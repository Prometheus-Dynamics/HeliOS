//! Hardware pin map and RGB565 timing constants for Waveshare ESP32-S3-LCD-3.16 (SKU 31786).
//!
//! Sources (see also `coord/boards.md`):
//! - Schematics: `ESP32-S3-LCD-3.16-Schematic.pdf` (Rev1.0) & `ESP32-S3-LCD-3.16-Rev1.1.pdf` (Rev1.1)
//! - Vendor ESP-IDF example: `waveshareteam/ESP32-S3-LCD-3.16` ->
//!   `examples/esp-idf/07_LVGL_V8_Test/main/{user_config.h,main.c}`
//! - Vendor backlight driver: `examples/esp-idf/07_LVGL_V8_Test/components/lcd_bl_pwm_bsp/lcd_bl_pwm_bsp.{h,c}`
//!
//! Pin summary:
//! - 3-wire 9-bit SPI init:
//!   - `LCD_CS`  = `GPIO0` (Rev1.1, matches `user_config.h`) / `GPIO42` (Rev1.0)
//!     Both are toggled together during the one-time ST7701S init and then held HIGH.
//!   - `LCD_SCK` = `GPIO2`
//!   - `LCD_SDA` = `GPIO1`
//!   - `LCD_RST` = `GPIO16` (active low)
//! - 16-bit RGB565 `LCD_CAM` (`Dpi`):
//!   - `HSYNC=GPIO38`, `VSYNC=GPIO39`, `DE=GPIO40`, `PCLK=GPIO41`
//!   - Blue  (`D0..D4`):  `GPIO21, GPIO5, GPIO45, GPIO48, GPIO47`
//!   - Green (`D5..D10`): `GPIO14, GPIO13, GPIO12, GPIO11, GPIO10, GPIO9`
//!   - Red   (`D11..D15`): `GPIO17, GPIO46, GPIO3, GPIO8, GPIO18`
//! - Backlight: `GPIO6` (**ACTIVE LOW** per `lcd_bl_pwm_bsp.h`: `LCD_PWM_MODE_255 = 0xff - 255 = 0`!)
//! - Shared sensor I2C0 (`QMI8658` 6-axis IMU @ `0x6B`/`0x6A` + `PCF85063AT` RTC @ `0x51`):
//!   - `I2C_SCL` = `GPIO7`
//!   - `I2C_SDA` = `GPIO15`

pub const LCD_WIDTH: usize = 320;
pub const LCD_HEIGHT: usize = 820;
pub const FRAME_BYTES: usize = LCD_WIDTH * LCD_HEIGHT * 2; // 524,800 B (multiple of 64 B)

/// Pixel clock in MHz (`160 MHz / 16 = 10.000 MHz` exact integer divider, zero fractional clock
/// jitter -> `28.8 Hz` continuous circular DMA scanout at `20 MB/s`, leaving `20 MB/s` Octal
/// PSRAM headroom for Core 0 + Core 1 720p vision + LIVE-RX with zero LCD AFIFO underruns!).
pub const LCD_PCLK_MHZ: u32 = 10;

/// Shared I2C0 clock frequency in kHz for QMI8658 IMU and PCF85063AT RTC.
pub const I2C_FREQ_KHZ: u32 = 400;

// Horizontal timings from Waveshare `07_LVGL_V8_Test/main/main.c`
pub const HSYNC_PULSE_WIDTH: usize = 6;
pub const HSYNC_BACK_PORCH: usize = 30;
pub const HSYNC_FRONT_PORCH: usize = 30;
pub const H_BLANK_FRONT: usize = HSYNC_PULSE_WIDTH + HSYNC_BACK_PORCH; // 36
pub const H_TOTAL: usize = H_BLANK_FRONT + LCD_WIDTH + HSYNC_FRONT_PORCH; // 386

// Vertical timings from Waveshare `07_LVGL_V8_Test/main/main.c`
pub const VSYNC_PULSE_WIDTH: usize = 40;
pub const VSYNC_BACK_PORCH: usize = 20;
pub const VSYNC_FRONT_PORCH: usize = 20;
pub const V_BLANK_FRONT: usize = VSYNC_PULSE_WIDTH + VSYNC_BACK_PORCH; // 60
pub const V_TOTAL: usize = V_BLANK_FRONT + LCD_HEIGHT + VSYNC_FRONT_PORCH; // 900
