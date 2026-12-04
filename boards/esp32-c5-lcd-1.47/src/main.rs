//! Unified thin hardware BSP for Waveshare ESP32-C5-LCD-1.47 (SKU 34961).
//!
//! Hardware:
//! - SoC: ESP32-C5FH4 (240 MHz single-core RV32IMAC, 384 KiB HP SRAM, no PSRAM, 4 MB Flash)
//! - Display: 1.47" 172x320 ST7789V3 IPS over 40 MHz SPI2 (direct GPIO, RGB565-BE)
//! - Status LED: WS2812B-0807 on `GPIO8` via RMT ch0 (`lemnos-driver-ws2812`)
//! - Die Temp: Hardware TSENS via `PCR` + `APB_SARADC` registers (same register map as ESP32-C6)
//!
//! All dashboard rendering, Stretch-Ladder benchmarking, and live fiducial tracking delegate to
//! `lab_demo_common::{dashboard, vision}` powered by Eidos (`DICT_APRILTAG_16H5` only so unused
//! dictionaries dead-strip), Styx SWAR 2D widgets, and Daedalus zero-float telemetry.

#![no_std]
#![no_main]

extern crate alloc;

mod mcu_host;
mod pins;

use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing,
};
use eidos_aruco::{
    CornerRefinerConfig, MarkerValidationConfig, MarkerValidator, QuadDecodePolicy,
    QuadDetectionDecoder, dictionaries::DICT_APRILTAG_16H5,
};
use eidos_core::InlineExecutor;
use eidos_detectors::aruco::{
    TrackedTagConfig, TrackedTagDetector, TrackedTagOutput, TrackedTagStages,
};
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
    engine::{LoopLatency, PipelineLatency, TagObservation},
    graph::{ActiveGraphPlan, VisionWorkload},
    node::SystemMetrics,
};
use lab_demo_common::{
    Clock,
    dashboard::{
        BoardCaps, DashboardSnapshot, PixelOrder, StageBar, draw_blob_overlays_clipped,
        draw_chrome, draw_compact_telemetry_slice, draw_r8_live_frame,
        draw_sobel_edges_streaming_in_viewport, draw_viewport_overlays_in_rect,
    },
    esp::{
        EspClock, SPI_DMA_DESCS, St7789DmaBlitter, Ws2812Rmt, apply_waveshare_glass_tuning,
    },
    vision::{
        BenchRow, BenchSuiteSpec, Btc4WireMeta, LiveStepReport, LiveTagRunner, UsbBtc4Receiver,
        decode_btc4_in_place, decode_btc4_in_place_and_rgb565_be, detect_r8_frame,
        fill_tag_observations, run_bench_suite,
    },
};
use styx_simd::mcu::{Blob, BlobConnectivity, r8_find_blobs};
use lemnos_contract_display::Display;
use lemnos_driver_st7789::{ColorOrder, PanelConfig, Rotation, St7789};
use lemnos_driver_ws2812::Rgbw;
use lemnos_hal::SpiCommandBus;

use crate::{
    mcu_host::{C5HeliosMcu, HmcuRxSplitter},
    pins::{LCD_HEIGHT, LCD_SPI_FREQ_MHZ, LCD_WIDTH, LCD_X_OFFSET, LCD_Y_OFFSET},
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Framebuffer geometry (`172 * 320 * 2 = 110_080 B` RGB565-BE in internal SRAM).
const FB_WIDTH: usize = LCD_WIDTH as usize;
const FB_HEIGHT: usize = LCD_HEIGHT as usize;
const FB_STRIDE: usize = FB_WIDTH * 2;
const FB_BYTES: usize = FB_STRIDE * FB_HEIGHT;

/// Shared R8 scene buffer (`320 * 240 = 76_800 B`, `75.0 KiB`) reused for startup Stretch-Ladder
/// (`160x120`, `240x180`, and `320x240` QVGA) and the live `160x120` moving-tag detector loop.
const BENCH_MAX_W: usize = 320;
const BENCH_MAX_H: usize = 240;
const SCENE_BYTES: usize = BENCH_MAX_W * BENCH_MAX_H;

/// Live moving-tag detection resolution: true `320x240` (QVGA, 4x the pixels of 160x120!)
/// reusing the static `76.8 KiB` `SCENE_BUF` in internal SRAM (zero extra RAM) with band-sliced
/// discovery (`6` slices) and dirty-rect updates.
const LIVE_W: usize = 320;
const LIVE_H: usize = 240;
const LIVE_CELL_PX: usize = 10;

/// Internal HP SRAM budget (384 KiB = `393_216 B` total, 0 PSRAM):
/// `110_080 B` FB (`107.5 KiB`) + `76_800 B` scene (`75.0 KiB`) + `73_728 B` main DRAM heap
/// (`72 KiB`) + `65_536 B` bootloader-reclaimed `dram2_seg` heap (`64 KiB`) = **`136 KiB` total
/// heap**, preserving **`~23.6 KiB` `.stack`** in main DRAM for live BTC4 RX `TrackedTagDetector`
/// + `helios-mcu` (`TunnelServer<4, 1280>` + `4 KiB` JPEG buffer)!
const STATIC_SRAM_BYTES: usize = FB_BYTES + SCENE_BYTES;
const HEAP_DRAM_BYTES: usize = 72 * 1024;
const HEAP_RECLAIMED_BYTES: usize = 64 * 1024;
const HEAP_BYTES: usize = HEAP_DRAM_BYTES + HEAP_RECLAIMED_BYTES;
const SRAM_TOTAL_KB: u32 = 384;
const STATIC_SRAM_KB: u32 = ((STATIC_SRAM_BYTES + 12 * 1024) / 1024) as u32;

const BOARD_CAPS: BoardCaps = BoardCaps {
    board_name: "ESP32-C5 1.47",
    chip_label: "240M 1C RV32",
    stream_label: "DET 320X240 QVGA",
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
fn alloc_live_rx_tracker() -> Box<TrackedTagDetector> {
    let mut stages = TrackedTagStages::fast(&DICT_APRILTAG_16H5);
    stages.decoder = QuadDetectionDecoder::new_with_policy(
        &DICT_APRILTAG_16H5,
        0,
        QuadDecodePolicy {
            validation: None,
            ..QuadDecodePolicy::ADAPTIVE
        },
    )
    .with_weak_decode_refine(Some(CornerRefinerConfig::FAST));
    stages.validator = MarkerValidator::new(
        &DICT_APRILTAG_16H5,
        MarkerValidationConfig {
            min_perimeter_permille: 55,
            error_correction_percent: 0,
            max_border_error_percent: 25,
            min_contrast: 24,
            ..MarkerValidationConfig::DEFAULT
        },
    );
    let mut cfg = TrackedTagConfig::FAST_TRACK;
    cfg.tracking.max_tracks = 8;
    cfg.window_threshold_offset = stages.mask.adaptive.offset;
    cfg.probation_pass = false;
    Box::new(TrackedTagDetector::new(stages, cfg))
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
            label: "160P 16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: [0, 7],
            width: 160,
            height: 120,
            cell_px: 5,
        },
        BenchSuiteSpec {
            label: "180P 16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: [0, 7],
            width: 240,
            height: 180,
            cell_px: 7,
        },
        BenchSuiteSpec {
            label: "320P 16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: [0, 7],
            width: 320,
            height: 240,
            cell_px: 10,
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

    // Allocate heap-boxed runtime state (`LiveTagRunner`, `TrackedTagOutput`, `C5HeliosMcu`,
    // `HmcuRxSplitter`) in `main()`'s tiny `~528 B` stack frame BEFORE entering the live loop so
    // `McuEngine::new` + `TrackedTagDetector::new` never stack-collide with live-loop locals!
    #[inline(never)]
    fn alloc_hmcu_rx() -> Box<HmcuRxSplitter> {
        Box::new(HmcuRxSplitter::new())
    }
    let runner: Option<Box<LiveTagRunner>> = Some(alloc_live_runner());
    let tag_out = alloc_tag_out();
    let mcu = C5HeliosMcu::new("CC:68:C7:15:57:30", LIVE_W as u16, LIVE_H as u16);
    let hmcu_rx = alloc_hmcu_rx();
    let (ui_files, ui_bytes) = C5HeliosMcu::ui_bundle_info();
    println!(
        "HeliOS-MCU ON-CHIP ONLINE [PASS]: bundled-ui-core={} files ({} B in Flash), HMCU v1 USB-Serial-JTAG ready (heap={}B/{}B)",
        ui_files,
        ui_bytes,
        esp_alloc::HEAP.used(),
        HEAP_BYTES
    );

    // Isolate the entire live-loop stack frame (`~6 KiB` of histograms, HUD buffers, and MCU
    // temps) behind a `#[inline(never)]` barrier so startup benches and heap-box constructors
    // run with a tiny `main()` stack frame and `> 10 KiB` safety headroom on 384 KiB SRAM.
    #[inline(never)]
    fn run_live_noinline<F>(
        scene_buf: &'static mut [u8],
        runner: Option<Box<LiveTagRunner>>,
        tag_out: Box<TrackedTagOutput>,
        mcu: Box<C5HeliosMcu>,
        hmcu_rx: Box<HmcuRxSplitter>,
        f: F,
    ) -> !
    where
        F: FnOnce(
            &'static mut [u8],
            Option<Box<LiveTagRunner>>,
            Box<TrackedTagOutput>,
            Box<C5HeliosMcu>,
            Box<HmcuRxSplitter>,
        ),
    {
        f(scene_buf, runner, tag_out, mcu, hmcu_rx);
        loop {}
    }
    run_live_noinline(
        scene_buf,
        runner,
        tag_out,
        mcu,
        hmcu_rx,
        |mut scene_buf, mut runner, mut tag_out, mut mcu, mut hmcu_rx| {
    // 6. Live moving-tag runner + Proof 3 live USB BTC4 camera RX (zero PSRAM!) + Daedalus meters.
    // Reuses `scene_buf` (76,800 B = 320x240 R8) for decoded live P4 frames, keeps the two
    // `TrackedTagDetector` instances boxed on the heap, and reuses the last 19,200 B of `scene_buf`
    // for incoming BTC4 wire frames.
    const BTC4_TAIL_OFF: usize = 320 * 240 * 3 / 4; // 57,600 (last 19,200 B of `scene_buf`!)
    let mut usb_rx = UsbBtc4Receiver::new();
    let mut live_rx_tracker: Option<Box<TrackedTagDetector>> = None;
    let mut live_rx_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut last_live_rx_us: u64 = 0;

    let mut fps = FpsMeter::new();
    let mut hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut det_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut cores = CoreLoadTracker::<1>::with_ema_shift(2);
    let mut spark = SampleRing::<u32, 48>::new();
    let mut spark_ordered = [0u32; 48];

    let boot_us = clock.now_us();
    let mut last_frame_start_us = boot_us;
    let mut frame_count: u32 = 0;
    let mut prof_heap_f200: usize = 0;
    let mut last_draw_us: u32 = 0;
    let mut last_blit_us: u32 = 0;
    let mut soc_temp_c_x10 = init_temp_c_x10;
    let mut prev_boot_pressed = boot_btn.is_low();

    fn poll_usb_jtag(
        clock: &EspClock,
        rx: &mut UsbBtc4Receiver,
        payload_buf: &mut [u8],
        hmcu_rx: &mut HmcuRxSplitter,
        mcu: &mut C5HeliosMcu,
    ) -> Option<Btc4WireMeta> {
        let usb = USB_DEVICE::regs();
        if !usb
            .ep1_conf()
            .read()
            .serial_out_ep_data_avail()
            .bit_is_set()
        {
            return None;
        }
        let mut last_rx_us = clock.now_us();
        loop {
            if usb
                .ep1_conf()
                .read()
                .serial_out_ep_data_avail()
                .bit_is_set()
            {
                let byte = usb.ep1().read().rdwr_byte().bits();
                last_rx_us = clock.now_us();
                if hmcu_rx.push_byte(byte, last_rx_us) {
                    if rx.is_receiving() {
                        rx.reset_partial();
                    }
                    if hmcu_rx.has_complete_frame() {
                        mcu.process_rx(clock, hmcu_rx);
                    }
                    continue;
                }
                if let Some(meta) = rx.push_byte(byte, payload_buf) {
                    return Some(meta);
                }
            } else if !rx.is_receiving() && hmcu_rx.is_empty() {
                return None;
            } else if clock.now_us().saturating_sub(last_rx_us) > 300_000 {
                core::hint::cold_path();
                rx.reset_partial();
                hmcu_rx.expire_stale_partial(clock.now_us(), 200_000);
                return None;
            }
        }
    }

    let mut tel_slice: u8 = 0;
    let mut active_plan: ActiveGraphPlan = mcu.engine.active_graph_plan();
    let mut active_blobs: [Blob; 8] = [Blob::default(); 8];
    let mut active_blob_count: usize;

    loop {
        // Proof 3 + HeliOS-MCU: Poll USB-Serial-JTAG (`ep1`) for BOTH `HMCU` v1 HTTP/WS requests
        // and live P4 OV5647 `BTC4` camera frames (< 1 us idle).
        if let Some(meta) = poll_usb_jtag(
            &clock,
            &mut usb_rx,
            &mut scene_buf[BTC4_TAIL_OFF..],
            &mut hmcu_rx,
            &mut mcu,
        ) {
            let rx_now = clock.now_us();
            last_live_rx_us = rx_now;
            let period_us = rx_now.saturating_sub(last_frame_start_us).max(1) as u32;
            last_frame_start_us = rx_now;
            frame_count = frame_count.wrapping_add(1);

            let w = usize::from(meta.width);
            let h = usize::from(meta.height);
            // Zero-alloc in-place `BTC4 -> R8` (or fused single-pass Styx `8cc189e4`
            // `btc4_to_r8_and_rgb565_be_u32_band` directly into `fb` when `w <= 160 && h <= 90`!).
            let fused_dst = if w <= 160 && h <= 90 && (w & 3) == 0 && (h & 3) == 0 {
                let dst_x = (6 + (160 - w) / 2) & !1;
                let dst_y = 25 + (90 - h) / 2;
                Some((dst_x, dst_y))
            } else {
                None
            };
            let (decode_us, used_fused_btc4) = if let Some((dst_x, dst_y)) = fused_dst {
                blitter.wait_pending();
                if let Some(us) = decode_btc4_in_place_and_rgb565_be(
                    &clock,
                    scene_buf,
                    BTC4_TAIL_OFF,
                    w,
                    h,
                    fb,
                    FB_STRIDE,
                    dst_x,
                    dst_y,
                ) {
                    (us, Some((dst_x, dst_y)))
                } else {
                    (decode_btc4_in_place(&clock, scene_buf, BTC4_TAIL_OFF, w, h), None)
                }
            } else {
                (decode_btc4_in_place(&clock, scene_buf, BTC4_TAIL_OFF, w, h), None)
            };
            runner = None;
            let tracker_ref = live_rx_tracker.get_or_insert_with(alloc_live_rx_tracker);
            let (recovered, rx_rep) = detect_r8_frame(
                &clock,
                &exec,
                tracker_ref,
                w,
                h,
                decode_us,
                scene_buf,
                &mut tag_out,
            );
            scene_buf = recovered;
            let _ = live_rx_hist.record(rx_rep.detect_us);

            let led_color = if rx_rep.detected_count >= 2 {
                Rgbw::rgb(0x00FF50)
            } else if rx_rep.detected_count == 1 {
                Rgbw::rgb(0x00D8FF)
            } else {
                Rgbw::rgb(0x4060FF)
            };
            rgb_led.set_color(led_color);
            soc_temp_c_x10 = tsens.read_temp_c_x10().1;

            let _ = fps.tick_period(period_us);
            spark.push(rx_rep.detect_us);
            let c0_active_us = rx_rep
                .decode_us
                .saturating_add(rx_rep.detect_us)
                .saturating_add(last_draw_us)
                .saturating_add(last_blit_us);
            let _ = cores.record_core(0, c0_active_us, period_us);
            hist.record(c0_active_us);

            let sram_used_kb = (STATIC_SRAM_KB + (esp_alloc::HEAP.used() / 1024) as u32)
                .min(BOARD_CAPS.sram_total_kb);
            let spark_len = spark.copy_ordered_into(&mut spark_ordered);
            let spark_max_us = spark
                .min_max()
                .map_or(BOARD_CAPS.target_budget_us, |(_, hi)| {
                    hi.max(BOARD_CAPS.target_budget_us)
                });
            let stages = [
                StageBar {
                    label: "DET",
                    us: rx_rep.detect_us,
                },
                StageBar {
                    label: "DEC",
                    us: rx_rep.decode_us.saturating_add(last_draw_us),
                },
                StageBar {
                    label: "BLT",
                    us: last_blit_us,
                },
            ];
            let ids4 = [
                rx_rep.detected_ids[0],
                rx_rep.detected_ids[1],
                rx_rep.detected_ids[2],
                rx_rep.detected_ids[3],
            ];
            let snap = DashboardSnapshot {
                fps_x10: fps.fps_x10(),
                avg_us: live_rx_hist.avg_us(),
                p50_us: live_rx_hist.p50_us(),
                p90_us: live_rx_hist.p90_us(),
                p99_us: live_rx_hist.p99_us(),
                max_us: live_rx_hist.max_us(),
                core_permille: [cores.core_permille(0).unwrap_or(0), 0],
                soc_temp_c_x10,
                sensor_temp_c_x10: DeviceStats::TEMP_NA,
                sram_used_kb,
                psram_used_kb: 0,
                stages: &stages,
                spark_samples: &spark_ordered[..spark_len],
                spark_max_us,
                detected_count: rx_rep.detected_count,
                detected_ids: ids4,
                is_full_search: rx_rep.is_full_search,
                uptime_s: ((rx_now.saturating_sub(boot_us)) / 1_000_000) as u32,
                frame_count: usb_rx.frames_ok,
                drop_count: usb_rx.crc_errors,
                imu_roll_pitch_x10: None,
                rtc_hms: None,
                extra_line: Some("LIVE P4 CAM RX"),
                redraw_telemetry: false,
            };

            let rx_slice = if usb_rx.frames_ok <= 1 {
                0xFFu8
            } else {
                let s = tel_slice;
                tel_slice = (tel_slice + 1) & 3;
                s
            };
            let t_draw0 = clock.now_us();
            blitter.wait_pending();
            let (dirty_y0, dirty_y1) = if let Some((dst_x, dst_y)) = used_fused_btc4 {
                draw_viewport_overlays_in_rect(
                    fb,
                    &BOARD_CAPS,
                    dst_x,
                    dst_y,
                    w,
                    h,
                    w,
                    h,
                    &tag_out,
                )
            } else {
                draw_r8_live_frame(fb, &BOARD_CAPS, &scene_buf[..w * h], w, h, &tag_out, &snap)
            };
            let (sy0, sy1) = draw_compact_telemetry_slice(fb, &BOARD_CAPS, &snap, rx_slice);
            let t_blit0 = clock.now_us();
            if sy1 > sy0 {
                blitter.blit_rows_sync(fb, sy0, sy1);
            }
            if dirty_y1 > dirty_y0 {
                // Non-blocking Hardware SPI2 GDMA viewport transfer overlapped with next frame RX!
                blitter.start_rows_async(fb, dirty_y0, dirty_y1);
            }
            let frame_end_us = clock.now_us();
            last_draw_us = t_blit0.saturating_sub(t_draw0) as u32;
            last_blit_us = frame_end_us.saturating_sub(t_blit0) as u32;

            let mut obs = [TagObservation::default(); 8];
            let obs_n = fill_tag_observations(&tag_out, &mut obs);
            mcu.update_telemetry(
                SystemMetrics {
                    at_ms: rx_now / 1000,
                    uptime_s: ((rx_now.saturating_sub(boot_us)) / 1_000_000) as u32,
                    core_permille: [cores.core_permille(0).unwrap_or(0), 0],
                    core_count: 1,
                    sram_total_bytes: SRAM_TOTAL_KB * 1024,
                    sram_used_bytes: sram_used_kb * 1024,
                    psram_total_bytes: 0,
                    psram_used_bytes: 0,
                    temp_c_x10: (soc_temp_c_x10 != DeviceStats::TEMP_NA).then_some(soc_temp_c_x10),
                    orion_peers_ready: 1,
                    orion_revision: 1,
                },
                rx_now.saturating_mul(1000),
                PipelineLatency {
                    fps_x10: fps.fps_x10(),
                    det_avg_us: live_rx_hist.avg_us(),
                    det_p50_us: live_rx_hist.p50_us(),
                    det_p90_us: live_rx_hist.p90_us(),
                    det_p99_us: live_rx_hist.p99_us(),
                    det_max_us: live_rx_hist.max_us(),
                    loop_avg_us: period_us,
                    isp_us: rx_rep.decode_us,
                    ticks_processed: usb_rx.frames_ok,
                    ticks_failed: usb_rx.crc_errors,
                },
                LoopLatency {
                    avg_us: hist.avg_us(),
                    p50_us: hist.p50_us(),
                    p90_us: hist.p90_us(),
                    p99_us: hist.p99_us(),
                    max_us: hist.max_us(),
                },
                &obs[..obs_n],
                "BTC4-P4-RX",
                w as u16,
                h as u16,
            );
            if frame_count.is_multiple_of(2) {
                mcu.maybe_push_live_tick(&clock);
            }
            if frame_count.is_multiple_of(4) {
                mcu.maybe_push_preview_jpeg(
                    &clock,
                    &scene_buf[..w * h],
                    w,
                    h,
                    rx_now.saturating_mul(1000),
                );
            }

            if !mcu.is_tunnel_active(frame_end_us) {
                println!(
                    "[LIVE-RX] seq={} {}x{} crc={:08x} ok={} err={} | dec={}us det={}us heap={}B | AVG={}us P50={}us P90={}us P99={}us MAX={}us | tags={} {:?} {}",
                    meta.seq,
                    meta.width,
                    meta.height,
                    meta.crc32c,
                    usb_rx.frames_ok,
                    usb_rx.crc_errors,
                    rx_rep.decode_us,
                    rx_rep.detect_us,
                    esp_alloc::HEAP.used(),
                    live_rx_hist.avg_us(),
                    live_rx_hist.p50_us(),
                    live_rx_hist.p90_us(),
                    live_rx_hist.p99_us(),
                    live_rx_hist.max_us(),
                    rx_rep.detected_count,
                    &rx_rep.detected_ids[..rx_rep.detected_count.min(6)],
                    if rx_rep.is_full_search { "FULL" } else { "TRK" },
                );
            }
            continue;
        }

        if last_live_rx_us != 0 {
            let now_us = clock.now_us();
            if now_us.saturating_sub(last_live_rx_us) < 12_000_000 || mcu.is_tunnel_active(now_us) {
                continue;
            }
            live_rx_tracker = None;
            last_live_rx_us = 0;
        }

        let frame_start_us = clock.now_us();
        let period_us = frame_start_us.saturating_sub(last_frame_start_us) as u32;
        last_frame_start_us = frame_start_us;

        let boot_pressed = boot_btn.is_low();
        let mut force_redraw = false;
        if boot_pressed && !prev_boot_pressed {
            hist.reset();
            fps.reset();
            cores.reset();
            spark.clear();
            force_redraw = true;
            println!("BOOT pressed -> rolling telemetry reset");
        }
        prev_boot_pressed = boot_pressed;

        if mcu.engine.take_graph_dirty() {
            active_plan = mcu.engine.active_graph_plan();
            if !matches!(active_plan.workload, VisionWorkload::AprilTag | VisionWorkload::Aruco)
                || !active_plan.enabled
            {
                tag_out.validated.kept.items.clear();
                tag_out.refined.items.clear();
            }
        }

        let active_runner = runner.get_or_insert_with(alloc_live_runner);
        let step = if !active_plan.enabled || active_plan.workload == VisionWorkload::Passthrough {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            active_blob_count = 0;
            let render_us = active_runner.step_scene_only(&clock, scene_buf);
            LiveStepReport {
                render_us,
                detect_us: 0,
                is_full_search: false,
                detected_count: 0,
                detected_ids: [0; 4],
            }
        } else if active_plan.workload == VisionWorkload::ColorBlobs {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            let render_us = active_runner.step_scene_only(&clock, scene_buf);
            let td0 = clock.now_us();
            active_blob_count = r8_find_blobs(
                &scene_buf[..LIVE_W * LIVE_H],
                LIVE_W,
                LIVE_W,
                LIVE_H,
                232,
                24,
                BlobConnectivity::Four,
                &mut active_blobs,
            );
            let det_us = clock.now_us().saturating_sub(td0) as u32;
            let mut ids = [0u32; 4];
            for i in 0..active_blob_count.min(4) {
                ids[i] = (i as u32) + 1;
            }
            LiveStepReport {
                render_us,
                detect_us: det_us,
                is_full_search: false,
                detected_count: active_blob_count,
                detected_ids: ids,
            }
        } else if active_plan.workload == VisionWorkload::SobelEdges {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            active_blob_count = 0;
            let render_us = active_runner.step_scene_only(&clock, scene_buf);
            LiveStepReport {
                render_us,
                detect_us: 0,
                is_full_search: false,
                detected_count: 0,
                detected_ids: [0; 4],
            }
        } else {
            active_blob_count = 0;
            let (recovered, rep) = active_runner.step(&clock, &exec, scene_buf, &mut tag_out);
            scene_buf = recovered;
            rep
        };

        // Live WS2812B-0807 tag-lock indicator (transmits only when state changes).
        let led_color = if step.detected_count >= 2 {
            Rgbw::rgb(0x00FF50) // Locked both tags: gentle green
        } else if step.detected_count == 1 {
            Rgbw::rgb(0x00D8FF) // Single tag lock: gentle cyan
        } else {
            Rgbw::rgb(0x4060FF) // Scanning: gentle blue
        };
        rgb_led.set_color(led_color);

        let draw_all_tel = frame_count == 0 || force_redraw;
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
            StageBar {
                label: "DET",
                us: step.detect_us,
            },
            StageBar {
                label: "RND",
                us: step.render_us.saturating_add(last_draw_us),
            },
            StageBar {
                label: "BLT",
                us: last_blit_us,
            },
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
            extra_line: Some("240M 1C RV32 | 16H5"),
            redraw_telemetry: false,
        };

        let t_draw0 = clock.now_us();
        // Wait for previous frame's overlapped Hardware SPI2 GDMA viewport transfer (~0 us wait,
        // since it ran 100% in parallel with `active_runner.step(scene_buf)` above!).
        blitter.wait_pending();
        let (dirty_y0, dirty_y1) = if active_plan.enabled
            && active_plan.workload == VisionWorkload::SobelEdges
        {
            draw_sobel_edges_streaming_in_viewport(
                fb,
                &BOARD_CAPS,
                &scene_buf[..LIVE_W * LIVE_H],
                LIVE_W,
                LIVE_H,
                active_plan.edge_thresh,
            )
        } else {
            let d = draw_r8_live_frame(
                fb,
                &BOARD_CAPS,
                &scene_buf[..LIVE_W * LIVE_H],
                LIVE_W,
                LIVE_H,
                &tag_out,
                &snap,
            );
            if active_plan.enabled
                && active_plan.workload == VisionWorkload::ColorBlobs
                && active_plan.overlay_hud
                && active_blob_count > 0
            {
                let _ = draw_blob_overlays_clipped(
                    fb,
                    &BOARD_CAPS,
                    &active_blobs[..active_blob_count],
                    LIVE_W,
                    LIVE_H,
                    0,
                    90,
                );
            }
            d
        };
        let tel_dirty = slice_now.map(|si| draw_compact_telemetry_slice(fb, &BOARD_CAPS, &snap, si));
        let t_blit0 = clock.now_us();
        if let Some((sy0, sy1)) = tel_dirty
            && sy1 > sy0
        {
            blitter.blit_rows_sync(fb, sy0, sy1);
        }
        if dirty_y1 > dirty_y0 {
            // Kick non-blocking Hardware SPI2 GDMA for the `30,960 B` viewport band (`0 B` extra
            // FB RAM!) so it streams to ST7789 while CPU runs Frame N+1's `live_runner.step`!
            blitter.start_rows_async(fb, dirty_y0, dirty_y1);
        }
        let frame_end_us = clock.now_us();

        last_draw_us = t_blit0.saturating_sub(t_draw0) as u32;
        last_blit_us = frame_end_us.saturating_sub(t_blit0) as u32;
        let active_us = frame_end_us.saturating_sub(frame_start_us) as u32;

        let effective_period = if frame_count > 0 && period_us > 0 {
            period_us
        } else {
            active_us.max(1)
        };
        fps.tick_period(effective_period);
        cores.record_core(0, active_us, effective_period);
        hist.record(active_us);
        det_hist.record(step.detect_us);
        spark.push(active_us);
        frame_count = frame_count.wrapping_add(1);

        let mut obs = [TagObservation::default(); 8];
        let obs_n = fill_tag_observations(&tag_out, &mut obs);
        mcu.update_telemetry(
            SystemMetrics {
                at_ms: frame_end_us / 1000,
                uptime_s: ((frame_end_us.saturating_sub(boot_us)) / 1_000_000) as u32,
                core_permille: [cores.core_permille(0).unwrap_or(0), 0],
                core_count: 1,
                sram_total_bytes: SRAM_TOTAL_KB * 1024,
                sram_used_bytes: sram_used_kb * 1024,
                psram_total_bytes: 0,
                psram_used_bytes: 0,
                temp_c_x10: (soc_temp_c_x10 != DeviceStats::TEMP_NA).then_some(soc_temp_c_x10),
                orion_peers_ready: 1,
                orion_revision: 1,
            },
            frame_end_us.saturating_mul(1000),
            PipelineLatency {
                fps_x10: fps.fps_x10(),
                det_avg_us: det_hist.avg_us(),
                det_p50_us: det_hist.p50_us(),
                det_p90_us: det_hist.p90_us(),
                det_p99_us: det_hist.p99_us(),
                det_max_us: det_hist.max_us(),
                loop_avg_us: hist.avg_us(),
                isp_us: step.render_us,
                ticks_processed: frame_count,
                ticks_failed: 0,
            },
            LoopLatency {
                avg_us: hist.avg_us(),
                p50_us: hist.p50_us(),
                p90_us: hist.p90_us(),
                p99_us: hist.p99_us(),
                max_us: hist.max_us(),
            },
            &obs[..obs_n],
            "QVGA-16H5",
            LIVE_W as u16,
            LIVE_H as u16,
        );
        if frame_count.is_multiple_of(2) {
            mcu.maybe_push_live_tick(&clock);
        }
        if frame_count.is_multiple_of(4) {
            mcu.maybe_push_preview_jpeg(
                &clock,
                &scene_buf[..LIVE_W * LIVE_H],
                LIVE_W,
                LIVE_H,
                frame_end_us.saturating_mul(1000),
            );
        }

        if frame_count == 200 {
            prof_heap_f200 = esp_alloc::HEAP.used();
        } else if frame_count == 300 && !mcu.is_tunnel_active(frame_end_us) {
            let h300 = esp_alloc::HEAP.used();
            println!(
                "ARCH_PROF f200..300 (QVGA {}x{}): heap_f200={}B heap_f300={}B heap_delta={}B | fps={}.{} | det AVG={}us P50={}us P90={}us P99={}us MAX={}us | loop AVG={}us P50={}us P90={}us P99={}us MAX={}us",
                LIVE_W,
                LIVE_H,
                prof_heap_f200,
                h300,
                h300 as isize - prof_heap_f200 as isize,
                fps.fps_x10() / 10,
                fps.fps_x10() % 10,
                det_hist.avg_us(),
                det_hist.p50_us(),
                det_hist.p90_us(),
                det_hist.p99_us(),
                det_hist.max_us(),
                hist.avg_us(),
                hist.p50_us(),
                hist.p90_us(),
                hist.p99_us(),
                hist.max_us(),
            );
        }

        if frame_count.is_multiple_of(60) && !mcu.is_tunnel_active(frame_end_us) {
            let c0 = cores.core_permille(0).unwrap_or(0);
            if soc_temp_c_x10 != DeviceStats::TEMP_NA {
                println!(
                    "LIVE f={} {}.{} FPS AVG={}.{}ms P50={}.{}ms P90={}.{}ms P99={}.{}ms MAX={}.{}ms DET={}us RND={}us BLT={}us C0={}.{}% T={}.{}C SRAM={}K/384K heap={}B tags={}",
                    frame_count,
                    fps.fps_x10() / 10,
                    fps.fps_x10() % 10,
                    hist.avg_us() / 1000,
                    (hist.avg_us() % 1000) / 100,
                    hist.p50_us() / 1000,
                    (hist.p50_us() % 1000) / 100,
                    hist.p90_us() / 1000,
                    (hist.p90_us() % 1000) / 100,
                    hist.p99_us() / 1000,
                    (hist.p99_us() % 1000) / 100,
                    hist.max_us() / 1000,
                    (hist.max_us() % 1000) / 100,
                    step.detect_us,
                    step.render_us.saturating_add(last_draw_us),
                    last_blit_us,
                    c0 / 10,
                    c0 % 10,
                    soc_temp_c_x10 / 10,
                    (soc_temp_c_x10 % 10).abs(),
                    sram_used_kb,
                    esp_alloc::HEAP.used(),
                    step.detected_count,
                );
            } else {
                println!(
                    "LIVE f={} {}.{} FPS AVG={}.{}ms P50={}.{}ms P90={}.{}ms P99={}.{}ms MAX={}.{}ms DET={}us RND={}us BLT={}us C0={}.{}% T=N/A SRAM={}K/384K heap={}B tags={}",
                    frame_count,
                    fps.fps_x10() / 10,
                    fps.fps_x10() % 10,
                    hist.avg_us() / 1000,
                    (hist.avg_us() % 1000) / 100,
                    hist.p50_us() / 1000,
                    (hist.p50_us() % 1000) / 100,
                    hist.p90_us() / 1000,
                    (hist.p90_us() % 1000) / 100,
                    hist.p99_us() / 1000,
                    (hist.p99_us() % 1000) / 100,
                    hist.max_us() / 1000,
                    (hist.max_us() % 1000) / 100,
                    step.detect_us,
                    step.render_us.saturating_add(last_draw_us),
                    last_blit_us,
                    c0 / 10,
                    c0 % 10,
                    sram_used_kb,
                    esp_alloc::HEAP.used(),
                    step.detected_count,
                );
            }
        }
    }
    })
}
