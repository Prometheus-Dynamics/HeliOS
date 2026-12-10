//! The Waveshare ESP32-C3-LCD-1.47 as the HeliOS core sees it: its facts and the drivers `main` brought up.

use daedalus_cpu::chip::DeviceStats;
use embedded_hal::delay::DelayNs;
use embedded_hal_bus::i2c::RefCellDevice;
use esp_hal::{Blocking, delay::Delay, gpio::Input, i2c::master::I2c, tsens::TemperatureSensor};
use helios_mcu::{
    Attitude, Board, HeapUse, Screen,
    dashboard::{BoardCaps, PixelOrder},
    esp::{EspClock, St7789DmaBlitter, UsbSerialJtag},
};
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_qmi8658::Qmi8658;

use crate::STATIC_SRAM_BYTES;
use crate::ch32v003::Ch32v003Expander;
use crate::pins::{LCD_HEIGHT, LCD_WIDTH};

/// The shared I2C0 bus, as each device on it holds it.
pub type I2cBus<'b, 'd> = RefCellDevice<'b, I2c<'d, Blocking>>;

/// The backlight's PWM duty at full brightness (of 255).
const BACKLIGHT_DUTY: u8 = 220;

/// The panel: SPI2 with DMA for the pixels from its framebuffer, and the CH32V003 expander for its backlight (and
/// its CS, held low).
pub struct C3Screen<'b, 'd> {
    pub blitter: St7789DmaBlitter<'d>,
    pub fb: &'static mut [u8],
    pub expander: Option<Ch32v003Expander<I2cBus<'b, 'd>>>,
    pub delay: Delay,
}

impl Screen for C3Screen<'_, '_> {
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
        if let Some(exp) = self.expander.as_mut() {
            let duty = (u16::from(BACKLIGHT_DUTY) * u16::from(level.min(100)) / 100) as u8;
            if exp.set_backlight(duty, &mut self.delay).is_err() {
                helios_mcu::log!("WARNING: CH32V003 backlight PWM write failed");
            }
        }
    }
}

/// The drivers `main` brought up.
pub struct C3Board<'b, 'd> {
    pub screen: C3Screen<'b, 'd>,
    pub tsens: Option<TemperatureSensor<'d>>,
    pub imu: Option<Qmi8658<I2cBus<'b, 'd>>>,
    pub fusion: ComplementaryFixed,
    pub boot_btn: Input<'d>,
    pub serial: UsbSerialJtag<EspClock>,
    pub delay: Delay,
}

impl<'b, 'd> Board for C3Board<'b, 'd> {
    const ID: &'static str = "esp32-c3-147";
    const CHIP: &'static str = "esp32c3";
    const IMU: Option<helios_mcu::imu::ImuFacts> = Some(helios_mcu::imu::ImuFacts {
        part: "QMI8658",
        accel: true,
        gyro: true,
        mag: false,
    });
    const CAPS: BoardCaps = BoardCaps {
        board_name: "ESP32-C3 1.47",
        chip_label: "160M 1C 400K",
        stream_label: "DET 160X120 LIVE",
        width: LCD_WIDTH as usize,
        height: LCD_HEIGHT as usize,
        order: PixelOrder::BigEndian,
        core_count: 1,
        sram_total_kb: 400,
        psram_total_kb: 0,
        target_budget_us: 50_000,
    };
    const STATIC_SRAM_KB: u32 = (STATIC_SRAM_BYTES / 1024) as u32;
    const CAN_RESTART: bool = true;
    const HARDWARE: &'static [helios_mcu::HardwareSpec] = &[
        helios_mcu::HardwareSpec {
            name: "imu",
            shown: "QMI8658 6-Axis IMU",
            kind: "imu",
        },
        helios_mcu::HardwareSpec {
            name: "thermal",
            shown: "ESP32-C3 Die Thermal",
            kind: "thermal",
        },
        helios_mcu::HardwareSpec {
            name: "display",
            shown: "ST7789T 1.47\" LCD",
            kind: "display",
        },
        helios_mcu::HardwareSpec {
            name: "button",
            shown: "BOOT Button",
            kind: "gpio",
        },
        helios_mcu::HardwareSpec {
            name: "soc",
            shown: "ESP32-C3 SoC",
            kind: "system",
        },
    ];

    type Clock = EspClock;
    type Screen = C3Screen<'b, 'd>;

    fn clock(&self) -> EspClock {
        EspClock
    }

    fn screen(&mut self) -> &mut C3Screen<'b, 'd> {
        &mut self.screen
    }

    fn delay_us(&mut self, us: u32) {
        self.delay.delay_us(us);
    }

    fn heap() -> HeapUse {
        HeapUse {
            used: esp_alloc::HEAP.used(),
            free: esp_alloc::HEAP.free(),
        }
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

    fn soc_temp_c_x10(&mut self) -> i16 {
        let Some(ts) = self.tsens.as_ref() else {
            return DeviceStats::TEMP_NA;
        };
        let c = ts.get_temperature().to_celsius();
        let scaled = if c >= 0.0 {
            c * 10.0 + 0.5
        } else {
            c * 10.0 - 0.5
        };
        (scaled as i32).clamp(-400, 1250) as i16
    }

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
