//! The Waveshare ESP32-S3-LCD-1.47B as the HeliOS core sees it: its facts and the drivers `main` brought up.

use embedded_hal::delay::DelayNs;
use embedded_hal_bus::spi::{ExclusiveDevice, NoDelay};
use esp_alloc::MemoryCapability;
use esp_hal::{
    Blocking,
    delay::Delay,
    gpio::{Input, Output},
    i2c::master::I2c,
    spi::master::Spi,
};
use helios_mcu::esp::PwmBacklight;
use helios_mcu::{
    Attitude, Board, HeapUse, Screen,
    dashboard::{BoardCaps, PixelOrder},
    esp::{EspClock, UsbSerialJtag, Ws2812Rmt},
};
use lemnos_contract_display::Window;
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_qmi8658::Qmi8658;
use lemnos_driver_st7789::St7789;
use lemnos_driver_ws2812::Rgbw;
use lemnos_hal::SpiCommandBus;

use crate::pins::{LCD_HEIGHT, LCD_WIDTH};
use crate::{FB_STRIDE, PSRAM_HEAP_BYTES, PSRAM_STATIC_BYTES, PSRAM_TOTAL_KB, SRAM_HEAP_BYTES};

/// The panel's bus: SPI2 with its CS line, and the DC line.
pub type PanelBus<'d> =
    SpiCommandBus<ExclusiveDevice<Spi<'d, Blocking>, Output<'d>, NoDelay>, Output<'d>>;

/// The ST7789T on SPI2, its framebuffer and its backlight on GPIO46 (dimmed by the LEDC's PWM). The framebuffer is in PSRAM, which the SPI
/// DMA blitter does not read, so the CPU sends the rows and a send is done when it returns.
pub struct S3Screen<'d> {
    display: St7789<PanelBus<'d>>,
    fb: &'static mut [u8],
    backlight: PwmBacklight,
    failed_sends: u32,
}

impl<'d> S3Screen<'d> {
    pub fn new(display: St7789<PanelBus<'d>>, fb: &'static mut [u8], backlight: PwmBacklight) -> Self {
        Self {
            display,
            fb,
            backlight,
            failed_sends: 0,
        }
    }
}

impl Screen for S3Screen<'_> {
    fn back_buffer(&mut self) -> &mut [u8] {
        self.fb
    }

    fn blit_rows_sync(&mut self, y0: usize, y1: usize) {
        let y1 = y1.min(usize::from(LCD_HEIGHT));
        if y1 <= y0 {
            return;
        }
        let window = Window::new(0, y0 as u16, LCD_WIDTH, (y1 - y0) as u16);
        if self
            .display
            .blit_window_strided(window, self.fb, FB_STRIDE)
            .is_err()
        {
            // The first failure and every 1024th after it, so a broken panel is seen without flooding the log.
            if self.failed_sends.is_multiple_of(1024) {
                helios_mcu::log!(
                    "WARNING: ST7789 send of rows {y0}..{y1} failed ({} so far)",
                    self.failed_sends + 1
                );
            }
            self.failed_sends = self.failed_sends.wrapping_add(1);
        }
    }

    fn present(&mut self, y0: usize, y1: usize) {
        self.blit_rows_sync(y0, y1);
    }

    fn wait_pending(&mut self) {}

    fn set_backlight(&mut self, level: u8) {
        self.backlight.set(level);
    }
}

/// The drivers `main` brought up.
pub struct S3Board<'d> {
    /// The settings a user chose, kept in the `nvs` partition (`None`: the image has none).
    pub settings: Option<helios_mcu::stored::Stored<helios_mcu::esp::EspFlash>>,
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
    // The dashboard's SRAM is the internal heap: the static buffers are in PSRAM.
    const STATIC_SRAM_KB: u32 = 0;
    const CAN_RESTART: bool = true;
    const STATIC_PSRAM_KB: u32 = (PSRAM_STATIC_BYTES / 1024) as u32;

    type Clock = EspClock;
    type Screen = S3Screen<'d>;

    fn clock(&self) -> EspClock {
        EspClock
    }

    fn screen(&mut self) -> &mut S3Screen<'d> {
        &mut self.screen
    }

    fn load_settings(&mut self, buf: &mut [u8]) -> usize {
        self.settings.as_mut().map_or(0, |store| store.load(buf))
    }

    fn store_settings(&mut self, bytes: &[u8]) -> bool {
        self.settings.as_mut().is_some_and(|store| store.store(bytes))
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

    fn read_attitude(&mut self, dt_us: u32) -> Option<Attitude> {
        let sample = self.imu.as_mut()?.read_fixed().ok()?;
        let att = self.fusion.update(sample.accel_mg, sample.gyro_mdps, dt_us);
        Some(Attitude {
            roll_x10: att.roll_deg_x10,
            pitch_x10: att.pitch_deg_x10,
            yaw_x10: att.yaw_deg_x10,
            temp_c_x10: sample.temp_c_x10,
        })
    }
}
