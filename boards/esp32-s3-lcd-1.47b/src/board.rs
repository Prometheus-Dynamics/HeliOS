//! The Waveshare ESP32-S3-LCD-1.47B as the HeliOS core sees it: its facts and the drivers `main` brought up.

use embedded_hal::delay::DelayNs;
use esp_alloc::MemoryCapability;
use esp_hal::{Blocking, delay::Delay, gpio::Input, i2c::master::I2c};
use helios_mcu::esp::{PwmBacklight, St7789DmaBlitter};
use helios_mcu::{
    Attitude, Board, HardwareSpec, HeapUse, Screen,
    dashboard::{BoardCaps, PixelOrder},
    esp::{EspClock, UsbSerialJtag, Ws2812Rmt},
};
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_qmi8658::Qmi8658;
use lemnos_driver_ws2812::Rgbw;

use crate::pins::{LCD_HEIGHT, LCD_WIDTH};
use crate::{PSRAM_HEAP_BYTES, PSRAM_TOTAL_KB, SRAM_HEAP_BYTES, STATIC_SRAM_BYTES};

/// The ST7789T on SPI2 with Hardware GDMA (`DMA_CH0`), its internal-SRAM framebuffer, and its
/// backlight on GPIO46 (dimmed by LEDC PWM).
pub struct S3Screen<'d> {
    blitter: St7789DmaBlitter<'d>,
    fb: &'static mut [u8],
    backlight: PwmBacklight,
}

impl<'d> S3Screen<'d> {
    pub fn new(
        blitter: St7789DmaBlitter<'d>,
        fb: &'static mut [u8],
        backlight: PwmBacklight,
    ) -> Self {
        Self {
            blitter,
            fb,
            backlight,
        }
    }
}

impl Screen for S3Screen<'_> {
    fn back_buffer(&mut self) -> &mut [u8] {
        self.fb
    }

    fn blit_rows_sync(&mut self, y0: usize, y1: usize) {
        self.blitter.blit_rows_sync(self.fb, y0, y1);
    }

    fn present(&mut self, y0: usize, y1: usize) {
        self.blitter.start_rows_async(self.fb, y0, y1);
    }

    fn wait_pending(&mut self) {
        self.blitter.wait_pending();
    }

    fn set_backlight(&mut self, level: u8) {
        self.backlight.set(level);
    }
}

/// The drivers `main` brought up.
pub struct S3Board<'d> {
    pub screen: S3Screen<'d>,
    pub led: Ws2812Rmt<'d>,
    pub imu: Option<Qmi8658<I2c<'d, Blocking>>>,
    pub fusion: ComplementaryFixed,
    pub boot_btn: Input<'d>,
    pub serial: UsbSerialJtag<EspClock>,
    pub delay: Delay,
}

impl<'d> Board for S3Board<'d> {
    const ID: &'static str = "esp32-s3-147b";
    const CHIP: &'static str = "esp32s3";
    const IMU: Option<helios_mcu::imu::ImuFacts> = Some(helios_mcu::imu::ImuFacts {
        part: "QMI8658",
        accel: true,
        gyro: true,
        mag: false,
    });
    const CAPS: BoardCaps = BoardCaps {
        board_name: "ESP32-S3 1.47B",
        chip_label: "240M 2C 8M PS",
        stream_label: "DET 160X120 R8",
        width: LCD_WIDTH as usize,
        height: LCD_HEIGHT as usize,
        order: PixelOrder::BigEndian,
        core_count: 2,
        sram_total_kb: (SRAM_HEAP_BYTES / 1024) as u32,
        psram_total_kb: PSRAM_TOTAL_KB,
        target_budget_us: 33_333,
    };
    // Static FB + scene live in fast internal SRAM for zero-copy SPI2 GDMA and low-latency detection.
    const STATIC_SRAM_KB: u32 = (STATIC_SRAM_BYTES / 1024) as u32;
    const CAN_RESTART: bool = true;
    const STATIC_PSRAM_KB: u32 = 0;
    const HARDWARE: &'static [HardwareSpec] = &[
        HardwareSpec {
            name: "led",
            shown: "WS2812 RGB LED",
            kind: "indicator",
        },
        HardwareSpec {
            name: "imu",
            shown: "QMI8658 6-Axis IMU",
            kind: "imu",
        },
        HardwareSpec {
            name: "display",
            shown: "ST7789T 1.47\" LCD",
            kind: "display",
        },
        HardwareSpec {
            name: "button",
            shown: "BOOT Button",
            kind: "gpio",
        },
        HardwareSpec {
            name: "soc",
            shown: "ESP32-S3 SoC",
            kind: "system",
        },
    ];

    type Clock = EspClock;
    type Screen = S3Screen<'d>;

    fn clock(&self) -> EspClock {
        EspClock
    }

    fn screen(&mut self) -> &mut S3Screen<'d> {
        &mut self.screen
    }

    fn delay_us(&mut self, us: u32) {
        self.delay.delay_us(us);
    }

    fn heap() -> HeapUse {
        let free = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
        HeapUse {
            used: SRAM_HEAP_BYTES.saturating_sub(free),
            free,
        }
    }

    fn psram_heap() -> Option<HeapUse> {
        let free = esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
        Some(HeapUse {
            used: PSRAM_HEAP_BYTES.saturating_sub(free),
            free,
        })
    }

    fn serial_read(&mut self, buf: &mut [u8]) -> usize {
        self.serial.read(buf)
    }

    fn serial_write(&mut self, bytes: &[u8]) -> usize {
        self.serial.write(bytes)
    }

    fn chip_id(&mut self) -> u64 {
        helios_mcu::esp::system::chip_id()
    }

    fn restart(&mut self) {
        helios_mcu::esp::system::restart()
    }

    fn set_led(&mut self, [r, g, b]: [u8; 3]) {
        self.led.set_color(Rgbw::new(r, g, b, 0));
    }

    // No `soc_temp_c_x10`: esp-hal 1.2.3 has no TSENS for the S3; the IMU's temperature stands in.

    fn button_pressed(&mut self) -> bool {
        self.boot_btn.is_low()
    }

    fn button_reset(&mut self) {
        self.fusion.set_yaw_deg_x10(0);
    }

    fn read_attitude(&mut self, dt_us: u32, cal: &helios_mcu::imu::ImuCal) -> Option<Attitude> {
        let sample = self.imu.as_mut()?.read_fixed().ok()?;
        let (accel, gyro) = cal.fixed(sample.accel_mg, sample.gyro_mdps);
        let att = self.fusion.update(accel, gyro, dt_us);
        Some(Attitude {
            roll_x10: att.roll_deg_x10,
            pitch_x10: att.pitch_deg_x10,
            yaw_x10: att.yaw_deg_x10,
            temp_c_x10: sample.temp_c_x10,
            accel_mg: sample.accel_mg,
            gyro_mdps: sample.gyro_mdps,
        })
    }
}
