//! The board's own IMU as a Limelight's: a heading of its own for MegaTag2 (`imumode_set` 2 to 4), and the `imu` key.
//!
//! Lemnos publishes the board's BMI088 on `lemnos.imu.values` (contract `imu/1`): acceleration x, y, z in m/s², angular
//! rate x, y, z in rad/s, then `live`, in the chip's own axes, each sample stamped with CLOCK_MONOTONIC as it was read
//! (the clock Styx stamps frames with), and a field only when it changed. The heading is the gyro's rate about the
//! up the accelerometer finds, summed: it needs no knowledge of how the chip sits in the board or the board in the
//! robot, only that the robot drives on a level floor. Lemnos's own `orientation` yaw is not used: it is a yaw about
//! the chip's z, which on a Raze is not up.

use std::collections::VecDeque;

use crate::math::{Vec3, length};

/// Standard gravity, m/s².
const G: f64 = 9.80665;
/// An accelerometer reading this near to 1 g is taken as the way up.
const NEAR_G: f64 = 0.03 * G;
/// How much each such reading moves the up found so far.
const UP_STEP: f64 = 0.02;
/// Still: every rate under this (rad/s, 1.1°/s) and the accelerometer near 1 g, for [`STILL_FOR`].
const STILL_RATE: f64 = 0.02;
const STILL_FOR: u64 = 500_000_000;
/// How much each still reading moves the gyro's bias about up.
const BIAS_STEP: f64 = 0.01;
/// Two gyro readings further apart than this (ns) are not summed across: the turn between them is lost.
const GAP: u64 = 50_000_000;
/// How much heading is kept, to find a frame's (ns).
const KEEP: u64 = 2_000_000_000;
/// How the summed heading strays (1 sigma): the gyro's white noise (a BMI088's 0.014 °/s/√Hz, as degrees per √s),
/// what is left of its bias after learning it while still (°/s), and what turning adds (degrees per √degree turned:
/// up found a little off while the robot speeds and turns, a walk rather than a steady scale error). The last is
/// fitted to drive2's P1 on its four boards (82% of errors within one deviation, 96% within two).
const NOISE: f64 = 0.014;
const BIAS_LEFT: f64 = 0.01;
const TURNING: f64 = 0.008;

/// The board's IMU, as it is read.
#[derive(Debug, Default)]
pub struct Imu {
    /// The newest of each field, and the time of the readings not yet used.
    accel: Vec3,
    rate: Vec3,
    accel_at: Option<u64>,
    rate_at: Option<u64>,
    /// Up, in the chip's axes, once found.
    up: Option<Vec3>,
    /// The gyro's bias about up, rad/s.
    bias: f64,
    still_since: Option<u64>,
    last: Option<(u64, Vec3)>,
    /// The summed heading (rad, counter-clockwise seen from above), how far it has turned either way (rad), the
    /// turn lost in gaps (its variance, rad²), and their recent history.
    heading: f64,
    turned: f64,
    lost: f64,
    history: VecDeque<Mark>,
    /// Readings more than [`GAP`] apart, the turn between them lost.
    pub gaps: u32,
    pub live: bool,
}

impl Imu {
    /// Takes field `at` of `lemnos.imu.values`, read at `time` (ns).
    pub fn take(&mut self, at: usize, time: u64, payload: &[u8]) {
        let Some(v) = payload.try_into().ok().map(f64::from_le_bytes) else {
            if at == 6 {
                self.live = payload.first().is_some_and(|b| *b != 0);
            }
            return;
        };
        if !v.is_finite() {
            return;
        }
        match at {
            0..=2 => {
                if self.accel_at.is_some_and(|t| t != time) {
                    self.use_accel();
                }
                self.accel[at] = v;
                self.accel_at = Some(time);
            }
            3..=5 => {
                if self.rate_at.is_some_and(|t| t != time) {
                    self.use_rate();
                }
                self.rate[at - 3] = v;
                self.rate_at = Some(time);
            }
            6 => self.live = v != 0.0,
            _ => {}
        }
    }

    /// Uses what was taken: after each batch of samples.
    pub fn settle(&mut self) {
        // The accelerometer first: up is found from it, and the gyro is summed about up.
        if self.accel_at.is_some() {
            self.use_accel();
        }
        if self.rate_at.is_some() {
            self.use_rate();
        }
    }

    fn use_accel(&mut self) {
        self.accel_at = None;
        let g = length(self.accel);
        if (g - G).abs() > NEAR_G {
            self.still_since = None;
            return;
        }
        let unit = self.accel.map(|a| a / g);
        self.up = Some(match self.up {
            None => unit,
            Some(up) => unitise(std::array::from_fn(|k| up[k] + UP_STEP * (unit[k] - up[k]))),
        });
    }

    fn use_rate(&mut self) {
        let Some(time) = self.rate_at.take() else {
            return;
        };
        let rate = self.rate;
        let Some(up) = self.up else {
            self.last = Some((time, rate));
            return;
        };
        let near_g = (length(self.accel) - G).abs() <= NEAR_G;
        if near_g && rate.iter().all(|r| r.abs() < STILL_RATE) {
            let since = *self.still_since.get_or_insert(time);
            if time - since >= STILL_FOR {
                self.bias += BIAS_STEP * (dot(rate, up) - self.bias);
            }
        } else {
            self.still_since = None;
        }
        if let Some((before, was)) = self.last
            && time > before
        {
            if time - before > GAP {
                self.gaps += 1;
                // As fast as it last turned, for as long as it was not read.
                let fastest = (dot(rate, up) - self.bias)
                    .abs()
                    .max((dot(was, up) - self.bias).abs());
                self.lost += (fastest * (time - before) as f64 / 1e9).powi(2);
            } else {
                let dt = (time - before) as f64 / 1e9;
                let mean: Vec3 = std::array::from_fn(|k| (rate[k] + was[k]) / 2.0);
                // Up stays where it is on the field: in the chip's axes it turns against the chip.
                let turned: Vec3 = std::array::from_fn(|k| up[k] - cross(mean, up)[k] * dt);
                self.up = Some(unitise(turned));
                let step = (dot(mean, up) - self.bias) * dt;
                self.heading += step;
                self.turned += step.abs();
            }
        }
        self.last = Some((time, rate));
        self.history.push_back(Mark {
            time,
            summed: self.heading,
            turned: self.turned,
            lost: self.lost,
        });
        while self.history.front().is_some_and(|m| time - m.time > KEEP) {
            self.history.pop_front();
        }
    }

    /// The summed heading at `time` (ns), degrees, between the readings either side, or the newest when `time` is
    /// after it by no more than [`GAP`].
    pub fn heading_at(&self, time: u64) -> Option<f64> {
        self.at(time).map(|m| m.summed.to_degrees())
    }

    /// The summed heading at `time` (ns), with what it takes to say how far it strays from there.
    pub fn at(&self, time: u64) -> Option<Mark> {
        let after = self.history.iter().position(|m| m.time >= time);
        let mut mark = match after {
            Some(0) => {
                let m = self.history[0];
                (m.time - time <= GAP).then_some(m)?
            }
            Some(i) => {
                let (a, b) = (self.history[i - 1], self.history[i]);
                let f = (time - a.time) as f64 / (b.time - a.time) as f64;
                Mark {
                    time,
                    summed: a.summed + (b.summed - a.summed) * f,
                    turned: a.turned + (b.turned - a.turned) * f,
                    lost: b.lost,
                }
            }
            None => {
                let m = *self.history.back()?;
                (time - m.time <= GAP).then_some(m)?
            }
        };
        mark.time = time;
        Some(mark)
    }

    /// The rate about up (deg/s), with the bias taken out, and the chip's newest readings.
    pub fn now(&self) -> Option<(f64, Vec3, Vec3)> {
        let up = self.up?;
        let yaw_rate = (dot(self.rate, up) - self.bias).to_degrees();
        Some((yaw_rate, self.rate.map(f64::to_degrees), self.accel))
    }

    /// Roll and pitch (degrees) of the chip's own axes from up: how the board is tilted, not the robot.
    pub fn tilt(&self) -> Option<[f64; 2]> {
        let [x, y, z] = self.up?;
        Some([y.atan2(z).to_degrees(), (-x).atan2(y.hypot(z)).to_degrees()])
    }
}

/// The summed heading at a time, and how far it had turned and lost by then.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mark {
    time: u64,
    /// Radians.
    summed: f64,
    turned: f64,
    lost: f64,
}

impl Mark {
    /// The variance (degrees²) of how far the summed heading strays between `self` and `to`.
    pub fn strays(&self, to: &Mark) -> f64 {
        let dt = self.time.abs_diff(to.time) as f64 / 1e9;
        let turned = (to.turned - self.turned).abs().to_degrees();
        let lost = (to.lost - self.lost).abs() * 1f64.to_degrees().powi(2);
        NOISE * NOISE * dt + (BIAS_LEFT * dt).powi(2) + TURNING * TURNING * turned + lost
    }
}

/// What MegaTag2's heading comes from: Limelight's `imumode_set`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// 0: the robot's (`robot_orientation_set`); the board's IMU is not used.
    #[default]
    External,
    /// 1: the robot's, and the board's set to it at each one.
    Seed,
    /// 2: the board's, from the last time it was set.
    Internal,
    /// 3: the board's, drawn toward MegaTag1's heading by `imuassistalpha_set` at each frame with two tags or more.
    AssistMt1,
    /// 4: the board's, drawn toward the robot's by `imuassistalpha_set` at each one.
    AssistExternal,
}

impl Mode {
    pub fn of(value: f64) -> Option<Mode> {
        Some(match value.round() as i64 {
            0 => Mode::External,
            1 => Mode::Seed,
            2 => Mode::Internal,
            3 => Mode::AssistMt1,
            4 => Mode::AssistExternal,
            _ => return None,
        })
    }

    pub fn number(self) -> u8 {
        self as u8
    }
}

/// One camera's heading: its mode, and how far the board's summed heading is from the field's.
#[derive(Clone, Copy, Debug)]
pub struct Heading {
    pub mode: Mode,
    /// Limelight's default.
    pub alpha: f64,
    /// Field heading = summed heading + offset (degrees), once set.
    pub offset: Option<f64>,
    /// The offset's variance (degrees²) as of when it was last set or drawn, and that time.
    var: f64,
    since: Option<Mark>,
}

impl Default for Heading {
    fn default() -> Self {
        Heading {
            mode: Mode::External,
            alpha: 0.001,
            offset: None,
            var: 0.0,
            since: None,
        }
    }
}

impl Heading {
    /// The robot said its heading (degrees, its deviation `sigma`) as of a time the board's summed heading was at.
    pub fn robot_said(&mut self, at: Option<Mark>, yaw: f64, sigma: f64) {
        let Some(at) = at else {
            return;
        };
        match self.mode {
            Mode::Seed => {
                self.offset = Some(wrap(yaw - at.summed.to_degrees()));
                (self.var, self.since) = (sigma * sigma, Some(at));
            }
            Mode::AssistExternal => self.draw(at, yaw, sigma),
            _ => {}
        }
    }

    /// MegaTag1 found the robot's heading (degrees, its deviation `sigma`) from two tags or more, in a frame taken at.
    pub fn mt1_found(&mut self, at: Option<Mark>, yaw: f64, sigma: f64) {
        if self.mode == Mode::AssistMt1
            && let Some(at) = at
        {
            self.draw(at, yaw, sigma);
        }
    }

    /// Drawn toward `yaw` by alpha; set to it if never set. The variance is drawn the same way, which holds however
    /// alike the errors of what it is drawn to are (a robot's gyro's are much alike from one to the next).
    fn draw(&mut self, at: Mark, yaw: f64, sigma: f64) {
        let summed = at.summed.to_degrees();
        let alpha = self.alpha.clamp(0.0, 1.0);
        let (offset, var) = match (self.offset, self.since) {
            (Some(offset), Some(since)) => (
                offset + alpha * wrap(yaw - (summed + offset)),
                (1.0 - alpha) * (self.var + since.strays(&at)) + alpha * sigma * sigma,
            ),
            _ => (yaw - summed, sigma * sigma),
        };
        self.offset = Some(wrap(offset));
        (self.var, self.since) = (var, Some(at));
    }

    /// The deviation (degrees) of the board's heading on the field at a frame's mark, once it has been set.
    pub fn sigma(&self, at: Option<Mark>) -> Option<f64> {
        let (since, at) = (self.since?, at?);
        self.offset?;
        Some((self.var + since.strays(&at)).sqrt())
    }

    /// The deviation of the heading MegaTag2 uses, as [`Heading::for_mt2`] chooses it: the robot's gyro's, or the
    /// board's (all the way round when it was never set to the field's).
    pub fn sigma_for_mt2(&self, robot: f64, at: Option<Mark>) -> f64 {
        match self.mode {
            Mode::External | Mode::Seed => robot,
            Mode::Internal | Mode::AssistMt1 | Mode::AssistExternal => {
                self.sigma(at).unwrap_or(180.0)
            }
        }
    }

    /// The board's heading on the field (degrees), at a frame's `summed`: set or not, as a Limelight's is.
    pub fn internal(&self, summed: Option<f64>) -> Option<f64> {
        summed.map(|s| wrap(s + self.offset.unwrap_or(0.0)))
    }

    /// The heading MegaTag2 uses for a frame: the robot's or the board's, as the mode says.
    pub fn for_mt2(&self, robot: Option<f64>, summed: Option<f64>) -> Option<f64> {
        match self.mode {
            Mode::External | Mode::Seed => robot,
            Mode::Internal | Mode::AssistMt1 | Mode::AssistExternal => self.internal(summed),
        }
    }
}

/// Degrees into (-180, 180].
pub fn wrap(deg: f64) -> f64 {
    let w = (deg + 180.0).rem_euclid(360.0) - 180.0;
    if w == -180.0 { 180.0 } else { w }
}

fn dot(a: Vec3, b: Vec3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn unitise(v: Vec3) -> Vec3 {
    let n = length(v).max(1e-12);
    v.map(|x| x / n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn feed(imu: &mut Imu, time: u64, accel: Vec3, rate: Vec3) {
        for (k, v) in accel.iter().chain(&rate).enumerate() {
            imu.take(k, time, &v.to_le_bytes());
        }
        imu.settle();
    }

    /// A board standing on its edge (the chip's x up, as Lemnos's bench log has it) turning at `rate` rad/s about up
    /// for `secs`, read every 5 ms, its gyro off by `bias`.
    fn turn(imu: &mut Imu, from: u64, secs: f64, rate: f64, bias: f64) -> u64 {
        let n = (secs * 200.0) as u64;
        for i in 0..n {
            feed(
                imu,
                from + i * 5 * MS,
                [G, 0.0, 0.0],
                [rate + bias, 0.0, 0.0],
            );
        }
        from + n * 5 * MS
    }

    #[test]
    fn a_turn_about_up_is_the_heading_whatever_way_the_chip_sits() {
        let mut imu = Imu::default();
        let t = turn(&mut imu, 0, 0.1, 0.0, 0.0);
        let before = imu.heading_at(t - 5 * MS).unwrap();
        let t = turn(&mut imu, t, 1.0, 90f64.to_radians(), 0.0);
        let after = imu.heading_at(t - 5 * MS).unwrap();
        assert!((after - before - 90.0).abs() < 0.5, "{before} {after}");
        // Upside down, the same turn on the field reads the other way on the chip.
        let mut down = Imu::default();
        for i in 0..20 {
            feed(&mut down, i * 5 * MS, [-G, 0.0, 0.0], [0.0; 3]);
        }
        for i in 20..220 {
            feed(
                &mut down,
                i * 5 * MS,
                [-G, 0.0, 0.0],
                [-(90f64.to_radians()), 0.0, 0.0],
            );
        }
        let h = down.heading_at(219 * 5 * MS).unwrap();
        assert!((h - 90.0).abs() < 0.5, "{h}");
    }

    #[test]
    fn a_bias_is_learnt_while_still_and_then_does_not_turn_it() {
        let mut imu = Imu::default();
        let bias = 0.003;
        let t = turn(&mut imu, 0, 30.0, 0.0, bias);
        let a = imu.heading_at(t - 5 * MS).unwrap();
        let t = turn(&mut imu, t, 10.0, 0.0, bias);
        let b = imu.heading_at(t - 5 * MS).unwrap();
        // Unlearnt, 10 s at 0.003 rad/s is 1.7°.
        assert!((b - a).abs() < 0.05, "{a} {b}");
    }

    #[test]
    fn a_frame_gets_the_heading_of_its_time_and_a_gap_is_counted() {
        let mut imu = Imu::default();
        let t = turn(&mut imu, 0, 1.0, 1.0, 0.0);
        let mid = imu.heading_at(t - 500 * MS).unwrap();
        let end = imu.heading_at(t - 5 * MS).unwrap();
        assert!((end - mid - (0.495f64).to_degrees()).abs() < 0.1);
        assert!(imu.heading_at(t + 200 * MS).is_none(), "too new");
        feed(&mut imu, t + 300 * MS, [G, 0.0, 0.0], [0.0; 3]);
        assert_eq!(imu.gaps, 1);
    }

    /// Against a drive's truth: `LL_IMU_DRIVE=<drive2>/p1 LL_IMU_BOARD=front cargo test -- --ignored --nocapture`.
    /// The board's 200 Hz readings (noise and bias as a BMI088's), after 30 s still before the drive as a robot waits
    /// for its match; the heading's error against the robot's true yaw over the drive.
    #[test]
    #[ignore]
    fn against_a_drives_truth() {
        let (Ok(drive), Ok(board)) = (std::env::var("LL_IMU_DRIVE"), std::env::var("LL_IMU_BOARD"))
        else {
            return;
        };
        let rows = |name: &str| -> Vec<Vec<f64>> {
            let text = std::fs::read_to_string(format!("{drive}/{name}")).unwrap();
            text.lines()
                .skip(1)
                .map(|l| {
                    l.split(',')
                        .map(|v| v.parse().unwrap_or(f64::NAN))
                        .collect()
                })
                .collect()
        };
        let imu_rows = rows(&format!("imu/{board}_200hz_noisy.csv"));
        let bias = rows(&format!("imu/{board}_200hz_bias.csv"));
        let truth = rows("traj_1k.csv");
        let boards: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(format!("{drive}/boards.json")).unwrap())
                .unwrap();
        let clock = &boards["boards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["name"] == board.as_str())
            .unwrap()["clock"];
        let (offset, drift) = (
            clock["offset_s"].as_f64().unwrap(),
            clock["drift"].as_f64().unwrap_or(0.0),
        );
        let true_of = |board_s: f64| (board_s - offset) / (1.0 + drift);
        let mut imu = Imu::default();
        // The board's clock as CLOCK_MONOTONIC: from 100 s, so 30 s still go before the drive.
        let ns = |s: f64| ((100.0 + s) * 1e9).round() as u64;
        // Still before: the turn-on bias, white noise as a BMI088's at 200 Hz (0.014 °/s/√Hz), the force at rest.
        let sigma = 0.014f64.to_radians() * 200f64.sqrt();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut gauss = || {
            let mut u = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 11) as f64 / (1u64 << 53) as f64
            };
            let (a, b) = (u().max(1e-12), u());
            (-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos()
        };
        let first = &imu_rows[0];
        let t0 = first[0];
        for k in (1..=6000).rev() {
            let t = ns(t0 - k as f64 * 0.005);
            let rate = [
                bias[0][1] + sigma * gauss(),
                bias[0][2] + sigma * gauss(),
                bias[0][3] + sigma * gauss(),
            ];
            feed(&mut imu, t, [first[4], first[5], first[6]], rate);
        }
        let mut worst: f64 = 0.0;
        let mut errs = Vec::new();
        let start = imu.heading_at(ns(t0) - 5 * MS).unwrap();
        let from = imu.at(ns(t0) - 5 * MS).unwrap();
        let (mut within, mut within2, mut n) = (0, 0, 0);
        let mut unwrapped = truth[0][4];
        let yaw0 = unwrapped;
        let mut ti = 0;
        for r in &imu_rows {
            let t = ns(r[0]);
            feed(&mut imu, t, [r[4], r[5], r[6]], [r[1], r[2], r[3]]);
            let now = true_of(r[0]);
            while ti + 1 < truth.len() && truth[ti + 1][0] <= now {
                ti += 1;
                unwrapped += wrap((truth[ti][4] - truth[ti - 1][4]).to_degrees()).to_radians();
            }
            let h = imu.heading_at(t).unwrap() - start;
            let e = wrap(h - (unwrapped - yaw0).to_degrees());
            worst = worst.max(e.abs());
            // Set exactly at the start: its deviation since is how far it strays.
            let here = imu.at(t).unwrap();
            let sigma = from.strays(&here).sqrt();
            if let Ok(path) = std::env::var("LL_IMU_TRACE") {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .unwrap();
                writeln!(
                    f,
                    "{board},{now},{e},{},{sigma}",
                    (here.turned - from.turned).to_degrees()
                )
                .unwrap();
            }
            n += 1;
            within += usize::from(e.abs() <= sigma);
            within2 += usize::from(e.abs() <= 2.0 * sigma);
            errs.push((now, e));
        }
        let at = |s: f64| {
            errs.iter()
                .find(|(t, _)| *t >= s)
                .map_or(f64::NAN, |(_, e)| *e)
        };
        println!(
            "{board}: heading error after 2 s {:.3}°, 5 s {:.3}°, 10 s {:.3}°, end {:.3}° ({:.1} s); worst {worst:.3}°; gaps {}",
            at(2.0),
            at(5.0),
            at(10.0),
            errs.last().unwrap().1,
            errs.last().unwrap().0,
            imu.gaps
        );
        println!(
            "{board}: within its deviation {:.0}%, two {:.0}%; deviation at the end {:.3}°",
            100.0 * within as f64 / n as f64,
            100.0 * within2 as f64 / n as f64,
            from.strays(&imu.at(ns(imu_rows.last().unwrap()[0])).unwrap())
                .sqrt()
        );
    }

    /// What the IMU costs the add-on: a minute of readings at 1 kHz (the FIFO's rate to come; 200 Hz today), each
    /// field its own sample as Lemnos sends them, and a frame's heading looked up 120 times a second.
    /// `cargo test --release -- --ignored --nocapture what_the_imu_costs`.
    #[test]
    #[ignore]
    fn what_the_imu_costs() {
        let mut imu = Imu::default();
        let started = std::time::Instant::now();
        let n = 60_000u64;
        for i in 0..n {
            let t = i * MS;
            let rate = [0.1 * (i as f64 * 0.001).sin(), 0.0, 0.0];
            for (k, v) in [G, 0.01, 0.02].iter().chain(&rate).enumerate() {
                imu.take(k, t, &v.to_le_bytes());
            }
            if i % 10 == 9 {
                imu.settle();
            }
        }
        let taking = started.elapsed();
        let started = std::time::Instant::now();
        let mut sum = 0.0;
        let frames = 60 * 120;
        for f in 0..frames {
            let t = 58_000 * MS + f as u64 * 250_000;
            sum += imu.heading_at(t).unwrap_or(0.0);
        }
        let looking = started.elapsed();
        println!(
            "readings: {:.2} µs each ({:.4} of a core at 1 kHz); a frame's heading: {:.2} µs ({sum:.0})",
            taking.as_secs_f64() * 1e6 / n as f64,
            taking.as_secs_f64() / 60.0,
            looking.as_secs_f64() * 1e6 / frames as f64
        );
    }

    /// The summed heading `deg` at `secs`, having turned as far.
    fn mark(secs: f64, deg: f64) -> Option<Mark> {
        Some(Mark {
            time: (secs * 1e9) as u64,
            summed: deg.to_radians(),
            turned: deg.abs().to_radians(),
            lost: 0.0,
        })
    }

    #[test]
    fn the_modes_choose_and_draw_the_heading() {
        let mut h = Heading::default();
        assert_eq!(h.for_mt2(Some(30.0), Some(5.0)), Some(30.0));
        h.mode = Mode::Seed;
        h.robot_said(mark(0.0, 5.0), 30.0, 1.0);
        assert_eq!(h.for_mt2(Some(30.0), Some(5.0)), Some(30.0));
        h.mode = Mode::Internal;
        // The robot's no longer counts; the board's turned 10° since.
        h.robot_said(mark(0.0, 15.0), 99.0, 1.0);
        assert_eq!(h.for_mt2(Some(99.0), Some(15.0)), Some(40.0));
        h.mode = Mode::AssistExternal;
        h.alpha = 0.5;
        h.robot_said(mark(0.0, 15.0), 50.0, 1.0);
        assert_eq!(h.internal(Some(15.0)), Some(45.0));
        h.mode = Mode::AssistMt1;
        h.robot_said(mark(0.0, 15.0), 0.0, 1.0);
        assert_eq!(
            h.internal(Some(15.0)),
            Some(45.0),
            "the robot's does not count in 3"
        );
        h.mt1_found(mark(0.0, 15.0), 55.0, 1.0);
        assert_eq!(h.internal(Some(15.0)), Some(50.0));
        // Across ±180 it is drawn the short way.
        let mut h = Heading {
            mode: Mode::AssistExternal,
            alpha: 0.5,
            offset: Some(170.0),
            var: 0.0,
            since: mark(0.0, 0.0),
        };
        h.robot_said(mark(0.0, 0.0), -170.0, 1.0);
        assert_eq!(h.internal(Some(0.0)), Some(180.0));
        assert_eq!(Mode::of(4.0), Some(Mode::AssistExternal));
        assert_eq!(Mode::of(5.0), None);
    }

    #[test]
    fn the_boards_heading_strays_from_where_it_was_set_and_is_drawn_back() {
        let mut h = Heading {
            mode: Mode::Internal,
            ..Heading::default()
        };
        // Never set: it is anywhere.
        assert_eq!(h.sigma_for_mt2(1.0, mark(1.0, 0.0)), 180.0);
        h.mode = Mode::Seed;
        h.robot_said(mark(0.0, 0.0), 0.0, 1.0);
        assert_eq!(
            h.sigma_for_mt2(2.5, mark(0.0, 0.0)),
            2.5,
            "the robot's, as it is given"
        );
        h.mode = Mode::Internal;
        let set = h.sigma(mark(0.0, 0.0)).unwrap();
        assert!((set - 1.0).abs() < 1e-12);
        // 100 s and ten turns later, it is further from the field's.
        let later = h.sigma(mark(100.0, 3600.0)).unwrap();
        let strays =
            NOISE * NOISE * 100.0 + (BIAS_LEFT * 100.0).powi(2) + TURNING * TURNING * 3600.0;
        assert!((later - (1.0 + strays).sqrt()).abs() < 1e-9, "{later}");
        // Drawn toward a robot's 0.5° at each of its headings, it comes back toward 0.5°.
        h.mode = Mode::AssistExternal;
        h.alpha = 0.01;
        for i in 0..2000 {
            h.robot_said(mark(100.0 + i as f64 * 0.02, 3600.0), 0.0, 0.5);
        }
        let drawn = h.sigma(mark(140.0, 3600.0)).unwrap();
        assert!(drawn < 0.55 && drawn > 0.5, "{drawn}");
    }
}
