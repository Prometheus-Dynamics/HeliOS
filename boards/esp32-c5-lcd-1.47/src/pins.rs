//! Hardware pin map and display geometry for Waveshare ESP32-C5-LCD-1.47 (SKU 34961).
//!
//! Sources (see also `coord/boards.md`):
//! - Schematic: `waveshareteam/esp32-c5-lcd-1.47` -> `hardware/schematics/esp32_c5_lcd_1_47_schematics.pdf`
//! - Hardware reference: `waveshareteam/esp32-c5-lcd-1.47` -> `HARDWARE_REFERENCE.md`
//! - Vendor LCD basic example: `waveshareteam/esp32-c5-lcd-1.47` -> `examples/arduino/01_lcd_panel_basic/01_lcd_panel_basic.ino`
//!
//! Pin summary:
//! - `LCD_CLK`  = `GPIO7`  (SPI2 SCLK, shared with TF card `SD_SCLK`)
//! - `LCD_MOSI` = `GPIO6`  (SPI2 MOSI, shared with TF card `SD_MOSI`)
//! - `LCD_CS`   = `GPIO23` (active low)
//! - `LCD_DC`   = `GPIO24` (low = command, high = data)
//! - `LCD_RST`  = `GPIO26` (active low)
//! - `LCD_BL`   = `GPIO10` (active high via transistor `Q1`; driven as plain GPIO high
//!   because `esp-hal 1.2.3` lacks LEDC on ESP32-C5)
//! - `BOOT`     = `GPIO28` (active low, internal pull-up)
//! - `WS2812`   = `GPIO8`  (WS2812B-0807 under acrylic interlayer, driven via RMT ch0)

/// Active panel width in portrait orientation (`MADCTL = 0x00`).
pub const LCD_WIDTH: u16 = 172;

/// Active panel height in portrait orientation (`MADCTL = 0x00`).
pub const LCD_HEIGHT: u16 = 320;

/// Column offset inside the ST7789V3's 240x320 GRAM (`(240 - 172) / 2 = 34`).
pub const LCD_X_OFFSET: u16 = 34;

/// Row offset inside the ST7789V3's 240x320 GRAM.
pub const LCD_Y_OFFSET: u16 = 0;

/// SPI clock frequency in MHz (matches Waveshare vendor demo `40 * 1000 * 1000`).
pub const LCD_SPI_FREQ_MHZ: u32 = 40;
