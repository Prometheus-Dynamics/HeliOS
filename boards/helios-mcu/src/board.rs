//! What a board hands the HeliOS core: its facts and the drivers the main loop drives. A board crate is its
//! pins, its memory, one `impl Board` and a `main` that brings the hardware up and calls [`crate::run`].

use core::fmt;

use daedalus_cpu::chip::DeviceStats;

use crate::Clock;
use crate::dashboard::BoardCaps;

/// The heap's use, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapUse {
    pub used: usize,
    pub free: usize,
}

/// What a board's IMU says once its readings are fused: roll, pitch and yaw in tenths of a degree, and the
/// sensor's temperature in tenths of a degree (or [`DeviceStats::TEMP_NA`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attitude {
    pub roll_x10: i16,
    pub pitch_x10: i16,
    pub yaw_x10: i16,
    pub temp_c_x10: i16,
}

/// A board's facts and drivers.
pub trait Board {
    /// The board's id in its serial lines and its pipeline config (`esp32-c5-147`).
    const ID: &'static str;
    /// The chip (`esp32c5`).
    const CHIP: &'static str;
    /// What the dashboard says about the board, and its screen's geometry.
    const CAPS: BoardCaps;
    /// The SRAM the board's static buffers take, in KiB; the dashboard adds the heap's use to it.
    const STATIC_SRAM_KB: u32;
    /// The PSRAM the board's static buffers take, in KiB; the dashboard adds the PSRAM heap's use to it.
    const STATIC_PSRAM_KB: u32 = 0;

    /// The board's microsecond clock. Plain data, copied into the loop.
    type Clock: Clock + Copy;
    /// The board's screen.
    type Screen: Screen;

    fn clock(&self) -> Self::Clock;
    fn screen(&mut self) -> &mut Self::Screen;
    fn delay_us(&mut self, us: u32);
    /// The internal SRAM heap's use now. A plain function: the bench runner takes it as a `fn`.
    fn heap() -> HeapUse;
    /// The PSRAM heap's use now, `None` on a board without one.
    fn psram_heap() -> Option<HeapUse> {
        None
    }
    /// Writes one line to the board's console.
    fn log(&mut self, line: fmt::Arguments<'_>);
    /// Reads what the host sent, without waiting; gives the number of bytes read.
    fn serial_read(&mut self, buf: &mut [u8]) -> usize;
    /// Sends text to the host, giving up on a piece the host does not take in time.
    fn serial_write(&mut self, text: &str);
    /// Waits, bounded, until what was sent has left.
    fn serial_flush(&mut self) {}
    /// The status LED, red, green, blue. A board without one ignores it.
    fn set_led(&mut self, _rgb: [u8; 3]) {}
    /// The chip's temperature in tenths of a degree, or [`DeviceStats::TEMP_NA`].
    fn soc_temp_c_x10(&mut self) -> i16 {
        DeviceStats::TEMP_NA
    }
    /// Whether the board's button is held now.
    fn button_pressed(&mut self) -> bool {
        false
    }
    /// The button was pressed: the board starts over what it keeps of its own (an IMU's heading).
    fn button_reset(&mut self) {}
    /// Reads the IMU and fuses the reading, `dt_us` after the last one (0 the first time); the board keeps the
    /// filter. `None` without an IMU, or when it did not answer.
    fn read_attitude(&mut self, _dt_us: u32) -> Option<Attitude> {
        None
    }
}

/// A screen the loop draws into: rows of the framebuffer sent to the panel, and its backlight.
pub trait Screen {
    /// Sends rows `y0..y1` of `fb` and waits until they are out.
    fn blit_rows_sync(&mut self, fb: &[u8], y0: usize, y1: usize);
    /// Starts sending rows `y0..y1` of `fb`; [`Screen::wait_pending`] waits for them.
    fn start_rows_async(&mut self, fb: &[u8], y0: usize, y1: usize);
    /// Waits until a started send is out.
    fn wait_pending(&mut self);
    fn set_backlight(&mut self, on: bool);
}
