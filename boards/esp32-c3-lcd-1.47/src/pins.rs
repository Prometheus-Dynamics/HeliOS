//! Hardware pin map and display geometry for Waveshare ESP32-C3-LCD-1.47 (SKU 34663).
//!
//! Sources (see also `coord/boards.md`):
//! - Schematic: `waveshareteam/ESP32-C3-LCD-1.47` -> `schematic/ESP32-C3-LCD-1.47.pdf`
//! - Vendor ESP-IDF LCD driver: `waveshareteam/ESP32-C3-LCD-1.47` ->
//!   `example/ESP-IDF/components/LCD_Driver/ST7789.{h,c}`
//! - Vendor I2C IO expander driver: `waveshareteam/ESP32-C3-LCD-1.47` ->
//!   `example/ESP-IDF/components/io_extension/io_extension.{h,c}`
//!
//! Pin summary:
//! - `LCD_CLK`  = `GPIO7` (SPI2 SCLK, shared with TF card `SD_CLK`)
//! - `LCD_MOSI` = `GPIO5` (SPI2 MOSI, shared with TF card `SD_MOSI`)
//! - `LCD_DC`   = `GPIO8` (low = command, high = data)
//! - `I2C0_SCL` = `GPIO3` (400 kHz, shared with CH32V003 IO expander `0x24` & QMI8658 IMU)
//! - `I2C0_SDA` = `GPIO4`
//! - `LCD_CS`   = `EXIO0` on CH32V003 (`0x24` reg `0x03` bit 0, active low)
//! - `LCD_RST`  = `EXIO1` on CH32V003 (`0x24` reg `0x03` bit 1, active low)
//! - `SD_CS`    = `EXIO2` on CH32V003 (`0x24` reg `0x03` bit 2, kept high so TF card stays idle)
//! - `LCD_BL`   = CH32V003 PWM register `0x05` (`0..=255`, active high via `Q1`)
//! - `BOOT`     = `GPIO9` (active low, internal pull-up)

/// Active panel width in portrait orientation (`MADCTL = 0x00`).
pub const LCD_WIDTH: u16 = 172;

/// Active panel height in portrait orientation (`MADCTL = 0x00`).
pub const LCD_HEIGHT: u16 = 320;

/// Column offset inside the ST7789T's 240x320 GRAM (`(240 - 172) / 2 = 34`).
/// Note: vendor demo uses `H_RES=180, X_GAP=30` (centered at 30+4=34 for 172 px);
/// the 1-px outer white border verifies exact alignment on hardware.
pub const LCD_X_OFFSET: u16 = 34;

/// Row offset inside the ST7789T's 240x320 GRAM.
pub const LCD_Y_OFFSET: u16 = 0;

/// SPI clock frequency in MHz (`40 MHz` = 2x faster than conservative 20 MHz bring-up while staying
/// well inside ST7789T's `62.5 MHz` write clock spec and Waveshare's `ST7789.h` `80 MHz` vendor demo).
pub const LCD_SPI_FREQ_MHZ: u32 = 40;

/// I2C clock frequency in kHz (`400 kHz` Fast-mode per Waveshare `ESP32-C3-LCD-1.47` vendor demo
/// `i2c_bus.h` for CH32V003 IO expander `0x24` & QMI8658 IMU).
pub const EXIO_I2C_FREQ_KHZ: u32 = 400;
