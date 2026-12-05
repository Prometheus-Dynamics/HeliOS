//! Unified thin hardware BSP for Waveshare ESP32-C5-LCD-1.47 (SKU 34961).
//!
//! Hardware:
//! - SoC: ESP32-C5FH4 (240 MHz single-core RV32IMAC, 384 KiB HP SRAM, no PSRAM, 4 MB Flash)
//! - Display: 1.47" 172x320 ST7789V3 IPS over 40 MHz SPI2 (direct GPIO, RGB565-BE)
//! - Status LED: WS2812B-0807 on `GPIO8` via RMT ch0 (`lemnos-driver-ws2812`)
//! - Die Temp: Hardware TSENS via `PCR` + `APB_SARADC` registers (same register map as ESP32-C6)
//!
//! All dashboard rendering, Stretch-Ladder benchmarking, and live fiducial tracking delegate to
//! `helios_mcu::{dashboard, vision}` powered by Eidos (`DICT_APRILTAG_16H5` only so unused
//! dictionaries dead-strip), Styx SWAR 2D widgets, and Daedalus zero-float telemetry.

#![no_std]
#![no_main]

extern crate alloc;

mod pins;

use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing,
};
use eidos_aruco::dictionaries::DICT_APRILTAG_16H5;
use eidos_core::InlineExecutor;
use eidos_detectors::aruco::TrackedTagOutput;
use embedded_hal::delay::DelayNs;
use embedded_hal::spi::{Operation, SpiBus, SpiDevice};
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
    dma::{DmaDescriptor, DmaRxBuf, DmaTxBuf, aligned::DmaAlignedMut},
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    peripherals::{APB_SARADC, PCR, USB_DEVICE},
    ram,
    rmt::{Rmt, TxChannelConfig, TxChannelCreator},
    spi::{
        Mode,
        master::{Config as SpiConfig, Spi},
    },
    time::Rate,
};
use esp_println::println;
use helios_mcu::{
    AtlasTelemetry, Clock,
    dashboard::{
        BoardCaps, DashboardSnapshot, PixelOrder, StageBar, draw_chrome,
        draw_compact_telemetry_slice, draw_r8_live_frame,
    },
    esp::{
        EspClock, SPI_DMA_DESCS, St7789DmaBlitter, Ws2812Rmt, apply_waveshare_glass_tuning,
    },
    node_proto::{
        NodeActions, NodeProto, STREAM_BYTES, STREAM_H, STREAM_W, downsample_r8_to_80x60,
        emit_frame_r8_b64, execute_graph_r8,
    },
    vision::{BenchRow, BenchSuiteSpec, LiveStepReport, LiveTagRunner, run_bench_suite},
};
use lemnos_contract_display::Display;
use lemnos_driver_st7789::{ColorOrder, PanelConfig, Rotation, St7789};
use lemnos_driver_ws2812::Rgbw;
use lemnos_hal::SpiCommandBus;

use crate::pins::{LCD_HEIGHT, LCD_SPI_FREQ_MHZ, LCD_WIDTH, LCD_X_OFFSET, LCD_Y_OFFSET};

esp_bootloader_esp_idf::esp_app_desc!();

/// Framebuffer geometry (`172 * 320 * 2 = 110_080 B` RGB565-BE in internal SRAM).
const FB_WIDTH: usize = LCD_WIDTH as usize;
const FB_HEIGHT: usize = LCD_HEIGHT as usize;
const FB_STRIDE: usize = FB_WIDTH * 2;
const FB_BYTES: usize = FB_STRIDE * FB_HEIGHT;

/// Shared R8 scene buffer (`40_960 B` = `40.0 KiB`, sized for live P4 `256x144` `36,864 B`
/// BTC4 in-place RX + `4 KiB` headroom) reused for startup Stretch-Ladder (`128x96`, `160x120`,
/// `256x144`) and the native `160x120` moving-tag detector loop.
const SCENE_BYTES: usize = 40 * 1024;

/// Live moving-tag detection resolution: `160x120` (1:1 native for the `172x320` LCD viewport),
/// freeing `+35 KiB` static SRAM + `~65 KiB` detector heap on zero-PSRAM ESP32-C5 so noisy live
/// P4 frames + concurrent `HMCU` WebUI traffic never OOM.
const LIVE_W: usize = 160;
const LIVE_H: usize = 120;
const LIVE_CELL_PX: usize = 5;

/// Internal HP SRAM budget (384 KiB = `393_216 B` total, 0 PSRAM):
/// `110_080 B` FB (`107.5 KiB`) + `40_960 B` scene (`40.0 KiB`) + `106_496 B` main DRAM heap
/// (`104 KiB`) + `65_536 B` bootloader-reclaimed `dram2_seg` heap (`64 KiB`) = **`168 KiB` total
/// heap**, preserving **`~28 KiB` `.stack`** in main DRAM with `> 130 KiB` live headroom for
/// `TrackedTagDetector` (zero `helios-mcu` overhead).
const STATIC_SRAM_BYTES: usize = FB_BYTES + SCENE_BYTES;
const HEAP_DRAM_BYTES: usize = 104 * 1024;
const HEAP_RECLAIMED_BYTES: usize = 64 * 1024;
const HEAP_BYTES: usize = HEAP_DRAM_BYTES + HEAP_RECLAIMED_BYTES;
const SRAM_TOTAL_KB: u32 = 384;
const STATIC_SRAM_KB: u32 = ((STATIC_SRAM_BYTES + 12 * 1024) / 1024) as u32;

const BOARD_CAPS: BoardCaps = BoardCaps {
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

struct SyncBuf<const N: usize>(UnsafeCell<[u8; N]>);
// SAFETY: each static buffer is claimed at most once at boot via `BUFS_TAKEN`.
unsafe impl<const N: usize> Sync for SyncBuf<N> {}

static FB_BUF: SyncBuf<FB_BYTES> = SyncBuf(UnsafeCell::new([0u8; FB_BYTES]));
static SCENE_BUF: SyncBuf<SCENE_BYTES> = SyncBuf(UnsafeCell::new([0u8; SCENE_BYTES]));
static BUFS_TAKEN: AtomicBool = AtomicBool::new(false);

/// Borrowed `SpiDevice` adapter for one-time `St7789::init` so `SpiDma`, `CS`, and `DC` remain
/// owned for zero-copy Hardware SPI2 GDMA overlapped viewport transfers afterwards!
struct BorrowedSpiDev<'a, S, CS> {
    spi: &'a mut S,
    cs: &'a mut CS,
}

impl<S: SpiBus<u8>, CS: embedded_hal::digital::OutputPin> embedded_hal::spi::ErrorType
    for BorrowedSpiDev<'_, S, CS>
{
    type Error = S::Error;
}

impl<S: SpiBus<u8>, CS: embedded_hal::digital::OutputPin> SpiDevice for BorrowedSpiDev<'_, S, CS> {
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        let _ = self.cs.set_low();
        let mut res = Ok(());
        for op in operations {
            res = match op {
                Operation::Read(buf) => self.spi.read(buf),
                Operation::Write(buf) => self.spi.write(buf),
                Operation::Transfer(read, write) => self.spi.transfer(read, write),
                Operation::TransferInPlace(buf) => self.spi.transfer_in_place(buf),
                Operation::DelayNs(_) => Ok(()),
            };
            if res.is_err() {
                break;
            }
        }
        let _ = self.spi.flush();
        let _ = self.cs.set_high();
        res
    }
}

fn take_static_buffers() -> (&'static mut [u8], &'static mut [u8]) {
    assert!(
        !BUFS_TAKEN.swap(true, Ordering::AcqRel),
        "static buffers already claimed"
    );
    // SAFETY: guarded by `BUFS_TAKEN`, executed once on single-core boot.
    unsafe {
        (
            core::slice::from_raw_parts_mut(FB_BUF.0.get().cast::<u8>(), FB_BYTES),
            core::slice::from_raw_parts_mut(SCENE_BUF.0.get().cast::<u8>(), SCENE_BYTES),
        )
    }
}

/// Direct PAC driver for ESP32-C5's hardware temperature sensor (TSENS).
///
/// `esp-hal 1.2.3` omits `soc_has_tsens` for `esp32c5`, even though ESP32-C5 shares the exact
/// `PCR::SARADC_CONF` / `PCR::TSENS_CLK_CONF` and `APB_SARADC::TSENS_CTRL{,2}` register layout
/// with ESP32-C6 (`esp32c5` PAC v0.3.0; `TSENS_CLK_SEL = 0` selects `XTAL_CLK`).
struct C5Tsens<'d> {
    _saradc: APB_SARADC<'d>,
}

impl<'d> C5Tsens<'d> {
    fn init(saradc: APB_SARADC<'d>, delay: &mut Delay) -> Self {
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
    fn read_temp_c_x10(&self) -> (u8, i16) {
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

#[inline(never)]
fn alloc_live_runner() -> Box<LiveTagRunner> {
    Box::new(
        LiveTagRunner::new(
            &DICT_APRILTAG_16H5,
            LIVE_W,
            LIVE_H,
            LIVE_CELL_PX,
            [0, 7],
            true,
        )
        .with_discovery_slices(6),
    )
}

#[inline(never)]
fn alloc_tag_out() -> Box<TrackedTagOutput> {
    Box::new(TrackedTagOutput::default())
}

#[inline(never)]
fn run_startup_benches(
    clock: &EspClock,
    exec: &InlineExecutor,
    specs: [BenchSuiteSpec; 3],
    mut scene_buf: &'static mut [u8],
) -> (&'static mut [u8], [BenchRow; 3]) {
    let mut rows = [BenchRow::EMPTY; 3];
    for (i, spec) in specs.into_iter().enumerate() {
        let (recovered, row) =
            run_bench_suite(clock, exec, spec, scene_buf, || esp_alloc::HEAP.used());
        scene_buf = recovered;
        println!("{row}");
        rows[i] = row;
    }
    (scene_buf, rows)
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    // 156 KiB internal SRAM heap (92 KiB main DRAM + 64 KiB bootloader-reclaimed `dram2_seg`).
    esp_alloc::heap_allocator!(size: HEAP_DRAM_BYTES);
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: HEAP_RECLAIMED_BYTES);

    println!(
        "esp32-c5-lcd-1.47 unified BSP boot (240 MHz RV32IMAC, 384 KiB SRAM, {}x{} ST7789V3 @ {} MHz SPI | FB={}B R8={}B heap={}B)",
        LCD_WIDTH, LCD_HEIGHT, LCD_SPI_FREQ_MHZ, FB_BYTES, SCENE_BYTES, HEAP_BYTES
    );

    let clock = EspClock;
    let mut delay = Delay::new();
    let (fb, scene_buf) = take_static_buffers();

    // 1. WS2812B-0807 status LED on GPIO8 via RMT ch0 (80 MHz PLL_F80M / 2 = 40 MHz = 25 ns/tick).
    let rmt = Rmt::new(peripherals.RMT, Rate::from_mhz(80)).expect("RMT 80 MHz init failed");
    let rmt_tx_cfg = TxChannelConfig::default()
        .with_clk_divider(2)
        .with_idle_output_level(Level::Low)
        .with_idle_output(true);
    let rmt_tx = rmt
        .channel0
        .configure_tx(&rmt_tx_cfg)
        .expect("RMT TX channel0 config valid")
        .with_pin(peripherals.GPIO8);
    let mut rgb_led = Ws2812Rmt::new(rmt_tx);
    rgb_led.set_color(Rgbw::rgb(0xFF9000)); // Soft amber while running startup bench

    // 2. Hardware die temperature sensor (TSENS via PCR + APB_SARADC).
    let tsens = C5Tsens::init(peripherals.APB_SARADC, &mut delay);
    let (tsens_raw, init_temp_c_x10) = tsens.read_temp_c_x10();
    if init_temp_c_x10 != DeviceStats::TEMP_NA {
        println!(
            "TSENS ready: raw={} temp={}.{}C",
            tsens_raw,
            init_temp_c_x10 / 10,
            (init_temp_c_x10 % 10).abs()
        );
    } else {
        println!("TSENS unavailable (raw={}); reporting TEMP_NA", tsens_raw);
    }

    // 3. ST7789V3 172x320 SPI2 display (backlight off until initial dashboard chrome is painted).
    let mut backlight = Output::new(peripherals.GPIO10, Level::Low, OutputConfig::default());
    let mut lcd_cs = Output::new(peripherals.GPIO23, Level::High, OutputConfig::default());
    let mut lcd_dc = Output::new(peripherals.GPIO24, Level::High, OutputConfig::default());
    let mut lcd_rst = Output::new(peripherals.GPIO26, Level::High, OutputConfig::default());
    let boot_btn = Input::new(
        peripherals.GPIO28,
        InputConfig::default().with_pull(Pull::Up),
    );

    let mut spi = Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(LCD_SPI_FREQ_MHZ))
            .with_mode(Mode::_0),
    )
    .expect("SPI2 config valid")
    .with_sck(peripherals.GPIO7)
    .with_mosi(peripherals.GPIO6);

    let panel_cfg = PanelConfig::new(LCD_WIDTH, LCD_HEIGHT)
        .with_offset(LCD_X_OFFSET, LCD_Y_OFFSET)
        .with_color_order(ColorOrder::Rgb)
        .with_invert(true)
        .with_rotation(Rotation::Deg0);

    {
        let spi_dev = BorrowedSpiDev {
            spi: &mut spi,
            cs: &mut lcd_cs,
        };
        let bus = SpiCommandBus::new(spi_dev, &mut lcd_dc);
        let mut display = St7789::new(bus, panel_cfg).expect("ST7789 panel config invalid");
        display
            .hard_reset(&mut lcd_rst, &mut delay)
            .expect("ST7789V3 hard reset failed");
        display.init(&mut delay).expect("ST7789V3 init failed");
        apply_waveshare_glass_tuning(&mut display)
            .expect("Waveshare ST7789V3 glass tuning failed");
        let info = display.info().expect("Display::info failed");
        println!(
            "Lemnos ST7789V3 ready ({}x{}, {:?}) | SPI2 GDMA overlap @ {} MHz",
            info.width, info.height, info.format, LCD_SPI_FREQ_MHZ
        );
    }

    let (rx_buf, rx_descs, tx_buf, tx_descs) = esp_hal::dma_buffers!(64);
    let dma_rx_buf = DmaRxBuf::new(
        DmaAlignedMut::new(rx_descs).expect("rx descs aligned"),
        DmaAlignedMut::new(rx_buf).expect("rx buf aligned"),
    )
    .expect("64B SPI DMA rx buf");
    let dma_tx_buf = DmaTxBuf::new(
        DmaAlignedMut::new(tx_descs).expect("tx descs aligned"),
        DmaAlignedMut::new(tx_buf).expect("tx buf aligned"),
    )
    .expect("64B SPI DMA tx buf");
    let spi = spi
        .with_dma(peripherals.DMA_CH0)
        .with_buffers(dma_rx_buf, dma_tx_buf);

    static mut SPI_DMA_DESC_ARR: [DmaDescriptor; SPI_DMA_DESCS] =
        [DmaDescriptor::EMPTY; SPI_DMA_DESCS];
    // SAFETY: `main` runs once; exclusive `&'static mut` ownership of the 8-descriptor TX ring.
    let spi_descs = unsafe { &mut *core::ptr::addr_of_mut!(SPI_DMA_DESC_ARR) };
    let mut blitter = St7789DmaBlitter::new(
        spi,
        Some(lcd_cs),
        lcd_dc,
        spi_descs,
        LCD_WIDTH,
        LCD_HEIGHT,
        LCD_X_OFFSET,
        LCD_Y_OFFSET,
    );

    // 4. Startup Eidos Stretch-Ladder benchmark (`DICT_APRILTAG_16H5` only -> dead-strips others).
    let exec = InlineExecutor;
    let specs = [
        BenchSuiteSpec {
            label: "96P  16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: [0, 7],
            width: 128,
            height: 96,
            cell_px: 4,
        },
        BenchSuiteSpec {
            label: "160P 16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: [0, 7],
            width: 160,
            height: 120,
            cell_px: 5,
        },
        BenchSuiteSpec {
            label: "256P 16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: [0, 7],
            width: 256,
            height: 144,
            cell_px: 6,
        },
    ];
    let (scene_buf, bench_rows) = run_startup_benches(&clock, &exec, specs, scene_buf);

    // 5. Paint static dashboard chrome + Stretch Ladder once, push full screen, turn backlight ON.
    draw_chrome(fb, &BOARD_CAPS, &bench_rows);
    blitter.blit_rows_sync(fb, 0, FB_HEIGHT);
    backlight.set_high();
    println!(
        "Dashboard live (GPIO10 BL ON, GPIO8 WS2812 ON, heap used={}B free={}B).",
        esp_alloc::HEAP.used(),
        esp_alloc::HEAP.free()
    );

    let mut runner = alloc_live_runner();
    let mut tag_out = alloc_tag_out();
    let mut proto = NodeProto::new("esp32-c5-147", "virtual", 4, 5);
    // Zero-heap `80x60` graph buffers carved directly from the unused `21.7 KiB` tail of `scene_buf`!
    let (mut scene_buf, graph_tail) = scene_buf.split_at_mut(LIVE_W * LIVE_H);
    let (raw_small_s, graph_tail) = graph_tail.split_at_mut(STREAM_BYTES);
    let (stream_buf_s, graph_tail) = graph_tail.split_at_mut(STREAM_BYTES);
    let raw_small: &mut [u8; STREAM_BYTES] = raw_small_s.try_into().expect("raw_small");
    let stream_buf: &mut [u8; STREAM_BYTES] = stream_buf_s.try_into().expect("stream_buf");
    let graph_scratch: &mut [u8; STREAM_BYTES] =
        (&mut graph_tail[..STREAM_BYTES]).try_into().expect("graph_scratch");
    println!(
        "[MCU-BOOT] board=esp32-c5-147 chip=esp32c5 fw={} res={}x{} heap_used={}KiB heap_free={}KiB",
        helios_mcu::FW_VERSION,
        LIVE_W,
        LIVE_H,
        esp_alloc::HEAP.used() / 1024,
        esp_alloc::HEAP.free() / 1024,
    );

    let mut fps = FpsMeter::new();
    let mut hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut cores = CoreLoadTracker::<1>::with_ema_shift(2);
    let mut spark = SampleRing::<u32, 48>::new();
    let mut spark_ordered = [0u32; 48];

    let boot_us = clock.now_us();
    let mut last_frame_start_us = boot_us;
    let mut last_log_us = boot_us;
    let mut log_seq: u32 = 0;
    let mut frame_count: u32 = 0;
    let mut last_draw_us: u32 = 0;
    let mut last_blit_us: u32 = 0;
    let mut soc_temp_c_x10 = init_temp_c_x10;
    let mut prev_boot_pressed = boot_btn.is_low();
    let mut tel_slice: u8 = 0;

    loop {
        let frame_start_us = clock.now_us();
        let period_us = frame_start_us.saturating_sub(last_frame_start_us) as u32;
        last_frame_start_us = frame_start_us;

        // Non-blocking USB-Serial-JTAG command drain (`GET CFG`, `SET ...`, `SNAP`, `STREAM ON/OFF`).
        let mut actions = NodeActions::default();
        {
            let usb = USB_DEVICE::regs();
            for _ in 0..128 {
                if usb.ep1_conf().read().serial_out_ep_data_avail().bit_is_clear() {
                    break;
                }
                let byte = usb.ep1().read().rdwr_byte().bits();
                proto.push_rx_byte(byte, &mut actions);
            }
        }
        if actions.family_changed {
            runner.set_dictionary(proto.cfg.family.dictionary(), false, 4);
        }
        if actions.mode_changed {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            runner.invalidate_bg();
        }
        if actions.emit_graph {
            println!("{}", proto.graph_json());
        }
        if actions.emit_cfg {
            println!("{}", proto.cfg);
        }

        let boot_pressed = boot_btn.is_low();
        let mut force_redraw = false;
        if boot_pressed && !prev_boot_pressed {
            hist.reset();
            fps.reset();
            cores.reset();
            spark.clear();
            force_redraw = true;
            println!("[MCU] board=esp32-c5-147 event=boot_btn_reset");
        }
        prev_boot_pressed = boot_pressed;

        let live_n = LIVE_W * LIVE_H;
        let has_px = proto.graph.has_pixel_ops();
        let has_tag = proto.graph.has_apriltag();
        let step = if has_tag {
            let (recovered, mut s) = runner.step(&clock, &exec, scene_buf, &mut tag_out);
            scene_buf = recovered;
            if has_px {
                let t_cv0 = clock.now_us();
                downsample_r8_to_80x60(&scene_buf[..live_n], LIVE_W, LIVE_H, raw_small);
                let _ = execute_graph_r8(
                    &proto.graph,
                    raw_small,
                    stream_buf,
                    graph_scratch,
                    STREAM_W,
                    STREAM_H,
                );
                s.detect_us = s
                    .detect_us
                    .saturating_add(clock.now_us().saturating_sub(t_cv0) as u32);
            }
            s
        } else {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            let render_us = runner.step_scene_only(&clock, &mut scene_buf[..live_n]);
            let t_cv0 = clock.now_us();
            let features = if has_px {
                downsample_r8_to_80x60(&scene_buf[..live_n], LIVE_W, LIVE_H, raw_small);
                execute_graph_r8(
                    &proto.graph,
                    raw_small,
                    stream_buf,
                    graph_scratch,
                    STREAM_W,
                    STREAM_H,
                )
                .features
            } else {
                0
            };
            let detect_us = clock.now_us().saturating_sub(t_cv0) as u32;
            LiveStepReport {
                render_us,
                detect_us,
                is_full_search: false,
                detected_count: features,
                detected_ids: [0; 4],
            }
        };

        let led_color = if proto.cfg.led_override {
            let [r, g, b] = proto.cfg.led;
            Rgbw::new(r, g, b, 0)
        } else if step.detected_count >= 2 {
            Rgbw::rgb(0x00FF50)
        } else if step.detected_count == 1 {
            Rgbw::rgb(0x00D8FF)
        } else {
            Rgbw::rgb(0x4060FF)
        };
        rgb_led.set_color(led_color);

        let draw_all_tel = frame_count == 0 || force_redraw || actions.mode_changed || actions.family_changed;
        let slice_now = if draw_all_tel {
            Some(0xFFu8)
        } else if !step.is_full_search {
            let s = tel_slice;
            tel_slice = (tel_slice + 1) & 3;
            Some(s)
        } else {
            None
        };
        if draw_all_tel || slice_now == Some(0) {
            soc_temp_c_x10 = tsens.read_temp_c_x10().1;
        }

        let sram_used_kb = (STATIC_SRAM_KB + (esp_alloc::HEAP.used() / 1024) as u32)
            .min(BOARD_CAPS.sram_total_kb);
        let spark_len = spark.copy_ordered_into(&mut spark_ordered);
        let spark_max_us = spark.min_max().map_or(BOARD_CAPS.target_budget_us, |(_, hi)| {
            hi.max(BOARD_CAPS.target_budget_us)
        });
        let stages = [
            StageBar { label: "DET", us: step.detect_us },
            StageBar { label: "RND", us: step.render_us.saturating_add(last_draw_us) },
            StageBar { label: "BLT", us: last_blit_us },
        ];

        let snap = DashboardSnapshot {
            fps_x10: fps.fps_x10(),
            avg_us: hist.avg_us(),
            p50_us: hist.p50_us(),
            p90_us: hist.p90_us(),
            p99_us: hist.p99_us(),
            max_us: hist.max_us(),
            core_permille: [cores.core_permille(0).unwrap_or(0), 0],
            soc_temp_c_x10,
            sensor_temp_c_x10: DeviceStats::TEMP_NA,
            sram_used_kb,
            psram_used_kb: 0,
            stages: &stages,
            spark_samples: &spark_ordered[..spark_len],
            spark_max_us,
            detected_count: step.detected_count,
            detected_ids: step.detected_ids,
            is_full_search: step.is_full_search,
            uptime_s: ((frame_start_us.saturating_sub(boot_us)) / 1_000_000) as u32,
            frame_count,
            drop_count: 0,
            imu_roll_pitch_x10: None,
            rtc_hms: None,
            extra_line: Some(proto.graph.hud_label()),
            redraw_telemetry: false,
        };

        let t_draw0 = clock.now_us();
        blitter.wait_pending();
        let (disp_slice, disp_w, disp_h): (&[u8], usize, usize) = if has_px {
            (&stream_buf[..], STREAM_W, STREAM_H)
        } else {
            (&scene_buf[..live_n], LIVE_W, LIVE_H)
        };
        let (dirty_y0, dirty_y1) = draw_r8_live_frame(
            fb,
            &BOARD_CAPS,
            disp_slice,
            disp_w,
            disp_h,
            &tag_out,
            &snap,
        );
        let tel_dirty = slice_now.map(|si| draw_compact_telemetry_slice(fb, &BOARD_CAPS, &snap, si));
        let t_blit0 = clock.now_us();
        if let Some((sy0, sy1)) = tel_dirty
            && sy1 > sy0
        {
            blitter.blit_rows_sync(fb, sy0, sy1);
        }
        if dirty_y1 > dirty_y0 {
            blitter.start_rows_async(fb, dirty_y0, dirty_y1);
        }

        // On-demand `SNAP` / `STREAM ON` USB-serial frame emit (zero cost when idle).
        let now_stream = clock.now_us();
        if proto.should_emit_frame(now_stream) {
            if !has_px {
                downsample_r8_to_80x60(&scene_buf[..live_n], LIVE_W, LIVE_H, stream_buf);
            }
            let usb = USB_DEVICE::regs();
            emit_frame_r8_b64(stream_buf, |s| {
                let t0 = clock.now_us();
                while usb.ep1_conf().read().serial_in_ep_data_free().bit_is_clear() {
                    if clock.now_us().saturating_sub(t0) >= 20_000 {
                        return;
                    }
                }
                for &b in s.as_bytes() {
                    usb.ep1().write(|w| unsafe { w.rdwr_byte().bits(b) });
                }
                usb.ep1_conf().write(|w| w.wr_done().set_bit());
            });
            let t0 = clock.now_us();
            while usb.ep1_conf().read().serial_in_ep_data_free().bit_is_clear()
                && clock.now_us().saturating_sub(t0) < 20_000
            {}
        }

        let frame_end_us = clock.now_us();
        last_draw_us = t_blit0.saturating_sub(t_draw0) as u32;
        last_blit_us = frame_end_us.saturating_sub(t_blit0) as u32;
        let active_us = frame_end_us.saturating_sub(frame_start_us) as u32;
        let pace_us = proto.pacing_delay_us(active_us);
        if pace_us > 0 {
            delay.delay_us(pace_us);
        }
        let effective_period = if frame_count > 0 && period_us > 0 {
            period_us
        } else {
            active_us.max(1)
        };
        fps.tick_period(effective_period);
        cores.record_core(0, active_us, effective_period);
        hist.record(active_us);
        spark.push(active_us);
        frame_count = frame_count.wrapping_add(1);

        if frame_end_us.saturating_sub(last_log_us) >= 1_000_000 {
            last_log_us = frame_end_us;
            log_seq = log_seq.wrapping_add(1);
            let heap_free_kb = esp_alloc::HEAP.free() / 1024;
            let tel = AtlasTelemetry {
                board: "esp32-c5-147",
                chip: "esp32c5",
                seq: log_seq,
                fps_x10: fps.fps_x10(),
                avg_us: hist.avg_us(),
                p50_us: hist.p50_us(),
                p90_us: hist.p90_us(),
                p99_us: hist.p99_us(),
                max_us: hist.max_us(),
                tags: step.detected_count,
                heap_used_kb: esp_alloc::HEAP.used() / 1024,
                heap_free_kb,
                sram_free_kb: Some(heap_free_kb),
                psram_free_kb: None,
                temp_c_x10: (soc_temp_c_x10 != DeviceStats::TEMP_NA).then_some(soc_temp_c_x10),
                imu_roll_pitch_x10: None,
                uptime_s: ((frame_end_us.saturating_sub(boot_us)) / 1_000_000) as u32,
                cam: None,
            };
            println!("{tel}");
        }
    }
}
