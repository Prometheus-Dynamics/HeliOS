//! The board's IMU for the calibration tool: the API's `imu` module (`api/board.toml`).
//!
//! - The calibration each sensor applies ([`ImuCal`]): lemnos-axis-cal's `M (raw − offset)` from the twelve
//!   `<sensor>_cal_*` settings, kept with the user's settings under those names. The fused orientation goes
//!   through it ([`ImuCal::fixed`]); with none set, the fusion's input is the sensor's as it always was.
//! - A sample stream while a tool holds a lease ([`ImuStream`]): each sample the loop reads, corrected and in SI
//!   units, gathered in a batch per sensor and published on `<resource>.imu`. A batch never spans a calibration
//!   change: a sample whose calibration differs from its batch's closes the batch first.
//!
//! With no lease the stream costs the loop one comparison per IMU read.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

pub use lemnos_axis_cal::{Correction, Sensor, UNCALIBRATED};

use crate::json;

/// Standard gravity: a milli-g is this / 1000 m/s².
const G: f32 = 9.806_65;
/// A milli-degree in radians.
const RAD_PER_MDEG: f32 = core::f32::consts::PI / 180_000.0;
/// The sensors, in the API's order.
pub const SENSORS: [Sensor; 3] = [Sensor::Accel, Sensor::Gyro, Sensor::Mag];
/// The samples in a batch: one sensor's quarter second at 100 Hz, well inside a topic's payload.
pub const BATCH: usize = 24;
/// Batches waiting for the link; past this the oldest goes (its `seq` is missing at the reader).
const READY_MAX: usize = 8;
/// The shortest and longest lease a start takes, in ms.
pub const LEASE_MS: (u64, u64) = (100, 60_000);

/// The API's name of a sensor.
pub const fn name(sensor: Sensor) -> &'static str {
    match sensor {
        Sensor::Accel => "accel",
        Sensor::Gyro => "gyro",
        Sensor::Mag => "mag",
    }
}

/// The sensor an API name names.
pub fn sensor_named(name: &str) -> Option<Sensor> {
    SENSORS.into_iter().find(|s| self::name(*s) == name)
}

/// The unit of a sensor's readings.
pub const fn unit(sensor: Sensor) -> &'static str {
    match sensor {
        Sensor::Accel => "m/s2",
        Sensor::Gyro => "rad/s",
        Sensor::Mag => "T",
    }
}

/// What a board says of its IMU: its part (for a details line) and which sensors it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImuFacts {
    pub part: &'static str,
    pub accel: bool,
    pub gyro: bool,
    pub mag: bool,
}

impl ImuFacts {
    pub const fn has(&self, sensor: Sensor) -> bool {
        match sensor {
            Sensor::Accel => self.accel,
            Sensor::Gyro => self.gyro,
            Sensor::Mag => self.mag,
        }
    }
}

/// The calibration each of the IMU's sensors applies.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ImuCal {
    pub accel: Option<Correction>,
    pub gyro: Option<Correction>,
    pub mag: Option<Correction>,
}

impl ImuCal {
    pub const fn get(&self, sensor: Sensor) -> Option<&Correction> {
        match sensor {
            Sensor::Accel => self.accel.as_ref(),
            Sensor::Gyro => self.gyro.as_ref(),
            Sensor::Mag => self.mag.as_ref(),
        }
    }

    pub fn set(&mut self, sensor: Sensor, correction: Option<Correction>) {
        match sensor {
            Sensor::Accel => self.accel = correction,
            Sensor::Gyro => self.gyro = correction,
            Sensor::Mag => self.mag = correction,
        }
    }

    /// The id of the calibration `sensor` applies ([`Correction::id`]), [`UNCALIBRATED`] for none.
    pub fn id(&self, sensor: Sensor) -> u32 {
        lemnos_axis_cal::id_of(self.get(sensor))
    }

    /// A fixed-point sample (milli-g, milli-degrees per second) through the calibration, for the fused
    /// orientation. With neither sensor calibrated it is the sample itself, and no float is worked.
    #[inline]
    pub fn fixed(&self, accel_mg: [i32; 3], gyro_mdps: [i32; 3]) -> ([i32; 3], [i32; 3]) {
        if self.accel.is_none() && self.gyro.is_none() {
            return (accel_mg, gyro_mdps);
        }
        let accel = match &self.accel {
            Some(c) => c.apply(mps2(accel_mg)).map(|v| round(v * 1000.0 / G)),
            None => accel_mg,
        };
        let gyro = match &self.gyro {
            Some(c) => c.apply(rad_s(gyro_mdps)).map(|v| round(v / RAD_PER_MDEG)),
            None => gyro_mdps,
        };
        (accel, gyro)
    }

    /// The calibrations from kept settings (a JSON object holding the `<sensor>_cal_*` members among others).
    /// A sensor whose twelve are refused stays uncalibrated, and the refusal is given back.
    pub fn from_settings(text: &str) -> (Self, Option<String>) {
        let mut cal = Self::default();
        let mut refused = None;
        for sensor in SENSORS {
            match correction_of(sensor, text) {
                Ok(c) => cal.set(sensor, c),
                Err(e) => refused = Some(e),
            }
        }
        (cal, refused)
    }

    /// Appends each calibrated sensor's twelve settings as members of a JSON object, each after a comma when
    /// `out` already holds a member: what the board keeps.
    pub fn push_settings(&self, out: &mut String) {
        for sensor in SENSORS {
            let Some(c) = self.get(sensor) else { continue };
            for (key, value) in c.values() {
                if !out.ends_with('{') {
                    out.push(',');
                }
                json::push_str(out, key);
                // The f32 the calibration keeps, written shortest: read back, it is the same f32 (and id).
                let _ = write!(out, ":{}", value as f32);
            }
        }
    }

    /// The JSON object of a sensor's twelve settings, `{}` when uncalibrated.
    pub fn keys_json(&self, sensor: Sensor) -> String {
        let mut out = String::from("{");
        if let Some(c) = self.get(sensor) {
            for (key, value) in c.values() {
                if out.len() > 1 {
                    out.push(',');
                }
                json::push_str(&mut out, key);
                let _ = write!(out, ":{}", value as f32);
            }
        }
        out.push('}');
        out
    }
}

/// A sensor's calibration from the `<sensor>_cal_*` members of a JSON object: `None` when it has none of them.
pub fn correction_of(sensor: Sensor, text: &str) -> Result<Option<Correction>, String> {
    let mut wrong = None;
    let c = Correction::from_settings(sensor, |key| {
        let value = json::member(text, key)?;
        let number = json::as_f64(value);
        if number.is_none() && !json::is_null(value) {
            wrong = Some(key);
        }
        number
    });
    if let Some(key) = wrong {
        return Err(alloc::format!("{key}: must be a number"));
    }
    c.map_err(|e| alloc::format!("{e}"))
}

/// Milli-g in m/s².
pub fn mps2(mg: [i32; 3]) -> [f32; 3] {
    mg.map(|v| v as f32 * (G / 1000.0))
}

/// Milli-degrees per second in rad/s.
pub fn rad_s(mdps: [i32; 3]) -> [f32; 3] {
    mdps.map(|v| v as f32 * RAD_PER_MDEG)
}

/// Half away from zero, saturating (no `f32::round` without std).
fn round(v: f32) -> i32 {
    if v >= 0.0 {
        (v + 0.5) as i32
    } else {
        (v - 0.5) as i32
    }
}

/// One sensor's batch being gathered.
#[derive(Default)]
struct Open {
    cal_id: u32,
    t_ns: Vec<u64>,
    xyz: Vec<[f32; 3]>,
}

/// The sample stream: its lease, the batch each sensor is gathering, and the batches waiting for the link.
#[derive(Default)]
pub struct ImuStream {
    /// Until when (the link's ms clock) the stream runs; `None` when off.
    until_ms: Option<u32>,
    seq: u64,
    open: [Open; 3],
    ready: VecDeque<String>,
    /// The samples' measured period, ns (0 until two were taken).
    period_ns: u64,
    last_t_ns: Option<u64>,
}

impl ImuStream {
    /// Starts the stream, or renews it: it stops by itself `lease_ms` after `now_ms`.
    pub fn start(&mut self, now_ms: u32, lease_ms: u64) -> u64 {
        let lease = lease_ms.clamp(LEASE_MS.0, LEASE_MS.1);
        self.until_ms = Some(now_ms.wrapping_add(lease as u32));
        lease
    }

    /// Stops it; what it gathered and did not send goes.
    pub fn stop(&mut self) {
        self.until_ms = None;
        self.open = Default::default();
        self.ready.clear();
        self.last_t_ns = None;
    }

    /// Whether it runs at `now_ms`; a lease that ran out stops it.
    #[inline]
    pub fn on(&mut self, now_ms: u32) -> bool {
        match self.until_ms {
            None => false,
            Some(until) if (until.wrapping_sub(now_ms) as i32) > 0 => true,
            Some(_) => {
                self.stop();
                false
            }
        }
    }

    /// The rate samples come at, measured, or `nominal` before two did.
    pub fn hz(&self, nominal: f32) -> f32 {
        if self.period_ns == 0 {
            nominal
        } else {
            1e9 / self.period_ns as f32
        }
    }

    /// Takes a sample read at `t_ns`: each sensor `facts` has, through `cal`, into its batch.
    pub fn push(
        &mut self,
        facts: &ImuFacts,
        t_ns: u64,
        accel_mg: [i32; 3],
        gyro_mdps: [i32; 3],
        cal: &ImuCal,
    ) {
        if let Some(last) = self.last_t_ns
            && t_ns > last
        {
            let dt = t_ns - last;
            // An average over about 16 samples.
            self.period_ns = if self.period_ns == 0 {
                dt
            } else {
                self.period_ns - self.period_ns / 16 + dt / 16
            };
        }
        self.last_t_ns = Some(t_ns);
        if facts.accel {
            let v = lemnos_axis_cal::apply(cal.accel.as_ref(), mps2(accel_mg));
            self.add(Sensor::Accel, t_ns, v, cal.id(Sensor::Accel));
        }
        if facts.gyro {
            let v = lemnos_axis_cal::apply(cal.gyro.as_ref(), rad_s(gyro_mdps));
            self.add(Sensor::Gyro, t_ns, v, cal.id(Sensor::Gyro));
        }
    }

    fn add(&mut self, sensor: Sensor, t_ns: u64, xyz: [f32; 3], cal_id: u32) {
        let i = sensor as usize;
        if !self.open[i].t_ns.is_empty() && self.open[i].cal_id != cal_id {
            self.close(sensor);
        }
        let open = &mut self.open[i];
        open.cal_id = cal_id;
        open.t_ns.push(t_ns);
        open.xyz.push(xyz);
        if open.t_ns.len() >= BATCH {
            self.close(sensor);
        }
    }

    /// Closes every open batch: what was gathered before a calibration change goes out under its own `cal_id`.
    pub fn close_all(&mut self) {
        for sensor in SENSORS {
            self.close(sensor);
        }
    }

    fn close(&mut self, sensor: Sensor) {
        let open = core::mem::take(&mut self.open[sensor as usize]);
        if open.t_ns.is_empty() {
            return;
        }
        let mut out = String::with_capacity(64 + open.t_ns.len() * 56);
        let _ = write!(
            out,
            "{{\"seq\":{},\"sensor\":\"{}\",\"cal_id\":{},\"t_ns\":[",
            self.seq,
            name(sensor),
            open.cal_id
        );
        for (i, t) in open.t_ns.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{t}");
        }
        for (axis, key) in ["x", "y", "z"].into_iter().enumerate() {
            let _ = write!(out, "],\"{key}\":[");
            for (i, v) in open.xyz.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{}", v[axis]);
            }
        }
        out.push_str("]}");
        self.seq += 1;
        if self.ready.len() == READY_MAX {
            self.ready.pop_front();
        }
        self.ready.push_back(out);
    }

    /// The oldest batch waiting for the link.
    pub fn front(&self) -> Option<&String> {
        self.ready.front()
    }

    /// The oldest batch went (or never can).
    pub fn pop(&mut self) {
        self.ready.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QMI: ImuFacts = ImuFacts {
        part: "QMI8658",
        accel: true,
        gyro: true,
        mag: false,
    };

    fn offset_accel(dz: f64) -> Correction {
        Correction::new(
            Sensor::Accel,
            [0.0, 0.0, dz],
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        )
        .unwrap()
    }

    #[test]
    fn with_no_calibration_the_fused_input_is_the_sample() {
        let cal = ImuCal::default();
        assert_eq!(cal.fixed([1, -2, 1000], [5, 6, -7]), ([1, -2, 1000], [5, 6, -7]));
    }

    #[test]
    fn a_calibration_corrects_the_fused_input() {
        let mut cal = ImuCal::default();
        // An offset of 1 g on z: 1000 mg reads 0.
        cal.set(Sensor::Accel, Some(offset_accel(f64::from(G))));
        let (a, g) = cal.fixed([10, -20, 1000], [5, 6, -7]);
        assert_eq!(a, [10, -20, 0]);
        assert_eq!(g, [5, 6, -7], "the gyro has none");
    }

    #[test]
    fn kept_settings_give_back_the_same_calibration_and_id() {
        let mut cal = ImuCal::default();
        let c = Correction::new(
            Sensor::Gyro,
            [0.0012345, -0.0004, 0.00031],
            [[1.01, 0.002, 0.0], [0.0, 0.993, -0.001], [0.0005, 0.0, 1.0]],
        )
        .unwrap();
        cal.set(Sensor::Gyro, Some(c));
        let mut kept = String::from("{\"theme\":\"dark\"");
        cal.push_settings(&mut kept);
        kept.push('}');
        let (back, refused) = ImuCal::from_settings(&kept);
        assert_eq!(refused, None);
        assert_eq!(back, cal);
        assert_eq!(back.id(Sensor::Gyro), c.id());
        assert_eq!(back.id(Sensor::Accel), UNCALIBRATED);
        assert!(kept.len() < crate::SETTINGS_STORED_MAX / 2, "{}", kept.len());
    }

    #[test]
    fn some_but_not_all_keys_are_refused_by_the_first_missing() {
        let e = correction_of(Sensor::Accel, "{\"accel_cal_offset_x\":0.1}").unwrap_err();
        assert!(e.starts_with("accel_cal_offset_y"), "{e}");
        assert_eq!(correction_of(Sensor::Accel, "{\"theme\":\"dark\"}"), Ok(None));
        let e = correction_of(Sensor::Accel, "{\"accel_cal_offset_x\":\"a\"}").unwrap_err();
        assert!(e.contains("must be a number"), "{e}");
    }

    #[test]
    fn a_lease_runs_out_and_a_start_renews_it() {
        let mut s = ImuStream::default();
        assert!(!s.on(0));
        assert_eq!(s.start(1000, 3000), 3000);
        assert!(s.on(3999));
        s.start(3000, 3000);
        assert!(s.on(5999));
        assert!(!s.on(6000), "lapsed");
        assert_eq!(s.start(0, 5), LEASE_MS.0, "too short a lease is the shortest");
    }

    #[test]
    fn batches_carry_seq_and_corrected_si_and_never_span_a_calibration_change() {
        let mut s = ImuStream::default();
        let mut cal = ImuCal::default();
        s.start(0, 3000);
        for i in 0..BATCH as u64 {
            s.push(&QMI, 10_000_000 * (i + 1), [0, 0, 1000], [1000, 0, 0], &cal);
        }
        let first = s.front().unwrap().clone();
        assert!(first.starts_with("{\"seq\":0,\"sensor\":\"accel\",\"cal_id\":0,\"t_ns\":[10000000,"));
        assert!(first.contains("\"z\":[9.80665,"), "{first}");
        s.pop();
        assert!(s.front().unwrap().starts_with("{\"seq\":1,\"sensor\":\"gyro\""));
        s.pop();
        assert!((s.hz(100.0) - 100.0).abs() < 0.5, "{}", s.hz(100.0));

        s.push(&QMI, 1_000_000_000, [0, 0, 1000], [0, 0, 0], &cal);
        cal.set(Sensor::Accel, Some(offset_accel(f64::from(G))));
        s.push(&QMI, 1_010_000_000, [0, 0, 1000], [0, 0, 0], &cal);
        let before = s.front().unwrap().clone();
        assert!(before.starts_with("{\"seq\":2,\"sensor\":\"accel\",\"cal_id\":0,\"t_ns\":[1000000000]"), "{before}");
        s.close_all();
        s.pop();
        let accel = s.front().unwrap().clone();
        let id = cal.id(Sensor::Accel);
        assert!(accel.starts_with(&alloc::format!("{{\"seq\":3,\"sensor\":\"accel\",\"cal_id\":{id},")), "{accel}");
        assert!(accel.contains("\"z\":[0]"), "{accel}: corrected");
        s.pop();
        let gyro = s.front().unwrap().clone();
        assert!(
            gyro.starts_with("{\"seq\":4,\"sensor\":\"gyro\",\"cal_id\":0,\"t_ns\":[1000000000,1010000000]"),
            "{gyro}: the gyro's batch, uncalibrated throughout, closed by close_all"
        );
    }

    #[test]
    fn a_stopped_stream_keeps_nothing_and_a_full_queue_drops_the_oldest() {
        let mut s = ImuStream::default();
        let cal = ImuCal::default();
        s.start(0, 3000);
        for i in 0..(BATCH * (READY_MAX + 2)) as u64 {
            s.push(&QMI, i + 1, [0; 3], [0; 3], &cal);
        }
        assert_eq!(s.ready.len(), READY_MAX);
        assert!(!s.front().unwrap().starts_with("{\"seq\":0,"), "the oldest went");
        s.stop();
        assert!(s.front().is_none());
    }
}
