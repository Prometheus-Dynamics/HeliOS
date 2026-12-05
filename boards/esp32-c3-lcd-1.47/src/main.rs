//! Thin hardware BSP for Waveshare ESP32-C3-LCD-1.47 (SKU 34663) driving the unified
//! `helios-mcu::{dashboard, vision}` firmware.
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
mod pins;

use alloc::boxed::Box;
use core::cell::{RefCell, UnsafeCell};

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing, StrBuf,
};
use eidos_aruco::dictionaries::DICT_APRILTAG_16H5;
use eidos_core::InlineExecutor;
use eidos_detectors::aruco::TrackedTagOutput;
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
    AtlasTelemetry, Clock,
    dashboard::{
        BoardCaps, DashboardSnapshot, PixelOrder, StageBar, draw_chrome,
        draw_compact_telemetry_slice, draw_r8_live_frame,
    },
    esp::{EspClock, SPI_DMA_DESCS, St7789DmaBlitter},
    node_proto::{
        NodeActions, NodeProto, STREAM_BYTES, STREAM_H, STREAM_W, downsample_r8_to_80x60,
        emit_frame_r8_b64, execute_graph_r8,
    },
    vision::{BenchRow, BenchSuiteSpec, LiveStepReport, LiveTagRunner, run_bench_suite},
};
use lemnos_contract_display::Display;
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_qmi8658::{ADDR_HIGH, ADDR_LOW, ImuConfig, Qmi8658};
use lemnos_driver_st7789::{ColorOrder, PanelConfig, Rotation, St7789};
use lemnos_hal::{CommandBus, SpiCommandBus};

use crate::{
    ch32v003::{Ch32v003Expander, scan_i2c_bus},
    pins::{
        EXIO_I2C_FREQ_KHZ, LCD_HEIGHT, LCD_SPI_FREQ_MHZ, LCD_WIDTH, LCD_X_OFFSET, LCD_Y_OFFSET,
    },
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Static RGB565-BE framebuffer: `172 * 320 * 2 = 110_080` bytes (`107.5 KiB`).
const FB_STRIDE: usize = (LCD_WIDTH as usize) * 2;
const FB_BYTES: usize = FB_STRIDE * (LCD_HEIGHT as usize);
/// Static reusable R8 scene buffer (`40_960 B` = `40.0 KiB`, sized for live P4 `256x144`
/// `36,864 B` BTC4 in-place RX + `4 KiB` headroom) reused for Stretch-Ladder & live `160x120`.
const SCENE_MAX_BYTES: usize = 40 * 1024;
/// Total static image buffers in main DRAM (`151_040` bytes = `147.5 KiB`).
const STATIC_SRAM_BYTES: usize = FB_BYTES + SCENE_MAX_BYTES;
/// 176 KiB (`180_224` bytes) total internal heap split across main DRAM (`112 KiB` = `114_688 B`) +
/// bootloader-reclaimed `dram2_seg` (`64 KiB` = `65_536 B` out of `66_320 B` available on ESP32-C3).
/// Main DRAM static + heap = `110_080 + 40_960 + 114_688 = 265_728 B` (`259.5 KiB` / `313 KiB`),
/// preserving `~49 KiB` free in main DRAM for stack + `.bss` + `.data` while eliminating live OOM
/// even on noisy live P4 frames + concurrent `HMCU` WebUI traffic!
const HEAP_DRAM_BYTES: usize = 112 * 1024;
const HEAP_RECLAIMED_BYTES: usize = 64 * 1024;
const HEAP_BYTES: usize = HEAP_DRAM_BYTES + HEAP_RECLAIMED_BYTES;

/// Live moving-tag detection resolution: `160x120` (1:1 native for the `172x320` LCD viewport),
/// freeing `+35 KiB` static SRAM + `~65 KiB` detector heap on zero-PSRAM ESP32-C3.
const LIVE_W: usize = 160;
const LIVE_H: usize = 120;
const LIVE_CELL_PX: usize = 5;
const TAG_IDS: [u32; 2] = [3, 17];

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
            label: "96P  16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: TAG_IDS,
            width: 128,
            height: 96,
            cell_px: 4,
        },
        BenchSuiteSpec {
            label: "160P 16H5",
            dict: &DICT_APRILTAG_16H5,
            ids: TAG_IDS,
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

    let (scene_buf, bench_rows) = run_startup_benches(&clock, &exec, bench_specs, scene_buf);

    // 6. Paint static dashboard chrome + verified Stretch-Ladder card once into `fb`.
    draw_chrome(fb, &CAPS, &bench_rows);

    let mut live = alloc_live_runner();
    let mut out = alloc_tag_out();
    let mut proto = NodeProto::new("esp32-c3-147", "virtual", 4, 5);
    // Zero-heap `80x60` graph buffers carved directly from the unused `21.7 KiB` tail of `scene_buf`!
    let (mut scene_buf, graph_tail) = scene_buf.split_at_mut(LIVE_W * LIVE_H);
    let (raw_small_s, graph_tail) = graph_tail.split_at_mut(STREAM_BYTES);
    let (stream_buf_s, graph_tail) = graph_tail.split_at_mut(STREAM_BYTES);
    let raw_small: &mut [u8; STREAM_BYTES] = raw_small_s.try_into().expect("raw_small");
    let stream_buf: &mut [u8; STREAM_BYTES] = stream_buf_s.try_into().expect("stream_buf");
    let graph_scratch: &mut [u8; STREAM_BYTES] =
        (&mut graph_tail[..STREAM_BYTES]).try_into().expect("graph_scratch");
    println!(
        "[MCU-BOOT] board=esp32-c3-147 chip=esp32c3 fw={} res={}x{} heap_used={}KiB heap_free={}KiB",
        helios_mcu::FW_VERSION,
        LIVE_W,
        LIVE_H,
        esp_alloc::HEAP.used() / 1024,
        esp_alloc::HEAP.free() / 1024,
    );

    let mut fps_meter = FpsMeter::with_ema_shift(2);
    let mut hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut core_load = CoreLoadTracker::<1>::with_ema_shift(2);
    let mut spark_ring = SampleRing::<u32, 48>::new();

    let boot_us = clock.now_us();
    let mut last_frame_end_us = boot_us;
    let mut last_log_us = boot_us;
    let mut log_seq: u32 = 0;
    let mut frame_count: u32 = 0;
    let mut last_ui_us: u32 = 0;
    let mut last_blit_us: u32 = 0;
    let mut soc_temp_c_x10 = init_soc_temp;
    let mut prev_boot_pressed = boot_btn.is_low();
    let mut tel_slice: u8 = 0;
    let mut imu_yaw_x10: Option<i16> = None;

    loop {
        let frame_t0 = clock.now_us();
        frame_count = frame_count.wrapping_add(1);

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
            live.set_dictionary(proto.cfg.family.dictionary(), false, 4);
        }
        if actions.mode_changed {
            out.validated.kept.items.clear();
            out.refined.items.clear();
            live.invalidate_bg();
        }
        if actions.emit_graph {
            println!("{}", proto.graph_json());
        }
        if actions.emit_cfg {
            println!("{}", proto.cfg);
        }

        let boot_pressed = boot_btn.is_low();
        if boot_pressed && !prev_boot_pressed {
            hist.reset();
            attitude.set_yaw_deg_x10(0);
            println!("[MCU] board=esp32-c3-147 event=boot_btn_reset");
        }
        prev_boot_pressed = boot_pressed;

        if frame_count.is_multiple_of(8)
            && let Some(ref mut dev) = imu
            && let Ok(sample) = dev.read_fixed()
        {
            let dt_us = frame_t0.saturating_sub(last_imu_us).min(250_000) as u32;
            last_imu_us = frame_t0;
            let att = attitude.update(sample.accel_mg, sample.gyro_mdps, dt_us);
            imu_roll_pitch_x10 = Some((att.roll_deg_x10, att.pitch_deg_x10));
            imu_yaw_x10 = Some(att.yaw_deg_x10);
            sensor_temp_c_x10 = sample.temp_c_x10;
        }
        if frame_count.is_multiple_of(30) {
            soc_temp_c_x10 = read_soc_temp_c_x10(tsens.as_ref());
        }

        let live_n = LIVE_W * LIVE_H;
        let has_px = proto.graph.has_pixel_ops();
        let has_tag = proto.graph.has_apriltag();
        let step_rep = if has_tag {
            let (buf_back, mut s) = live.step(&clock, &exec, scene_buf, &mut out);
            scene_buf = buf_back;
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
            out.validated.kept.items.clear();
            out.refined.items.clear();
            let render_us = live.step_scene_only(&clock, &mut scene_buf[..live_n]);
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

        let mut extra_buf = StrBuf::<24>::new();
        if has_px {
            let _ = extra_buf.push_str(proto.graph.hud_label());
            let _ = extra_buf.push_str(" T:");
            let _ = extra_buf.push_u32(u32::from(proto.cfg.threshold));
        } else if sensor_temp_c_x10 != DeviceStats::TEMP_NA {
            let _ = extra_buf.push_str("IMU:");
            let _ = extra_buf.push_signed_tenths(i32::from(sensor_temp_c_x10));
            let _ = extra_buf.push_byte(b'C');
            if let Some(yaw) = imu_yaw_x10 {
                let _ = extra_buf.push_str(" Y:");
                let _ = extra_buf.push_i32(i32::from(yaw) / 10);
            }
        } else {
            let _ = extra_buf.push_str("FULL-V3 | ");
            let _ = extra_buf.push_str(proto.cfg.family.as_str());
        }

        let stages = [
            StageBar { label: "DET", us: step_rep.detect_us },
            StageBar { label: "RND", us: step_rep.render_us.saturating_add(last_ui_us) },
            StageBar { label: "BLT", us: last_blit_us },
        ];
        let mut spark_buf = [0u32; 48];
        let spark_len = spark_ring.copy_ordered_into(&mut spark_buf);
        let spark_max_us = spark_ring
            .min_max()
            .map_or(CAPS.target_budget_us, |(_, hi)| hi.max(CAPS.target_budget_us));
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
        blitter.wait_pending();
        let (disp_slice, disp_w, disp_h): (&[u8], usize, usize) = if has_px {
            (&stream_buf[..], STREAM_W, STREAM_H)
        } else {
            (&scene_buf[..live_n], LIVE_W, LIVE_H)
        };
        let (dirty_y0, dirty_y1) = draw_r8_live_frame(
            fb,
            &CAPS,
            disp_slice,
            disp_w,
            disp_h,
            &out,
            &snap,
        );
        let tel_dirty = slice_now.map(|si| draw_compact_telemetry_slice(fb, &CAPS, &snap, si));
        let blit_t0 = clock.now_us();
        last_ui_us = blit_t0.saturating_sub(ui_t0) as u32;

        if frame_count == 1 {
            blitter.blit_rows_sync(fb, 0, LCD_HEIGHT as usize);
        } else {
            if let Some((sy0, sy1)) = tel_dirty
                && sy1 > sy0
            {
                blitter.blit_rows_sync(fb, sy0, sy1);
            }
            if dirty_y1 > dirty_y0 {
                blitter.start_rows_async(fb, dirty_y0, dirty_y1);
            }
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
        last_blit_us = frame_end_us.saturating_sub(blit_t0) as u32;
        let active_us = frame_end_us.saturating_sub(frame_t0) as u32;
        let pace_us = proto.pacing_delay_us(active_us);
        if pace_us > 0 {
            delay.delay_us(pace_us);
        }
        let period_us = frame_end_us
            .saturating_sub(last_frame_end_us)
            .max(u64::from(active_us)) as u32;
        last_frame_end_us = frame_end_us;

        fps_meter.tick_period(period_us);
        hist.record(active_us);
        core_load.record_core(0, active_us, period_us);
        spark_ring.push(active_us);

        if frame_count == 1 {
            if let Some(ref mut exp) = expander {
                exp.set_backlight(220, &mut delay)
                    .expect("CH32V003 backlight PWM write failed");
            }
            last_frame_end_us = clock.now_us();
        }

        if frame_end_us.saturating_sub(last_log_us) >= 1_000_000 {
            last_log_us = frame_end_us;
            log_seq = log_seq.wrapping_add(1);
            let heap_free_kb = esp_alloc::HEAP.free() / 1024;
            let tel = AtlasTelemetry {
                board: "esp32-c3-147",
                chip: "esp32c3",
                seq: log_seq,
                fps_x10: fps_meter.fps_x10(),
                avg_us: hist.avg_us(),
                p50_us: hist.p50_us(),
                p90_us: hist.p90_us(),
                p99_us: hist.p99_us(),
                max_us: hist.max_us(),
                tags: step_rep.detected_count,
                heap_used_kb: esp_alloc::HEAP.used() / 1024,
                heap_free_kb,
                sram_free_kb: Some(heap_free_kb),
                psram_free_kb: None,
                temp_c_x10: (soc_temp_c_x10 != DeviceStats::TEMP_NA).then_some(soc_temp_c_x10),
                imu_roll_pitch_x10,
                uptime_s,
                cam: None,
            };
            println!("{tel}");
        }
    }
}
