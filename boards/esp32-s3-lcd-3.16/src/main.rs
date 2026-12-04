//! Thin hardware BSP for Waveshare ESP32-S3-LCD-3.16 (SKU 31786) calling the unified
//! `lab_demo_common::{dashboard, vision}` firmware core.
//!
//! Hardware & stack summary:
//! - Display: 320x820 ST7701S IPS panel — 3-wire 9-bit SPI init (`CS=GPIO0+GPIO42`, `SCK=GPIO2`,
//!   `SDA=GPIO1`, `RST=GPIO16`) + continuous circular 16-bit RGB565-LE GDMA at **8 MHz PCLK**
//!   (`160 MHz / 20`, 16 MB/s, ~23.0 Hz) with VSYNC-aligned GDMA/AFIFO resync and exact dirty-row
//!   PSRAM cache writeback.
//! - Compute: Dual-core Xtensa LX7 (`Core 0 + Core 1 @ 240 MHz`) via [`DualCoreExecutor`]
//!   (`Stack<16_384>`, `AtomicU32` busy-time tracking) + 192 KiB internal SRAM heap + 4.5 MiB
//!   Octal PSRAM heap (single 525 KB FB + 2.07 MB 1080p bench/scene buffer + 4.5 MiB heap =
//!   ~7.0 MiB < 8 MiB OPI PSRAM).
//! - Sensors (shared I2C0 `SCL=GPIO7`, `SDA=GPIO15`, 400 kHz):
//!   - Lemnos `Qmi8658` 6-axis IMU (`read_fixed()` -> die temp + zero-float `ComplementaryFixed`).
//!   - Lemnos `Pcf85063` RTC (`0x51`, live `HH:MM:SS`).
//! - Telemetry & Vision: Daedalus (`FpsMeter`, `RollingLogLinearHist<16>`, `CoreLoadTracker<2>`,
//!   `SampleRing<u32, 64>`) + Eidos Stretch-Ladder (`new_fast` 480p + Step-7 `new_fast_coarse`
//!   720p / 1080p) and live `240x180` dual-tag `AprilTag16h5` dashboard.

#![no_std]
#![no_main]

extern crate alloc;

mod dual_core;
mod mcu_host;
mod pins;
mod st7701s;

use alloc::{boxed::Box, vec::Vec};
use core::cell::RefCell;

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing,
};
use eidos_aruco::dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5};
use eidos_core::BandExecutor;
use eidos_detectors::aruco::{TrackedTagDetector, TrackedTagOutput};
use embedded_hal::delay::DelayNs;
use embedded_hal_bus::i2c::RefCellDevice;
use esp_alloc::{HeapRegion, MemoryCapability};
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
    dma::{
        BurstConfig, DmaDescriptor, DmaDescriptorFlags, DmaTxBuffer, ExternalBurstConfig,
        Preparation, aligned::DmaAlignedMut,
    },
    gpio::{Level, Output, OutputConfig},
    i2c::master::{Config as I2cConfig, I2c},
    lcd_cam::{
        LcdCam,
        lcd::{
            ClockMode, Phase, Polarity,
            dpi::{Config as DpiConfig, Dpi, Format as DpiFormat, FrameTiming},
        },
    },
    peripherals::{DMA, LCD_CAM, USB_DEVICE},
    psram::{Psram, PsramConfig},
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
        BoardCaps, CachedCard1, PixelOrder, StageBar, draw_blob_overlays_clipped, draw_chrome,
        draw_r8_live_frame, draw_r8_live_frame_parallel_rows, draw_sobel_edges_in_viewport,
        draw_tall_telemetry_slice_in_band, draw_viewport_overlays_in_rect, viewport_rect,
    },
    esp::EspClock,
    vision::{
        BenchRow, BenchSuiteSpec, Btc4WireMeta, LiveStepReport, LiveTagRunner, UsbBtc4Receiver,
        decode_and_detect_btc4, decode_btc4_to_r8_and_rgb565_band, detect_r8_frame,
        fill_tag_observations, run_bench_suite, run_bench_suite_coarse,
    },
};
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_pcf85063::{DateTime, Pcf85063};
use lemnos_driver_qmi8658::{ADDR_HIGH, ADDR_LOW, ImuConfig, Qmi8658};
use styx_format::{FourCc, MediaFormat, Resolution, plane_sizes};
use styx_simd::mcu::{Blob, BlobConnectivity, r8_find_blobs, r8_sobel_mag_band};

use crate::{
    dual_core::DualCoreExecutor,
    mcu_host::{HmcuRxSplitter, S3316HeliosMcu},
    pins::{
        FRAME_BYTES, H_BLANK_FRONT, H_TOTAL, HSYNC_PULSE_WIDTH, I2C_FREQ_KHZ, LCD_HEIGHT,
        LCD_PCLK_MHZ, LCD_WIDTH, V_BLANK_FRONT, V_TOTAL, VSYNC_PULSE_WIDTH,
    },
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Bytes per RGB565 scanline (`320 * 2 = 640 B = 10 * 64 B`, always 64-byte cache-line aligned).
const ROW_BYTES: usize = LCD_WIDTH * 2;
/// 64-byte-aligned chunk size per DMA descriptor (`<= 4092 B`, multiple of 64 B for
/// `ExternalBurstConfig::Size64`). `524,800 = 130 * 4032 + 640` -> 131 descriptors.
const CHUNK_BYTES: usize = 4032;
const NUM_DESCS: usize = FRAME_BYTES.div_ceil(CHUNK_BYTES);

/// Internal SRAM heap (`184 KiB` primary + `64 KiB` bootloader-reclaimed `dram2_seg` = `248 KiB`,
/// leaving `37.6 KiB` for `.rwtext.hot` IRAM + `~75 KiB` Core 0 stack!)
/// + 8 MB OPI PSRAM static/heap partition:
/// `1,049,600 B` (2x 320x820 double-buffered RGB565 FBs) + `2,073,600 B` (1920x1080 R8 bench /
/// 1280x720 live 720p + P4 RX buffers) + `4,194,304 B` (4.0 MiB PSRAM heap) = `7,317,504 B`.
const SRAM_HEAP_BYTES: usize = (184 + 64) * 1024;
const BENCH_BUF_BYTES: usize = 1920 * 1080; // 2,073,600 B (multiple of 64 B)
const PSRAM_HEAP_BYTES: usize = 4_096 * 1024; // 4.0 MiB (multiple of 64 B)
const PSRAM_STATIC_BYTES: usize = 2 * FRAME_BYTES + BENCH_BUF_BYTES;

/// Live moving-tag detection resolution: true `1280x720` (720p HD) in 8 MB Octal PSRAM,
/// downscaled cleanly across both 240 MHz cores into the full-width `304x172` 16:9 Tall viewport!
const LIVE_W: usize = 1280;
const LIVE_H: usize = 720;
const LIVE_CELL_PX: usize = 16;

const BOARD_CAPS: BoardCaps = BoardCaps {
    board_name: "ESP32-S3 3.16",
    chip_label: "240M 2C 8M PS",
    stream_label: "DET 1280X720 720P",
    width: LCD_WIDTH,
    height: LCD_HEIGHT,
    order: PixelOrder::LittleEndian,
    core_count: 2,
    sram_total_kb: (SRAM_HEAP_BYTES / 1024) as u32,
    psram_total_kb: 8192,
    target_budget_us: 33_333,
};

fn heap_used_bytes() -> usize {
    esp_alloc::HEAP.used()
}

/// Custom continuous circular PSRAM `DmaTxBuffer` for `Dpi::send(true, ...)`.
///
/// Hands GDMA the head of a pre-linked circular descriptor chain in internal SRAM pointing into
/// a 64-byte-aligned Octal PSRAM framebuffer (`accesses_psram = true`,
/// `ExternalBurstConfig::Size64`, `check_owner = Some(false)` so GDMA loops continuously).
struct CircularPsramStart {
    start: *mut DmaDescriptor,
}

// SAFETY: `start` points to a `'static` internal-SRAM descriptor array whose buffer pointers
// target a `'static` 64-byte-aligned Octal PSRAM framebuffer that outlives the transfer.
unsafe impl DmaTxBuffer for CircularPsramStart {
    type View = ();
    type Final = ();

    fn prepare(&mut self) -> Preparation {
        Preparation {
            start: self.start,
            accesses_psram: true,
            burst_transfer: BurstConfig::from(ExternalBurstConfig::Size64),
            check_owner: Some(false),
            auto_write_back: false,
        }
    }

    fn into_view(self) -> Self::View {}

    fn from_view(_view: Self::View) -> Self::Final {}
}

/// Populates a circular DMA descriptor chain in internal SRAM covering `FRAME_BYTES` starting
/// at `fb_ptr` (`last.next` loops back to `&mut descs[0]`, `last.suc_eof = true`).
fn init_circular_chain(descs: &mut [DmaDescriptor; NUM_DESCS], fb_ptr: *mut u8) {
    let head_ptr = descs.as_mut_ptr();
    let mut offset = 0usize;
    for (i, slot) in descs.iter_mut().enumerate() {
        let len = (FRAME_BYTES - offset).min(CHUNK_BYTES);
        let is_last = i + 1 == NUM_DESCS;
        let mut flags = DmaDescriptorFlags(0);
        flags.set_size(len as u16);
        flags.set_length(len as u16);
        flags.set_suc_eof(is_last);
        flags.set_owner(true); // DMA owns
        *slot = DmaDescriptor {
            flags,
            // SAFETY: `offset + len <= FRAME_BYTES` within the mapped PSRAM framebuffer.
            buffer: unsafe { fb_ptr.add(offset) },
            // SAFETY: `i + 1 < NUM_DESCS` when `!is_last`; loops to `head_ptr` on `is_last`.
            next: if is_last {
                head_ptr
            } else {
                unsafe { head_ptr.add(i + 1) }
            },
        };
        offset += len;
    }
    debug_assert_eq!(offset, FRAME_BYTES);
}

#[inline]
fn vsync_pending() -> bool {
    LCD_CAM::regs()
        .lc_dma_int_raw()
        .read()
        .lcd_vsync_int_raw()
        .bit_is_set()
}

#[inline]
fn clear_vsync() {
    LCD_CAM::regs()
        .lc_dma_int_clr()
        .write(|w| w.lcd_vsync_int_clr().set_bit());
}

#[inline]
fn wait_vsync() {
    while !vsync_pending() {
        core::hint::spin_loop();
    }
    clear_vsync();
}

/// Flushes Xtensa external-memory DCache lines ONLY for rows `y_start..y_end` of the
/// 64-byte-aligned PSRAM framebuffer (`fb_ptr + y_start * 320 * 2`, `(y_end - y_start) * 640 B`).
#[inline]
fn writeback_rows(fb: &mut [u8], y_start: usize, y_end: usize) {
    let ys = y_start.min(LCD_HEIGHT);
    let ye = y_end.min(LCD_HEIGHT);
    if ys < ye {
        DmaAlignedMut::new(&mut fb[ys * ROW_BYTES..ye * ROW_BYTES])
            .expect("row slice 64B aligned")
            .writeback();
    }
}

/// Resynchronizes GDMA CH0 and `LCD_CAM` Async Tx FIFO at the exact start of VSYNC blanking
/// (60 blanking lines = ~2.90 ms @ 8 MHz before first active `DE`), matching ESP-IDF
/// `esp_lcd_panel_rgb.c` (`gdma_reset` + `lcd_ll_fifo_reset` + `gdma_start`).
///
/// Crucially does NOT touch `lcd_reset` or `lcd_start`, so PCLK/HSYNC/VSYNC run continuously
/// while guaranteeing any transient MSPI underrun can never shift or wrap the display frame.
#[inline]
fn resync_dma_and_afifo_at_vsync(next_head: *mut DmaDescriptor) {
    let ch = DMA::regs().ch(0);
    ch.out_link().modify(|_, w| w.outlink_stop().set_bit());
    ch.out_conf0().modify(|_, w| w.out_rst().set_bit());
    ch.out_conf0().modify(|_, w| w.out_rst().clear_bit());
    LCD_CAM::regs()
        .lcd_misc()
        .modify(|_, w| w.lcd_afifo_reset().set_bit());
    let addr20 = (next_head as u32) & 0x000f_ffff;
    ch.out_link()
        .modify(|_, w| unsafe { w.outlink_addr().bits(addr20) });
    ch.out_link().modify(|_, w| w.outlink_start().set_bit());
}

#[inline(never)]
fn alloc_live_runner_with(dict: &'static eidos_aruco::ArucoDictionary) -> Box<LiveTagRunner> {
    Box::new(LiveTagRunner::new_coarse(
        dict,
        LIVE_W,
        LIVE_H,
        LIVE_CELL_PX,
        [0, 7],
        true,
        24,
    ))
}

#[inline(never)]
fn alloc_live_runner() -> Box<LiveTagRunner> {
    alloc_live_runner_with(&DICT_APRILTAG_16H5)
}

#[inline(never)]
fn alloc_live_rx_tracker() -> Box<TrackedTagDetector> {
    Box::new(TrackedTagDetector::new_fast(&DICT_APRILTAG_16H5))
}

#[inline(never)]
fn alloc_tag_out() -> Box<TrackedTagOutput> {
    Box::new(TrackedTagOutput::default())
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    // 184 KiB primary internal SRAM heap + 64 KiB bootloader-reclaimed `dram2_seg` (`248 KiB`
    // total fast internal SRAM heap, preserving `~75 KiB` Core 0 stack); 4.0 MiB OPI PSRAM below.
    esp_alloc::heap_allocator!(size: 184 * 1024);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);

    let clock = EspClock;
    let boot_us = clock.now_us();
    let mut delay = Delay::new();

    println!("================================================================");
    println!(
        "esp32-s3-lcd-3.16 UNIFIED DASHBOARD: {}x{} RGB565-LE @ {} MHz PCLK | Dual-Core 240 MHz",
        LCD_WIDTH, LCD_HEIGHT, LCD_PCLK_MHZ
    );
    println!("================================================================");

    // 1. Map 8 MB Octal PSRAM and partition into:
    //    - 2x 320x820 double-buffered RGB565-LE framebuffers (`2 * 524,800 B`, 64B-aligned)
    //    - 1x 1920x1080 R8 bench/live scene buffer (`2,073,600 B`, 64B-aligned)
    //    - 4.0 MiB external PSRAM heap (`4,194,304 B`)
    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    let base_addr = (psram_ptr as usize + 63) & !63;
    let align_pad = base_addr - (psram_ptr as usize);
    let min_needed = align_pad + 2 * FRAME_BYTES + BENCH_BUF_BYTES + PSRAM_HEAP_BYTES;
    println!(
        "Octal PSRAM mapped: ptr={:p} size={} B ({} MB) | plan: 2xFB={}B + BUF={}B + HEAP={}B = {}B",
        psram_ptr,
        psram_len,
        psram_len / (1024 * 1024),
        2 * FRAME_BYTES,
        BENCH_BUF_BYTES,
        PSRAM_HEAP_BYTES,
        2 * FRAME_BYTES + BENCH_BUF_BYTES + PSRAM_HEAP_BYTES,
    );
    assert!(
        psram_len >= min_needed,
        "8 MB OPI PSRAM required (got {} B, need {} B)",
        psram_len,
        min_needed
    );

    // SAFETY: `psram` lives for `'static` (`main` never returns); slices are 64B-aligned and disjoint.
    let psram_slice: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(base_addr as *mut u8, psram_len - align_pad) };
    let (fb_a, rest) = psram_slice.split_at_mut(FRAME_BYTES);
    let (fb_b, rest) = rest.split_at_mut(FRAME_BYTES);
    let (mut bench_buf, rest) = rest.split_at_mut(BENCH_BUF_BYTES);
    let (psram_heap, _) = rest.split_at_mut(PSRAM_HEAP_BYTES);

    // SAFETY: `psram_heap` is a disjoint `'static` slice in mapped external Octal PSRAM.
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            psram_heap.as_mut_ptr(),
            psram_heap.len(),
            MemoryCapability::External.into(),
        ));
    }

    // Boot Core 1 AFTER PSRAM mapping & heap registration so both cores see the full memory map.
    let dual_exec = DualCoreExecutor::start(peripherals.CPU_CTRL);
    println!(
        "Heap ready: {} KiB SRAM + {} KiB OPI PSRAM (free={} B) | DualCoreExecutor ONLINE (Core 0 + Core 1 @ 240 MHz)",
        SRAM_HEAP_BYTES / 1024,
        PSRAM_HEAP_BYTES / 1024,
        esp_alloc::HEAP.free()
    );

    // 2. Keep backlight OFF (GPIO6 HIGH = OFF on Waveshare 3.16" active-low backlight!) during init.
    let mut backlight = Output::new(peripherals.GPIO6, Level::High, OutputConfig::default());

    // 3. Shared sensor I2C0 (`SCL=GPIO7`, `SDA=GPIO15`, 400 kHz): Lemnos QMI8658 IMU + PCF85063 RTC.
    let i2c = I2c::new(
        peripherals.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(I2C_FREQ_KHZ)),
    )
    .expect("I2C0 config valid")
    .with_scl(peripherals.GPIO7)
    .with_sda(peripherals.GPIO15);
    let i2c_bus = RefCell::new(i2c);

    let mut imu = {
        let mut dev = Qmi8658::new(RefCellDevice::new(&i2c_bus), ImuConfig::new(ADDR_HIGH))
            .expect("0x6B valid");
        if dev.init(&mut delay).is_ok() {
            Some(dev)
        } else {
            let mut alt = Qmi8658::new(RefCellDevice::new(&i2c_bus), ImuConfig::new(ADDR_LOW))
                .expect("0x6A valid");
            if alt.init(&mut delay).is_ok() {
                Some(alt)
            } else {
                None
            }
        }
    };
    if let Some(ref mut dev) = imu {
        let who = dev.who_am_i().unwrap_or(0);
        let rev = dev.revision_id().unwrap_or(0);
        delay.delay_ms(50);
        let fixed = dev.read_fixed().unwrap_or_default();
        println!(
            "Lemnos QMI8658 ready @ 0x{:02x}: WHO_AM_I=0x{:02x} REV=0x{:02x} | accel_mg={:?} temp={}.{}C",
            dev.config().address,
            who,
            rev,
            fixed.accel_mg,
            fixed.temp_c_x10 / 10,
            fixed.temp_c_x10.unsigned_abs() % 10,
        );
    } else {
        println!("WARNING: QMI8658 not detected on I2C0 (SCL=GPIO7, SDA=GPIO15)");
    }

    let mut rtc = {
        let mut dev = Pcf85063::with_default_address(RefCellDevice::new(&i2c_bus));
        let seed = DateTime {
            year: 2026,
            month: 11,
            day: 27,
            weekday: 5,
            hour: 0,
            minute: 0,
            second: 0,
        };
        match dev.read_time_raw() {
            Ok(reading) => {
                if reading.oscillator_stopped {
                    let _ = dev.set_time(seed);
                    println!("Lemnos PCF85063 ready @ 0x51 (OS cleared, seeded 00:00:00)");
                } else {
                    println!(
                        "Lemnos PCF85063 ready @ 0x51 ({:04}-{:02}-{:02} {:02}:{:02}:{:02})",
                        reading.datetime.year,
                        reading.datetime.month,
                        reading.datetime.day,
                        reading.datetime.hour,
                        reading.datetime.minute,
                        reading.datetime.second,
                    );
                }
                Some(dev)
            }
            Err(_) if dev.is_oscillator_stopped().is_ok() => {
                if dev.set_time(seed).is_ok() {
                    println!("Lemnos PCF85063 ready @ 0x51 (BCD reset, seeded 00:00:00)");
                    Some(dev)
                } else {
                    println!("WARNING: PCF85063 @ 0x51 set_time failed");
                    None
                }
            }
            Err(st) => {
                println!(
                    "WARNING: PCF85063 not detected on I2C0 (SCL=GPIO7, SDA=GPIO15): {:?}",
                    st
                );
                None
            }
        }
    };

    // 4. One-time ST7701S 3-wire 9-bit SPI initialization (asserts both Rev1.1 GPIO0 & Rev1.0 GPIO42).
    let mut cs_rev11 = Output::new(peripherals.GPIO0, Level::High, OutputConfig::default());
    let mut cs_rev10 = Output::new(peripherals.GPIO42, Level::High, OutputConfig::default());
    let mut spi_sck = Output::new(peripherals.GPIO2, Level::Low, OutputConfig::default());
    let mut spi_sda = Output::new(peripherals.GPIO1, Level::Low, OutputConfig::default());
    let mut lcd_rst = Output::new(peripherals.GPIO16, Level::High, OutputConfig::default());

    st7701s::init_st7701s(
        &mut cs_rev11,
        &mut cs_rev10,
        &mut spi_sck,
        &mut spi_sda,
        &mut lcd_rst,
        &mut delay,
    );
    println!("ST7701S 3-wire 9-bit SPI init complete (CS GPIO0+GPIO42, RST GPIO16)");

    // 5. Styx display format check + Eidos Stretch-Ladder benchmarks on DualCoreExecutor in PSRAM.
    let disp_res =
        Resolution::new(LCD_WIDTH as u32, LCD_HEIGHT as u32).expect("non-zero 320x820");
    let disp_fmt = MediaFormat::with_defaults(FourCc::RGBP, disp_res);
    let disp_planes = plane_sizes(
        FourCc::RGBP,
        LCD_WIDTH as u32,
        LCD_HEIGHT as u32,
        None,
        None,
    )
    .expect("RGBP plane geometry valid");
    println!(
        "Styx display fmt: {:?} ({} B/frame)",
        disp_fmt, disp_planes[0].len
    );

    let bench_suites: [(BenchSuiteSpec, bool); 4] = [
        (
            BenchSuiteSpec {
                label: "480P TAG16H5",
                dict: &DICT_APRILTAG_16H5,
                ids: [0, 7],
                width: 640,
                height: 480,
                cell_px: 13,
            },
            false,
        ),
        (
            BenchSuiteSpec {
                label: "480P ARUCO4",
                dict: &DICT_4X4_50,
                ids: [0, 7],
                width: 640,
                height: 480,
                cell_px: 13,
            },
            false,
        ),
        (
            BenchSuiteSpec {
                label: "720P ARUCO4",
                dict: &DICT_4X4_50,
                ids: [0, 7],
                width: 1280,
                height: 720,
                cell_px: 20,
            },
            true,
        ),
        (
            BenchSuiteSpec {
                label: "1080P ARUCO4",
                dict: &DICT_4X4_50,
                ids: [0, 7],
                width: 1920,
                height: 1080,
                cell_px: 30,
            },
            true,
        ),
    ];

    let mut bench_rows = [BenchRow::EMPTY; 4];
    println!("--- Eidos Stretch-Ladder (Dual-Core 240 MHz + 8 MB OPI PSRAM) ---");
    for (slot, (spec, coarse)) in bench_rows.iter_mut().zip(bench_suites) {
        let (buf_back, row) = if coarse {
            run_bench_suite_coarse(&clock, &dual_exec, spec, bench_buf, heap_used_bytes)
        } else {
            run_bench_suite(&clock, &dual_exec, spec, bench_buf, heap_used_bytes)
        };
        bench_buf = buf_back;
        println!(
            "BENCH {:<12} {}x{} [{}]: full={}us ({}.{} FPS) | trk AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | err={}.{:02}px heap={}B",
            row.label,
            row.width,
            row.height,
            if row.ok { "PASS" } else { "FAIL" },
            row.full_us,
            row.full_fps_x10 / 10,
            row.full_fps_x10 % 10,
            row.trk_avg_us,
            row.trk_fps_x10 / 10,
            row.trk_fps_x10 % 10,
            row.trk_p50_us,
            row.trk_p90_us,
            row.trk_p99_us,
            row.trk_max_us,
            row.err_x100 / 100,
            row.err_x100 % 100,
            row.heap_bytes,
        );
        *slot = row;
    }
    let _ = dual_exec.take_core1_busy_us();

    // Proof 2 (opt-in `--features clip-replay`): unthrottled real OV5647 BTC4X4 clip replay
    // (ZERO synthetic pixels!) on dual-core 240 MHz ESP32-S3!
    #[cfg(feature = "clip-replay")]
    {
        use lab_demo_common::vision::run_btc4_clip_replay;
        const CLIP_QVGA: &[u8] =
            include_bytes!("../../../fixtures/clips/ov5647_wall_qvga_btc4/frames.bin");
        const CLIP_480P: &[u8] =
            include_bytes!("../../../fixtures/clips/ov5647_wall_480p_btc4/frames.bin");
        println!("=== S3-3.16 PROOF 2: REAL OV5647 WALL-TAG BTC4 CLIP REPLAY (ZERO SYNTHETIC PIXELS) ===");
        let (b1, r_qvga) = run_btc4_clip_replay(
            &clock,
            &dual_exec,
            &DICT_APRILTAG_16H5,
            CLIP_QVGA,
            320,
            240,
            8,
            4,
            false,
            bench_buf,
        );
        bench_buf = b1;
        println!(
            "PROOF2 S3_316 OV5647_WALL_QVGA 320x240 (8 real frames x4): full={}us dec={}us | det AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | hits={}/{} relock_hits={} tags={} {:?}",
            r_qvga.full_us,
            r_qvga.decode_avg_us,
            r_qvga.det_avg_us,
            r_qvga.det_fps_x10 / 10,
            r_qvga.det_fps_x10 % 10,
            r_qvga.det_p50_us,
            r_qvga.det_p90_us,
            r_qvga.det_p99_us,
            r_qvga.det_max_us,
            r_qvga.hit_frames,
            r_qvga.total_frames,
            r_qvga.relock_hits_total,
            r_qvga.last_tag_count,
            &r_qvga.last_tag_ids[..r_qvga.last_tag_count.min(6)],
        );
        let (b2, r_480) = run_btc4_clip_replay(
            &clock,
            &dual_exec,
            &DICT_APRILTAG_16H5,
            CLIP_480P,
            640,
            480,
            4,
            6,
            false,
            bench_buf,
        );
        bench_buf = b2;
        println!(
            "PROOF2 S3_316 OV5647_WALL_480P 640x480 (4 real frames x6): full={}us dec={}us | det AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | hits={}/{} relock_hits={} tags={} {:?}",
            r_480.full_us,
            r_480.decode_avg_us,
            r_480.det_avg_us,
            r_480.det_fps_x10 / 10,
            r_480.det_fps_x10 % 10,
            r_480.det_p50_us,
            r_480.det_p90_us,
            r_480.det_p99_us,
            r_480.det_max_us,
            r_480.hit_frames,
            r_480.total_frames,
            r_480.relock_hits_total,
            r_480.last_tag_count,
            &r_480.last_tag_ids[..r_480.last_tag_count.min(6)],
        );
    }

    // 6. Paint unified dark-slate dashboard chrome + verified Stretch-Ladder table into BOTH
    //    double-buffered Octal PSRAM framebuffers (`fb_a`, `fb_b`) & flush both.
    draw_chrome(fb_a, &BOARD_CAPS, &bench_rows);
    writeback_rows(fb_a, 0, LCD_HEIGHT);
    draw_chrome(fb_b, &BOARD_CAPS, &bench_rows);
    writeback_rows(fb_b, 0, LCD_HEIGHT);

    // 7. Build TWO circular DMA descriptor chains in internal SRAM (`2 * 131` descriptors) for
    //    zero-tear double-buffered swaps on fresh VSYNC rising edges!
    let (tx_desc_a, tx_desc_b) = {
        static mut DESC_A: [DmaDescriptor; NUM_DESCS] = [DmaDescriptor::EMPTY; NUM_DESCS];
        static mut DESC_B: [DmaDescriptor; NUM_DESCS] = [DmaDescriptor::EMPTY; NUM_DESCS];
        // SAFETY: `main` runs once; exclusive `&'static mut` ownership of both descriptor rings.
        unsafe {
            (
                &mut *core::ptr::addr_of_mut!(DESC_A),
                &mut *core::ptr::addr_of_mut!(DESC_B),
            )
        }
    };
    init_circular_chain(tx_desc_a, fb_a.as_mut_ptr());
    init_circular_chain(tx_desc_b, fb_b.as_mut_ptr());
    let desc_heads: [*mut DmaDescriptor; 2] = [tx_desc_a.as_mut_ptr(), tx_desc_b.as_mut_ptr()];
    let fbs: [&'static mut [u8]; 2] = [fb_a, fb_b];
    let mut front_idx: usize = 0;

    // 8. Configure 16-bit RGB565 LCD_CAM DPI peripheral @ 8 MHz PCLK with verified timings.
    let lcd_cam = LcdCam::new(peripherals.LCD_CAM);
    let dpi_cfg = DpiConfig::default()
        .with_frequency(Rate::from_mhz(LCD_PCLK_MHZ))
        .with_clock_mode(ClockMode {
            polarity: Polarity::IdleLow,
            phase: Phase::ShiftLow,
        })
        .with_format(DpiFormat {
            enable_2byte_mode: true,
            ..Default::default()
        })
        .with_timing(FrameTiming {
            horizontal_active_width: LCD_WIDTH,
            horizontal_total_width: H_TOTAL,
            horizontal_blank_front_porch: H_BLANK_FRONT,
            vertical_active_height: LCD_HEIGHT,
            vertical_total_height: V_TOTAL,
            vertical_blank_front_porch: V_BLANK_FRONT,
            hsync_width: HSYNC_PULSE_WIDTH,
            vsync_width: VSYNC_PULSE_WIDTH,
            hsync_position: 0,
        })
        .with_vsync_idle_level(Level::High)
        .with_hsync_idle_level(Level::High)
        .with_de_idle_level(Level::Low)
        .with_hs_blank_en(true)
        .with_disable_black_region(false);

    let dpi = Dpi::new(lcd_cam.lcd, peripherals.DMA_CH0, dpi_cfg)
        .expect("LCD_CAM DPI config valid")
        .with_hsync(peripherals.GPIO38)
        .with_vsync(peripherals.GPIO39)
        .with_de(peripherals.GPIO40)
        .with_pclk(peripherals.GPIO41)
        // Blue (B0..B4 -> D0..D4)
        .with_data0(peripherals.GPIO21)
        .with_data1(peripherals.GPIO5)
        .with_data2(peripherals.GPIO45)
        .with_data3(peripherals.GPIO48)
        .with_data4(peripherals.GPIO47)
        // Green (G0..G5 -> D5..D10)
        .with_data5(peripherals.GPIO14)
        .with_data6(peripherals.GPIO13)
        .with_data7(peripherals.GPIO12)
        .with_data8(peripherals.GPIO11)
        .with_data9(peripherals.GPIO10)
        .with_data10(peripherals.GPIO9)
        // Red (R0..R4 -> D11..D15)
        .with_data11(peripherals.GPIO17)
        .with_data12(peripherals.GPIO46)
        .with_data13(peripherals.GPIO3)
        .with_data14(peripherals.GPIO8)
        .with_data15(peripherals.GPIO18);

    // Start continuous circular hardware DMA ONCE on `fb_a` — PCLK/HSYNC/VSYNC never stop again.
    clear_vsync();
    let _continuous_transfer = dpi
        .send(
            true,
            CircularPsramStart {
                start: desc_heads[front_idx],
            },
        )
        .map_err(|(err, _, _)| err)
        .expect("continuous circular DPI DMA send failed");

    // Give LCD GDMA CH0 highest arbitration priority on Octal PSRAM.
    DMA::regs()
        .ch(0)
        .out_pri()
        .write(|w| unsafe { w.tx_pri().bits(9) });

    // Resync GDMA + AFIFO on a fresh VSYNC rising edge so frame 0 begins aligned at (0, 0), then BL ON.
    clear_vsync();
    wait_vsync();
    resync_dma_and_afifo_at_vsync(desc_heads[front_idx]);
    backlight.set_low();
    println!(
        "Backlight ON (GPIO6 LOW). Double-buffered RGB565 DMA @ {} MHz ({} MB/s, VSYNC swap).",
        LCD_PCLK_MHZ,
        LCD_PCLK_MHZ * 2
    );

    // 9. Live 1280x720 (720p) dual-tag AprilTag 16h5 loop + Proof 3 live USB BTC4 camera RX.
    //    Carves disjoint buffers directly from the idle 1080p `bench_buf` (`2,073,600 B`) in
    //    Octal PSRAM: `rx_payload` (`76.8 KiB`) + `rx_r8` (`307.2 KiB`) + `scene_buf` (`1280x720`
    //    = `921.6 KiB`) + offscreen atomic `card1_buf` (`370` rows = `236.8 KiB`) = `1,542.4 KiB
    //    <= 2,073.6 KiB`, leaving 100% of fast Internal SRAM for Eidos hot buffers!
    const TALL_SPLIT_Y: usize = 256;
    const CARD1_END_Y: usize = 626;
    const TALL_SPLIT_BYTES: usize = TALL_SPLIT_Y * ROW_BYTES;
    const CARD1_END_BYTES: usize = CARD1_END_Y * ROW_BYTES;
    const CARD1_BUF_BYTES: usize = CARD1_END_BYTES - TALL_SPLIT_BYTES;
    let (rx_payload, bench_rest) = bench_buf.split_at_mut(76_800);
    let (rx_r8_slice, bench_rest) = bench_rest.split_at_mut(307_200);
    let mut rx_r8 = rx_r8_slice;
    let (scene_slice_buf, bench_rest) = bench_rest.split_at_mut(LIVE_W * LIVE_H);
    let mut scene_buf = scene_slice_buf;
    let card1_buf = &mut bench_rest[..CARD1_BUF_BYTES];
    card1_buf.copy_from_slice(&fbs[0][TALL_SPLIT_BYTES..CARD1_END_BYTES]);

    let mut live_runner = alloc_live_runner();
    let mut tag_out = alloc_tag_out();
    let mut usb_rx = UsbBtc4Receiver::new();
    let mut live_rx_tracker = alloc_live_rx_tracker();
    let mut live_rx_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut det_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut last_live_rx_us: u64 = 0;

    // Pre-warm `live_runner` (24 slices so BOTH 1280x720 tags discover & lock!) + `live_rx_tracker`
    // (256x144) into fast 240 MHz INTERNAL SRAM BEFORE `S3316HeliosMcu::new()` so Eidos's hot
    // buffers NEVER spill into 80 MHz Octal PSRAM or contend with 12 MHz RGB LCD GDMA!
    let sram_free_pre_warm = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
    for _ in 0..24 {
        let (s_back, _) = live_runner.step(&clock, &dual_exec, scene_buf, &mut tag_out);
        scene_buf = s_back;
    }
    let (rx_warm_back, _) =
        detect_r8_frame(&clock, &dual_exec, &mut live_rx_tracker, 256, 144, 0, rx_r8, &mut tag_out);
    rx_r8 = rx_warm_back;
    let _ = dual_exec.take_core1_busy_us();
    let sram_free_post_warm = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());

    // Temporarily pin remaining Internal SRAM so cold `S3316HeliosMcu` (~180 KiB HTTP/WS/JPEG)
    // allocates cleanly in 4 MiB Octal PSRAM (`0x3c...`), leaving fast Internal SRAM headroom!
    let mut sram_guards: Vec<Vec<u8>> = Vec::new();
    for _ in 0..32 {
        let rem = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
        if rem < 2048 {
            break;
        }
        let chunk = (rem - 1024).min(8 * 1024);
        sram_guards.push(Vec::with_capacity(chunk));
    }

    let mut mcu = S3316HeliosMcu::new(
        "B8:1F:3F:CA:F0:54",
        LIVE_W as u16,
        LIVE_H as u16,
        imu.is_some(),
        rtc.is_some(),
    );
    // Zero-alloc dynamic vision graph scratch buffers allocated in 4 MiB Octal PSRAM (0 B SRAM!)
    // for live `VisionWorkload::{SobelEdges, ColorBlobs}` hot-swaps (`320x180`).
    const GRAPH_W: usize = 320;
    const GRAPH_H: usize = 180;
    let mut graph_r8: Vec<u8> = alloc::vec![0u8; GRAPH_W * GRAPH_H];
    let mut graph_out_u32: Vec<u32> = alloc::vec![0u32; (GRAPH_W / 4) * GRAPH_H];
    let mut active_plan: ActiveGraphPlan = mcu.engine.active_graph_plan();
    let mut active_dict_tag: u8 = 0; // 0=16h5, 2=4x4_50
    let mut active_blobs: [Blob; 16] = [Blob::default(); 16];
    let mut active_blob_count: usize;
    drop(sram_guards);
    let sram_free_post_mcu = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
    println!(
        "SRAM AUDIT: total={}B free_pre_warm={}B free_post_warm={}B free_post_mcu={}B | ptrs: scene={:p} tag_out={:p} refined={:p} mcu={:p}",
        SRAM_HEAP_BYTES,
        sram_free_pre_warm,
        sram_free_post_warm,
        sram_free_post_mcu,
        scene_buf.as_ptr(),
        &*tag_out as *const TrackedTagOutput,
        tag_out.refined.items.as_ptr(),
        &*mcu as *const S3316HeliosMcu,
    );
    #[inline(never)]
    fn alloc_hmcu_rx() -> Box<HmcuRxSplitter> {
        Box::new(HmcuRxSplitter::new())
    }
    let mut hmcu_rx = alloc_hmcu_rx();
    let (ui_files, ui_bytes) = S3316HeliosMcu::ui_bundle_info();
    println!(
        "HeliOS-MCU ON-CHIP ONLINE [PASS]: bundled-ui-full={} files ({} B in Flash), HMCU v1 USB-Serial-JTAG ready",
        ui_files, ui_bytes
    );

    let mut fps_meter = FpsMeter::new();
    let mut lat_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut core_load = CoreLoadTracker::<2>::with_ema_shift(2);
    let mut spark_ring = SampleRing::<u32, 64>::new();
    let mut spark_buf = [0u32; 64];

    let mut imu_filter = ComplementaryFixed::default();
    let mut last_imu_us = clock.now_us();
    let mut cached_rtc_hms: Option<(u8, u8, u8)> = None;

    let mut frame_idx: u32 = 0;
    let mut rx_frame_idx: u32 = 0;
    let mut prof_heap_f200: usize = 0;
    let mut prev_frame_t0 = clock.now_us();
    let mut last_draw_us: u32 = 0;
    let mut last_flush_us: u32 = 0;

    // Frozen Card 1 telemetry snapshot shared identically across BOTH double-buffered FBs
    // (`fb_a` and `fb_b`) so VSYNC swaps never ping-pong or flicker Card 1 graphs/text!
    let mut cached_card1 = CachedCard1::empty(BOARD_CAPS.target_budget_us + 8_000);
    // Atomic 2-phase Card 1 sync across BOTH double-buffered FBs (`fb_a` & `fb_b`):
    //   Phase 1: Build slices `0..=3` into offscreen PSRAM `card1_buf` (`y = 256..626`) without
    //            mutating either visible FB while half-drawn!
    //   Phase 2: Once `card1_next_slice == 4`, set `card1_copy_mask = 0b11` and atomically copy
    //            the complete `card1_buf` into `fb_a` and `fb_b` (zero mismatched-slice flicker!).
    let mut card1_next_slice: u8 = 4;
    let mut card1_copy_mask: u8 = 0;
    let mut frames_since_card1: u32 = 24;
    let (_, tall_vy, _, tall_vh) = viewport_rect(&BOARD_CAPS);
    let tall_vp_y0 = tall_vy;
    let tall_vp_y1 = tall_vy + tall_vh;
    let mut rx_vp_clear_mask: u8 = 0b11;

    // Pure non-blocking USB-Serial-JTAG (`ep1`) receiver demuxing BOTH `HMCU` v1 HTTP/WS frames
    // and live P4 `BTC4` camera frames without ever disturbing RGB DMA/AFIFO!
    fn poll_usb_jtag(
        clock: &EspClock,
        rx: &mut UsbBtc4Receiver,
        payload_buf: &mut [u8],
        hmcu_rx: &mut HmcuRxSplitter,
        mcu: &mut S3316HeliosMcu,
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
                rx.reset_partial();
                hmcu_rx.expire_stale_partial(clock.now_us(), 200_000);
                return None;
            }
        }
    }

    loop {
        // Proof 3 + HeliOS-MCU: Check USB-Serial-JTAG (`ep1`) for BOTH `HMCU` v1 HTTP/WS frames
        // and live P4 OV5647 `BTC4` camera frames (< 1 us idle).
        if let Some(meta) = poll_usb_jtag(&clock, &mut usb_rx, rx_payload, &mut hmcu_rx, &mut mcu) {
            let rx_now = clock.now_us();
            let entering_rx = last_live_rx_us == 0;
            last_live_rx_us = rx_now;
            if entering_rx {
                rx_vp_clear_mask = 0b11;
            }
            let frame_period_us = rx_now.saturating_sub(prev_frame_t0).max(1) as u32;
            prev_frame_t0 = rx_now;
            rx_frame_idx = rx_frame_idx.wrapping_add(1);

            let w = usize::from(meta.width);
            let h = usize::from(meta.height);
            let back_idx = 1 - front_idx;
            let back_bit = 1u8 << back_idx;
            // Clear the full `320x180` viewport (`y = 52..232`) of BOTH FBs on mode transition
            // so centered `256x144` LIVE-RX frames never inherit stale 720p border strips!
            if (rx_vp_clear_mask & back_bit) != 0 {
                rx_vp_clear_mask &= !back_bit;
                let vp_bytes = &mut fbs[back_idx][tall_vp_y0 * ROW_BYTES..tall_vp_y1 * ROW_BYTES];
                // Dark slate `#080C10` in RGB565-LE (`[0x22, 0x08]` -> `0x0822`), matching Tall bg.
                for px in vp_bytes.chunks_exact_mut(2) {
                    px[0] = 0x22;
                    px[1] = 0x08;
                }
            }
            // Fused single-pass dual-core Styx `8cc189e4` `btc4_to_r8_and_rgb565_le_u32_band`
            // directly into BOTH `rx_r8` AND off-screen `fbs[back_idx]` centered 1:1 when the
            // frame fits inside the `320x180` Tall viewport (e.g. P4 `256x144` at `(32, 70)`)!
            let fused_rect = if w <= 320 && h <= 180 && (w & 3) == 0 && (h & 3) == 0 {
                let dst_x = ((LCD_WIDTH - w) / 2) & !1;
                let dst_y = 52 + (180 - h) / 2;
                Some((dst_x, dst_y))
            } else {
                None
            };
            let (rx_back, rx_rep, used_fused_btc4) = if let Some((dst_x, dst_y)) = fused_rect
                && let Some(dec_us) = decode_btc4_to_r8_and_rgb565_band(
                    &clock,
                    &dual_exec,
                    &rx_payload[..meta.payload_len],
                    w,
                    h,
                    rx_r8,
                    fbs[back_idx],
                    ROW_BYTES,
                    dst_x,
                    dst_y,
                    false,
                )
            {
                let (b, r) = detect_r8_frame(
                    &clock,
                    &dual_exec,
                    &mut live_rx_tracker,
                    w,
                    h,
                    dec_us,
                    rx_r8,
                    &mut tag_out,
                );
                (b, r, Some((dst_x, dst_y)))
            } else {
                let (b, r) = decode_and_detect_btc4(
                    &clock,
                    &dual_exec,
                    &mut live_rx_tracker,
                    &rx_payload[..meta.payload_len],
                    w,
                    h,
                    rx_r8,
                    &mut tag_out,
                );
                (b, r, None)
            };
            rx_r8 = rx_back;
            let c1_busy_us = dual_exec.take_core1_busy_us();
            let _ = live_rx_hist.record(rx_rep.detect_us);
            let work_us = rx_rep
                .decode_us
                .saturating_add(rx_rep.detect_us)
                .saturating_add(last_draw_us)
                .saturating_add(last_flush_us);
            let _ = fps_meter.tick_period(frame_period_us);
            lat_hist.record(work_us);
            spark_ring.push(work_us);
            let _ = core_load.record_core(0, work_us, frame_period_us);
            let _ = core_load.record_core(1, c1_busy_us, frame_period_us);

            // Atomic 2-phase Card 1 update during LIVE-RX: render ALL 4 slices into offscreen
            // `card1_buf` on snapshot frames, then atomically copy the finished Card 1 into both
            // `fb_a` and `fb_b` so VSYNC swaps NEVER flicker half-updated telemetry slices!
            frames_since_card1 = frames_since_card1.saturating_add(1);
            let card1_idle = card1_next_slice >= 4 && card1_copy_mask == 0;
            let snapshot_now = rx_frame_idx <= 1 || (card1_idle && frames_since_card1 >= 8);
            if snapshot_now {
                let sram_free = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
                let ps_heap_free = esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
                let sram_used_kb = (SRAM_HEAP_BYTES.saturating_sub(sram_free) >> 10) as u32;
                let psram_used_kb = (PSRAM_STATIC_BYTES
                    .saturating_add(PSRAM_HEAP_BYTES.saturating_sub(ps_heap_free))
                    >> 10) as u32;
                let spark_n = spark_ring.copy_ordered_into(&mut spark_buf);
                let spark_max_us = spark_ring
                    .min_max()
                    .map(|(_, hi)| hi)
                    .unwrap_or(0)
                    .max(BOARD_CAPS.target_budget_us + 8_000);
                cached_card1.fps_x10 = fps_meter.fps_x10();
                cached_card1.avg_us = live_rx_hist.avg_us();
                cached_card1.p50_us = live_rx_hist.p50_us();
                cached_card1.p90_us = live_rx_hist.p90_us();
                cached_card1.p99_us = live_rx_hist.p99_us();
                cached_card1.max_us = live_rx_hist.max_us();
                cached_card1.core_permille = [
                    core_load.core_permille(0).unwrap_or(0),
                    core_load.core_permille(1).unwrap_or(0),
                ];
                cached_card1.sensor_temp_c_x10 = DeviceStats::TEMP_NA;
                cached_card1.sram_used_kb = sram_used_kb;
                cached_card1.psram_used_kb = psram_used_kb;
                cached_card1.stages[..3].copy_from_slice(&[
                    StageBar {
                        label: "DET",
                        us: rx_rep.detect_us,
                    },
                    StageBar {
                        label: "DEC",
                        us: rx_rep.decode_us.saturating_add(last_draw_us),
                    },
                    StageBar {
                        label: "FLSH",
                        us: last_flush_us,
                    },
                ]);
                cached_card1.stage_count = 3;
                cached_card1.spark_buf = spark_buf;
                cached_card1.spark_n = spark_n;
                cached_card1.spark_max_us = spark_max_us;
                cached_card1.detected_count = rx_rep.detected_count;
                cached_card1.detected_ids = [
                    rx_rep.detected_ids[0],
                    rx_rep.detected_ids[1],
                    rx_rep.detected_ids[2],
                    rx_rep.detected_ids[3],
                ];
                cached_card1.is_full_search = rx_rep.is_full_search;
                cached_card1.uptime_s = (rx_now.saturating_sub(boot_us) / 1_000_000) as u32;
                cached_card1.frame_count = usb_rx.frames_ok;
                cached_card1.drop_count = usb_rx.crc_errors;
                cached_card1.imu_roll_pitch_x10 = None;
                cached_card1.rtc_hms = cached_rtc_hms;
                cached_card1.set_extra_line(Some("LIVE P4 CAM RX"));
                card1_next_slice = 0;
                frames_since_card1 = 0;
            }
            let snap = cached_card1.as_snapshot(false);

            // Render viewport overlays on Core 0 || complete offscreen Card 1 into `card1_buf` on
            // Core 1, atomically stamp finished `card1_buf` into `fbs[back_idx]`, and flush the
            // FULL viewport (`52..232`) + Card 1 (`256..626`) before clean VSYNC swap!
            let build_c1_offscreen = card1_next_slice < 4 && card1_copy_mask == 0;
            let t_draw0 = clock.now_us();
            {
                let (fb_top, _fb_bot) = fbs[back_idx].split_at_mut(TALL_SPLIT_BYTES);
                let rx_slice = &rx_r8[..w * h];
                let tag_ref = &tag_out;
                let snap_ref = &snap;
                let c1_off_ref: &mut [u8] = card1_buf;
                if let Some((dst_x, dst_y)) = used_fused_btc4 {
                    dual_exec.join(
                        || {
                            let _ = draw_viewport_overlays_in_rect(
                                fb_top,
                                &BOARD_CAPS,
                                dst_x,
                                dst_y,
                                w,
                                h,
                                w,
                                h,
                                tag_ref,
                            );
                        },
                        move || {
                            if build_c1_offscreen {
                                let _ = draw_tall_telemetry_slice_in_band(
                                    c1_off_ref,
                                    TALL_SPLIT_Y,
                                    &BOARD_CAPS,
                                    snap_ref,
                                    0xFF,
                                );
                            }
                        },
                    );
                } else {
                    dual_exec.join(
                        || {
                            let _ = draw_r8_live_frame(
                                fb_top,
                                &BOARD_CAPS,
                                rx_slice,
                                w,
                                h,
                                tag_ref,
                                snap_ref,
                            );
                        },
                        move || {
                            if build_c1_offscreen {
                                let _ = draw_tall_telemetry_slice_in_band(
                                    c1_off_ref,
                                    TALL_SPLIT_Y,
                                    &BOARD_CAPS,
                                    snap_ref,
                                    0xFF,
                                );
                            }
                        },
                    );
                }
            }
            if build_c1_offscreen {
                card1_next_slice = 4;
                card1_copy_mask = 0b11;
            }
            let copied_card1 = (card1_copy_mask & back_bit) != 0;
            if copied_card1 {
                fbs[back_idx][TALL_SPLIT_BYTES..CARD1_END_BYTES].copy_from_slice(card1_buf);
                card1_copy_mask &= !back_bit;
            }
            let t_flush0 = clock.now_us();
            writeback_rows(fbs[back_idx], tall_vp_y0, tall_vp_y1);
            if copied_card1 {
                writeback_rows(fbs[back_idx], TALL_SPLIT_Y, CARD1_END_Y);
            }
            let t_flush1 = clock.now_us();
            clear_vsync();
            wait_vsync();
            resync_dma_and_afifo_at_vsync(desc_heads[back_idx]);
            front_idx = back_idx;
            last_draw_us = t_flush0.saturating_sub(t_draw0) as u32;
            last_flush_us = t_flush1.saturating_sub(t_flush0) as u32;

            let mut obs = [TagObservation::default(); 16];
            let obs_n = fill_tag_observations(&tag_out, &mut obs);
            mcu.update_telemetry(
                SystemMetrics {
                    at_ms: rx_now / 1000,
                    uptime_s: (rx_now.saturating_sub(boot_us) / 1_000_000) as u32,
                    core_permille: [
                        core_load.core_permille(0).unwrap_or(0),
                        core_load.core_permille(1).unwrap_or(0),
                    ],
                    core_count: 2,
                    sram_total_bytes: SRAM_HEAP_BYTES as u32,
                    sram_used_bytes: cached_card1.sram_used_kb * 1024,
                    psram_total_bytes: BOARD_CAPS.psram_total_kb * 1024,
                    psram_used_bytes: cached_card1.psram_used_kb * 1024,
                    temp_c_x10: None,
                    orion_peers_ready: 1,
                    orion_revision: 1,
                },
                rx_now.saturating_mul(1000),
                PipelineLatency {
                    fps_x10: fps_meter.fps_x10(),
                    det_avg_us: live_rx_hist.avg_us(),
                    det_p50_us: live_rx_hist.p50_us(),
                    det_p90_us: live_rx_hist.p90_us(),
                    det_p99_us: live_rx_hist.p99_us(),
                    det_max_us: live_rx_hist.max_us(),
                    loop_avg_us: lat_hist.avg_us(),
                    isp_us: rx_rep.decode_us,
                    ticks_processed: usb_rx.frames_ok,
                    ticks_failed: usb_rx.crc_errors,
                },
                LoopLatency {
                    avg_us: lat_hist.avg_us(),
                    p50_us: lat_hist.p50_us(),
                    p90_us: lat_hist.p90_us(),
                    p99_us: lat_hist.p99_us(),
                    max_us: lat_hist.max_us(),
                },
                &obs[..obs_n],
                "BTC4-P4-RX",
                w as u16,
                h as u16,
            );
            if rx_frame_idx.is_multiple_of(2) {
                mcu.maybe_push_live_tick(&clock);
            }
            if rx_frame_idx.is_multiple_of(4) {
                mcu.maybe_push_preview_jpeg(
                    &clock,
                    &rx_r8[..w * h],
                    w,
                    h,
                    rx_now.saturating_mul(1000),
                );
            }

            if !mcu.is_tunnel_active(t_flush1) {
                println!(
                    "[LIVE-RX] seq={} {}x{} crc={:08x} ok={} err={} | dec={}us det={}us | AVG={}us P50={}us P90={}us P99={}us MAX={}us | tags={} {:?} {}",
                    meta.seq,
                    meta.width,
                    meta.height,
                    meta.crc32c,
                    usb_rx.frames_ok,
                    usb_rx.crc_errors,
                    rx_rep.decode_us,
                    rx_rep.detect_us,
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

        // Hold the live P4 camera image cleanly on screen for up to 12 s after the last USB frame
        // (circular DMA scans `fbs[front_idx]` continuously with zero mid-scan resets!).
        if last_live_rx_us != 0 && clock.now_us().saturating_sub(last_live_rx_us) < 12_000_000 {
            continue;
        }
        if last_live_rx_us != 0 {
            last_live_rx_us = 0;
            rx_frame_idx = 0;
            frames_since_card1 = 24;
        }

        let now = clock.now_us();
        let frame_period_us = now.saturating_sub(prev_frame_t0) as u32;
        prev_frame_t0 = now;
        frame_idx = frame_idx.wrapping_add(1);

        // Read QMI8658 fixed-point 6-axis + die temp and fuse zero-float roll/pitch.
        let imu_dt_us = now.saturating_sub(last_imu_us).min(500_000) as u32;
        last_imu_us = now;
        let (sensor_temp_c_x10, imu_roll_pitch_x10) = if let Some(ref mut dev) = imu {
            match dev.read_fixed() {
                Ok(sample) => {
                    let att = imu_filter.update(sample.accel_mg, sample.gyro_mdps, imu_dt_us);
                    (sample.temp_c_x10, Some((att.roll_deg_x10, att.pitch_deg_x10)))
                }
                Err(_) => (DeviceStats::TEMP_NA, None),
            }
        } else {
            (DeviceStats::TEMP_NA, None)
        };

        // Zero-alloc Dynamic Vision Graph hot-swap hook (applies `/v1/pipelines` edits immediately!).
        if mcu.engine.take_graph_dirty() {
            let plan = mcu.engine.active_graph_plan();
            active_plan = plan;
            if matches!(plan.workload, VisionWorkload::AprilTag | VisionWorkload::Aruco) {
                let (new_tag, new_dict): (u8, &'static eidos_aruco::ArucoDictionary) =
                    if plan.workload == VisionWorkload::Aruco
                        || plan.dictionary.as_str() == "aruco_4x4_50"
                        || plan.dictionary.as_str() == "4x4_50"
                    {
                        (2, &DICT_4X4_50)
                    } else {
                        (0, &DICT_APRILTAG_16H5)
                    };
                if new_tag != active_dict_tag {
                    active_dict_tag = new_tag;
                    live_runner = alloc_live_runner_with(new_dict);
                    for _ in 0..24 {
                        let (sb, _) = live_runner.step(&clock, &dual_exec, scene_buf, &mut tag_out);
                        scene_buf = sb;
                    }
                }
            } else {
                tag_out.validated.kept.items.clear();
                tag_out.refined.items.clear();
            }
            if !mcu.is_tunnel_active(now) {
                println!(
                    "GRAPH hot-swap rev={} wl={} dict={} en={}",
                    plan.revision,
                    plan.workload.as_str(),
                    plan.dictionary.as_str(),
                    u8::from(plan.enabled),
                );
            }
        }

        // Step live 1280x720 (720p) active Dynamic Vision Graph workload across Core 0 + Core 1!
        let step_rep = if !active_plan.enabled || active_plan.workload == VisionWorkload::Passthrough {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            active_blob_count = 0;
            let render_us = live_runner.step_scene_only(&clock, scene_buf);
            LiveStepReport {
                render_us,
                detect_us: 0,
                is_full_search: false,
                detected_count: 0,
                detected_ids: [0; 4],
            }
        } else if matches!(active_plan.workload, VisionWorkload::SobelEdges | VisionWorkload::ColorBlobs) {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            let render_us = live_runner.step_scene_only(&clock, scene_buf);
            let t_det0 = clock.now_us();
            // 4x downsample `1280x720 -> 320x180` into `graph_r8` across both cores.
            let scene_ref: &[u8] = &scene_buf[..LIVE_W * LIVE_H];
            dual_exec.run_bands_mut(GRAPH_H, GRAPH_W, &mut graph_r8, |_b, yr, dst_band| {
                for (ry, gy) in yr.enumerate() {
                    let sy = gy << 2;
                    let srow = &scene_ref[sy * LIVE_W..(sy + 1) * LIVE_W];
                    let drow = &mut dst_band[ry * GRAPH_W..(ry + 1) * GRAPH_W];
                    for gx in 0..GRAPH_W {
                        drow[gx] = srow[gx << 2];
                    }
                }
            });
            if active_plan.workload == VisionWorkload::SobelEdges {
                active_blob_count = 0;
                let r8_ref: &[u8] = &graph_r8;
                let dst_stride_u32 = GRAPH_W / 4;
                let graph_out_bytes: &mut [u8] = unsafe {
                    core::slice::from_raw_parts_mut(
                        graph_out_u32.as_mut_ptr().cast::<u8>(),
                        graph_out_u32.len() * 4,
                    )
                };
                dual_exec.run_bands_mut(
                    GRAPH_H,
                    GRAPH_W,
                    graph_out_bytes,
                    |_b, yr, dst_band| {
                        let dst_u32: &mut [u32] = unsafe {
                            core::slice::from_raw_parts_mut(
                                dst_band.as_mut_ptr().cast::<u32>(),
                                dst_band.len() >> 2,
                            )
                        };
                        r8_sobel_mag_band(r8_ref, GRAPH_W, dst_u32, dst_stride_u32, GRAPH_W, GRAPH_H, yr);
                    },
                );
            } else {
                // Dark fiducial blobs (invert R8 into dark-threshold binary mask, find blobs).
                let thresh = 255u8.saturating_sub(active_plan.sat_min.max(80));
                for p in &mut graph_r8 {
                    *p = if *p < thresh { 255 } else { 0 };
                }
                active_blob_count = r8_find_blobs(
                    &graph_r8,
                    GRAPH_W,
                    GRAPH_W,
                    GRAPH_H,
                    128,
                    32,
                    BlobConnectivity::Four,
                    &mut active_blobs,
                );
            }
            let det_us = clock.now_us().saturating_sub(t_det0) as u32;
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
        } else {
            active_blob_count = 0;
            let (buf_back, rep) = live_runner.step(&clock, &dual_exec, scene_buf, &mut tag_out);
            scene_buf = buf_back;
            rep
        };

        // Atomic 2-phase offscreen Card 1 sync across BOTH double-buffered FBs (`fb_a` & `fb_b`):
        // Phase A builds slices 0..3 into the offscreen PSRAM `card1_buf` (never visible during
        // partial updates); Phase B atomically copies the finished Card 1 into both FBs so
        // `fb_a` and `fb_b` NEVER diverge or flicker between frames.
        frames_since_card1 = frames_since_card1.saturating_add(1);
        let card1_idle = card1_next_slice >= 4 && card1_copy_mask == 0;
        let snapshot_now = frame_idx <= 1 || (card1_idle && frames_since_card1 >= 24);
        if snapshot_now {
            if let Some(ref mut dev) = rtc
                && let Ok(reading) = dev.read_time_raw()
            {
                cached_rtc_hms = Some((
                    reading.datetime.hour,
                    reading.datetime.minute,
                    reading.datetime.second,
                ));
            }
            let sram_free = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
            let ps_heap_free = esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
            let sram_used_kb = (SRAM_HEAP_BYTES.saturating_sub(sram_free) >> 10) as u32;
            let psram_used_kb = (PSRAM_STATIC_BYTES
                .saturating_add(PSRAM_HEAP_BYTES.saturating_sub(ps_heap_free))
                >> 10) as u32;
            let spark_n = spark_ring.copy_ordered_into(&mut spark_buf);
            let spark_max_us = spark_ring
                .min_max()
                .map(|(_, hi)| hi)
                .unwrap_or(0)
                .max(BOARD_CAPS.target_budget_us + 8_000);
            cached_card1.fps_x10 = fps_meter.fps_x10();
            cached_card1.avg_us = lat_hist.avg_us();
            cached_card1.p50_us = lat_hist.p50_us();
            cached_card1.p90_us = lat_hist.p90_us();
            cached_card1.p99_us = lat_hist.p99_us();
            cached_card1.max_us = lat_hist.max_us();
            cached_card1.core_permille = [
                core_load.core_permille(0).unwrap_or(0),
                core_load.core_permille(1).unwrap_or(0),
            ];
            cached_card1.sensor_temp_c_x10 = sensor_temp_c_x10;
            cached_card1.sram_used_kb = sram_used_kb;
            cached_card1.psram_used_kb = psram_used_kb;
            cached_card1.stages[..3].copy_from_slice(&[
                StageBar {
                    label: "DET",
                    us: step_rep.detect_us,
                },
                StageBar {
                    label: "RND",
                    us: step_rep.render_us.saturating_add(last_draw_us),
                },
                StageBar {
                    label: "FLSH",
                    us: last_flush_us,
                },
            ]);
            cached_card1.stage_count = 3;
            cached_card1.spark_buf = spark_buf;
            cached_card1.spark_n = spark_n;
            cached_card1.spark_max_us = spark_max_us;
            cached_card1.detected_count = step_rep.detected_count;
            cached_card1.detected_ids = step_rep.detected_ids;
            cached_card1.is_full_search = step_rep.is_full_search;
            cached_card1.uptime_s = (now.saturating_sub(boot_us) / 1_000_000) as u32;
            cached_card1.frame_count = frame_idx;
            cached_card1.drop_count = 0;
            cached_card1.imu_roll_pitch_x10 = imu_roll_pitch_x10;
            cached_card1.rtc_hms = cached_rtc_hms;
            cached_card1.set_extra_line(None);
            card1_next_slice = 0;
            frames_since_card1 = 0;
        }
        let snap = cached_card1.as_snapshot(false);

        // Always repaint the FULL `320x180` viewport (`0..tall_vh`) into the OFF-SCREEN back
        // buffer using dual-core Styx Batch 89, eliminating all dirty-band tag/label ghosting.
        let back_idx = 1 - front_idx;
        let back_bit = 1u8 << back_idx;

        let t_draw0 = clock.now_us();
        let mut copied_card1 = false;
        {
            let (fb_top, fb_bot) = fbs[back_idx].split_at_mut(TALL_SPLIT_BYTES);
            let scene_slice = &scene_buf[..LIVE_W * LIVE_H];
            let tag_ref = &tag_out;
            let snap_ref = &snap;
            if active_plan.enabled && active_plan.workload == VisionWorkload::SobelEdges {
                let _ = draw_sobel_edges_in_viewport(
                    &dual_exec,
                    fb_top,
                    &BOARD_CAPS,
                    &graph_out_u32,
                    GRAPH_W,
                    GRAPH_H,
                    active_plan.edge_thresh,
                    0,
                    tall_vh,
                );
            } else {
                // Always run Styx Batch 89 `1280x720 -> 320x180` (exact 4x!) across BOTH cores!
                let _ = draw_r8_live_frame_parallel_rows(
                    &dual_exec,
                    fb_top,
                    &BOARD_CAPS,
                    scene_slice,
                    LIVE_W,
                    LIVE_H,
                    0..tall_vh,
                    tag_ref,
                    snap_ref,
                );
                if active_plan.enabled
                    && active_plan.workload == VisionWorkload::ColorBlobs
                    && active_plan.overlay_hud
                    && active_blob_count > 0
                {
                    let _ = draw_blob_overlays_clipped(
                        fb_top,
                        &BOARD_CAPS,
                        &active_blobs[..active_blob_count],
                        GRAPH_W,
                        GRAPH_H,
                        0,
                        tall_vh,
                    );
                }
            }
            // Phase A: build Card 1 offscreen into `card1_buf` (never visible half-drawn).
            if frame_idx == 1 {
                let _ = draw_tall_telemetry_slice_in_band(
                    card1_buf,
                    TALL_SPLIT_Y,
                    &BOARD_CAPS,
                    snap_ref,
                    0xFF,
                );
                card1_next_slice = 4;
                card1_copy_mask = 0b11;
            } else if !step_rep.is_full_search && card1_next_slice < 4 {
                let _ = draw_tall_telemetry_slice_in_band(
                    card1_buf,
                    TALL_SPLIT_Y,
                    &BOARD_CAPS,
                    snap_ref,
                    card1_next_slice,
                );
                card1_next_slice += 1;
                if card1_next_slice == 4 {
                    card1_copy_mask = 0b11;
                }
            }
            // Phase B: atomically copy finished Card 1 into `fbs[back_idx]` when pending.
            if (card1_copy_mask & back_bit) != 0 {
                fb_bot[..card1_buf.len()].copy_from_slice(card1_buf);
                card1_copy_mask &= !back_bit;
                copied_card1 = true;
            }
        }
        let t_flush0 = clock.now_us();
        writeback_rows(fbs[back_idx], tall_vp_y0, tall_vp_y1);
        if copied_card1 {
            writeback_rows(fbs[back_idx], TALL_SPLIT_Y, CARD1_END_Y);
        }
        let t_flush1 = clock.now_us();
        last_draw_us = t_flush0.saturating_sub(t_draw0) as u32;
        last_flush_us = t_flush1.saturating_sub(t_flush0) as u32;
        let c1_busy_us = dual_exec.take_core1_busy_us();
        let work_us = step_rep
            .render_us
            .saturating_add(step_rep.detect_us)
            .saturating_add(last_draw_us)
            .saturating_add(last_flush_us);
        if frame_idx > 2 {
            let _ = fps_meter.tick_period(frame_period_us);
            lat_hist.record(work_us);
            det_hist.record(step_rep.detect_us);
            spark_ring.push(work_us);
            let _ = core_load.record_core(0, work_us, frame_period_us);
            let _ = core_load.record_core(1, c1_busy_us, frame_period_us);
        }
        clear_vsync();
        wait_vsync();
        resync_dma_and_afifo_at_vsync(desc_heads[back_idx]);
        front_idx = back_idx;

        let mut obs = [TagObservation::default(); 16];
        let obs_n = if active_plan.enabled && active_plan.workload == VisionWorkload::ColorBlobs {
            let bn = active_blob_count.min(obs.len());
            for (i, b) in active_blobs[..bn].iter().enumerate() {
                let x0 = (i32::from(b.x0) * (LIVE_W as i32) * 10) / (GRAPH_W as i32);
                let x1 = ((i32::from(b.x1) + 1) * (LIVE_W as i32) * 10) / (GRAPH_W as i32);
                let y0 = (i32::from(b.y0) * (LIVE_H as i32) * 10) / (GRAPH_H as i32);
                let y1 = ((i32::from(b.y1) + 1) * (LIVE_H as i32) * 10) / (GRAPH_H as i32);
                obs[i] = TagObservation {
                    id: (i as u32) + 1,
                    hamming: 0,
                    rotation: 0,
                    corners_x10: [(x0, y0), (x1, y0), (x1, y1), (x0, y1)],
                    translation_mm: None,
                    quat_x1000: None,
                };
            }
            bn
        } else {
            fill_tag_observations(&tag_out, &mut obs)
        };
        mcu.update_telemetry(
            SystemMetrics {
                at_ms: now / 1000,
                uptime_s: (now.saturating_sub(boot_us) / 1_000_000) as u32,
                core_permille: [
                    core_load.core_permille(0).unwrap_or(0),
                    core_load.core_permille(1).unwrap_or(0),
                ],
                core_count: 2,
                sram_total_bytes: SRAM_HEAP_BYTES as u32,
                sram_used_bytes: cached_card1.sram_used_kb * 1024,
                psram_total_bytes: BOARD_CAPS.psram_total_kb * 1024,
                psram_used_bytes: cached_card1.psram_used_kb * 1024,
                temp_c_x10: (sensor_temp_c_x10 != DeviceStats::TEMP_NA)
                    .then_some(sensor_temp_c_x10),
                orion_peers_ready: 1,
                orion_revision: 1,
            },
            now.saturating_mul(1000),
            PipelineLatency {
                fps_x10: fps_meter.fps_x10(),
                det_avg_us: det_hist.avg_us(),
                det_p50_us: det_hist.p50_us(),
                det_p90_us: det_hist.p90_us(),
                det_p99_us: det_hist.p99_us(),
                det_max_us: det_hist.max_us(),
                loop_avg_us: lat_hist.avg_us(),
                isp_us: step_rep.render_us,
                ticks_processed: frame_idx,
                ticks_failed: 0,
            },
            LoopLatency {
                avg_us: lat_hist.avg_us(),
                p50_us: lat_hist.p50_us(),
                p90_us: lat_hist.p90_us(),
                p99_us: lat_hist.p99_us(),
                max_us: lat_hist.max_us(),
            },
            &obs[..obs_n],
            "720P-16H5",
            LIVE_W as u16,
            LIVE_H as u16,
        );
        if frame_idx.is_multiple_of(2) {
            mcu.maybe_push_live_tick(&clock);
        }
        if frame_idx.is_multiple_of(4) {
            mcu.maybe_push_preview_jpeg(
                &clock,
                &scene_buf[..LIVE_W * LIVE_H],
                LIVE_W,
                LIVE_H,
                now.saturating_mul(1000),
            );
        }

        if frame_idx == 200 {
            prof_heap_f200 = esp_alloc::HEAP.used();
        } else if frame_idx == 300 && !mcu.is_tunnel_active(t_flush1) {
            let h300 = esp_alloc::HEAP.used();
            let sram_f = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
            println!(
                "ARCH_PROF f200..300 (720P {}x{}): heap_f200={}B heap_f300={}B heap_delta={}B sram_free={}B | fps={}.{} | det AVG={}us P50={}us P90={}us P99={}us MAX={}us | loop AVG={}us P50={}us P90={}us P99={}us MAX={}us",
                LIVE_W,
                LIVE_H,
                prof_heap_f200,
                h300,
                h300 as isize - prof_heap_f200 as isize,
                sram_f,
                snap.fps_x10 / 10,
                snap.fps_x10 % 10,
                det_hist.avg_us(),
                det_hist.p50_us(),
                det_hist.p90_us(),
                det_hist.p99_us(),
                det_hist.max_us(),
                snap.avg_us,
                snap.p50_us,
                snap.p90_us,
                snap.p99_us,
                snap.max_us,
            );
        }

        if frame_idx.is_multiple_of(60) && !mcu.is_tunnel_active(t_flush1) {
            println!(
                "dash: f={} {}x{} fps={}.{} avg={}us p50={}us p90={}us p99={}us max={}us | c0={}.{}% c1={}.{}% | scn={}us det={}us drw={}us flsh={}us | dirty={}..{} | sram={}/{}K psram={}K | imu_t={} tilt={:?} rtc={:?} | tags={} {:?}",
                frame_idx,
                LIVE_W,
                LIVE_H,
                snap.fps_x10 / 10,
                snap.fps_x10 % 10,
                snap.avg_us,
                snap.p50_us,
                snap.p90_us,
                snap.p99_us,
                snap.max_us,
                snap.core_permille[0] / 10,
                snap.core_permille[0] % 10,
                snap.core_permille[1] / 10,
                snap.core_permille[1] % 10,
                step_rep.render_us,
                step_rep.detect_us,
                last_draw_us,
                last_flush_us,
                tall_vp_y0,
                tall_vp_y1,
                cached_card1.sram_used_kb,
                BOARD_CAPS.sram_total_kb,
                cached_card1.psram_used_kb,
                sensor_temp_c_x10,
                imu_roll_pitch_x10,
                cached_rtc_hms,
                step_rep.detected_count,
                &step_rep.detected_ids[..step_rep.detected_count.min(4)],
            );
        }
    }
}
