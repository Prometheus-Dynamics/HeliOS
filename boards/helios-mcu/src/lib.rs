//! Shared `#![no_std]` firmware core for all 5 Waveshare ESP32 boards (`ESP32-P4`,
//! `ESP32-S3-LCD-3.16`, `ESP32-S3-LCD-1.47B`, `ESP32-C5-LCD-1.47`, `ESP32-C3-LCD-1.47`).
//!
//! Default features stay 100% HAL-agnostic (`x86_64` host-testable):
//! - [`dashboard`]: responsive Device Stats (graphs + values), 3D AR pose overlays, and Eidos
//!   Stretch-Ladder UI supporting Compact (`172x320` BE), Tall (`320x820` LE), and Tablet
//!   (`800x1280` LE) screens.
//! - [`vision`]: shared `TrackedTagDetector::new_fast` Stretch-Ladder benchmark runner, live
//!   moving fiducial scene engine, BTC4 wire framing, and `TagObservation` conversion.
//! - [`esp`]: opt-in ESP-HAL board adapters (`EspClock`, `St7789DmaBlitter`, `St7789Screen`, `Ws2812Rmt`,
//!   `UsbSerialJtag`, `apply_waveshare_glass_tuning`) enabled per-board via Cargo features.
//! - [`board`] and [`run`]: what a board hands the core ([`Board`], [`Screen`]) and the main loop that drives
//!   it. A board crate brings its hardware up and calls [`run`].

#![no_std]

extern crate alloc;

pub mod api;
pub mod board;
pub mod dashboard;
pub mod esp;
pub mod node_proto;
pub mod run;
pub mod vision;

pub use board::{Attitude, Board, HeapUse, Screen};
pub use run::{Executor, Memory, Vision, run};

/// Active width of the 1.47" portrait ST7789 panels.
pub const PANEL_WIDTH: u16 = 172;

/// Active height of the 1.47" portrait ST7789 panels.
pub const PANEL_HEIGHT: u16 = 320;

/// Monotonic microsecond clock supplied by the board HAL.
pub trait Clock {
    /// Current monotonic timestamp in microseconds.
    fn now_us(&self) -> u64;
}

/// The firmware's version, by HeliOS's version rule (`<release>-dev.<count>+<commit>`), given at build time as
/// `HELIOS_VERSION`. A build that gives none says `unversioned`.
pub const FW_VERSION: &str = match option_env!("HELIOS_VERSION") {
    Some(version) => version,
    None => "unversioned",
};

/// Standardized zero-alloc Atlas Desktop & Orion-friendly serial telemetry line (`fps=`, `avg=..ms`,
/// `p50=..ms`, `p90=..ms`, `p99=..ms`, `max=..ms` — strictly omits `min` and any soak fail-pattern
/// tokens).
pub struct AtlasTelemetry<'a> {
    pub board: &'a str,
    pub chip: &'a str,
    pub seq: u32,
    pub fps_x10: u32,
    pub avg_us: u32,
    pub p50_us: u32,
    pub p90_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
    pub tags: usize,
    pub heap_used_kb: usize,
    pub heap_free_kb: usize,
    pub sram_free_kb: Option<usize>,
    pub psram_free_kb: Option<usize>,
    pub temp_c_x10: Option<i16>,
    pub imu_roll_pitch_x10: Option<(i16, i16)>,
    pub uptime_s: u32,
    pub cam: Option<&'a str>,
}

impl core::fmt::Display for AtlasTelemetry<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let fmt_ms = |us: u32| (us / 1000, (us % 1000) / 10);
        let (a_i, a_f) = fmt_ms(self.avg_us);
        let (p50_i, p50_f) = fmt_ms(self.p50_us);
        let (p90_i, p90_f) = fmt_ms(self.p90_us);
        let (p99_i, p99_f) = fmt_ms(self.p99_us);
        let (mx_i, mx_f) = fmt_ms(self.max_us);
        write!(
            f,
            "[MCU] board={} chip={} fw={} seq={} fps={}.{} avg={}.{:02}ms p50={}.{:02}ms p90={}.{:02}ms p99={}.{:02}ms max={}.{:02}ms tags={} heap_used={}KiB heap_free={}KiB",
            self.board,
            self.chip,
            FW_VERSION,
            self.seq,
            self.fps_x10 / 10,
            self.fps_x10 % 10,
            a_i,
            a_f,
            p50_i,
            p50_f,
            p90_i,
            p90_f,
            p99_i,
            p99_f,
            mx_i,
            mx_f,
            self.tags,
            self.heap_used_kb,
            self.heap_free_kb,
        )?;
        if let Some(sram_kb) = self.sram_free_kb {
            write!(f, " sram_free={}KiB", sram_kb)?;
        }
        if let Some(psram_kb) = self.psram_free_kb {
            write!(f, " psram_free={}KiB", psram_kb)?;
        }
        if let Some(t) = self.temp_c_x10 {
            let sign = if t < 0 { "-" } else { "" };
            let abs = t.unsigned_abs();
            write!(f, " temp={}{}.{}C", sign, abs / 10, abs % 10)?;
        }
        if let Some((r, p)) = self.imu_roll_pitch_x10 {
            let rs = if r < 0 { "-" } else { "" };
            let ra = r.unsigned_abs();
            let ps = if p < 0 { "-" } else { "" };
            let pa = p.unsigned_abs();
            write!(
                f,
                " imu={}{}.{},{}{}.{}",
                rs,
                ra / 10,
                ra % 10,
                ps,
                pa / 10,
                pa % 10
            )?;
        }
        write!(f, " uptime={}s", self.uptime_s)?;
        if let Some(cam) = self.cam {
            write!(f, " cam={}", cam)?;
        }
        Ok(())
    }
}

/// Fast `#![no_std]` pure-`f32` square root (~1e-7 accuracy, zero `libm`/`f64`).
#[inline]
pub(crate) fn fast_sqrt_f32(x: f32) -> f32 {
    if x <= 0.0 || !x.is_finite() {
        return 0.0;
    }
    let mut y = f32::from_bits((x.to_bits() >> 1) + 0x1fc0_0000);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y
}
