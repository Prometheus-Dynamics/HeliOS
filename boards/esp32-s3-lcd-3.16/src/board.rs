//! The Waveshare ESP32-S3-LCD-3.16 as the HeliOS core sees it: its facts and the drivers `main` brought up.

use embedded_hal::delay::DelayNs;
use embedded_hal_bus::i2c::RefCellDevice;
use esp_alloc::MemoryCapability;
use esp_hal::{Blocking, delay::Delay, i2c::master::I2c};
use helios_mcu::{
    Attitude, Board, HardwareSpec, HeapUse,
    dashboard::{BoardCaps, PixelOrder},
    esp::{EspClock, UsbSerialJtag},
};
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_pcf85063::Pcf85063;
use lemnos_driver_qmi8658::Qmi8658;

use crate::dpi_screen::DpiScreen;
use crate::pins::{LCD_HEIGHT, LCD_WIDTH};
use crate::{PSRAM_HEAP_BYTES, PSRAM_STATIC_BYTES, PSRAM_TOTAL_KB, SRAM_HEAP_BYTES};

/// The shared I2C0 bus, as each device on it holds it.
pub type I2cBus<'b, 'd> = RefCellDevice<'b, I2c<'d, Blocking>>;

/// What the dashboard says about the board, and its screen's geometry.
pub const BOARD_CAPS: BoardCaps = BoardCaps {
    board_name: "ESP32-S3 3.16",
    chip_label: "240M 2C 8M PS",
    stream_label: "DET 1280X720 720P",
    width: LCD_WIDTH,
    height: LCD_HEIGHT,
    order: PixelOrder::LittleEndian,
    core_count: 2,
    sram_total_kb: (SRAM_HEAP_BYTES / 1024) as u32,
    psram_total_kb: PSRAM_TOTAL_KB,
    target_budget_us: 33_333,
};

/// The drivers `main` brought up.
pub struct S316Board<'b, 'd> {
    pub screen: DpiScreen<'d>,
    pub imu: Option<Qmi8658<I2cBus<'b, 'd>>>,
    pub fusion: ComplementaryFixed,
    pub rtc: Option<Pcf85063<I2cBus<'b, 'd>>>,
    pub serial: UsbSerialJtag<EspClock>,
    pub delay: Delay,
}

impl<'b, 'd> Board for S316Board<'b, 'd> {
    const ID: &'static str = "esp32-s3-316";
    const CHIP: &'static str = "esp32s3";
    const IMU: Option<helios_mcu::imu::ImuFacts> = Some(helios_mcu::imu::ImuFacts {
        part: "QMI8658",
        accel: true,
        gyro: true,
        mag: false,
    });
    const CAPS: BoardCaps = BOARD_CAPS;
    // The dashboard's SRAM is the internal heap: the static buffers are in PSRAM.
    const STATIC_SRAM_KB: u32 = 0;
    const CAN_RESTART: bool = true;
    const STATIC_PSRAM_KB: u32 = (PSRAM_STATIC_BYTES / 1024) as u32;
    const HARDWARE: &'static [HardwareSpec] = &[
        HardwareSpec {
            name: "imu",
            shown: "QMI8658 6-Axis IMU",
            kind: "imu",
        },
        HardwareSpec {
            name: "rtc",
            shown: "PCF85063 RTC",
            kind: "rtc",
        },
        HardwareSpec {
            name: "display",
            shown: "ST7701S 3.16\" RGB LCD",
            kind: "display",
        },
        HardwareSpec {
            name: "soc",
            shown: "ESP32-S3 SoC",
            kind: "system",
        },
    ];

    type Clock = EspClock;
    type Screen = DpiScreen<'d>;

    fn clock(&self) -> EspClock {
        EspClock
    }

    fn screen(&mut self) -> &mut DpiScreen<'d> {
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

    // No `soc_temp_c_x10`: esp-hal 1.2.3 has no TSENS for the S3; the IMU's temperature stands in. No button:
    // GPIO0 is the Rev 1.1 panel's chip select.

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

    fn rtc_hms(&mut self) -> Option<(u8, u8, u8)> {
        let t = self.rtc.as_mut()?.read_time().ok()?;
        Some((t.hour, t.minute, t.second))
    }
}
