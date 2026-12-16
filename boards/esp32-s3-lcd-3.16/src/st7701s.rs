//! Bit-banged 3-wire 9-bit SPI initialization for the Sitronix ST7701S panel on
//! Waveshare ESP32-S3-LCD-3.16 (SKU 31786).
//!
//! Init table copied verbatim from `waveshareteam/ESP32-S3-LCD-3.16` ->
//! `examples/esp-idf/07_LVGL_V8_Test/main/main.c` (`lcd_init_cmds[]`).
//!
//! Drives BOTH `GPIO0` (Rev1.1 `LCD_CS`) and `GPIO42` (Rev1.0 `LCD_CS`) together
//! during the one-time init sequence so either hardware revision initializes
//! cleanly without requiring manual silkscreen selection, then leaves both HIGH.

use embedded_hal::{delay::DelayNs, digital::OutputPin};

struct InitCmd {
    cmd: u8,
    data: &'static [u8],
    delay_ms: u32,
}

const ST7701S_INIT_CMDS: &[InitCmd] = &[
    InitCmd {
        cmd: 0xFF,
        data: &[0x77, 0x01, 0x00, 0x00, 0x13],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xEF,
        data: &[0x08],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xFF,
        data: &[0x77, 0x01, 0x00, 0x00, 0x10],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xC0,
        data: &[0xE5, 0x02],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xC1,
        data: &[0x15, 0x0A],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xC2,
        data: &[0x07, 0x02],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xCC,
        data: &[0x10],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB0,
        data: &[
            0x00, 0x08, 0x51, 0x0D, 0xCE, 0x06, 0x00, 0x08, 0x08, 0x24, 0x05, 0xD0, 0x0F, 0x6F,
            0x36, 0x1F,
        ],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB1,
        data: &[
            0x00, 0x10, 0x4F, 0x0C, 0x11, 0x05, 0x00, 0x07, 0x07, 0x18, 0x02, 0xD3, 0x11, 0x6E,
            0x34, 0x1F,
        ],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xFF,
        data: &[0x77, 0x01, 0x00, 0x00, 0x11],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB0,
        data: &[0x4D],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB1,
        data: &[0x37],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB2,
        data: &[0x87],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB3,
        data: &[0x80],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB5,
        data: &[0x4A],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB7,
        data: &[0x85],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB8,
        data: &[0x21],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xB9,
        data: &[0x00, 0x13],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xC0,
        data: &[0x09],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xC1,
        data: &[0x78],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xC2,
        data: &[0x78],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xD0,
        data: &[0x88],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE0,
        data: &[0x80, 0x00, 0x02],
        delay_ms: 100,
    },
    InitCmd {
        cmd: 0xE1,
        data: &[
            0x0F, 0xA0, 0x00, 0x00, 0x10, 0xA0, 0x00, 0x00, 0x00, 0x60, 0x60,
        ],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE2,
        data: &[
            0x30, 0x30, 0x60, 0x60, 0x45, 0xA0, 0x00, 0x00, 0x46, 0xA0, 0x00, 0x00, 0x00,
        ],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE3,
        data: &[0x00, 0x00, 0x33, 0x33],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE4,
        data: &[0x44, 0x44],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE5,
        data: &[
            0x0F, 0x4A, 0xA0, 0xA0, 0x11, 0x4A, 0xA0, 0xA0, 0x13, 0x4A, 0xA0, 0xA0, 0x15, 0x4A,
            0xA0, 0xA0,
        ],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE6,
        data: &[0x00, 0x00, 0x33, 0x33],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE7,
        data: &[0x44, 0x44],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE8,
        data: &[
            0x10, 0x4A, 0xA0, 0xA0, 0x12, 0x4A, 0xA0, 0xA0, 0x14, 0x4A, 0xA0, 0xA0, 0x16, 0x4A,
            0xA0, 0xA0,
        ],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xEB,
        data: &[0x02, 0x00, 0x4E, 0x4E, 0xEE, 0x44, 0x00],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xED,
        data: &[
            0xFF, 0xFF, 0x04, 0x56, 0x72, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x27, 0x65, 0x40,
            0xFF, 0xFF,
        ],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xEF,
        data: &[0x08, 0x08, 0x08, 0x40, 0x3F, 0x64],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xFF,
        data: &[0x77, 0x01, 0x00, 0x00, 0x13],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE8,
        data: &[0x00, 0x0E],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xFF,
        data: &[0x77, 0x01, 0x00, 0x00, 0x00],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0x11,
        data: &[],
        delay_ms: 120,
    }, // SLPOUT
    InitCmd {
        cmd: 0xFF,
        data: &[0x77, 0x01, 0x00, 0x00, 0x13],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xE8,
        data: &[0x00, 0x0C],
        delay_ms: 10,
    },
    InitCmd {
        cmd: 0xE8,
        data: &[0x00, 0x00],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0xFF,
        data: &[0x77, 0x01, 0x00, 0x00, 0x00],
        delay_ms: 0,
    },
    InitCmd {
        cmd: 0x3A,
        data: &[0x55],
        delay_ms: 0,
    }, // COLMOD = 16-bit RGB565
    InitCmd {
        cmd: 0x36,
        data: &[0x00],
        delay_ms: 0,
    }, // MADCTL = RGB normal
    InitCmd {
        cmd: 0x35,
        data: &[0x00],
        delay_ms: 0,
    }, // TEON
    InitCmd {
        cmd: 0x29,
        data: &[],
        delay_ms: 20,
    }, // DISPON
];

fn write_word_9bit<SCK: OutputPin, SDA: OutputPin, D: DelayNs>(
    sck: &mut SCK,
    sda: &mut SDA,
    delay: &mut D,
    is_data: bool,
    byte: u8,
) {
    let word = (u16::from(is_data) << 8) | u16::from(byte);
    for shift in (0..9).rev() {
        let _ = sck.set_low();
        if ((word >> shift) & 1) != 0 {
            let _ = sda.set_high();
        } else {
            let _ = sda.set_low();
        }
        delay.delay_us(1);
        let _ = sck.set_high();
        delay.delay_us(1);
    }
    let _ = sck.set_low();
}

/// Resets the ST7701S panel and sends the complete Waveshare 3.16" 3-wire 9-bit SPI init sequence.
pub fn init_st7701s<CS0, CS1, SCK, SDA, RST, D>(
    cs_rev11: &mut CS0,
    cs_rev10: &mut CS1,
    sck: &mut SCK,
    sda: &mut SDA,
    rst: &mut RST,
    delay: &mut D,
) where
    CS0: OutputPin,
    CS1: OutputPin,
    SCK: OutputPin,
    SDA: OutputPin,
    RST: OutputPin,
    D: DelayNs,
{
    let _ = cs_rev11.set_high();
    let _ = cs_rev10.set_high();
    let _ = sck.set_low();
    let _ = sda.set_low();

    // Hardware reset pulse (active low)
    let _ = rst.set_high();
    delay.delay_ms(20);
    let _ = rst.set_low();
    delay.delay_ms(20);
    let _ = rst.set_high();
    delay.delay_ms(120);

    for entry in ST7701S_INIT_CMDS {
        let _ = cs_rev11.set_low();
        let _ = cs_rev10.set_low();
        delay.delay_us(1);

        write_word_9bit(sck, sda, delay, false, entry.cmd);
        for &b in entry.data {
            write_word_9bit(sck, sda, delay, true, b);
        }

        delay.delay_us(1);
        let _ = cs_rev11.set_high();
        let _ = cs_rev10.set_high();
        delay.delay_us(2);

        if entry.delay_ms > 0 {
            delay.delay_ms(entry.delay_ms);
        }
    }
}
