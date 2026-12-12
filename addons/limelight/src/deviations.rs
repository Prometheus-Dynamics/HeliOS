//! `stddevs` from the board's own uncertainty: Eidos's covariance of the solved pose (`robot_pose.covariance`, 36
//! numbers, the 6x6 matrix row by row in the order rotation x, y, z then translation x, y, z, a turn of the field's
//! axes on the left: a point `x` of the pose moves by `w x x + v`), as Limelight's twelve: MegaTag1's x, y, z (m),
//! roll, pitch, yaw (degrees), then MegaTag2's.
//!
//! MegaTag1 is the solved pose: its place moves by `w x place + v`. MegaTag2 takes the tags' centre from the solve and
//! puts the robot back from it with the heading it is given, so its place moves by `w x centre + v` (the solve, at
//! the tags) and by `e z x (place - centre)` for a heading `e` off: the heading's own deviation, times the distance
//! to the tags, across the line to them. Its yaw deviation is the heading's; its roll and pitch the solve's.

use crate::math::{Mat3, Pose, Vec3};

/// What MegaTag2 is made from besides the solve.
#[derive(Clone, Copy, Debug)]
pub struct Mt2 {
    /// The centre of the tags seen, on the field (m).
    pub centre: Vec3,
    /// The deviation of the heading it was given (degrees).
    pub heading: f64,
}

/// Twelve numbers: MegaTag1's six deviations, then MegaTag2's (MegaTag1's when there is no MegaTag2).
pub fn stddevs(robot: &Pose, covariance: &[f64; 36], mt2: Option<Mt2>) -> Option<[f64; 12]> {
    if covariance.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let c: [[f64; 6]; 6] = std::array::from_fn(|i| std::array::from_fn(|j| covariance[6 * i + j]));
    let ww: Mat3 = std::array::from_fn(|i| std::array::from_fn(|k| c[i][k]));
    let root = |v: f64| v.max(0.0).sqrt();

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
    let turn = [root(rpy[0][0]), root(rpy[1][1]), root(rpy[2][2])];

    let mt1 = at(&c, robot.t);
    let (mt2, mt2_turn) = match mt2 {
        Some(Mt2 { centre, heading }) => {
            let mut place = at(&c, centre);
            let e = heading.to_radians();
            let u = [-(robot.t[1] - centre[1]), robot.t[0] - centre[0], 0.0];
            for i in 0..3 {
                for k in 0..3 {
                    place[i][k] += e * e * u[i] * u[k];
                }
            }
            (place, [turn[0], turn[1], heading.abs()])
        }
        None => (mt1, turn),
    };
    Some([
        root(mt1[0][0]),
        root(mt1[1][1]),
        root(mt1[2][2]),
        turn[0],
        turn[1],
        turn[2],
        root(mt2[0][0]),
        root(mt2[1][1]),
        root(mt2[2][2]),
        mt2_turn[0],
        mt2_turn[1],
        mt2_turn[2],
    ])
}

/// The covariance of the solve's point `x` on the field: of `w x x + v`, that is `v - [x]x w`.
fn at(c: &[[f64; 6]; 6], x: Vec3) -> Mat3 {
    let s = skew(x);
    // J = [-[x]x, I] against [w; v].
    let j: [[f64; 6]; 3] = std::array::from_fn(|i| {
        std::array::from_fn(|m| {
            if m < 3 {
                -s[i][m]
            } else {
                f64::from(u8::from(m - 3 == i))
            }
        })
    });
    std::array::from_fn(|i| {
        std::array::from_fn(|k| {
            (0..6)
                .map(|a| j[i][a] * (0..6).map(|b| c[a][b] * j[k][b]).sum::<f64>())
                .sum()
        })
    })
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
            let given = Mt2 {
                centre: [6.0 + (i % 7) as f64 * 1e-3, 2.0, 1.0],
                heading: 1.0,
            };
            sum += stddevs(&robot, &c, Some(given)).unwrap()[6];
        }
        println!(
            "stddevs: {:.2} µs a frame ({sum:.0})",
            started.elapsed().as_secs_f64() * 1e6 / n as f64
        );
    }

    #[test]
    fn megatag1_keeps_the_solves_deviations_and_megatag2_adds_the_headings() {
        let robot = Pose::from_six([0.0, 0.0, 0.0, 0.0, 0.0, 30.0]);
        let d = stddevs(&robot, &diagonal(0.5, 0.02), None).unwrap();
        for i in 0..3 {
            assert!((d[i] - 0.02).abs() < 1e-9, "{d:?}");
            assert!((d[6 + i] - 0.02).abs() < 1e-9, "{d:?}");
            // The field's turn is the robot's roll, pitch and yaw for a robot on the floor, whichever way it faces.
            assert!((d[3 + i] - 0.5).abs() < 1e-3, "{d:?}");
        }
        let given = Mt2 {
            centre: robot.t,
            heading: 2.0,
        };
        let d = stddevs(&robot, &diagonal(0.5, 0.02), Some(given)).unwrap();
        assert!(
            (d[6] - 0.02).abs() < 1e-9 && (d[11] - 2.0).abs() < 1e-12,
            "{d:?}"
        );
    }

    #[test]
    fn a_turn_moves_a_place_away_from_the_field_origin_and_a_heading_one_away_from_the_tags() {
        // Only the solve's yaw is in doubt, by 1°: a robot 1 m along x moves along y by 1° of 1 m.
        let robot = Pose::from_six([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let rad = 1f64.to_radians();
        let d = stddevs(&robot, &diagonal(1.0, 0.0), None).unwrap();
        assert!(d[0].abs() < 1e-9 && (d[1] - rad).abs() < 1e-9, "{d:?}");
        // MegaTag2 with the tags at 3 m: the solve's 1° at them, and a heading 1° off swings the robot 2 m from them.
        let given = Mt2 {
            centre: [3.0, 0.0, 0.0],
            heading: 1.0,
        };
        let d = stddevs(&robot, &diagonal(1.0, 0.0), Some(given)).unwrap();
        assert!(d[6].abs() < 1e-9, "{d:?}");
        assert!((d[7] - 13f64.sqrt() * rad).abs() < 1e-9, "{d:?}");
        assert!(stddevs(&robot, &[f64::NAN; 36], None).is_none());
    }
}
