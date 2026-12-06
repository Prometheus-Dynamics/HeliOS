//! HeliOS on the Waveshare ESP32-S3-LCD-3.16 (SKU 31786): its pins, its memory and its drivers. The rest is
//! the HeliOS core (`helios_mcu::run`).
//!
//! Hardware:
//! - SoC: ESP32-S3, dual-core Xtensa LX7 @ 240 MHz (`src/dual_core.rs` runs Eidos's bands and the viewport's
//!   blit on both), 8 MB OPI PSRAM holding the two framebuffers, the scene and a 4 MiB heap beside the 248 KiB
//!   internal one
//! - Display: 320x820 ST7701S IPS, 3-wire 9-bit SPI init (`CS=GPIO0+GPIO42`, `SCK=GPIO2`, `SDA=GPIO1`,
//!   `RST=GPIO16`), then continuous 16-bit RGB565-LE DPI from PSRAM, double-buffered and swapped at vsync
//!   (`src/dpi_screen.rs`)
//! - Sensors on the shared I2C0 (`SCL=GPIO7`, `SDA=GPIO15`, 400 kHz): QMI8658 IMU (fused by
//!   `lemnos-driver-orientation`; it gives the board's temperature too, since esp-hal has no TSENS for the S3)
//!   and PCF85063 RTC (`0x51`)
//!
//! Vision runs a true `1280x720` scene with the coarse tracker.

#![no_std]
#![no_main]

extern crate alloc;

mod board;
mod dpi_screen;
mod dual_core;
mod pins;
mod st7701s;

use alloc::boxed::Box;
use core::cell::RefCell;

use eidos_aruco::dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5};
use embedded_hal_bus::i2c::RefCellDevice;
use esp_alloc::{HeapRegion, MemoryCapability};
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
    dma::DmaDescriptor,
    gpio::{Level, Output, OutputConfig},
    i2c::master::{Config as I2cConfig, I2c},
    lcd_cam::{
        LcdCam,
        lcd::{
            ClockMode, Phase, Polarity,
            dpi::{Config as DpiConfig, Dpi, Format as DpiFormat, FrameTiming},
        },
    },
    psram::{Psram, PsramConfig},
    time::Rate,
};
use helios_mcu::{
    Memory, Modules, Vision,
    dashboard::telemetry_band_bytes,
    esp::{EspClock, UsbSerialJtag},
    vision::{BenchSuiteSpec, LiveTagRunner},
};
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_pcf85063::{DateTime, Pcf85063};
use lemnos_driver_qmi8658::{ADDR_HIGH, ADDR_LOW, ImuConfig, Qmi8658};

use crate::board::{BOARD_CAPS, I2cBus, S316Board};
use crate::dpi_screen::{DpiScreen, NUM_DESCS};
use crate::dual_core::DualCoreExecutor;
use crate::pins::{
    FRAME_BYTES, H_BLANK_FRONT, H_TOTAL, HSYNC_PULSE_WIDTH, I2C_FREQ_KHZ, LCD_HEIGHT, LCD_PCLK_MHZ,
    LCD_WIDTH, V_BLANK_FRONT, V_TOTAL, VSYNC_PULSE_WIDTH,
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Internal SRAM heap: 184 KiB primary + 64 KiB bootloader-reclaimed `dram2_seg` (leaving ~37.6 KiB for
/// `.rwtext.hot` and ~75 KiB for Core 0's stack).
const SRAM_HEAP_PRIMARY_BYTES: usize = 184 * 1024;
const SRAM_HEAP_RECLAIMED_BYTES: usize = 64 * 1024;
const SRAM_HEAP_BYTES: usize = SRAM_HEAP_PRIMARY_BYTES + SRAM_HEAP_RECLAIMED_BYTES;
/// The heap in OPI PSRAM (4 MiB).
const PSRAM_HEAP_BYTES: usize = 4 * 1024 * 1024;
const PSRAM_TOTAL_KB: u32 = 8192;

/// The scene: the startup benchmarks' frames up to 1080p (`1920 * 1080 = 2,073,600 B`, a multiple of 64), then
/// the live 720p frame, the pipeline's buffers and the telemetry card's band.
const SCENE_BYTES: usize = 1920 * 1080;

/// Live moving-tag detection resolution: a true `1280x720` scene.
const LIVE_W: usize = 1280;
const LIVE_H: usize = 720;
const LIVE_CELL_PX: usize = 16;
const _: () = assert!(
    Memory::scene_bytes(LIVE_W, LIVE_H) + telemetry_band_bytes(&BOARD_CAPS) <= SCENE_BYTES
);

/// The static buffers carved out of PSRAM: two framebuffers and the scene (`3,123,200 B`; with the heap
/// `7,317,504 B` of the 8 MiB).
const PSRAM_STATIC_BYTES: usize = 2 * FRAME_BYTES + SCENE_BYTES;

/// The startup Stretch-Ladder; 720p and 1080p take the coarse search.
static BENCH: [BenchSuiteSpec; 4] = [
    BenchSuiteSpec {
        label: "480P TAG16H5",
        dict: &DICT_APRILTAG_16H5,
        ids: [0, 7],
        width: 640,
        height: 480,
        cell_px: 13,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "480P ARUCO4",
        dict: &DICT_4X4_50,
        ids: [0, 7],
        width: 640,
        height: 480,
        cell_px: 13,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "720P ARUCO4",
        dict: &DICT_4X4_50,
        ids: [0, 7],
        width: 1280,
        height: 720,
        cell_px: 20,
        coarse: true,
    },
    BenchSuiteSpec {
        label: "1080P ARUCO4",
        dict: &DICT_4X4_50,
        ids: [0, 7],
        width: 1920,
        height: 1080,
        cell_px: 30,
        coarse: true,
    },
];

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

/// Brings the QMI8658 up at 0x6B, else at 0x6A; `None` when neither answers.
fn init_imu<'b, 'd>(
    bus: &'b RefCell<I2c<'d, esp_hal::Blocking>>,
    delay: &mut Delay,
) -> Option<Qmi8658<I2cBus<'b, 'd>>> {
    let mut dev = Qmi8658::new(RefCellDevice::new(bus), ImuConfig::new(ADDR_HIGH)).ok()?;
    if dev.init(delay).is_ok() {
        return Some(dev);
    }
    let mut alt = Qmi8658::new(RefCellDevice::new(bus), ImuConfig::new(ADDR_LOW)).ok()?;
    alt.init(delay).is_ok().then_some(alt)
}

/// Proof 2 (opt-in `--features clip-replay`): unthrottled replay of real OV5647 BTC4X4 wall-tag clips on both
/// cores (no synthetic pixels). Gives the scene back.
#[cfg(feature = "clip-replay")]
fn run_clip_replay(exec: &DualCoreExecutor<'_>, scene: &'static mut [u8]) -> &'static mut [u8] {
    use helios_mcu::vision::run_btc4_clip_replay;
    const CLIP_QVGA: &[u8] =
        include_bytes!("../../fixtures/clips/ov5647_wall_qvga_btc4/frames.bin");
    const CLIP_480P: &[u8] =
        include_bytes!("../../fixtures/clips/ov5647_wall_480p_btc4/frames.bin");
    helios_mcu::log!("=== S3-3.16 PROOF 2: REAL OV5647 WALL-TAG BTC4 CLIP REPLAY (ZERO SYNTHETIC PIXELS) ===");
    let (b1, r_qvga) = run_btc4_clip_replay(
        &EspClock,
        exec,
        &DICT_APRILTAG_16H5,
        CLIP_QVGA,
        320,
        240,
        8,
        4,
        false,
        scene,
    );
    let scene = b1;
    helios_mcu::log!(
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
        &EspClock,
        exec,
        &DICT_APRILTAG_16H5,
        CLIP_480P,
        640,
        480,
        4,
        6,
        false,
        scene,
    );
    let scene = b2;
    helios_mcu::log!(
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
    scene
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    // The internal SRAM heap; the 4 MiB PSRAM heap is added once PSRAM is mapped.
    esp_alloc::heap_allocator!(size: SRAM_HEAP_PRIMARY_BYTES);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: SRAM_HEAP_RECLAIMED_BYTES);

    // The firmware slot's trial, first thing once the heap is up (helios_mcu::esp::boot reads the partition table
    // into it; before the heap it panicked at every boot, dev.1158): a slot that started its trial before and was
    // not confirmed goes back to the slot before it now; one starting its trial arms the watchdog.
    // The other core is parked while the flash is written.
    let flash = helios_mcu::esp::boot(helios_mcu::esp::FlashStorage::new(peripherals.FLASH).multicore_auto_park());

    let mut delay = Delay::new();
    helios_mcu::log!(
        "esp32-s3-lcd-3.16 boot ({}x{} ST7701S RGB565-LE @ {} MHz PCLK | 2C 240 MHz + 8 MB OPI PSRAM)",
        LCD_WIDTH, LCD_HEIGHT, LCD_PCLK_MHZ
    );

    // 1. Map the 8 MB octal PSRAM before Core 1 starts, and carve it from a 64-byte boundary into the two
    //    framebuffers, the scene and the heap.
    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    let base_addr = (psram_ptr as usize + 63) & !63;
    let align_pad = base_addr - (psram_ptr as usize);
    let min_needed = align_pad + PSRAM_STATIC_BYTES + PSRAM_HEAP_BYTES;
    assert!(
        psram_len >= min_needed,
        "8 MB OPI PSRAM required (got {psram_len} B, need {min_needed} B)"
    );
    // SAFETY: `psram` lives for the rest of `main` (which never returns); the slices are 64-byte aligned and
    // disjoint inside the mapped region.
    let psram_buf: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(base_addr as *mut u8, psram_len - align_pad) };
    let (fb_a, rest) = psram_buf.split_at_mut(FRAME_BYTES);
    let (fb_b, rest) = rest.split_at_mut(FRAME_BYTES);
    let (scene, rest) = rest.split_at_mut(SCENE_BYTES);
    let (psram_heap, _) = rest.split_at_mut(PSRAM_HEAP_BYTES);
    // SAFETY: `psram_heap` is a disjoint `'static` slice of mapped PSRAM.
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            psram_heap.as_mut_ptr(),
            psram_heap.len(),
            MemoryCapability::External.into(),
        ));
    }

    // 2. Core 1 (APP_CPU) takes half of each band run.
    let exec = DualCoreExecutor::start(peripherals.CPU_CTRL);
    helios_mcu::log!(
        "PSRAM mapped ({psram_len} B), heap free {} B, Core 1 online",
        esp_alloc::HEAP.free()
    );

    // 3. Backlight off (GPIO6 high: it is active low) until the dashboard's first paint.
    // Active low: off until the dashboard's first paint.
    let backlight = helios_mcu::esp::PwmBacklight::new(peripherals.LEDC, peripherals.GPIO6, true)
        .expect("the LEDC takes the backlight's timer and channel");

    // 4. The shared sensor bus: QMI8658 IMU and PCF85063 RTC.
    let i2c = I2c::new(
        peripherals.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(I2C_FREQ_KHZ)),
    )
    .expect("I2C0 config valid")
    .with_scl(peripherals.GPIO7)
    .with_sda(peripherals.GPIO15);
    let i2c_bus = RefCell::new(i2c);
    let mut imu = init_imu(&i2c_bus, &mut delay);
    match imu.as_mut() {
        Some(dev) => helios_mcu::log!(
            "QMI8658 ready @ 0x{:02x}: WHO_AM_I=0x{:02x} REV=0x{:02x}",
            dev.config().address,
            dev.who_am_i().unwrap_or(0),
            dev.revision_id().unwrap_or(0)
        ),
        None => helios_mcu::log!("WARNING: QMI8658 not found on I2C0 (SCL=GPIO7, SDA=GPIO15)"),
    }
    let rtc = {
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
                    helios_mcu::log!("Lemnos PCF85063 ready @ 0x51 (OS cleared, seeded 00:00:00)");
                } else {
                    helios_mcu::log!(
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
                    helios_mcu::log!("Lemnos PCF85063 ready @ 0x51 (BCD reset, seeded 00:00:00)");
                    Some(dev)
                } else {
                    helios_mcu::log!("WARNING: PCF85063 @ 0x51 set_time failed");
                    None
                }
            }
            Err(st) => {
                helios_mcu::log!(
                    "WARNING: PCF85063 not detected on I2C0 (SCL=GPIO7, SDA=GPIO15): {:?}",
                    st
                );
                None
            }
        }
    };

    // 5. One-time ST7701S 3-wire 9-bit SPI initialization (asserts both Rev1.1 GPIO0 & Rev1.0 GPIO42).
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
    helios_mcu::log!("ST7701S 3-wire 9-bit SPI init complete (CS GPIO0+GPIO42, RST GPIO16)");

#[cfg(feature = "clip-replay")]
    let scene = run_clip_replay(&exec, scene);

    // 6. The 16-bit RGB565 DPI on LCD_CAM, scanning the framebuffers from PSRAM.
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

    let descs = {
        static mut DESC_A: [DmaDescriptor; NUM_DESCS] = [DmaDescriptor::EMPTY; NUM_DESCS];
        static mut DESC_B: [DmaDescriptor; NUM_DESCS] = [DmaDescriptor::EMPTY; NUM_DESCS];
        // SAFETY: `main` runs once; exclusive `&'static mut` ownership of both descriptor rings.
        unsafe {
            [
                &mut *core::ptr::addr_of_mut!(DESC_A),
                &mut *core::ptr::addr_of_mut!(DESC_B),
            ]
        }
    };
    let screen = DpiScreen::start(dpi, [fb_a, fb_b], descs, backlight);

    // The settings a user chose, kept across a restart in the image's `nvs` partition.
    let (settings, slots) = helios_mcu::esp::board_flash(flash);
    let mut board = S316Board {
        screen,
        imu,
        fusion: ComplementaryFixed::default(),
        rtc,
        serial: UsbSerialJtag::new(EspClock),
        delay,
    };
    let vision = Vision {
        bench: &BENCH,
        runner: alloc_live_runner,
        live_w: LIVE_W,
        live_h: LIVE_H,
        camera: "virtual",
        stream_hz: (4, 5),
    };
    // The board's Orion link keeps the settings, whichever loop serves it.
    let mut link = helios_mcu::OrionLink::for_board(&mut board, settings);
    link.keep_slots_in(slots);
    helios_mcu::run(board, exec, Memory { scene }, Modules { vision }, link)
}
