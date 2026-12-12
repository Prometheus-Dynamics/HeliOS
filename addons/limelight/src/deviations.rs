//! `stddevs` from the board's own uncertainty: Eidos's covariance of the solved pose (`robot_pose.covariance`, 36
//! numbers, the 6x6 matrix row by row in the order rotation x, y, z then translation x, y, z, a turn of the field's
//! axes on the left), as Limelight's twelve: MegaTag1's x, y, z (m), roll, pitch, yaw (degrees), then MegaTag2's.
//!
//! The rotation and the robot's place are moved together: a turn `w` of the pose about the field's axes moves the
//! robot by `w x lever` besides the translation's own part, `lever` being the robot's place less the point the
//! translation is of. MegaTag2 is given its turn by the robot, so its place's deviations are the place's given the
//! turn (the Gaussian conditioned on it); its turn is not measured, and its three turn deviations are the solve's own,
//! as MegaTag1's.

use crate::math::{Mat3, Pose, Vec3};

/// Twelve numbers: MegaTag1's six deviations, then MegaTag2's.
pub fn stddevs(robot: &Pose, covariance: &[f64; 36], lever: Vec3) -> Option<[f64; 12]> {
    if covariance.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let c: [[f64; 6]; 6] = std::array::from_fn(|i| std::array::from_fn(|j| covariance[6 * i + j]));
    // [w; place] = J [w; t]: J = [[I, 0], [-[lever]x, I]].
    let s = skew(lever);
    let mut j = [[0.0; 6]; 6];
    for i in 0..3 {
        j[i][i] = 1.0;
        j[3 + i][3 + i] = 1.0;
        for k in 0..3 {
            j[3 + i][k] = -s[i][k];
        }
    }
    let mut jc = [[0.0; 6]; 6];
    for (i, row) in jc.iter_mut().enumerate() {
        for (k, cell) in row.iter_mut().enumerate() {
            *cell = (0..6).map(|m| j[i][m] * c[m][k]).sum();
        }
    }
    let sigma: [[f64; 6]; 6] =
        std::array::from_fn(|i| std::array::from_fn(|k| (0..6).map(|m| jc[i][m] * j[k][m]).sum()));
    let block = |r: usize, cl: usize| -> Mat3 {
        std::array::from_fn(|i| std::array::from_fn(|k| sigma[r + i][cl + k]))
    };
    let (ww, pw, pp) = (block(0, 0), block(3, 0), block(3, 3));

    // Roll, pitch and yaw against the field's turn, by differences.
    let base = robot.rpy();
    let h = 1e-6;
    let mut jr = [[0.0; 3]; 3];
    for k in 0..3 {
        let mut w = [0.0; 3];
        w[k] = h;
        let turned = Pose {
            r: mul(rotation(w), robot.r),
            t: robot.t,
        }
        .rpy();
        for i in 0..3 {
            jr[i][k] = wrap(turned[i] - base[i]) / h;
        }
    }
    let rpy = mul(mul(jr, ww), transpose(jr));
    let root = |v: f64| v.max(0.0).sqrt();
    let turn = [root(rpy[0][0]), root(rpy[1][1]), root(rpy[2][2])];

    // The place given the turn: pp - pw ww^-1 wp.
    let given = match inverse(ww) {
        Some(wi) => {
            let k = mul(mul(pw, wi), transpose(pw));
            std::array::from_fn(|i| std::array::from_fn(|m| pp[i][m] - k[i][m]))
        }
        None => pp,
    };
    Some([
        root(pp[0][0]),
        root(pp[1][1]),
        root(pp[2][2]),
        turn[0],
        turn[1],
        turn[2],
        root(given[0][0]),
        root(given[1][1]),
        root(given[2][2]),
        turn[0],
        turn[1],
        turn[2],
    ])
}

fn wrap(deg: f64) -> f64 {
    (deg + 180.0).rem_euclid(360.0) - 180.0
}

fn skew([x, y, z]: Vec3) -> Mat3 {
    [[0.0, -z, y], [z, 0.0, -x], [-y, x, 0.0]]
}

fn mul(a: Mat3, b: Mat3) -> Mat3 {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

fn transpose(a: Mat3) -> Mat3 {
    std::array::from_fn(|i| std::array::from_fn(|j| a[j][i]))
}

/// A turn of `w` (radians) about its own axis.
fn rotation(w: Vec3) -> Mat3 {
    let angle = (w[0] * w[0] + w[1] * w[1] + w[2] * w[2]).sqrt();
    if angle < 1e-15 {
        return [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    }
    let k = skew(w.map(|v| v / angle));
    let k2 = mul(k, k);
    let (s, c) = angle.sin_cos();
    std::array::from_fn(|i| {
        std::array::from_fn(|j| f64::from(u8::from(i == j)) + s * k[i][j] + (1.0 - c) * k2[i][j])
    })
}

fn inverse(a: Mat3) -> Option<Mat3> {
    let det = a[0][0] * (a[1][1] * a[2][2] - a[1][2] * a[2][1])
        - a[0][1] * (a[1][0] * a[2][2] - a[1][2] * a[2][0])
        + a[0][2] * (a[1][0] * a[2][1] - a[1][1] * a[2][0]);
    let scale = a.iter().flatten().fold(0.0_f64, |m, v| m.max(v.abs()));
    if det.is_nan() || det.abs() <= 1e-12 * scale.powi(3) {
        return None;
    }
    let cof =
        |r0: usize, r1: usize, c0: usize, c1: usize| a[r0][c0] * a[r1][c1] - a[r0][c1] * a[r1][c0];
    let adj = [
        [cof(1, 2, 1, 2), -cof(0, 2, 1, 2), cof(0, 1, 1, 2)],
        [-cof(1, 2, 0, 2), cof(0, 2, 0, 2), -cof(0, 1, 0, 2)],
        [cof(1, 2, 0, 1), -cof(0, 2, 0, 1), cof(0, 1, 0, 1)],
    ];
    Some(adj.map(|row| row.map(|v| v / det)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagonal(rot_deg: f64, pos_m: f64) -> [f64; 36] {
        let mut c = [0.0; 36];
        for i in 0..3 {
            c[7 * i] = rot_deg.to_radians().powi(2);
            c[7 * (i + 3)] = pos_m.powi(2);
        }
        c
    }

    /// `cargo test --release -- --ignored --nocapture what_stddevs_cost`.
    #[test]
    #[ignore]
    fn what_stddevs_cost() {
        let robot = Pose::from_six([3.0, 2.0, 0.0, 1.0, -2.0, 30.0]);
        let mut c = diagonal(0.5, 0.02);
        c[2 * 6 + 4] = 1e-5;
        c[4 * 6 + 2] = 1e-5;
        let n = 1_000_000;
        let started = std::time::Instant::now();
        let mut sum = 0.0;
        for i in 0..n {
            let lever = [3.0 + (i % 7) as f64 * 1e-3, 2.0, 0.0];
            sum += stddevs(&robot, &c, lever).unwrap()[0];
        }
        println!(
            "stddevs: {:.2} µs a frame ({sum:.0})",
            started.elapsed().as_secs_f64() * 1e6 / n as f64
        );
    }

    #[test]
    fn a_pose_with_no_lever_keeps_its_own_deviations() {
        let robot = Pose::from_six([3.0, 2.0, 0.0, 0.0, 0.0, 30.0]);
        let d = stddevs(&robot, &diagonal(0.5, 0.02), [0.0; 3]).unwrap();
        for i in 0..3 {
            assert!((d[i] - 0.02).abs() < 1e-9, "{d:?}");
            assert!((d[6 + i] - 0.02).abs() < 1e-9, "{d:?}");
        }
        // The field's turn is the robot's roll, pitch and yaw for a robot on the floor, whichever way it faces.
        for i in 3..6 {
            assert!((d[i] - 0.5).abs() < 1e-3, "{d:?}");
        }
    }

    #[test]
    fn a_lever_turns_the_turn_into_place_and_the_given_turn_takes_it_back() {
        // The robot 1 m from the point the translation is of, along x: a yaw of sigma moves it along y.
        let robot = Pose::from_six([0.0; 6]);
        let d = stddevs(&robot, &diagonal(1.0, 0.0), [1.0, 0.0, 0.0]).unwrap();
        let along_y = 1f64.to_radians();
        assert!(d[0].abs() < 1e-9 && (d[1] - along_y).abs() < 1e-9, "{d:?}");
        // MegaTag2 is given the turn: nothing of it is left in its place.
        assert!(d[7].abs() < 1e-9, "{d:?}");
    }

    #[test]
    fn a_turn_correlated_with_place_is_taken_out_given_the_turn() {
        // Yaw and y move together (one tag far ahead): given the yaw, y is known better.
        let mut c = diagonal(1.0, 0.05);
        let (w, p) = (1f64.to_radians(), 0.05);
        c[2 * 6 + 4] = 0.9 * w * p;
        c[4 * 6 + 2] = 0.9 * w * p;
        let d = stddevs(&Pose::from_six([0.0; 6]), &c, [0.0; 3]).unwrap();
        assert!((d[1] - 0.05).abs() < 1e-9);
        assert!((d[7] - 0.05 * (1.0 - 0.81f64).sqrt()).abs() < 1e-9, "{d:?}");
        assert!(stddevs(&Pose::from_six([0.0; 6]), &[f64::NAN; 36], [0.0; 3]).is_none());
    }
}
