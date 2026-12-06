//! The Waveshare ESP32-C5-LCD-1.47 as the HeliOS core sees it: its facts and the drivers `main` brought up.

use daedalus_cpu::chip::DeviceStats;
use embedded_hal::delay::DelayNs;
use esp_hal::{
    delay::Delay,
    gpio::Input,
    peripherals::{APB_SARADC, PCR},
};
use helios_mcu::{
    Board, HardwareSpec, HeapUse,
    dashboard::{BoardCaps, PixelOrder},
    esp::{EspClock, St7789Screen, UsbSerialJtag, Ws2812Rmt},
};
use lemnos_driver_ws2812::Rgbw;

use crate::{FB_HEIGHT, FB_WIDTH, STATIC_SRAM_BYTES};

/// The C5's internal SRAM, KiB (no PSRAM).
const SRAM_TOTAL_KB: u32 = 384;

/// The drivers `main` brought up.
pub struct C5Board<'d> {
    pub screen: St7789Screen<'d>,
    pub led: Ws2812Rmt<'d>,
    pub tsens: C5Tsens<'d>,
    pub boot_btn: Input<'d>,
    pub serial: UsbSerialJtag<EspClock>,
    pub delay: Delay,
}

impl<'d> Board for C5Board<'d> {
    const ID: &'static str = "esp32-c5-147";
    const CHIP: &'static str = "esp32c5";
    const CAPS: BoardCaps = BoardCaps {
        board_name: "ESP32-C5 1.47",
        chip_label: "240M 1C RV32",
        stream_label: "DET 160X120 LIVE",
        width: FB_WIDTH,
        height: FB_HEIGHT,
        order: PixelOrder::BigEndian,
        core_count: 1,
        sram_total_kb: SRAM_TOTAL_KB,
        psram_total_kb: 0,
        target_budget_us: 33_333,
    };
    // The static buffers and 12 KiB for the rest of `.bss`/`.data`.
    const STATIC_SRAM_KB: u32 = ((STATIC_SRAM_BYTES + 12 * 1024) / 1024) as u32;
    const CAN_RESTART: bool = true;
    const HARDWARE: &'static [HardwareSpec] = &[
        HardwareSpec {
            name: "led",
            shown: "WS2812 RGB LED",
            kind: "indicator",
        },
        HardwareSpec {
            name: "thermal",
            shown: "ESP32-C5 Die Thermal",
            kind: "thermal",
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
            shown: "ESP32-C5 SoC",
            kind: "system",
        },
    ];

    type Clock = EspClock;
    type Screen = St7789Screen<'d>;

    fn clock(&self) -> EspClock {
        EspClock
    }

    fn screen(&mut self) -> &mut St7789Screen<'d> {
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

    fn set_led(&mut self, [r, g, b]: [u8; 3]) {
        self.led.set_color(Rgbw::new(r, g, b, 0));
    }

    fn soc_temp_c_x10(&mut self) -> i16 {
        self.tsens.read_temp_c_x10().1
    }

    fn button_pressed(&mut self) -> bool {
        self.boot_btn.is_low()
    }
}

/// Direct PAC driver for ESP32-C5's hardware temperature sensor (TSENS).
///
/// `esp-hal 1.2.3` omits `soc_has_tsens` for `esp32c5`, even though ESP32-C5 shares the exact
/// `PCR::SARADC_CONF` / `PCR::TSENS_CLK_CONF` and `APB_SARADC::TSENS_CTRL{,2}` register layout
/// with ESP32-C6 (`esp32c5` PAC v0.3.0; `TSENS_CLK_SEL = 0` selects `XTAL_CLK`).
pub struct C5Tsens<'d> {
    _saradc: APB_SARADC<'d>,
}

impl<'d> C5Tsens<'d> {
    pub fn init(saradc: APB_SARADC<'d>, delay: &mut Delay) -> Self {
        let pcr = PCR::regs();
        // Enable APB_SARADC register clock and pulse reset (matches esp-hal Peripheral::ApbSarAdc).
        pcr.saradc_conf()
            .modify(|_, w| w.saradc_reg_clk_en().set_bit());
        pcr.saradc_conf()
            .modify(|_, w| w.saradc_reg_rst_en().set_bit());
        pcr.saradc_conf()
            .modify(|_, w| w.saradc_reg_rst_en().clear_bit());

        // Enable TSENS clock on XTAL_CLK (bit 20 = 0 on ESP32-C5) and pulse reset.
        pcr.tsens_clk_conf()
            .modify(|_, w| w.tsens_clk_sel().clear_bit().tsens_clk_en().set_bit());
        pcr.tsens_clk_conf()
            .modify(|_, w| w.tsens_rst_en().set_bit());
        pcr.tsens_clk_conf()
            .modify(|_, w| w.tsens_rst_en().clear_bit());

        // Select XTAL source and power up TSENS (same sequence as esp-hal::tsens::TemperatureSensor).
        let sar = APB_SARADC::regs();
        sar.tsens_ctrl2().modify(|_, w| w.clk_sel().set_bit());
        sar.tsens_ctrl().modify(|_, w| w.pu().set_bit());
        delay.delay_ms(1);

        Self { _saradc: saradc }
    }

    /// Reads `(raw_adc, temp_c_x10)` using the default `-10..80 C` range (`offset = -1`):
    /// `T_C = raw * 0.4386 - (-1) * 27.88 - 20.52 = raw * 0.4386 + 7.36`.
    pub fn read_temp_c_x10(&self) -> (u8, i16) {
        let raw = APB_SARADC::regs().tsens_ctrl().read().out().bits();
        if raw == 0 || raw == 0xFF {
            return (raw, DeviceStats::TEMP_NA);
        }
        let c_x10 = (i32::from(raw) * 4386 + 73_600 + 500) / 1000;
        if (-400..=1250).contains(&c_x10) {
            (raw, c_x10 as i16)
        } else {
            (raw, DeviceStats::TEMP_NA)
        }
    }
}
