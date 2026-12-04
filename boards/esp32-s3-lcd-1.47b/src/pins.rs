//! Hardware pin map and display geometry for Waveshare ESP32-S3-LCD-1.47B (SKU 31501).
//!
//! Sources (see also `coord/boards.md`):
//! - Schematic: `ESP32-S3-LCD-1.47B_schematic_diagram.pdf`
//! - Vendor ESP-IDF driver: `waveshareteam/ESP32-S3-LCD-1.47B` ->
//!   `examples/esp-idf/ESP32-S3-LCD-1.47B-Test/main/LCD_Driver/ST7789.h`
//! - Vendor Arduino driver: `waveshareteam/ESP32-S3-LCD-1.47B` ->
//!   `examples/arduino/examples/LCD_Image/Display_ST7789.{h,cpp}`
//!
//! Pin summary:
//! - `LCD_CLK`  = `GPIO40` (dedicated SPI2 SCLK, NOT shared with TF card)
//! - `LCD_MOSI` = `GPIO45` (dedicated SPI2 MOSI)
//! - `LCD_CS`   = `GPIO42` (active low)
//! - `LCD_DC`   = `GPIO41` (low = command, high = data)
//! - `LCD_RST`  = `GPIO39` (active low)
//! - `LCD_BL`   = `GPIO46` (active high)
//! - `BOOT`     = `GPIO0`  (active low, internal pull-up)
//! - `WS2812`   = `GPIO38` (onboard acrylic WS2812B-0807 RGB LED via RMT)
//! - `QMI8658`  = `I2C0` (`SCL=GPIO47`, `SDA=GPIO48`, 7-bit address `0x6B`)

/// Active panel width in portrait orientation (`MADCTL = 0x00`).
pub const LCD_WIDTH: u16 = 172;

/// Active panel height in portrait orientation (`MADCTL = 0x00`).
pub const LCD_HEIGHT: u16 = 320;

/// Column offset inside the ST7789T's 240x320 GRAM (`(240 - 172) / 2 = 34`).
pub const LCD_X_OFFSET: u16 = 34;

/// Row offset inside the ST7789T's 240x320 GRAM.
pub const LCD_Y_OFFSET: u16 = 0;

/// SPI clock frequency in MHz (dedicated LCD SPI bus; Arduino demo runs up to 80 MHz).
pub const LCD_SPI_FREQ_MHZ: u32 = 40;

/// I2C0 clock frequency in kHz for the onboard QMI8658 6-axis IMU (`SCL=GPIO47`, `SDA=GPIO48`).
pub const IMU_I2C_FREQ_KHZ: u32 = 400;
