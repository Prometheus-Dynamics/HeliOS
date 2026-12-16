//! Board-local adapter for the Waveshare ESP32-C3-LCD-1.47 CH32V003F4U6 I2C IO
//! expander (`U7`, 7-bit address `0x24` on `I2C0` `SCL=GPIO3`, `SDA=GPIO4`).
//!
//! Register map verified against `waveshareteam/ESP32-C3-LCD-1.47` ->
//! `example/ESP-IDF/components/io_extension/io_extension.{h,c}` and `ST7789.c`:
//! - `0x02`: Direction bitmask (`0 = input`, `1 = output`; `0xFF` = all outputs)
//! - `0x03`: Output pin latch (`bit 0 = LCD_CS`, `bit 1 = LCD_RST`, `bit 2 = SD_CS`)
//! - `0x05`: Backlight PWM duty (`0..=255`)
//!
//! Includes an I2C bus scanner and CH32V003 register readback helper to verify
//! hardware revision (`0x24` CH32V003 + `0x6A`/`0x6B` QMI8658) on boot.

use embedded_hal::{delay::DelayNs, i2c::I2c};

/// 7-bit I2C address of the CH32V003 IO expander (`U7`).
pub const EXIO_ADDR: u8 = 0x24;

pub const REG_MODE: u8 = 0x02;
pub const REG_OUTPUT: u8 = 0x03;
#[allow(dead_code)]
pub const REG_INPUT: u8 = 0x04;
pub const REG_PWM: u8 = 0x05;

/// EXIO pin bit indices (from `io_extension.h`).
pub const EXIO_LCD_CS: u8 = 0;
pub const EXIO_LCD_RST: u8 = 1;
pub const EXIO_SD_CS: u8 = 2;

/// Initial output latch matching Waveshare `IO_EXTENSION_Init()` (`0xF7`:
/// `LCD_CS=1`, `LCD_RST=1`, `SD_CS=1` all deasserted high).
const INIT_OUTPUT_LATCH: u8 = 0xF7;

/// Scans 7-bit I2C addresses `0x08..=0x77`, prints every ACKing device,
/// and probes QMI8658 `WHO_AM_I` (reg `0x00`, expected `0x05`) on `0x6A`/`0x6B`.
/// Returns `true` if `0x24` (CH32V003 EXIO) ACKed.
pub fn scan_i2c_bus<I2C: I2c>(i2c: &mut I2C, delay: &mut impl DelayNs) -> bool {
    let mut found_exio = false;
    let mut count = 0usize;
    helios_mcu::log!("I2C0 scan (SCL=GPIO3, SDA=GPIO4, 0x08..=0x77):");
    for addr in 0x08u8..=0x77 {
        let mut dummy = [0u8; 1];
        let ack = i2c.write(addr, &[]).is_ok() || i2c.read(addr, &mut dummy).is_ok();
        if ack {
            count += 1;
            helios_mcu::log!("  I2C ACK at 0x{:02x}", addr);
            if addr == EXIO_ADDR {
                found_exio = true;
            }
            if addr == 0x6A || addr == 0x6B {
                let mut who = [0u8; 1];
                match i2c.write_read(addr, &[0x00], &mut who) {
                    Ok(()) => helios_mcu::log!(
                        "    QMI8658 probe @ 0x{:02x}: WHO_AM_I=0x{:02x} (expect 0x05)",
                        addr,
                        who[0]
                    ),
                    Err(_) => {
                        helios_mcu::log!("    QMI8658 probe @ 0x{:02x}: WHO_AM_I read failed", addr)
                    }
                }
            }
            delay.delay_ms(2);
        }
    }
    helios_mcu::log!(
        "I2C0 scan complete: {} device(s) found (0x24 EXIO present={})",
        count,
        found_exio
    );
    found_exio
}

/// Blocking handle to the CH32V003 IO expander on `I2C0`.
pub struct Ch32v003Expander<I2C> {
    i2c: I2C,
    output_latch: u8,
}

impl<I2C: I2c> Ch32v003Expander<I2C> {
    /// Initializes all 8 EXIO pins as outputs (`0xFF`) with default high latch (`0xF7`),
    /// leaving `REG_PWM` untouched until [`set_backlight`](Self::set_backlight) is called.
    pub fn init(mut i2c: I2C, delay: &mut impl DelayNs) -> Result<Self, I2C::Error> {
        i2c.write(EXIO_ADDR, &[REG_MODE, 0xFF])?;
        delay.delay_ms(5);
        i2c.write(EXIO_ADDR, &[REG_OUTPUT, INIT_OUTPUT_LATCH])?;
        delay.delay_ms(5);
        Ok(Self {
            i2c,
            output_latch: INIT_OUTPUT_LATCH,
        })
    }

    fn set_bit(&mut self, bit: u8, high: bool, delay: &mut impl DelayNs) -> Result<(), I2C::Error> {
        let mask = 1u8 << bit;
        let next = if high {
            self.output_latch | mask
        } else {
            self.output_latch & !mask
        };
        self.i2c.write(EXIO_ADDR, &[REG_OUTPUT, next])?;
        self.output_latch = next;
        delay.delay_ms(5);
        Ok(())
    }

    /// Selects the ST7789 LCD on the shared SPI2 bus (`SD_CS=1`, `LCD_CS=0`,
    /// 10 ms settling delay), matching Waveshare `ST7789.c::switch_bus_to_lcd()`.
    pub fn select_lcd(&mut self, delay: &mut impl DelayNs) -> Result<(), I2C::Error> {
        delay.delay_ms(10);
        self.set_bit(EXIO_SD_CS, true, delay)?;
        self.set_bit(EXIO_LCD_CS, false, delay)?;
        delay.delay_ms(10);
        Ok(())
    }

    /// Drives `EXIO_LCD_CS` high (`true`, deselected) or low (`false`, selected).
    pub fn set_lcd_cs(&mut self, high: bool, delay: &mut impl DelayNs) -> Result<(), I2C::Error> {
        self.set_bit(EXIO_LCD_CS, high, delay)
    }

    /// Pulses `EXIO_LCD_RST` matching Waveshare `ST7789.c::lcd_prepare_exio_lines()`
    /// (`1 -> 20 ms -> 0 -> 20 ms -> 1 -> 120 ms`).
    pub fn reset_lcd(&mut self, delay: &mut impl DelayNs) -> Result<(), I2C::Error> {
        self.set_bit(EXIO_LCD_RST, true, delay)?;
        delay.delay_ms(20);
        self.set_bit(EXIO_LCD_RST, false, delay)?;
        delay.delay_ms(20);
        self.set_bit(EXIO_LCD_RST, true, delay)?;
        delay.delay_ms(120);
        Ok(())
    }

    /// Sets the LCD backlight PWM duty (`0..=255`) with a 5 ms settling delay.
    pub fn set_backlight(&mut self, duty: u8, delay: &mut impl DelayNs) -> Result<(), I2C::Error> {
        self.i2c.write(EXIO_ADDR, &[REG_PWM, duty])?;
        delay.delay_ms(5);
        Ok(())
    }

    /// Reads back CH32V003 registers `0x02..=0x05` and prints their values for diagnostics.
    #[allow(dead_code)]
    pub fn dump_regs(&mut self, delay: &mut impl DelayNs) {
        for (name, reg) in [
            ("MODE(0x02)", REG_MODE),
            ("OUT(0x03)", REG_OUTPUT),
            ("IN(0x04)", REG_INPUT),
            ("PWM(0x05)", REG_PWM),
        ] {
            let mut val = [0u8; 1];
            match self.i2c.write_read(EXIO_ADDR, &[reg], &mut val) {
                Ok(()) => helios_mcu::log!("  EXIO {}: 0x{:02x}", name, val[0]),
                Err(_) => helios_mcu::log!("  EXIO {}: read failed", name),
            }
            delay.delay_ms(2);
        }
    }
}
