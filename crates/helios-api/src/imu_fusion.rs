//! Smooth 9-axis Mahony IMU orientation filter (accelerometer + gyroscope + magnetometer)
//! with automatic stillness gyro-bias estimation and low-jitter stationary tilt filtering.
//!
//! Conventions match `lemnos-driver-orientation` (ZYX intrinsic Euler, world Z up, X magnetic north):
//! - `accel` in m/s² (specific force: `[0, 0, +9.81]` when level upright)
//! - `gyro` in rad/s
//! - `mag` in Tesla (or µT; auto-normalized since values `< 1e-2` are converted `T -> µT`)

const G: f64 = 9.80665;
const FIELD_MIN_UT: f64 = 15.0;
const FIELD_MAX_UT: f64 = 85.0;
const FIELD_TOL: f64 = 0.20;
const STILL_GYRO_RAD_S: f64 = 0.045;
const STILL_ACCEL_ERR_M_S2: f64 = 0.65;
const STILL_HOLD_S: f64 = 0.25;
const AUTO_BIAS_MAX_RAD_S: f64 = 0.10;
const KP_DYNAMIC: f64 = 0.80;
const KP_SETTLED: f64 = 0.04;
const KP_MAG: f64 = 0.18;
const KP_MAG_SETTLED: f64 = 0.015;
const KI_ACCEL: f64 = 0.02;
/// Stationary angular deadband (rad) for tilt & yaw error when settled still — suppresses BMM150
/// magnetometer (~1–2° raw) and MEMS accelerometer micro-jitter while preserving full dynamic response.
const STILL_TILT_DEADBAND_RAD: f64 = 0.002;
const STILL_YAW_DEADBAND_RAD: f64 = 0.025;
/// Output hold hysteresis (rad) when settled still: tiny sub-0.06° residuals won't visibly wiggle
/// the 3D viewport, while any real motion immediately breaks stillness and tracks with zero lag.
const STILL_OUT_HOLD_RAD: f64 = 0.001;

#[derive(Clone, Copy, Debug)]
struct Quat {
    w: f64,
    x: f64,
    y: f64,
    z: f64,
}

impl Quat {
    const IDENTITY: Self = Self {
        w: 1.0,
        x: 0.0,
        y: 0.0,
        z: 0.0,
    };

    fn normalized(self) -> Self {
        let n = self
            .w
            .algebraic_mul(self.w)
            .algebraic_add(self.x.algebraic_mul(self.x))
            .algebraic_add(self.y.algebraic_mul(self.y))
            .algebraic_add(self.z.algebraic_mul(self.z))
            .sqrt();
        if n > 1e-12 {
            let inv = 1.0_f64.algebraic_div(n);
            Self {
                w: self.w.algebraic_mul(inv),
                x: self.x.algebraic_mul(inv),
                y: self.y.algebraic_mul(inv),
                z: self.z.algebraic_mul(inv),
            }
        } else {
            Self::IDENTITY
        }
    }

    fn conj(self) -> Self {
        Self {
            w: self.w,
            x: -self.x,
            y: -self.y,
            z: -self.z,
        }
    }

    fn mul(self, o: Self) -> Self {
        Self {
            w: self
                .w
                .algebraic_mul(o.w)
                .algebraic_sub(self.x.algebraic_mul(o.x))
                .algebraic_sub(self.y.algebraic_mul(o.y))
                .algebraic_sub(self.z.algebraic_mul(o.z)),
            x: self
                .w
                .algebraic_mul(o.x)
                .algebraic_add(self.x.algebraic_mul(o.w))
                .algebraic_add(self.y.algebraic_mul(o.z))
                .algebraic_sub(self.z.algebraic_mul(o.y)),
            y: self
                .w
                .algebraic_mul(o.y)
                .algebraic_sub(self.x.algebraic_mul(o.z))
                .algebraic_add(self.y.algebraic_mul(o.w))
                .algebraic_add(self.z.algebraic_mul(o.x)),
            z: self
                .w
                .algebraic_mul(o.z)
                .algebraic_add(self.x.algebraic_mul(o.y))
                .algebraic_sub(self.y.algebraic_mul(o.x))
                .algebraic_add(self.z.algebraic_mul(o.w)),
        }
    }

    fn rotate(self, v: [f64; 3]) -> [f64; 3] {
        let qv = Self {
            w: 0.0,
            x: v[0],
            y: v[1],
            z: v[2],
        };
        let r = self.mul(qv).mul(self.conj());
        [r.x, r.y, r.z]
    }

    fn from_euler_rad(roll: f64, pitch: f64, yaw: f64) -> Self {
        let (sr, cr) = (0.5 * roll).sin_cos();
        let (sp, cp) = (0.5 * pitch).sin_cos();
        let (sy, cy) = (0.5 * yaw).sin_cos();
        Self {
            w: cy * cp * cr + sy * sp * sr,
            x: cy * cp * sr - sy * sp * cr,
            y: cy * sp * cr + sy * cp * sr,
            z: sy * cp * cr - cy * sp * sr,
        }
        .normalized()
    }

    fn euler_rad(self) -> [f64; 3] {
        let sinr_cosp = 2.0 * (self.w * self.x + self.y * self.z);
        let cosr_cosp = 1.0 - 2.0 * (self.x * self.x + self.y * self.y);
        let roll = sinr_cosp.atan2(cosr_cosp);

        let sinp = (2.0 * (self.w * self.y - self.z * self.x)).clamp(-1.0, 1.0);
        let pitch = sinp.asin();

        let siny_cosp = 2.0 * (self.w * self.z + self.x * self.y);
        let cosy_cosp = 1.0 - 2.0 * (self.y * self.y + self.z * self.z);
        let yaw = siny_cosp.atan2(cosy_cosp);
        [roll, pitch, yaw]
    }
}

fn norm3(v: [f64; 3]) -> f64 {
    v[0].algebraic_mul(v[0])
        .algebraic_add(v[1].algebraic_mul(v[1]))
        .algebraic_add(v[2].algebraic_mul(v[2]))
        .sqrt()
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0].algebraic_mul(b[0])
        .algebraic_add(a[1].algebraic_mul(b[1]))
        .algebraic_add(a[2].algebraic_mul(b[2]))
}

fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1].algebraic_mul(b[2])
            .algebraic_sub(a[2].algebraic_mul(b[1])),
        a[2].algebraic_mul(b[0])
            .algebraic_sub(a[0].algebraic_mul(b[2])),
        a[0].algebraic_mul(b[1])
            .algebraic_sub(a[1].algebraic_mul(b[0])),
    ]
}

fn integrate(q: Quat, omega: [f64; 3], dt: f64) -> Quat {
    let w_mag = norm3(omega);
    let half = 0.5 * w_mag * dt;
    let dq = if half > 1e-6 {
        let (s, c) = half.sin_cos();
        let k = s / w_mag;
        Quat {
            w: c,
            x: omega[0] * k,
            y: omega[1] * k,
            z: omega[2] * k,
        }
    } else {
        Quat {
            w: 1.0,
            x: 0.5 * omega[0] * dt,
            y: 0.5 * omega[1] * dt,
            z: 0.5 * omega[2] * dt,
        }
    };
    q.mul(dq).normalized()
}

fn heading_from_mag(roll: f64, pitch: f64, mag_dir: [f64; 3]) -> f64 {
    let level = Quat::from_euler_rad(roll, pitch, 0.0);
    let u = level.rotate(mag_dir);
    -u[1].atan2(u[0])
}

fn normalize_mag_ut(mag: [f64; 3]) -> Option<([f64; 3], f64)> {
    let raw_norm = norm3(mag);
    if !raw_norm.is_finite() || raw_norm < 1e-9 {
        return None;
    }
    // Lemnos BMM150 publishes Tesla (~5e-5 T); convert to µT when magnitude < 1e-2.
    let scale = if raw_norm < 1e-2 { 1e6 } else { 1.0 };
    let ut = [mag[0] * scale, mag[1] * scale, mag[2] * scale];
    let mag_ut = raw_norm * scale;
    Some(([ut[0] / mag_ut, ut[1] / mag_ut, ut[2] / mag_ut], mag_ut))
}

#[derive(Clone, Debug)]
pub struct ImuFusion {
    q: Quat,
    out_q: Quat,
    initialized: bool,
    last_t_s: Option<f64>,
    gyro_bias: [f64; 3],
    integral: [f64; 3],
    still_s: f64,
    accel_lpf: [f64; 3],
    mag_lpf: Option<[f64; 3]>,
    field_ref_ut: Option<f64>,
    mag_active: bool,
}

impl Default for ImuFusion {
    fn default() -> Self {
        Self {
            q: Quat::IDENTITY,
            out_q: Quat::IDENTITY,
            initialized: false,
            last_t_s: None,
            gyro_bias: [0.0; 3],
            integral: [0.0; 3],
            still_s: 0.0,
            accel_lpf: [0.0, 0.0, G],
            mag_lpf: None,
            field_ref_ut: None,
            mag_active: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FusedAttitude {
    pub quat: [f64; 4],
    pub euler_deg: [f64; 3],
    pub mag_used: bool,
}

impl FusedAttitude {
    /// Lemnos orientation/1 publishes ZYX angles. Keep its choice of Euler angles
    /// even at the pitch singularity, and give quaternion clients the same pose.
    pub fn from_euler_rad(angles: [f64; 3]) -> Self {
        let [roll, pitch, yaw] = angles;
        let q = Quat::from_euler_rad(roll, pitch, yaw);
        Self {
            quat: [q.w, q.x, q.y, q.z],
            euler_deg: angles.map(f64::to_degrees),
            mag_used: false,
        }
    }

    pub fn from_quat([w, x, y, z]: [f64; 4]) -> Option<Self> {
        let norm_sq = w * w + x * x + y * y + z * z;
        if !norm_sq.is_finite() || norm_sq < 1e-12 {
            return None;
        }
        let q = Quat { w, x, y, z }.normalized();
        Some(Self {
            quat: [q.w, q.x, q.y, q.z],
            euler_deg: q.euler_rad().map(f64::to_degrees),
            mag_used: false,
        })
    }
}

impl ImuFusion {
    pub fn update(
        &mut self,
        t_s: f64,
        accel: [f64; 3],
        gyro: [f64; 3],
        mag: Option<[f64; 3]>,
    ) -> FusedAttitude {
        let a_mag = norm3(accel);
        let accel_valid = a_mag.is_finite() && (a_mag - G).abs() < 0.5 * G;

        // Validate magnetometer against Earth-field plausibility and running reference.
        let mut mag_dir: Option<[f64; 3]> = None;
        if let Some(m) = mag
            && let Some((dir, ut)) = normalize_mag_ut(m)
            && (FIELD_MIN_UT..=FIELD_MAX_UT).contains(&ut)
        {
            let disturbed = self
                .field_ref_ut
                .is_some_and(|r| (ut - r).abs() > FIELD_TOL * r);
            if !disturbed {
                self.field_ref_ut = Some(match self.field_ref_ut {
                    None => ut,
                    Some(r) => r + 0.01 * (ut - r),
                });
                mag_dir = Some(dir);
            }
        }
        self.mag_active = mag_dir.is_some();

        if !self.initialized {
            let (roll, pitch) = if accel_valid {
                self.accel_lpf = accel;
                (
                    accel[1].atan2(accel[2]),
                    (-accel[0]).atan2((accel[1] * accel[1] + accel[2] * accel[2]).sqrt()),
                )
            } else {
                (0.0, 0.0)
            };
            let yaw = mag_dir
                .map(|m| {
                    self.mag_lpf = Some(m);
                    heading_from_mag(roll, pitch, m)
                })
                .unwrap_or(0.0);
            self.q = Quat::from_euler_rad(roll, pitch, yaw);
            self.out_q = self.q;
            self.initialized = true;
            self.last_t_s = Some(t_s);
            return self.current();
        }

        let dt = self
            .last_t_s
            .map(|prev| (t_s - prev).clamp(0.0, 0.25))
            .unwrap_or(0.01);
        self.last_t_s = Some(t_s);
        if dt <= 1e-6 {
            return self.current();
        }

        // Low-pass filter accelerometer slightly (tau ~ 40 ms) to suppress high-frequency MEMS noise
        // before gravity comparison while staying responsive to real tilts.
        if accel_valid {
            let alpha = (dt / (0.04 + dt)).clamp(0.0, 1.0);
            for i in 0..3 {
                self.accel_lpf[i] += alpha * (accel[i] - self.accel_lpf[i]);
            }
        }

        let gyro_corr = [
            gyro[0] - self.gyro_bias[0],
            gyro[1] - self.gyro_bias[1],
            gyro[2] - self.gyro_bias[2],
        ];
        let gyro_mag = norm3(gyro_corr);

        // Detect genuine stillness for bias capture and quiet stationary holding.
        let is_still = gyro_mag < STILL_GYRO_RAD_S && (a_mag - G).abs() < STILL_ACCEL_ERR_M_S2;
        if is_still {
            self.still_s = (self.still_s + dt).min(10.0);
            if self.still_s >= STILL_HOLD_S {
                let bias_alpha = (dt / (0.5 + dt)).clamp(0.0, 1.0);
                for i in 0..3 {
                    self.gyro_bias[i] = (self.gyro_bias[i]
                        + bias_alpha * (gyro[i] - self.gyro_bias[i]))
                        .clamp(-AUTO_BIAS_MAX_RAD_S, AUTO_BIAS_MAX_RAD_S);
                }
            }
        } else {
            self.still_s = 0.0;
        }
        let settled_still = self.still_s >= STILL_HOLD_S;

        // Recompute bias-corrected gyro after bias update; apply tiny noise deadband only when settled still.
        let mut g = [
            gyro[0] - self.gyro_bias[0],
            gyro[1] - self.gyro_bias[1],
            gyro[2] - self.gyro_bias[2],
        ];
        if settled_still && norm3(g) < 0.012 {
            g = [0.0; 3];
        }

        let q_pred = integrate(self.q, g, dt);
        let v = q_pred.conj().rotate([0.0, 0.0, 1.0]);

        let mut e_accel = [0.0; 3];
        let mut kp_eff = KP_DYNAMIC;
        if accel_valid {
            let al_mag = norm3(self.accel_lpf);
            if al_mag > 1e-6 {
                let a_dir = [
                    self.accel_lpf[0] / al_mag,
                    self.accel_lpf[1] / al_mag,
                    self.accel_lpf[2] / al_mag,
                ];
                let cross_av = cross3(a_dir, v);
                let sin_err = norm3(cross_av);
                let theta = sin_err.atan2(dot3(a_dir, v));
                // Smoothly drop accel proportional gain when stationary and already aligned (< 1.5°),
                // and deadband sub-0.1° residual noise while settled still.
                if settled_still && theta < STILL_TILT_DEADBAND_RAD {
                    kp_eff = 0.0;
                } else if settled_still && theta < 0.026 {
                    kp_eff = KP_SETTLED;
                }
                let trust = (1.0 - ((a_mag - G).abs() / (0.5 * G))).clamp(0.0, 1.0);
                e_accel = [
                    cross_av[0] * trust,
                    cross_av[1] * trust,
                    cross_av[2] * trust,
                ];
            }
        }

        // Low-pass filter magnetometer direction (tau 0.15s dynamic, 1.2s when settled still)
        // so raw BMM150 ~1-2° heading jitter never wiggles yaw while stationary.
        let mag_filtered = mag_dir.map(|m| {
            let tau = if settled_still { 1.2 } else { 0.15 };
            let alpha = (dt / (tau + dt)).clamp(0.0, 1.0);
            let next = match self.mag_lpf {
                None => m,
                Some(prev) => {
                    let v = [
                        prev[0] + alpha * (m[0] - prev[0]),
                        prev[1] + alpha * (m[1] - prev[1]),
                        prev[2] + alpha * (m[2] - prev[2]),
                    ];
                    let vn = norm3(v);
                    if vn > 1e-9 {
                        [v[0] / vn, v[1] / vn, v[2] / vn]
                    } else {
                        m
                    }
                }
            };
            self.mag_lpf = Some(next);
            next
        });

        // Decoupled world-Z magnetometer heading correction (zero roll/pitch cross-talk).
        let mut e_mag = [0.0; 3];
        if let Some(m) = mag_filtered {
            let h = q_pred.rotate(m);
            let bx = (h[0] * h[0] + h[1] * h[1]).sqrt();
            if bx > 1e-6 {
                let yaw_err = (-h[1]).atan2(h[0]);
                // Deadband tiny stationary magnetometer noise (< ~1.4°) and use gentle gain when still.
                let mag_gain = if settled_still && yaw_err.abs() < STILL_YAW_DEADBAND_RAD {
                    0.0
                } else if settled_still && yaw_err.abs() < 0.08 {
                    KP_MAG_SETTLED
                } else {
                    KP_MAG
                };
                let z_corr = yaw_err.clamp(-1.0, 1.0) * mag_gain;
                e_mag = [v[0] * z_corr, v[1] * z_corr, v[2] * z_corr];
            }
        }

        if settled_still {
            let keep = (1.0 - dt / 0.15).clamp(0.0, 1.0);
            for i in &mut self.integral {
                *i *= keep;
            }
        } else {
            for i in 0..3 {
                self.integral[i] = (self.integral[i] + KI_ACCEL * e_accel[i] * dt).clamp(-0.2, 0.2);
            }
        }

        let omega = [
            g[0] + kp_eff * e_accel[0] + e_mag[0] + self.integral[0],
            g[1] + kp_eff * e_accel[1] + e_mag[1] + self.integral[1],
            g[2] + kp_eff * e_accel[2] + e_mag[2] + self.integral[2],
        ];
        self.q = integrate(self.q, omega, dt);

        // Hold rock-solid output quaternion while settled still unless the underlying estimate
        // shifts beyond STILL_OUT_HOLD_RAD; break immediately with zero lag on real motion.
        if settled_still {
            let dot = (self.out_q.w * self.q.w
                + self.out_q.x * self.q.x
                + self.out_q.y * self.q.y
                + self.out_q.z * self.q.z)
                .abs()
                .min(1.0);
            let ang = 2.0 * dot.acos();
            if ang >= STILL_OUT_HOLD_RAD {
                self.out_q = self.q;
            }
        } else {
            self.out_q = self.q;
        }
        self.current()
    }

    fn current(&self) -> FusedAttitude {
        let e = self.out_q.euler_rad();
        let deg = 180.0 / std::f64::consts::PI;
        FusedAttitude {
            quat: [self.out_q.w, self.out_q.x, self.out_q.y, self.out_q.z],
            euler_deg: [e[0] * deg, e[1] * deg, e[2] * deg],
            mag_used: self.mag_active,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stationary_noise_jitter_is_under_0_03_deg() {
        let mut f = ImuFusion::default();
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        let mut next_noise = |amp: f64| -> f64 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let u = ((seed >> 33) as f64) / ((1u64 << 31) as f64) - 1.0;
            u * amp
        };

        let mut rolls = Vec::new();
        let mut pitches = Vec::new();
        let mut yaws = Vec::new();
        for step in 0..600 {
            let t = step as f64 * 0.01;
            let accel = [
                1.15 + next_noise(0.10),
                0.65 + next_noise(0.10),
                -9.80 + next_noise(0.12),
            ];
            let gyro = [
                0.005 + next_noise(0.006),
                -0.004 + next_noise(0.006),
                0.003 + next_noise(0.005),
            ];
            let mag = Some([
                5.9e-5 + next_noise(1.5e-6),
                -2.3e-5 + next_noise(1.5e-6),
                -2.6e-5 + next_noise(1.5e-6),
            ]);
            let out = f.update(t, accel, gyro, mag);
            if step >= 300 {
                rolls.push(out.euler_deg[0]);
                pitches.push(out.euler_deg[1]);
                yaws.push(out.euler_deg[2]);
            }
        }
        let span = |xs: &[f64]| {
            xs.iter().copied().fold(f64::NEG_INFINITY, f64::max)
                - xs.iter().copied().fold(f64::INFINITY, f64::min)
        };
        assert!(
            span(&rolls) < 0.005,
            "roll jitter too large: {}",
            span(&rolls)
        );
        assert!(
            span(&pitches) < 0.005,
            "pitch jitter too large: {}",
            span(&pitches)
        );
        assert!(span(&yaws) < 0.005, "yaw jitter too large: {}", span(&yaws));

        // Verify real motion immediately wakes tracking without sticky deadband lag.
        let yaw_before = *yaws.last().unwrap();
        let mut last = f.current();
        for step in 600..650 {
            let t = step as f64 * 0.01;
            last = f.update(t, [1.15, 0.65, -9.80], [0.0, 0.0, 0.6], None);
        }
        let delta_yaw = (last.euler_deg[2] - yaw_before).abs();
        assert!(
            delta_yaw > 12.0,
            "motion should immediately break stillness: delta_yaw={delta_yaw}"
        );
    }

    #[test]
    fn nine_axis_magnetometer_locks_heading_and_rejects_spike() {
        let mut f = ImuFusion::default();
        // Start level, pointing 30 deg west of magnetic north (mag in body is rotated -30 deg).
        let yaw_true = 30.0_f64.to_radians();
        let mag_body = [40e-6 * yaw_true.cos(), -40e-6 * yaw_true.sin(), -35e-6];
        let mut last = f.update(0.0, [0.0, 0.0, G], [0.0; 3], Some(mag_body));
        assert!(
            (last.euler_deg[2] - 30.0).abs() < 0.5,
            "init yaw={}",
            last.euler_deg[2]
        );
        assert!(last.mag_used);

        // Inject a 300 µT magnetic iron disturbance — must be rejected cleanly.
        for i in 1..50 {
            last = f.update(
                i as f64 * 0.01,
                [0.0, 0.0, G],
                [0.0; 3],
                Some([300e-6, 150e-6, -50e-6]),
            );
            assert!(!last.mag_used);
        }
        assert!(
            (last.euler_deg[2] - 30.0).abs() < 0.5,
            "yaw drifted on spike: {}",
            last.euler_deg[2]
        );
    }
}
