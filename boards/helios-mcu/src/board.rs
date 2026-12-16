//! What a board hands the HeliOS core: its facts and the drivers the main loop drives. A board crate is its
//! pins, its memory, one `impl Board`, a `main` that brings the hardware up and calls [`crate::run`], and the
//! modules it has on: its Cargo features `screen` and `vision`, which turn on those of `helios-mcu`
//! ([`crate::MODULES`] is what the board then serves).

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
    /// The sample fused, as the sensor gave it (before the calibration): milli-g and milli-degrees per second.
    /// The IMU's stream ([`crate::imu`]) takes it.
    pub accel_mg: [i32; 3],
    pub gyro_mdps: [i32; 3],
}

/// One physical peripheral on an MCU board, reported by `board.hardware` and `controller.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareSpec {
    /// Stable device identifier (e.g. `"led"`, `"imu"`, `"display"`, `"camera"`, `"rtc"`, `"thermal"`, `"button"`, `"soc"`).
    pub name: &'static str,
    /// Human-readable label shown in Atlas Hardware cards (e.g. `"WS2812 RGB LED"`, `"QMI8658 6-Axis IMU"`).
    pub shown: &'static str,
    /// Hardware kind matching Linux board hardware pages (`"indicator"`, `"imu"`, `"display"`, `"camera"`, `"rtc"`, `"thermal"`, `"gpio"`, `"system"`).
    pub kind: &'static str,
}

/// A board's facts and drivers.
pub trait Board {
    /// The board's id in its serial lines and its pipeline config (`esp32-c5-147`).
    const ID: &'static str;
    /// The chip (`esp32c5`).
    const CHIP: &'static str;
    /// What the dashboard says about the board, and its screen's geometry.
    const CAPS: BoardCaps;
    /// The physical peripherals present on this board, reported via `board.hardware`.
    const HARDWARE: &'static [HardwareSpec] = &[];
    /// The SRAM the board's static buffers take, in KiB; the dashboard adds the heap's use to it.
    const STATIC_SRAM_KB: u32;
    /// The PSRAM the board's static buffers take, in KiB; the dashboard adds the PSRAM heap's use to it.
    const STATIC_PSRAM_KB: u32 = 0;
    /// Whether [`Board::restart`] restarts the board.
    const CAN_RESTART: bool = false;
    /// The board's IMU: its part and sensors (the API's `imu` module); `None` without one.
    const IMU: Option<crate::imu::ImuFacts> = None;

    /// The board's microsecond clock. Plain data, copied into the loop.
    type Clock: Clock + Copy;
    /// The board's screen (with the `screen` module).
    #[cfg(feature = "screen")]
    type Screen: Screen;

    fn clock(&self) -> Self::Clock;
    #[cfg(feature = "screen")]
    fn screen(&mut self) -> &mut Self::Screen;
    fn delay_us(&mut self, us: u32);
    /// The internal SRAM heap's use now. A plain function: the bench runner takes it as a `fn`.
    fn heap() -> HeapUse;
    /// The PSRAM heap's use now, `None` on a board without one.
    fn psram_heap() -> Option<HeapUse> {
        None
    }
    /// The chip's unique id (its factory MAC address): the board's Orion name carries it.
    fn chip_id(&mut self) -> u64;
    /// Reads what the host sent on the USB serial port, without waiting; gives the number of bytes read.
    fn serial_read(&mut self, buf: &mut [u8]) -> usize;
    /// Writes what the USB serial port takes now of `bytes`, without waiting; gives the number taken. The port
    /// carries the board's Orion frames and nothing else.
    fn serial_write(&mut self, bytes: &[u8]) -> usize;
    /// Whether everything written has left the board ([`crate::SerialPort::sent`]).
    fn serial_sent(&self) -> bool {
        true
    }
    /// What the port has counted ([`crate::SerialPort::stats`]).
    fn serial_stats(&self) -> Option<crate::serial::UartStats> {
        None
    }
    /// Restarts the board, when [`Board::CAN_RESTART`].
    fn restart(&mut self) {}
    /// The status LED, red, green, blue (the core has scaled them to the brightness setting). A board without one
    /// ignores it.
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
    /// Reads the IMU and fuses the reading through `cal` ([`crate::imu::ImuCal::fixed`]), `dt_us` after the last
    /// one (0 the first time); the board keeps the filter. `None` without an IMU, or when it did not answer.
    fn read_attitude(&mut self, _dt_us: u32, _cal: &crate::imu::ImuCal) -> Option<Attitude> {
        None
    }
    /// The real-time clock's hour, minute and second; `None` without one, or when it did not answer.
    fn rtc_hms(&mut self) -> Option<(u8, u8, u8)> {
        None
    }
}

/// A screen and the framebuffers it shows. The loop draws a frame into the back buffer, sends the rows it
/// changed, and presents it; before it draws the next one it waits until the screen is done with what it may
/// still be reading.
///
/// A single-buffered screen ([`Screen::BUFFERS`] 1, an SPI panel) has one framebuffer, and presenting sends rows
/// of it. A double-buffered one (2, an RGB panel scanning PSRAM) shows one buffer while the loop draws into the
/// other, and presenting swaps them at the panel's next refresh. A triple-buffered one (3, a MIPI-DSI panel) shows
/// its buffers in turn, so the loop draws into one the panel stopped showing a refresh ago.
pub trait Screen {
    /// How many framebuffers the screen shows in turn.
    const BUFFERS: usize = 1;
    /// The framebuffer the next frame is drawn into (`CAPS.width * CAPS.height * 2` bytes).
    fn back_buffer(&mut self) -> &mut [u8];
    /// Rows `y0..y1` of the back buffer are drawn: makes them reach the panel and returns when they have (sent,
    /// or written back from the cache to the memory the panel scans).
    fn blit_rows_sync(&mut self, y0: usize, y1: usize);
    /// The back buffer's frame is drawn, rows `y0..y1` changed besides those sent with
    /// [`Screen::blit_rows_sync`]: starts showing it. [`Screen::wait_pending`] waits until it is shown.
    fn present(&mut self, y0: usize, y1: usize);
    /// Waits until the last presented frame is shown, so the back buffer can be drawn into.
    fn wait_pending(&mut self);
    /// Starts an optional hardware-accelerated viewport blit (e.g. ESP32-P4 2D PPA SRM scaling
    /// `1280x720 UYVY -> 640x360 RGB565` in full color directly in PSRAM in parallel with CPU
    /// detection). Returns `true` when hardware is blitting into the back buffer.
    #[allow(clippy::too_many_arguments)]
    fn start_hw_blit_viewport(
        &mut self,
        _src: &[u8],
        _src_w: usize,
        _src_h: usize,
        _bytes_per_px: usize,
        _vx: usize,
        _vy: usize,
        _vw: usize,
        _vh: usize,
    ) -> bool {
        false
    }
    /// Waits for an in-flight [`Screen::start_hw_blit_viewport`] to finish before overlays or
    /// [`Screen::present`]. Returns `true` when the hardware blit succeeded; `false` falls back
    /// to the CPU viewport blitter.
    fn finish_hw_blit_viewport(&mut self) -> bool {
        false
    }
    /// The backlight at `level` percent (0 off, 100 full). A backlight that is only on or off is on above 0.
    fn set_backlight(&mut self, level: u8);
}
