//! Thin hardware BSP for Waveshare ESP32-S3-LCD-3.16 (SKU 31786) calling the unified
//! `helios_mcu::{dashboard, vision}` firmware core.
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
mod pins;
mod st7701s;

use alloc::boxed::Box;
use core::cell::RefCell;

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing,
};
use eidos_aruco::dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5};
use eidos_detectors::aruco::TrackedTagOutput;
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
    AtlasTelemetry, Clock,
    dashboard::{
        BoardCaps, CachedCard1, PixelOrder, StageBar, draw_chrome,
        draw_r8_live_frame_parallel_rows, draw_tall_telemetry_slice_in_band, viewport_rect,
    },
    esp::EspClock,
    node_proto::{
        NodeActions, NodeProto, STREAM_BYTES, STREAM_H, STREAM_W, downsample_r8_to_80x60,
        emit_frame_r8_b64, execute_graph_r8,
    },
    vision::{BenchRow, BenchSuiteSpec, LiveStepReport, LiveTagRunner, run_bench_suite},
};
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_pcf85063::{DateTime, Pcf85063};
use lemnos_driver_qmi8658::{ADDR_HIGH, ADDR_LOW, ImuConfig, Qmi8658};
use styx_format::{FourCc, MediaFormat, Resolution, plane_sizes};

use crate::{
    dual_core::DualCoreExecutor,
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
fn alloc_live_runner() -> Box<LiveTagRunner> {
    Box::new(LiveTagRunner::new_coarse(
        &DICT_APRILTAG_16H5,
        LIVE_W,
        LIVE_H,
        LIVE_CELL_PX,
        [0, 7],
        true,
        24,
    ))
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
                coarse: false,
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
                coarse: false,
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
                coarse: false,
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
                coarse: false,
            },
            true,
        ),
    ];

    let mut bench_rows = [BenchRow::EMPTY; 4];
    println!("--- Eidos Stretch-Ladder (Dual-Core 240 MHz + 8 MB OPI PSRAM) ---");
    for (slot, (spec, coarse)) in bench_rows.iter_mut().zip(bench_suites) {
        let spec = BenchSuiteSpec { coarse, ..spec };
        let (buf_back, row) =
            run_bench_suite(&clock, &dual_exec, spec, bench_buf, heap_used_bytes);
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
        use helios_mcu::vision::run_btc4_clip_replay;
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

    // 9. Clean minimal dual-core live AprilTag 16h5 dashboard + 1 Hz Atlas Desktop telemetry.
    const TALL_SPLIT_Y: usize = 256;
    const CARD1_END_Y: usize = 626;
    const TALL_SPLIT_BYTES: usize = TALL_SPLIT_Y * ROW_BYTES;
    const CARD1_END_BYTES: usize = CARD1_END_Y * ROW_BYTES;
    const CARD1_BUF_BYTES: usize = CARD1_END_BYTES - TALL_SPLIT_BYTES;
    let (scene_slice_buf, bench_rest) = bench_buf.split_at_mut(LIVE_W * LIVE_H);
    let mut scene_buf = scene_slice_buf;
    let card1_buf = &mut bench_rest[..CARD1_BUF_BYTES];
    card1_buf.copy_from_slice(&fbs[0][TALL_SPLIT_BYTES..CARD1_END_BYTES]);

    let mut live_runner = alloc_live_runner();
    let mut tag_out = alloc_tag_out();
    let mut proto = NodeProto::new("esp32-s3-316", "virtual", 4, 5);
    let mut raw_small = Box::new([0u8; STREAM_BYTES]);
    let mut stream_buf = Box::new([0u8; STREAM_BYTES]);
    let mut graph_scratch = Box::new([0u8; STREAM_BYTES]);

    println!(
        "[MCU-BOOT] board=esp32-s3-316 chip=esp32s3 fw={} res={}x{} heap_used={}KiB heap_free={}KiB",
        helios_mcu::FW_VERSION,
        LIVE_W,
        LIVE_H,
        esp_alloc::HEAP.used() / 1024,
        esp_alloc::HEAP.free() / 1024,
    );

    let mut fps_meter = FpsMeter::new();
    let mut lat_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut core_load = CoreLoadTracker::<2>::with_ema_shift(2);
    let mut spark_ring = SampleRing::<u32, 64>::new();
    let mut spark_buf = [0u32; 64];

    let mut imu_filter = ComplementaryFixed::default();
    let mut last_imu_us = clock.now_us();
    let mut cached_rtc_hms: Option<(u8, u8, u8)> = None;
    let mut imu_roll_pitch_x10: Option<(i16, i16)> = None;
    let mut sensor_temp_c_x10: i16 = DeviceStats::TEMP_NA;

    let mut frame_idx: u32 = 0;
    let mut last_t0_us = clock.now_us();
    let mut last_log_us = last_t0_us;
    let mut log_seq: u32 = 0;
    let mut last_draw_us: u32 = 0;
    let mut last_flush_us: u32 = 0;
    let mut cached_card1 = CachedCard1::empty(BOARD_CAPS.target_budget_us);
    let mut card1_next_slice: u8 = 0;
    let mut card1_copy_mask: u8 = 0;
    let (_, tall_vp_y0, _, tall_vp_h) = viewport_rect(&BOARD_CAPS);
    let tall_vp_y1 = tall_vp_y0 + tall_vp_h;

    loop {
        let now = clock.now_us();
        let frame_period_us = now.saturating_sub(last_t0_us).max(1) as u32;
        last_t0_us = now;
        frame_idx = frame_idx.wrapping_add(1);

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
            live_runner.set_dictionary(proto.cfg.family.dictionary(), true, 4);
        }
        if actions.mode_changed {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            live_runner.invalidate_bg();
        }
        if actions.emit_graph {
            println!("{}", proto.graph_json());
        }
        if actions.emit_cfg {
            println!("{}", proto.cfg);
        }

        if frame_idx.is_multiple_of(8)
            && let Some(ref mut dev) = imu
            && let Ok(sample) = dev.read_fixed()
        {
            let dt_us = now.saturating_sub(last_imu_us).min(250_000) as u32;
            last_imu_us = now;
            let att = imu_filter.update(sample.accel_mg, sample.gyro_mdps, dt_us);
            imu_roll_pitch_x10 = Some((att.roll_deg_x10, att.pitch_deg_x10));
            sensor_temp_c_x10 = sample.temp_c_x10;
        }
        if frame_idx.is_multiple_of(30)
            && let Some(ref mut r) = rtc
            && let Ok(dt) = r.read_time()
        {
            cached_rtc_hms = Some((dt.hour, dt.minute, dt.second));
        }

        let has_px = proto.graph.has_pixel_ops();
        let has_tag = proto.graph.has_apriltag();
        let step_rep = if has_tag {
            let (buf_back, mut rep) = live_runner.step(&clock, &dual_exec, scene_buf, &mut tag_out);
            scene_buf = buf_back;
            if has_px {
                let t_cv0 = clock.now_us();
                downsample_r8_to_80x60(&scene_buf[..LIVE_W * LIVE_H], LIVE_W, LIVE_H, &mut raw_small);
                let _ = execute_graph_r8(
                    &proto.graph,
                    &*raw_small,
                    &mut *stream_buf,
                    &mut *graph_scratch,
                    STREAM_W,
                    STREAM_H,
                );
                rep.detect_us = rep
                    .detect_us
                    .saturating_add(clock.now_us().saturating_sub(t_cv0) as u32);
            }
            rep
        } else {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            let render_us = live_runner.step_scene_only(&clock, scene_buf);
            let t_cv0 = clock.now_us();
            let features = if has_px {
                downsample_r8_to_80x60(&scene_buf[..LIVE_W * LIVE_H], LIVE_W, LIVE_H, &mut raw_small);
                execute_graph_r8(
                    &proto.graph,
                    &*raw_small,
                    &mut *stream_buf,
                    &mut *graph_scratch,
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

        let snapshot_now = frame_idx <= 2
            || frame_idx.is_multiple_of(12)
            || actions.mode_changed
            || actions.family_changed;
        if snapshot_now {
            let sram_free = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
            let ps_free = esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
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
            cached_card1.soc_temp_c_x10 = DeviceStats::TEMP_NA;
            cached_card1.sensor_temp_c_x10 = sensor_temp_c_x10;
            cached_card1.sram_used_kb = (SRAM_HEAP_BYTES.saturating_sub(sram_free) >> 10) as u32;
            cached_card1.psram_used_kb = ((FRAME_BYTES * 2
                + BENCH_BUF_BYTES
                + PSRAM_HEAP_BYTES.saturating_sub(ps_free))
                >> 10) as u32;
            cached_card1.stages = [
                StageBar { label: "DET", us: step_rep.detect_us },
                StageBar { label: "RND", us: step_rep.render_us.saturating_add(last_draw_us) },
                StageBar { label: "FLS", us: last_flush_us },
                StageBar { label: "", us: 0 },
            ];
            cached_card1.stage_count = 3;
            let n = spark_ring.copy_ordered_into(&mut spark_buf);
            cached_card1.spark_n = n.min(cached_card1.spark_buf.len());
            cached_card1.spark_buf[..cached_card1.spark_n]
                .copy_from_slice(&spark_buf[..cached_card1.spark_n]);
            cached_card1.spark_max_us = spark_ring
                .min_max()
                .map_or(BOARD_CAPS.target_budget_us, |(_, hi)| {
                    hi.max(BOARD_CAPS.target_budget_us)
                });
            cached_card1.detected_count = step_rep.detected_count;
            cached_card1.detected_ids = step_rep.detected_ids;
            cached_card1.is_full_search = step_rep.is_full_search;
            cached_card1.uptime_s = (now.saturating_sub(boot_us) / 1_000_000) as u32;
            cached_card1.frame_count = frame_idx;
            cached_card1.drop_count = 0;
            cached_card1.imu_roll_pitch_x10 = imu_roll_pitch_x10;
            cached_card1.rtc_hms = cached_rtc_hms;
            cached_card1.extra.clear();
            let _ = cached_card1.extra.push_str(proto.graph.hud_label());
            let _ = cached_card1.extra.push_str(" | ");
            let _ = cached_card1.extra.push_str(proto.cfg.family.as_str());
            card1_next_slice = 0;
        }

        let back_idx = 1 - front_idx;
        let back_bit = 1u8 << back_idx;
        let t_draw0 = clock.now_us();
        let snap = cached_card1.as_snapshot(false);
        let mut copied_card1 = false;
        {
            let (fb_top, fb_bot) = fbs[back_idx].split_at_mut(TALL_SPLIT_BYTES);
            let (disp_src, disp_w, disp_h): (&[u8], usize, usize) = if has_px {
                (&*stream_buf, STREAM_W, STREAM_H)
            } else {
                (&scene_buf[..LIVE_W * LIVE_H], LIVE_W, LIVE_H)
            };
            let _ = draw_r8_live_frame_parallel_rows(
                &dual_exec,
                fb_top,
                &BOARD_CAPS,
                disp_src,
                disp_w,
                disp_h,
                0..tall_vp_h,
                &tag_out,
                &snap,
            );
            if frame_idx <= 2 {
                let _ = draw_tall_telemetry_slice_in_band(
                    card1_buf,
                    TALL_SPLIT_Y,
                    &BOARD_CAPS,
                    &snap,
                    0xFF,
                );
                card1_next_slice = 4;
                card1_copy_mask = 0b11;
            } else if !step_rep.is_full_search && card1_next_slice < 4 {
                let _ = draw_tall_telemetry_slice_in_band(
                    card1_buf,
                    TALL_SPLIT_Y,
                    &BOARD_CAPS,
                    &snap,
                    card1_next_slice,
                );
                card1_next_slice += 1;
                if card1_next_slice == 4 {
                    card1_copy_mask = 0b11;
                }
            }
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
            spark_ring.push(work_us);
            let _ = core_load.record_core(0, work_us, frame_period_us);
            let _ = core_load.record_core(1, c1_busy_us, frame_period_us);
        }
        clear_vsync();
        wait_vsync();
        resync_dma_and_afifo_at_vsync(desc_heads[back_idx]);
        front_idx = back_idx;

        // On-demand `SNAP` / `STREAM ON` USB-serial frame emit (zero cost when idle).
        let now_stream = clock.now_us();
        if proto.should_emit_frame(now_stream) {
            if !has_px {
                downsample_r8_to_80x60(
                    &scene_buf[..LIVE_W * LIVE_H],
                    LIVE_W,
                    LIVE_H,
                    &mut stream_buf,
                );
            }
            let usb = USB_DEVICE::regs();
            emit_frame_r8_b64(&stream_buf, |s| {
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
        let elapsed_us = clock.now_us().saturating_sub(now) as u32;
        let pace_us = proto.pacing_delay_us(elapsed_us);
        if pace_us > 0 {
            delay.delay_us(pace_us);
        }

        if t_flush1.saturating_sub(last_log_us) >= 1_000_000 {
            last_log_us = t_flush1;
            log_seq = log_seq.wrapping_add(1);
            let sram_free_kb = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into()) / 1024;
            let psram_free_kb = esp_alloc::HEAP.free_caps(MemoryCapability::External.into()) / 1024;
            let tel = AtlasTelemetry {
                board: "esp32-s3-316",
                chip: "esp32s3",
                seq: log_seq,
                fps_x10: fps_meter.fps_x10(),
                avg_us: lat_hist.avg_us(),
                p50_us: lat_hist.p50_us(),
                p90_us: lat_hist.p90_us(),
                p99_us: lat_hist.p99_us(),
                max_us: lat_hist.max_us(),
                tags: step_rep.detected_count,
                heap_used_kb: esp_alloc::HEAP.used() / 1024,
                heap_free_kb: esp_alloc::HEAP.free() / 1024,
                sram_free_kb: Some(sram_free_kb),
                psram_free_kb: Some(psram_free_kb),
                temp_c_x10: (sensor_temp_c_x10 != DeviceStats::TEMP_NA)
                    .then_some(sensor_temp_c_x10),
                imu_roll_pitch_x10,
                uptime_s: (t_flush1.saturating_sub(boot_us) / 1_000_000) as u32,
                cam: None,
            };
            println!("{tel}");
        }
    }
}
