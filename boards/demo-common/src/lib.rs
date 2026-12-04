//! Shared `#![no_std]` firmware core for all 5 Waveshare ESP32 boards (`ESP32-P4`,
//! `ESP32-S3-LCD-3.16`, `ESP32-S3-LCD-1.47B`, `ESP32-C5-LCD-1.47`, `ESP32-C3-LCD-1.47`).
//!
//! Default features stay 100% HAL-agnostic (`x86_64` host-testable):
//! - [`dashboard`]: responsive Device Stats (graphs + values), 3D AR pose overlays, and Eidos
//!   Stretch-Ladder UI supporting Compact (`172x320` BE), Tall (`320x820` LE), and Tablet
//!   (`800x1280` LE) screens.
//! - [`vision`]: shared `TrackedTagDetector::new_fast` Stretch-Ladder benchmark runner, live
//!   moving fiducial scene engine, BTC4 wire framing, and `TagObservation` conversion.
//! - [`esp`]: opt-in ESP-HAL board adapters (`EspClock`, `St7789DmaBlitter`, `Ws2812Rmt`,
//!   `apply_waveshare_glass_tuning`) enabled per-board via Cargo features.

#![no_std]

extern crate alloc;

pub mod dashboard;
pub mod esp;
pub mod vision;

/// Active width of the 1.47" portrait ST7789 panels.
pub const PANEL_WIDTH: u16 = 172;

/// Active height of the 1.47" portrait ST7789 panels.
pub const PANEL_HEIGHT: u16 = 320;

/// Monotonic microsecond clock supplied by the board HAL.
pub trait Clock {
    /// Current monotonic timestamp in microseconds.
    fn now_us(&self) -> u64;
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
