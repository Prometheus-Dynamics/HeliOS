//! Rotations and poses: 3x3 matrices, row by row, and metres.

pub type Vec3 = [f64; 3];
pub type Mat3 = [[f64; 3]; 3];

/// A place and a turn: where `B` is in `A`, or what takes a point of `B` to `A`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub r: Mat3,
    pub t: Vec3,
}

/// A camera's optical frame (x right, y down, z forward) in a frame that is x forward, y left, z up.
pub const FLU_FROM_OPTICAL: Pose = Pose {
    r: [[0.0, 0.0, 1.0], [-1.0, 0.0, 0.0], [0.0, -1.0, 0.0]],
    t: [0.0; 3],
};

impl Pose {
    /// `A` from `C`, of `A` from `B` and `B` from `C`.
    pub fn then(&self, b: &Pose) -> Pose {
        let mut r = [[0.0; 3]; 3];
        for (i, row) in r.iter_mut().enumerate() {
            for (j, cell) in row.iter_mut().enumerate() {
                *cell = (0..3).map(|k| self.r[i][k] * b.r[k][j]).sum();
            }
        }
        Pose { r, t: self.at(b.t) }
    }

    pub fn inverse(&self) -> Pose {
        let r: Mat3 = std::array::from_fn(|i| std::array::from_fn(|j| self.r[j][i]));
        let t = Pose { r, t: [0.0; 3] }.at(self.t).map(|v| -v);
        Pose { r, t }
    }

    /// A point of `B`, in `A`.
    pub fn at(&self, p: Vec3) -> Vec3 {
        std::array::from_fn(|i| self.t[i] + (0..3).map(|k| self.r[i][k] * p[k]).sum::<f64>())
    }

    /// The turn as roll, pitch and yaw in degrees: about x, then y, then z, of the fixed axes.
    pub fn rpy(&self) -> Vec3 {
        let r = &self.r;
        let flat = r[0][0].hypot(r[1][0]);
        let pitch = (-r[2][0]).atan2(flat);
        if flat < 1e-9 {
            // Straight up or down: roll and yaw are one turn.
            return [
                0.0,
                pitch.to_degrees(),
                (-r[0][1]).atan2(r[1][1]).to_degrees(),
            ];
        }
        [
            r[2][1].atan2(r[2][2]).to_degrees(),
            pitch.to_degrees(),
            r[1][0].atan2(r[0][0]).to_degrees(),
        ]
    }

    /// Its six numbers as robot code reads them: x, y, z, then roll, pitch, yaw in degrees.
    pub fn six(&self) -> [f64; 6] {
        let [x, y, z] = self.t;
        let [roll, pitch, yaw] = self.rpy();
        [x, y, z, roll, pitch, yaw]
    }

    /// The other way round of [`Pose::six`].
    pub fn from_six([x, y, z, roll, pitch, yaw]: [f64; 6]) -> Pose {
        let (sr, cr) = roll.to_radians().sin_cos();
        let (sp, cp) = pitch.to_radians().sin_cos();
        let (sy, cy) = yaw.to_radians().sin_cos();
        Pose {
            r: [
                [cy * cp, cy * sp * sr - sy * cr, cy * sp * cr + sy * sr],
                [sy * cp, sy * sp * sr + cy * cr, sy * sp * cr - cy * sr],
                [-sp, cp * sr, cp * cr],
            ],
            t: [x, y, z],
        }
    }

    /// From a place and a quaternion (w, x, y, z), which need not be of unit length.
    pub fn from_quat(t: Vec3, q: [f64; 4]) -> Option<Pose> {
        let n = q.iter().map(|v| v * v).sum::<f64>().sqrt();
        if n.is_nan() || n < 1e-9 || t.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let [w, x, y, z] = q.map(|v| v / n);
        Some(Pose {
            r: [
                [
                    1.0 - 2.0 * (y * y + z * z),
                    2.0 * (x * y - w * z),
                    2.0 * (x * z + w * y),
                ],
                [
                    2.0 * (x * y + w * z),
                    1.0 - 2.0 * (x * x + z * z),
                    2.0 * (y * z - w * x),
                ],
                [
                    2.0 * (x * z - w * y),
                    2.0 * (y * z + w * x),
                    1.0 - 2.0 * (x * x + y * y),
                ],
            ],
            t,
        })
    }

    /// The turn as a quaternion (w, x, y, z).
    pub fn quat(&self) -> [f64; 4] {
        let [roll, pitch, yaw] = self.rpy().map(|v| v.to_radians() / 2.0);
        let (sr, cr) = roll.sin_cos();
        let (sp, cp) = pitch.sin_cos();
        let (sy, cy) = yaw.sin_cos();
        [
            cr * cp * cy + sr * sp * sy,
            sr * cp * cy - cr * sp * sy,
            cr * sp * cy + sr * cp * sy,
            cr * cp * sy - sr * sp * cy,
        ]
    }
}

pub fn length(v: Vec3) -> f64 {
    v.iter().map(|x| x * x).sum::<f64>().sqrt()
}

#[cfg(test)]
pub fn near(a: &[f64], b: &[f64], by: f64) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a - b).abs() <= by)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_numbers_and_back() {
        for six in [
            [1.0, -2.0, 0.5, 10.0, -20.0, 130.0],
            [0.0, 0.0, 0.0, 0.0, 0.0, -90.0],
            [4.0, 0.0, 0.0, -170.0, 60.0, 5.0],
        ] {
            let pose = Pose::from_six(six);
            assert!(near(&pose.six(), &six, 1e-9), "{:?}", pose.six());
            let again = Pose::from_quat(pose.t, pose.quat()).unwrap();
            assert!(near(&again.six(), &six, 1e-9), "{:?}", again.six());
            let none = pose.then(&pose.inverse());
            assert!(near(&none.six(), &[0.0; 6], 1e-9));
        }
        // Forward in the camera is forward on the robot.
        assert_eq!(FLU_FROM_OPTICAL.at([0.0, 0.0, 2.0]), [2.0, 0.0, 0.0]);
        assert_eq!(FLU_FROM_OPTICAL.at([1.0, 3.0, 0.0]), [0.0, -1.0, -3.0]);
        assert!(Pose::from_quat([0.0; 3], [0.0; 4]).is_none());
    }
}
