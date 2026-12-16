//! AprilTag pose quality for WPILib. The detector homography seeds the rotation.
//! Orthogonal iteration estimates the error in object space using undistorted rays.
//! A second solution is meaningful only if there is another local minimum in tilt.
use super::linalg::{M3, mat_vec, solve};

type V = [f64; 3];
type Axes = [V; 2];
type Quad = [V; 4];

fn dot(a: V, b: V) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: V, b: V) -> V {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn add(a: V, b: V) -> V {
    std::array::from_fn(|i| a[i] + b[i])
}
fn mul(a: V, s: f64) -> V {
    a.map(|x| x * s)
}
fn unit(a: V) -> Option<V> {
    let norm = dot(a, a).sqrt();
    (norm.is_normal()).then(|| mul(a, norm.recip()))
}

// The closest pair of orthonormal columns to a 3 x 2 matrix. The tag is planar,
// so this is the polar factor needed for both the seed and the Procrustes step.
fn polar(a: V, b: V) -> Option<Axes> {
    let n = unit(cross(a, b))?;
    let x = unit(add(a, cross(b, n)))?;
    Some([x, cross(n, x)])
}

#[derive(Copy, Clone)]
pub(crate) struct Fit {
    xy: Axes,
    pub t: V,
    pub error: f64,
}

impl Fit {
    pub(crate) fn rotation(self) -> M3 {
        let [x, y] = self.xy;
        let z = cross(x, y);
        std::array::from_fn(|i| [x[i], y[i], z[i]])
    }
}

struct Problem {
    rays: Quad,
    xy: [[f64; 2]; 4],
    inverse: M3,
    iterations: usize,
}
impl Problem {
    fn points(&self, [x, y]: Axes) -> Quad {
        self.xy.map(|[u, v]| add(mul(x, u), mul(y, v)))
    }
    fn normal(&self, p: V, i: usize) -> V {
        let d = self.rays[i];
        add(p, mul(d, -dot(p, d)))
    }
    // Solve sum (I - d dᵀ) (R p + t) = 0. The inverse is constant across all fits.
    fn translation(&self, p: &Quad) -> V {
        let sum = p
            .iter()
            .enumerate()
            .fold([0.; 3], |acc, (i, &q)| add(acc, self.normal(q, i)));
        mat_vec(&self.inverse, mul(sum, -1.))
    }
    fn residuals(&self, p: Quad, t: V) -> Quad {
        std::array::from_fn(|i| self.normal(add(p[i], t), i))
    }
    fn iterate(&self, mut xy: Axes) -> Option<Fit> {
        let mut fit = Fit {
            xy,
            t: [0.; 3],
            error: f64::INFINITY,
        };
        for _ in 0..self.iterations {
            let p = self.points(xy);
            let t = self.translation(&p);
            // Centring cancels since the four object points sum to zero.
            let mut a = [0.; 3];
            let mut b = [0.; 3];
            for ((point, d), [x, y]) in p.into_iter().zip(self.rays).zip(self.xy) {
                let q = mul(d, dot(d, add(point, t)));
                a = add(a, mul(q, x));
                b = add(b, mul(q, y));
            }
            xy = polar(a, b)?;
            let error = self
                .residuals(self.points(xy), t)
                .into_iter()
                .map(|v| dot(v, v))
                .sum::<f64>();
            if !error.is_finite() {
                return None;
            }
            let delta = (fit.error - error).abs();
            fit = Fit { xy, t, error };
            // WPILib stops on absolute change in squared object-space error.
            if delta < 1e-7 {
                break;
            }
        }
        Some(fit)
    }
    fn other(&self, fit: Fit) -> Option<Axes> {
        // Rotate the tag basis in its plane so only its first axis tilts
        // along the view direction. This leaves a one-dimensional search.
        let z = unit(fit.t)?;
        let [x, y] = fit.xy;
        let (u, v) = (-dot(x, z), -dot(y, z));
        let r = u.hypot(v);
        let (c, s) = if r > 1e-15 { (u / r, v / r) } else { (1., 0.) };
        let axis = unit(add(mul(x, -s), mul(y, c)))?;
        let across = cross(axis, z);
        let start = r.atan2(dot(cross(x, y), z));
        let rot = |a: V, b: V| [add(mul(a, c), mul(b, -s)), add(mul(a, s), mul(b, c))];
        // For w = tan(tilt/2), the unscaled rotated corner, its optimal
        // translation and its residual are quadratic in w. The objective is
        // ||p + q w + r w²||² / (1 + w²)². Its stationary points solve a quartic.
        let zero = [0.; 3];
        let residual = |axes: Axes| {
            let pts = self.points(axes);
            self.residuals(pts, self.translation(&pts))
        };
        let p = residual(rot(across, axis));
        let q = residual(rot(mul(z, -2.), zero));
        let r = residual(rot(mul(across, -1.), axis));
        let product = |a: Quad, b: Quad| a.into_iter().zip(b).map(|(u, v)| dot(u, v)).sum::<f64>();
        let a = product(p, p);
        let b = 2. * product(p, q);
        let c = product(q, q) + 2. * product(p, r);
        let d = 2. * product(q, r);
        let e = product(r, r);
        let coeff = [b, 2. * c - 4. * a, 3. * (d - b), 4. * e - 2. * c, -d];
        let mut roots = [0.; 4];
        let n = real_roots(&coeff, &mut roots);
        let mut other = None;
        for &w in &roots[..n] {
            let slope = coeff[1] + w * (2. * coeff[2] + w * (3. * coeff[3] + 4. * coeff[4] * w));
            let angle = 2. * w.atan();
            if slope <= 0. || (angle - start).abs() <= 0.1 {
                continue;
            }
            // As in AprilTag, multiple competing new minima are inconclusive.
            if other.is_some() {
                return None;
            }
            let (sin, cos) = angle.sin_cos();
            other = Some(rot(add(mul(across, cos), mul(z, -sin)), axis));
        }
        other
    }
}

// Isolate real roots between consecutive stationary points, then bisect.
// Only simple extrema are needed and the half-angle search is bounded.
fn real_roots(a: &[f64], roots: &mut [f64; 4]) -> usize {
    const LIMIT: f64 = 1000.;
    if a.len() == 2 {
        let x = -a[0] / a[1];
        if x.abs() < LIMIT {
            roots[0] = x;
            return 1;
        }
        return 0;
    }
    let mut deriv = [0.; 4];
    for (i, &k) in a.iter().enumerate().skip(1) {
        deriv[i - 1] = k * i as f64;
    }
    let mut ends = [0.; 4];
    let n = real_roots(&deriv[..a.len() - 1], &mut ends);
    ends[n] = LIMIT;
    let value = |x: f64| a.iter().rev().fold(0., |v, &k| v * x + k);
    let mut left = -LIMIT;
    let mut count = 0;
    for &right in &ends[..=n] {
        let neg = value(left) < 0.;
        if neg != (value(right) < 0.) {
            let (mut l, mut h) = (left, right);
            for _ in 0..55 {
                let m = (l + h) * 0.5;
                if (value(m) < 0.) == neg {
                    l = m;
                } else {
                    h = m;
                }
            }
            roots[count] = (l + h) * 0.5;
            count += 1;
        }
        left = right;
    }
    count
}

pub(crate) fn score(
    h: &[f64; 9],
    corners: &[f64; 8],
    side: f64,
    [fx, fy, cx, cy]: [f64; 4],
    iterations: usize,
) -> Option<(Fit, Option<Fit>)> {
    if iterations == 0 || !(fx > 0. && fy > 0. && side > 0.) || !h.iter().all(|x| x.is_finite()) || h[8] == 0. {
        return None;
    }
    // The first two columns of K⁻¹ H determine the initial orientation.
    // Keep the detector homography even when the corners were undistorted later.
    let col = |i: usize| [(h[i] - cx * h[i + 6]) / fx, (h[i + 3] - cy * h[i + 6]) / fy, h[i + 6]];
    let sign = h[8].signum();
    let seed = polar(mul(col(0), sign), mul(col(1), sign))?;
    // AprilTag rays are in the supplied convention. The half-pixel correction
    // belongs only to the separate Eidos fit.
    let mut rays = [[0.; 3]; 4];
    for (i, d) in rays.iter_mut().enumerate() {
        *d = unit([(corners[2 * i] - cx) / fx, (corners[2 * i + 1] - cy) / fy, 1.])?;
    }
    let matrix: M3 = std::array::from_fn(|i| {
        std::array::from_fn(|j| (if i == j { 4. } else { 0. }) - rays.iter().map(|p| p[i] * p[j]).sum::<f64>())
    });
    // The matrix is symmetric, so the solved columns are also the inverse rows.
    let inverse = [
        solve(matrix, [1., 0., 0.])?,
        solve(matrix, [0., 1., 0.])?,
        solve(matrix, [0., 0., 1.])?,
    ];
    let a = side / 2.;
    let problem = Problem {
        rays,
        xy: [[-a, a], [a, a], [a, -a], [-a, -a]],
        inverse,
        iterations,
    };
    let first = problem.iterate(seed)?;
    let other = problem.other(first).and_then(|seed| problem.iterate(seed));
    Some((first, other))
}
