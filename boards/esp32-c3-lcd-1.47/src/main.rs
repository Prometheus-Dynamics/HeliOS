//! Thin hardware BSP for Waveshare ESP32-C3-LCD-1.47 (SKU 34663) driving the unified
//! `lab-demo-common::{dashboard, vision}` firmware.
//!
//! Hardware verified from `coord/boards.md` and Waveshare schematic (`ESP32-C3-LCD-1.47.pdf`):
//! - MCU: ESP32-C3FH4 (160 MHz single-core RISC-V `riscv32imc`, 400 KiB SRAM, 4 MB Flash, no PSRAM)
//! - Display: 1.47" 172x320 ST7789T IPS over SPI2 (`SCLK=GPIO7`, `MOSI=GPIO5`, `MISO=GPIO6`,
//!   `DC=GPIO8`, 20 MHz, big-endian RGB565, `X_OFFSET=34, Y_OFFSET=0`, BGR + mirror-X)
//! - I2C0 (`SCL=GPIO3`, `SDA=GPIO4`, 100 kHz, shared via `embedded-hal-bus::i2c::RefCellDevice`):
//!   - `U7` CH32V003F4U6 IO expander (`0x24`): `LCD_CS=EXIO0`, `LCD_RST=EXIO1`, `SD_CS=EXIO2`,
//!     `LCD_BL` PWM reg `0x05`
//!   - `QMI8658` 6-axis IMU (`0x6B` / `0x6A`, `WHO_AM_I=0x05`) fused via Lemnos `ComplementaryFixed`
//! - Onboard SoC temperature sensor: ESP32-C3 `TSENS` (`esp_hal::tsens::TemperatureSensor`)
//! - User button: `BOOT` (`GPIO9`, active-low, resets rolling latency window & yaw)
//! - No onboard WS2812 RGB LED on schematic.

#![no_std]
#![no_main]

extern crate alloc;

mod ch32v003;
mod mcu_host;
mod pins;

use alloc::boxed::Box;
use core::cell::{RefCell, UnsafeCell};

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing, StrBuf,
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
use embedded_hal_bus::i2c::RefCellDevice;
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
    dma::{DmaDescriptor, DmaRxBuf, DmaTxBuf, aligned::DmaAlignedMut},
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    i2c::master::{Config as I2cConfig, I2c},
    peripherals::USB_DEVICE,
    ram,
    spi::{
        Mode,
        master::{Config as SpiConfig, Spi},
    },
    time::Rate,
    tsens::{Config as TsensConfig, TemperatureSensor},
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
    esp::{EspClock, SPI_DMA_DESCS, St7789DmaBlitter},
    vision::{
        BenchRow, BenchSuiteSpec, Btc4WireMeta, LiveStepReport, LiveTagRunner, UsbBtc4Receiver,
        decode_btc4_in_place, decode_btc4_in_place_and_rgb565_be, detect_r8_frame,
        fill_tag_observations, run_bench_suite,
    },
};
use styx_simd::mcu::{Blob, BlobConnectivity, r8_find_blobs};
use lemnos_contract_display::Display;
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_qmi8658::{ADDR_HIGH, ADDR_LOW, ImuConfig, Qmi8658};
use lemnos_driver_st7789::{ColorOrder, PanelConfig, Rotation, St7789};
use lemnos_hal::{CommandBus, SpiCommandBus};

use crate::{
    ch32v003::{Ch32v003Expander, scan_i2c_bus},
    mcu_host::{C3HeliosMcu, HmcuRxSplitter},
    pins::{
        EXIO_I2C_FREQ_KHZ, LCD_HEIGHT, LCD_SPI_FREQ_MHZ, LCD_WIDTH, LCD_X_OFFSET, LCD_Y_OFFSET,
    },
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Static RGB565-BE framebuffer: `172 * 320 * 2 = 110_080` bytes (`107.5 KiB`).
const FB_STRIDE: usize = (LCD_WIDTH as usize) * 2;
const FB_BYTES: usize = FB_STRIDE * (LCD_HEIGHT as usize);
/// Static reusable R8 scene buffer sized for the `320x240` QVGA Stretch-Ladder rung (`76_800` bytes = `75.0 KiB`).
const SCENE_MAX_BYTES: usize = 320 * 240;
/// Total static image buffers in main DRAM (`186_880` bytes = `182.5 KiB`).
const STATIC_SRAM_BYTES: usize = FB_BYTES + SCENE_MAX_BYTES;
/// 144 KiB (`147_456` bytes) total internal heap split across main DRAM (`80 KiB` = `81_920 B`) +
/// bootloader-reclaimed `dram2_seg` (`64 KiB` = `65_536 B` out of `66_320 B` available on ESP32-C3).
/// Main DRAM static + heap = `110_080 + 76_800 + 81_920 = 268_800 B` (`262.5 KiB` / `313 KiB`),
/// preserving `~47 KiB` free in main DRAM for stack + `.bss` + `.data` while eliminating live OOM!
const HEAP_DRAM_BYTES: usize = 80 * 1024;
const HEAP_RECLAIMED_BYTES: usize = 64 * 1024;
const HEAP_BYTES: usize = HEAP_DRAM_BYTES + HEAP_RECLAIMED_BYTES;

/// Live moving-tag detection resolution: true `320x240` (QVGA, 4x the pixels of 160x120!)
/// reusing the static `76.8 KiB` `SCENE_BUF` in internal SRAM (zero extra RAM) with band-sliced
/// discovery (`6` slices) and dirty-rect updates.
const LIVE_W: usize = 320;
const LIVE_H: usize = 240;
const LIVE_CELL_PX: usize = 10;
const TAG_IDS: [u32; 2] = [3, 17];

const CAPS: BoardCaps = BoardCaps {
    board_name: "ESP32-C3 1.47",
    chip_label: "160M 1C 400K",
    stream_label: "DET 320X240 QVGA",
    width: LCD_WIDTH as usize,
    height: LCD_HEIGHT as usize,
    order: PixelOrder::BigEndian,
    core_count: 1,
    sram_total_kb: 400,
    psram_total_kb: 0,
    target_budget_us: 50_000,
};

struct StaticBytes<const N: usize>(UnsafeCell<[u8; N]>);

// SAFETY: Accessed exclusively once from single-core `main()` at boot.
unsafe impl<const N: usize> Sync for StaticBytes<N> {}

static FB_MEM: StaticBytes<FB_BYTES> = StaticBytes(UnsafeCell::new([0u8; FB_BYTES]));
static SCENE_MEM: StaticBytes<SCENE_MAX_BYTES> =
    StaticBytes(UnsafeCell::new([0u8; SCENE_MAX_BYTES]));

fn heap_used_bytes() -> usize {
    esp_alloc::HEAP.used()
}

fn read_soc_temp_c_x10(tsens: Option<&TemperatureSensor<'_>>) -> i16 {
    let Some(ts) = tsens else {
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

fn fmt_signed_tenths(val_x10: i16) -> StrBuf<12> {
    let mut s = StrBuf::new();
    let _ = s.push_signed_tenths(i32::from(val_x10));
    s
}

fn fmt_temp_c(val_x10: i16) -> StrBuf<12> {
    let mut s = StrBuf::new();
    if val_x10 == DeviceStats::TEMP_NA {
        let _ = s.push_str("N/A");
    } else {
        let _ = s.push_signed_tenths(i32::from(val_x10));
        let _ = s.push_byte(b'C');
    }
    s
}

/// Borrowed no-CS `SpiDevice` adapter (EXIO0 holds `LCD_CS` LOW) for one-time `St7789::init` so
/// `SpiDma` and `DC` remain owned for zero-copy Hardware SPI2 GDMA overlapped viewport transfers!
struct BorrowedNoCsSpiDev<'a, S>(&'a mut S);

impl<S: SpiBus<u8>> embedded_hal::spi::ErrorType for BorrowedNoCsSpiDev<'_, S> {
    type Error = S::Error;
}

impl<S: SpiBus<u8>> SpiDevice for BorrowedNoCsSpiDev<'_, S> {
    fn transaction(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        for op in operations {
            match op {
                Operation::Read(buf) => self.0.read(buf)?,
                Operation::Write(buf) => self.0.write(buf)?,
                Operation::Transfer(read, write) => self.0.transfer(read, write)?,
                Operation::TransferInPlace(buf) => self.0.transfer_in_place(buf)?,
                Operation::DelayNs(_) => {}
            }
        }
        self.0.flush()
    }
}

/// One-time boot-init `CommandBus` wrapper that pulses CH32V003 `EXIO_LCD_CS` (`HIGH -> LOW`)
/// before every init command so the ST7789T 8-bit serial shift state machine resynchronizes
/// cleanly even when the shared SPI2 bus has no hardware CS pin.
///
/// After `St7789::init_with_setup` completes, `into_inner()` hands back the bare hardware
/// `SpiCommandBus` with `EXIO_LCD_CS` held LOW for zero-overhead 20 MHz SPI2 pixel streaming.
struct ExioFramedInitBus<'a, B, I2C> {
    inner: B,
    expander: Option<&'a mut Ch32v003Expander<I2C>>,
}

impl<B, I2C> CommandBus for ExioFramedInitBus<'_, B, I2C>
where
    B: CommandBus,
    I2C: embedded_hal::i2c::I2c,
{
    type Error = B::Error;

    fn write_command(&mut self, command: u8, params: &[u8]) -> Result<(), Self::Error> {
        if let Some(exp) = self.expander.as_deref_mut() {
            let mut d = Delay::new();
            let _ = exp.set_lcd_cs(true, &mut d);
            let _ = exp.set_lcd_cs(false, &mut d);
        }
        self.inner.write_command(command, params)
    }

    fn write_data(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        self.inner.write_data(data)
    }
}

/// Writes the Waveshare `Vernon_ST7789T.c` pre-`DISPON` porch, gate, VCOM, LCM, power, and
/// gamma registers via `St7789::init_with_setup`.
///
/// Uses `RAMCTRL` (`0xB0`) `[0x00, 0xE0]` (preserving Waveshare's `0xE8` `bit4=0` setting while
/// clearing `ENDIAN` bit 3 for MSB-first `Rgb565Be` matching Lemnos/Styx).
///
/// Sources:
/// - `waveshareteam/ESP32-C3-LCD-1.47` ->
///   `example/ESP-IDF/components/LCD_Driver/Vernon_ST7789T/Vernon_ST7789T.c`
/// - `waveshareteam/ESP32-C3-LCD-1.47` ->
///   `example/Arduino/libraries/ESP32_C3_LCD_1in47/ESP32_C3_LCD_1in47.cpp`
fn waveshare_st7789t_setup<B: CommandBus>(bus: &mut B) -> Result<(), B::Error> {
    bus.write_command(0xB0, &[0x00, 0xE0])?; // RAMCTRL: MSB-first Rgb565Be, bit4=0
    bus.write_command(0xB2, &[0x0C, 0x0C, 0x00, 0x33, 0x33])?; // PORCTRL
    bus.write_command(0xB7, &[0x75])?; // GCTRL (Vgh=13.65V, Vgl=-10.43V)
    bus.write_command(0xBB, &[0x1A])?; // VCOMS (1.175V)
    bus.write_command(0xC0, &[0x80])?; // LCMCTRL (per Vernon_ST7789T.c)
    bus.write_command(0xC2, &[0x01, 0xFF])?; // VDVVRHEN
    bus.write_command(0xC3, &[0x13])?; // VRHS
    bus.write_command(0xC4, &[0x20])?; // VDVS
    bus.write_command(0xC6, &[0x0F])?; // FRCTRL2 (60 Hz)
    bus.write_command(0xD0, &[0xA4, 0xA1])?; // PWCTRL1
    bus.write_command(
        0xE0, // PVGAMCTRL
        &[
            0xD0, 0x0D, 0x14, 0x0D, 0x0D, 0x09, 0x38, 0x44, 0x4E, 0x3A, 0x17, 0x18, 0x2F, 0x30,
        ],
    )?;
    bus.write_command(
        0xE1, // NVGAMCTRL
        &[
            0xD0, 0x09, 0x0F, 0x08, 0x07, 0x14, 0x37, 0x44, 0x4D, 0x38, 0x15, 0x16, 0x2C, 0x2E,
        ],
    )?;
    Ok(())
}

#[inline(never)]
fn alloc_live_runner() -> Box<LiveTagRunner> {
    Box::new(
        LiveTagRunner::new(
            &DICT_APRILTAG_16H5,
            LIVE_W,
            LIVE_H,
            LIVE_CELL_PX,
            TAG_IDS,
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
    for (slot, spec) in rows.iter_mut().zip(specs.into_iter()) {
        let (buf_back, row) = run_bench_suite(clock, exec, spec, scene_buf, heap_used_bytes);
        scene_buf = buf_back;
        println!("{row}");
        *slot = row;
    }
    (scene_buf, rows)
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    // 96 KiB internal SRAM heap (32 KiB main DRAM + 64 KiB bootloader-reclaimed `dram2_seg`).
    esp_alloc::heap_allocator!(size: HEAP_DRAM_BYTES);
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: HEAP_RECLAIMED_BYTES);

    // SAFETY: `main` executes once on single-core ESP32-C3; no aliasing references exist.
    let fb: &'static mut [u8] = unsafe { &mut *FB_MEM.0.get() };
    let scene_buf: &'static mut [u8] = unsafe { &mut *SCENE_MEM.0.get() };

    println!(
        "esp32-c3-lcd-1.47 unified dashboard boot: {}x{} @ {} MHz SPI | SRAM static={}B (FB={}B R8={}B) + heap={}B ({}K DRAM + {}K reclaimed)",
        LCD_WIDTH,
        LCD_HEIGHT,
        LCD_SPI_FREQ_MHZ,
        STATIC_SRAM_BYTES,
        FB_BYTES,
        SCENE_MAX_BYTES,
        HEAP_BYTES,
        HEAP_DRAM_BYTES / 1024,
        HEAP_RECLAIMED_BYTES / 1024,
    );

    let clock = EspClock;
    let mut delay = Delay::new();

    // 1. Onboard ESP32-C3 die temperature sensor (`TSENS`).
    let tsens = TemperatureSensor::new(peripherals.TSENS, TsensConfig::default()).ok();

    // 2. Shared I2C0 (`SCL=GPIO3`, `SDA=GPIO4`, 100 kHz): CH32V003 IO expander (`0x24`) +
    //    QMI8658 6-axis IMU (`0x6B` fallback `0x6A`).
    let mut i2c_raw = I2c::new(
        peripherals.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(EXIO_I2C_FREQ_KHZ)),
    )
    .expect("I2C0 config valid")
    .with_scl(peripherals.GPIO3)
    .with_sda(peripherals.GPIO4);

    let exio_present = scan_i2c_bus(&mut i2c_raw, &mut delay);
    let i2c_bus = RefCell::new(i2c_raw);

    let mut expander = if exio_present {
        let mut exp = Ch32v003Expander::init(RefCellDevice::new(&i2c_bus), &mut delay)
            .expect("CH32V003 EXIO (0x24) init failed");
        exp.reset_lcd(&mut delay)
            .expect("CH32V003 reset_lcd failed");
        Some(exp)
    } else {
        println!("WARNING: CH32V003 (0x24) did NOT ACK on I2C0! Skipping EXIO init.");
        None
    };

    let mut imu = match Qmi8658::new(RefCellDevice::new(&i2c_bus), ImuConfig::new(ADDR_HIGH)) {
        Ok(mut dev) => {
            if dev.init(&mut delay).is_ok() {
                Some(dev)
            } else {
                let mut alt = Qmi8658::new(dev.release(), ImuConfig::new(ADDR_LOW))
                    .expect("QMI8658 0x6A config valid");
                if alt.init(&mut delay).is_ok() {
                    Some(alt)
                } else {
                    None
                }
            }
        }
        Err(_) => None,
    };

    let mut attitude = ComplementaryFixed::default();
    let mut last_imu_us = clock.now_us();
    let mut imu_roll_pitch_x10: Option<(i16, i16)> = None;
    let mut sensor_temp_c_x10: i16 = DeviceStats::TEMP_NA;

    if let Some(ref mut dev) = imu {
        let who = dev.who_am_i().unwrap_or(0);
        let rev = dev.revision_id().unwrap_or(0);
        // Wait for first 250 Hz conversion after soft reset + enable.
        delay.delay_ms(50);
        if let Ok(sample) = dev.read_fixed() {
            let att = attitude.update(sample.accel_mg, sample.gyro_mdps, 0);
            imu_roll_pitch_x10 = Some((att.roll_deg_x10, att.pitch_deg_x10));
            sensor_temp_c_x10 = sample.temp_c_x10;
            last_imu_us = clock.now_us();
            println!(
                "Lemnos QMI8658 ready @ 0x{:02x}: WHO_AM_I=0x{:02x} REV=0x{:02x} | accel_mg={:?} roll={} pitch={} temp={}C",
                dev.config().address,
                who,
                rev,
                sample.accel_mg,
                fmt_signed_tenths(att.roll_deg_x10).as_str(),
                fmt_signed_tenths(att.pitch_deg_x10).as_str(),
                fmt_signed_tenths(sample.temp_c_x10).as_str(),
            );
        } else {
            println!(
                "Lemnos QMI8658 ready @ 0x{:02x}: WHO_AM_I=0x{:02x} REV=0x{:02x}",
                dev.config().address,
                who,
                rev
            );
        }
    } else {
        println!("INFO: QMI8658 not detected on I2C0 (GPIO3/4)");
    }

    // 3. Direct GPIOs (`LCD_DC=GPIO8`, `BOOT=GPIO9`) + hardware SPI2 GDMA (`SCLK=GPIO7`,
    //    `MOSI=GPIO5`, `MISO=GPIO6`) initialized while `EXIO_LCD_CS` stays HIGH.
    let mut lcd_dc = Output::new(peripherals.GPIO8, Level::High, OutputConfig::default());
    let boot_btn = Input::new(
        peripherals.GPIO9,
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
    .with_mosi(peripherals.GPIO5)
    .with_miso(peripherals.GPIO6);

    if let Some(ref mut exp) = expander {
        exp.select_lcd(&mut delay)
            .expect("CH32V003 select_lcd failed");
    }

    // 4. Match Waveshare C3 ST7789.c (BGR + mirror X=true, Y=false -> MADCTL=0x48) using
    //    Lemnos `St7789::init_with_setup` (`skip_swreset = true`) with EXIO_LCD_CS framed
    //    HIGH->LOW around each init command, then hand owned `SpiDma` to `St7789DmaBlitter`!
    let panel_cfg = PanelConfig::new(LCD_WIDTH, LCD_HEIGHT)
        .with_offset(LCD_X_OFFSET, LCD_Y_OFFSET)
        .with_color_order(ColorOrder::Bgr)
        .with_invert(true)
        .with_mirror(true, false)
        .with_rotation(Rotation::Deg0);

    {
        let spi_dev = BorrowedNoCsSpiDev(&mut spi);
        let raw_bus = SpiCommandBus::new(spi_dev, &mut lcd_dc);
        let init_bus = ExioFramedInitBus {
            inner: raw_bus,
            expander: expander.as_mut(),
        };
        let mut init_display =
            St7789::new(init_bus, panel_cfg).expect("ST7789 panel config invalid");
        init_display
            .init_with_setup(&mut delay, true, waveshare_st7789t_setup)
            .expect("Lemnos ST7789T init_with_setup failed");
        let info = init_display.info().expect("Display::info failed");
        println!(
            "Lemnos ST7789T ready ({}x{}, {:?}, MADCTL={:#04x}) | SPI2 GDMA overlap @ {} MHz",
            info.width,
            info.height,
            info.format,
            panel_cfg.madctl(),
            LCD_SPI_FREQ_MHZ,
        );
    }

    if let Some(ref mut exp) = expander {
        exp.set_lcd_cs(true, &mut delay)
            .expect("CH32V003 LCD_CS high failed");
        exp.set_lcd_cs(false, &mut delay)
            .expect("CH32V003 LCD_CS low failed");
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
        None,
        lcd_dc,
        spi_descs,
        LCD_WIDTH,
        LCD_HEIGHT,
        LCD_X_OFFSET,
        LCD_Y_OFFSET,
    );

    let init_soc_temp = read_soc_temp_c_x10(tsens.as_ref());
    if init_soc_temp != DeviceStats::TEMP_NA {
        println!(
            "ESP32-C3 TSENS ready: {}C",
            fmt_signed_tenths(init_soc_temp).as_str()
        );
    }

    // 5. Startup Eidos Stretch-Ladder benchmark (dead-stripping all dicts except AprilTag16h5).
    let exec = InlineExecutor;
    let bench_specs = [
        BenchSuiteSpec {
            label: "160P 16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: TAG_IDS,
            width: 160,
            height: 120,
            cell_px: 5,
        },
        BenchSuiteSpec {
            label: "180P 16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: TAG_IDS,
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

    let (scene_buf, bench_rows) = run_startup_benches(&clock, &exec, bench_specs, scene_buf);

    // 6. Paint static dashboard chrome + verified Stretch-Ladder card once into `fb`.
    draw_chrome(fb, &CAPS, &bench_rows);

    // Allocate heap-boxed runtime state (`LiveTagRunner`, `TrackedTagOutput`, `C3HeliosMcu`,
    // `HmcuRxSplitter`) in `main()`'s tiny `~784 B` stack frame BEFORE entering the live loop so
    // `McuEngine::new` + `TrackedTagDetector::new` never stack-collide with live-loop locals!
    #[inline(never)]
    fn alloc_hmcu_rx() -> Box<HmcuRxSplitter> {
        Box::new(HmcuRxSplitter::new())
    }
    let live: Option<Box<LiveTagRunner>> = Some(alloc_live_runner());
    let out = alloc_tag_out();
    let mcu = C3HeliosMcu::new(
        "9C:CC:01:D7:D8:B4",
        LIVE_W as u16,
        LIVE_H as u16,
        imu.is_some(),
    );
    let hmcu_rx = alloc_hmcu_rx();
    let (ui_files, ui_bytes) = C3HeliosMcu::ui_bundle_info();
    println!(
        "HeliOS-MCU ON-CHIP ONLINE [PASS]: bundled-ui-core={} files ({} B in Flash), HMCU v1 USB-Serial-JTAG ready (heap={}B/{}B)",
        ui_files,
        ui_bytes,
        esp_alloc::HEAP.used(),
        HEAP_BYTES
    );

    // Isolate the entire live-loop stack frame (`~6 KiB` of histograms, HUD buffers, and MCU
    // temps) behind a `#[inline(never)]` barrier so startup benches and heap-box constructors
    // run with a tiny `main()` stack frame on the 400 KiB zero-PSRAM SRAM stack.
    #[inline(never)]
    fn run_live_noinline<F>(
        scene_buf: &'static mut [u8],
        live: Option<Box<LiveTagRunner>>,
        out: Box<TrackedTagOutput>,
        mcu: Box<C3HeliosMcu>,
        hmcu_rx: Box<HmcuRxSplitter>,
        f: F,
    ) -> !
    where
        F: FnOnce(
            &'static mut [u8],
            Option<Box<LiveTagRunner>>,
            Box<TrackedTagOutput>,
            Box<C3HeliosMcu>,
            Box<HmcuRxSplitter>,
        ),
    {
        f(scene_buf, live, out, mcu, hmcu_rx);
        loop {}
    }
    run_live_noinline(
        scene_buf,
        live,
        out,
        mcu,
        hmcu_rx,
        |mut scene_buf, mut live, mut out, mut mcu, mut hmcu_rx| {
    // 7. Live moving-tag Eidos runner + Proof 3 live USB BTC4 camera RX (zero PSRAM!) + Daedalus.
    // Reuses `scene_buf` (76,800 B = 320x240 R8) for decoded live P4 frames, keeps the two
    // trackers mutually exclusive and boxed on the SRAM heap, and reuses the last 19,200 B of
    // `scene_buf` for incoming BTC4 wire frames.
    const BTC4_TAIL_OFF: usize = 320 * 240 * 3 / 4; // 57,600 (last 19,200 B of `scene_buf`!)
    let mut usb_rx = UsbBtc4Receiver::new();
    let mut live_rx_tracker: Option<Box<TrackedTagDetector>> = None;
    let mut live_rx_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut last_live_rx_us: u64 = 0;

    let mut fps_meter = FpsMeter::with_ema_shift(2);
    let mut hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut det_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut core_load = CoreLoadTracker::<1>::with_ema_shift(2);
    let mut spark_ring = SampleRing::<u32, 48>::new();

    let boot_us = clock.now_us();
    let mut last_frame_end_us = boot_us;
    let mut last_ui_us = 0u32;
    let mut last_blit_us = 0u32;
    let mut frame_count = 0u32;
    let mut prof_heap_f200: usize = 0;
    let mut prev_boot_pressed = boot_btn.is_low();

    fn poll_usb_jtag(
        clock: &EspClock,
        rx: &mut UsbBtc4Receiver,
        payload_buf: &mut [u8],
        hmcu_rx: &mut HmcuRxSplitter,
        mcu: &mut C3HeliosMcu,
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
        // Proof 3 + HeliOS-MCU: Poll USB-Serial-JTAG (`ep1`) once frame 1 has painted chrome &
        // turned backlight ON for BOTH `HMCU` v1 HTTP/WS requests and live P4 `BTC4` camera RX.
        if frame_count >= 1
            && let Some(meta) = poll_usb_jtag(
                &clock,
                &mut usb_rx,
                &mut scene_buf[BTC4_TAIL_OFF..],
                &mut hmcu_rx,
                &mut mcu,
            )
        {
            let rx_now = clock.now_us();
            last_live_rx_us = rx_now;
            let period_us = rx_now.saturating_sub(last_frame_end_us).max(1) as u32;
            frame_count = frame_count.wrapping_add(1);

            let w = usize::from(meta.width);
            let h = usize::from(meta.height);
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
            live = None;
            let tracker_ref = live_rx_tracker.get_or_insert_with(alloc_live_rx_tracker);
            let (buf_back, rx_rep) = detect_r8_frame(
                &clock,
                &exec,
                tracker_ref,
                w,
                h,
                decode_us,
                scene_buf,
                &mut out,
            );
            scene_buf = buf_back;

            let _ = live_rx_hist.record(rx_rep.detect_us);
            let soc_temp_c_x10 = read_soc_temp_c_x10(tsens.as_ref());
            let _ = fps_meter.tick_period(period_us);
            spark_ring.push(rx_rep.detect_us);
            let c0_active_us = rx_rep
                .decode_us
                .saturating_add(rx_rep.detect_us)
                .saturating_add(last_ui_us)
                .saturating_add(last_blit_us);
            let _ = core_load.record_core(0, c0_active_us, period_us);
            hist.record(c0_active_us);

            let mut spark_buf = [0u32; 48];
            let spark_len = spark_ring.copy_ordered_into(&mut spark_buf);
            let spark_max_us = spark_ring
                .min_max()
                .map_or(CAPS.target_budget_us, |(_, hi)| {
                    hi.max(CAPS.target_budget_us)
                });
            let sram_used_kb = ((STATIC_SRAM_BYTES + esp_alloc::HEAP.used()) / 1024) as u32;
            let stages = [
                StageBar {
                    label: "DET",
                    us: rx_rep.detect_us,
                },
                StageBar {
                    label: "DEC",
                    us: rx_rep.decode_us.saturating_add(last_ui_us),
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
                fps_x10: fps_meter.fps_x10(),
                avg_us: live_rx_hist.avg_us(),
                p50_us: live_rx_hist.p50_us(),
                p90_us: live_rx_hist.p90_us(),
                p99_us: live_rx_hist.p99_us(),
                max_us: live_rx_hist.max_us(),
                core_permille: [core_load.core_permille(0).unwrap_or(0), 0],
                soc_temp_c_x10,
                sensor_temp_c_x10,
                sram_used_kb,
                psram_used_kb: 0,
                stages: &stages,
                spark_samples: &spark_buf[..spark_len],
                spark_max_us,
                detected_count: rx_rep.detected_count,
                detected_ids: ids4,
                is_full_search: rx_rep.is_full_search,
                uptime_s: (rx_now.saturating_sub(boot_us) / 1_000_000) as u32,
                frame_count: usb_rx.frames_ok,
                drop_count: usb_rx.crc_errors,
                imu_roll_pitch_x10,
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
            let ui_t0 = clock.now_us();
            blitter.wait_pending();
            let (dirty_y0, dirty_y1) = if let Some((dst_x, dst_y)) = used_fused_btc4 {
                draw_viewport_overlays_in_rect(fb, &CAPS, dst_x, dst_y, w, h, w, h, &out)
            } else {
                draw_r8_live_frame(fb, &CAPS, &scene_buf[..w * h], w, h, &out, &snap)
            };
            let (sy0, sy1) = draw_compact_telemetry_slice(fb, &CAPS, &snap, rx_slice);
            let blit_t0 = clock.now_us();
            last_ui_us = blit_t0.saturating_sub(ui_t0) as u32;
            if sy1 > sy0 {
                blitter.blit_rows_sync(fb, sy0, sy1);
            }
            if dirty_y1 > dirty_y0 {
                blitter.start_rows_async(fb, dirty_y0, dirty_y1);
            }
            let frame_end_us = clock.now_us();
            last_blit_us = frame_end_us.saturating_sub(blit_t0) as u32;
            last_frame_end_us = frame_end_us;

            let mut obs = [TagObservation::default(); 8];
            let obs_n = fill_tag_observations(&out, &mut obs);
            mcu.update_telemetry(
                SystemMetrics {
                    at_ms: rx_now / 1000,
                    uptime_s: (rx_now.saturating_sub(boot_us) / 1_000_000) as u32,
                    core_permille: [core_load.core_permille(0).unwrap_or(0), 0],
                    core_count: 1,
                    sram_total_bytes: CAPS.sram_total_kb * 1024,
                    sram_used_bytes: sram_used_kb * 1024,
                    psram_total_bytes: 0,
                    psram_used_bytes: 0,
                    temp_c_x10: (soc_temp_c_x10 != DeviceStats::TEMP_NA).then_some(soc_temp_c_x10),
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
            if clock.now_us().saturating_sub(last_live_rx_us) < 12_000_000 {
                continue;
            }
            live_rx_tracker = None;
            last_live_rx_us = 0;
        }

        let frame_t0 = clock.now_us();
        frame_count = frame_count.wrapping_add(1);

        // BOOT button (`GPIO9`, active-low): reset rolling latency window + yaw zero.
        let boot_pressed = boot_btn.is_low();
        if boot_pressed && !prev_boot_pressed {
            hist.reset();
            attitude.set_yaw_deg_x10(0);
            println!("BOOT pressed: reset rolling latency window + IMU yaw");
        }
        prev_boot_pressed = boot_pressed;

        // Read live QMI8658 fixed-point IMU burst + update complementary attitude filter.
        let mut imu_yaw_x10: Option<i16> = None;
        if let Some(ref mut dev) = imu
            && let Ok(sample) = dev.read_fixed()
        {
            let now_imu = clock.now_us();
            let dt_us = now_imu.saturating_sub(last_imu_us).min(500_000) as u32;
            last_imu_us = now_imu;
            let att = attitude.update(sample.accel_mg, sample.gyro_mdps, dt_us);
            imu_roll_pitch_x10 = Some((att.roll_deg_x10, att.pitch_deg_x10));
            imu_yaw_x10 = Some(att.yaw_deg_x10);
            sensor_temp_c_x10 = sample.temp_c_x10;
        }

        let soc_temp_c_x10 = read_soc_temp_c_x10(tsens.as_ref());

        if mcu.engine.take_graph_dirty() {
            active_plan = mcu.engine.active_graph_plan();
            if !matches!(active_plan.workload, VisionWorkload::AprilTag | VisionWorkload::Aruco)
                || !active_plan.enabled
            {
                out.validated.kept.items.clear();
                out.refined.items.clear();
            }
        }

        // Step live 320x240 active Dynamic Vision Graph workload (zero extra SRAM!).
        let active_live = live.get_or_insert_with(alloc_live_runner);
        let step_rep = if !active_plan.enabled || active_plan.workload == VisionWorkload::Passthrough
        {
            out.validated.kept.items.clear();
            out.refined.items.clear();
            active_blob_count = 0;
            let render_us = active_live.step_scene_only(&clock, scene_buf);
            LiveStepReport {
                render_us,
                detect_us: 0,
                is_full_search: false,
                detected_count: 0,
                detected_ids: [0; 4],
            }
        } else if active_plan.workload == VisionWorkload::ColorBlobs {
            out.validated.kept.items.clear();
            out.refined.items.clear();
            let render_us = active_live.step_scene_only(&clock, scene_buf);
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
            out.validated.kept.items.clear();
            out.refined.items.clear();
            active_blob_count = 0;
            let render_us = active_live.step_scene_only(&clock, scene_buf);
            LiveStepReport {
                render_us,
                detect_us: 0,
                is_full_search: false,
                detected_count: 0,
                detected_ids: [0; 4],
            }
        } else {
            active_blob_count = 0;
            let (buf_back, rep) = active_live.step(&clock, &exec, scene_buf, &mut out);
            scene_buf = buf_back;
            rep
        };

        // Compact row 7 (`psram_total_kb == 0`): show QMI8658 die temp + yaw (or chip label).
        let mut extra_buf = StrBuf::<24>::new();
        if sensor_temp_c_x10 != DeviceStats::TEMP_NA {
            let _ = extra_buf.push_str("IMU:");
            let _ = extra_buf.push_signed_tenths(i32::from(sensor_temp_c_x10));
            let _ = extra_buf.push_byte(b'C');
            if let Some(yaw) = imu_yaw_x10 {
                let _ = extra_buf.push_str(" Y:");
                let _ = extra_buf.push_i32(i32::from(yaw) / 10);
            }
        } else {
            let _ = extra_buf.push_str(CAPS.chip_label);
        }

        let stages = [
            StageBar {
                label: "DET",
                us: step_rep.detect_us,
            },
            StageBar {
                label: "RND",
                us: step_rep.render_us.saturating_add(last_ui_us),
            },
            StageBar {
                label: "BLT",
                us: last_blit_us,
            },
        ];

        let mut spark_buf = [0u32; 48];
        let spark_len = spark_ring.copy_ordered_into(&mut spark_buf);
        let spark_max_us = spark_ring
            .min_max()
            .map_or(CAPS.target_budget_us, |(_, hi)| {
                hi.max(CAPS.target_budget_us)
            });

        let sram_used_kb = ((STATIC_SRAM_BYTES + esp_alloc::HEAP.used()) / 1024) as u32;
        let uptime_s = (frame_t0.saturating_sub(boot_us) / 1_000_000) as u32;
        let slice_now = if frame_count == 1 {
            Some(0xFFu8)
        } else if !step_rep.is_full_search {
            let s = tel_slice;
            tel_slice = (tel_slice + 1) & 3;
            Some(s)
        } else {
            None
        };

        let snap = DashboardSnapshot {
            fps_x10: fps_meter.fps_x10(),
            avg_us: hist.avg_us(),
            p50_us: hist.p50_us(),
            p90_us: hist.p90_us(),
            p99_us: hist.p99_us(),
            max_us: hist.max_us(),
            core_permille: [core_load.core_permille(0).unwrap_or(0), 0],
            soc_temp_c_x10,
            sensor_temp_c_x10,
            sram_used_kb,
            psram_used_kb: 0,
            stages: &stages,
            spark_samples: &spark_buf[..spark_len],
            spark_max_us,
            detected_count: step_rep.detected_count,
            detected_ids: step_rep.detected_ids,
            is_full_search: step_rep.is_full_search,
            uptime_s,
            frame_count,
            drop_count: 0,
            imu_roll_pitch_x10,
            rtc_hms: None,
            extra_line: Some(extra_buf.as_str()),
            redraw_telemetry: false,
        };

        let ui_t0 = clock.now_us();
        // Wait for Frame N-1's overlapped Hardware SPI2 GDMA viewport transfer (~0 us wait,
        // since it ran 100% in parallel with IMU read + `active_live.step(scene_buf)` above!).
        blitter.wait_pending();
        let (dirty_y0, dirty_y1) = if active_plan.enabled
            && active_plan.workload == VisionWorkload::SobelEdges
        {
            draw_sobel_edges_streaming_in_viewport(
                fb,
                &CAPS,
                &scene_buf[..LIVE_W * LIVE_H],
                LIVE_W,
                LIVE_H,
                active_plan.edge_thresh,
            )
        } else {
            let d = draw_r8_live_frame(
                fb,
                &CAPS,
                &scene_buf[..LIVE_W * LIVE_H],
                LIVE_W,
                LIVE_H,
                &out,
                &snap,
            );
            if active_plan.enabled
                && active_plan.workload == VisionWorkload::ColorBlobs
                && active_plan.overlay_hud
                && active_blob_count > 0
            {
                let _ = draw_blob_overlays_clipped(
                    fb,
                    &CAPS,
                    &active_blobs[..active_blob_count],
                    LIVE_W,
                    LIVE_H,
                    0,
                    90,
                );
            }
            d
        };
        let tel_dirty = slice_now.map(|si| draw_compact_telemetry_slice(fb, &CAPS, &snap, si));
        let blit_t0 = clock.now_us();
        last_ui_us = blit_t0.saturating_sub(ui_t0) as u32;

        if frame_count == 1 {
            // Paint entire dashboard (chrome + ladder + first live frame) before backlight ON.
            blitter.blit_rows_sync(fb, 0, LCD_HEIGHT as usize);
        } else {
            if let Some((sy0, sy1)) = tel_dirty
                && sy1 > sy0
            {
                blitter.blit_rows_sync(fb, sy0, sy1);
            }
            if dirty_y1 > dirty_y0 {
                // Non-blocking Hardware SPI2 GDMA viewport transfer (`30,960 B`, 0 B extra RAM!)
                // overlapped with Frame N+1's IMU + Eidos `live.step(scene_buf)`!
                blitter.start_rows_async(fb, dirty_y0, dirty_y1);
            }
        }

        let frame_end_us = clock.now_us();
        last_blit_us = frame_end_us.saturating_sub(blit_t0) as u32;

        let active_us = frame_end_us.saturating_sub(frame_t0) as u32;
        let period_us = frame_end_us
            .saturating_sub(last_frame_end_us)
            .max(u64::from(active_us)) as u32;
        last_frame_end_us = frame_end_us;

        fps_meter.tick_period(period_us);
        hist.record(active_us);
        det_hist.record(step_rep.detect_us);
        core_load.record_core(0, active_us, period_us);
        spark_ring.push(active_us);

        let mut obs = [TagObservation::default(); 8];
        let obs_n = fill_tag_observations(&out, &mut obs);
        mcu.update_telemetry(
            SystemMetrics {
                at_ms: frame_end_us / 1000,
                uptime_s,
                core_permille: [core_load.core_permille(0).unwrap_or(0), 0],
                core_count: 1,
                sram_total_bytes: CAPS.sram_total_kb * 1024,
                sram_used_bytes: sram_used_kb * 1024,
                psram_total_bytes: 0,
                psram_used_bytes: 0,
                temp_c_x10: (soc_temp_c_x10 != DeviceStats::TEMP_NA).then_some(soc_temp_c_x10),
                orion_peers_ready: 1,
                orion_revision: 1,
            },
            frame_end_us.saturating_mul(1000),
            PipelineLatency {
                fps_x10: fps_meter.fps_x10(),
                det_avg_us: det_hist.avg_us(),
                det_p50_us: det_hist.p50_us(),
                det_p90_us: det_hist.p90_us(),
                det_p99_us: det_hist.p99_us(),
                det_max_us: det_hist.max_us(),
                loop_avg_us: hist.avg_us(),
                isp_us: step_rep.render_us,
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

        if frame_count == 1 {
            if let Some(ref mut exp) = expander {
                exp.set_backlight(220, &mut delay)
                    .expect("CH32V003 backlight PWM write failed");
                println!("CH32V003 register readback after init + initial draw + PWM=220:");
                exp.dump_regs(&mut delay);
                println!("Backlight ON (CH32V003 PWM=220). Live dashboard active.");
            }
            last_frame_end_us = clock.now_us();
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
                fps_meter.fps_x10() / 10,
                fps_meter.fps_x10() % 10,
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
            let (r_str, p_str) = match imu_roll_pitch_x10 {
                Some((r, p)) => (fmt_signed_tenths(r), fmt_signed_tenths(p)),
                None => (StrBuf::new(), StrBuf::new()),
            };
            println!(
                "heartbeat: f={} fps={}.{} avg={}.{}ms p50={}ms p90={}ms p99={}ms max={}.{}ms det={}us blt={}us c0={}% soc={} imu={} rp=({},{}) tags={} sram={}K heap={}B",
                frame_count,
                fps_meter.fps_x10() / 10,
                fps_meter.fps_x10() % 10,
                hist.avg_us() / 1_000,
                (hist.avg_us() % 1_000) / 100,
                hist.p50_us().saturating_add(500) / 1_000,
                hist.p90_us().saturating_add(500) / 1_000,
                hist.p99_us().saturating_add(500) / 1_000,
                hist.max_us() / 1_000,
                (hist.max_us() % 1_000) / 100,
                step_rep.detect_us,
                last_blit_us,
                core_load.core_permille(0).unwrap_or(0) / 10,
                fmt_temp_c(soc_temp_c_x10).as_str(),
                fmt_temp_c(sensor_temp_c_x10).as_str(),
                r_str.as_str(),
                p_str.as_str(),
                step_rep.detected_count,
                sram_used_kb,
                esp_alloc::HEAP.used(),
            );
        }
    }
    })
}
