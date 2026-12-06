//! HeliOS on the Waveshare ESP32-C3-LCD-1.47 (SKU 34663): its pins, its memory and its drivers. The rest is
//! the HeliOS core (`helios_mcu::run`).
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
//! - User button: `BOOT` (`GPIO9`, active-low, resets the latency window and the IMU's heading)
//! - No onboard WS2812 RGB LED on schematic.

#![no_std]
#![no_main]

extern crate alloc;

mod board;
mod ch32v003;
mod pins;

use alloc::boxed::Box;
use core::cell::{RefCell, UnsafeCell};
use core::sync::atomic::{AtomicBool, Ordering};

use daedalus_cpu::chip::{DeviceStats, StrBuf};
use eidos_aruco::dictionaries::DICT_APRILTAG_16H5;
use eidos_core::InlineExecutor;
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
    ram,
    spi::{
        Mode,
        master::{Config as SpiConfig, Spi},
    },
    time::Rate,
    tsens::{Config as TsensConfig, TemperatureSensor},
};
use helios_mcu::{
    Memory, Modules, Vision,
    esp::{EspClock, SPI_DMA_DESCS, St7789DmaBlitter, UsbSerialJtag},
    vision::{BenchSuiteSpec, LiveTagRunner},
};
use lemnos_contract_display::Display;
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_qmi8658::{ADDR_HIGH, ADDR_LOW, ImuConfig, Qmi8658};
use lemnos_driver_st7789::{ColorOrder, PanelConfig, Rotation, St7789};
use lemnos_hal::{CommandBus, SpiCommandBus};

use crate::{
    board::{C3Board, C3Screen},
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

const _: () = assert!(Memory::scene_bytes(LIVE_W, LIVE_H) <= SCENE_MAX_BYTES);

/// The startup Stretch-Ladder (`DICT_APRILTAG_16H5` only, so the other dictionaries dead-strip).
static BENCH: [BenchSuiteSpec; 3] = [
    BenchSuiteSpec {
        label: "96P  16H5",
        dict: &DICT_APRILTAG_16H5,
        ids: TAG_IDS,
        width: 128,
        height: 96,
        cell_px: 4,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "160P 16H5",
        dict: &DICT_APRILTAG_16H5,
        ids: TAG_IDS,
        width: 160,
        height: 120,
        cell_px: 5,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "256P 16H5",
        dict: &DICT_APRILTAG_16H5,
        ids: [0, 7],
        width: 256,
        height: 144,
        cell_px: 6,
        coarse: false,
    },
];

struct StaticBytes<const N: usize>(UnsafeCell<[u8; N]>);

// SAFETY: each static buffer is claimed at most once at boot via `BUFS_TAKEN`.
unsafe impl<const N: usize> Sync for StaticBytes<N> {}

static FB_MEM: StaticBytes<FB_BYTES> = StaticBytes(UnsafeCell::new([0u8; FB_BYTES]));
static SCENE_MEM: StaticBytes<SCENE_MAX_BYTES> =
    StaticBytes(UnsafeCell::new([0u8; SCENE_MAX_BYTES]));
static BUFS_TAKEN: AtomicBool = AtomicBool::new(false);

/// The framebuffer and the scene.
fn take_static_buffers() -> (&'static mut [u8], Memory) {
    // The C3 (riscv32imc) has no atomic swap; boot is single-core, so a load and a store do.
    assert!(
        !BUFS_TAKEN.load(Ordering::Acquire),
        "static buffers already claimed"
    );
    BUFS_TAKEN.store(true, Ordering::Release);
    // SAFETY: guarded by `BUFS_TAKEN`, executed once on single-core boot.
    unsafe {
        (
            core::slice::from_raw_parts_mut(FB_MEM.0.get().cast::<u8>(), FB_BYTES),
            Memory {
                scene: core::slice::from_raw_parts_mut(
                    SCENE_MEM.0.get().cast::<u8>(),
                    SCENE_MAX_BYTES,
                ),
            },
        )
    }
}

fn fmt_signed_tenths(val_x10: i16) -> StrBuf<12> {
    let mut s = StrBuf::new();
    let _ = s.push_signed_tenths(i32::from(val_x10));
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

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    // 176 KiB internal SRAM heap (112 KiB main DRAM + 64 KiB bootloader-reclaimed `dram2_seg`).
    esp_alloc::heap_allocator!(size: HEAP_DRAM_BYTES);
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: HEAP_RECLAIMED_BYTES);

    // The firmware slot's trial, first thing once the heap is up (helios_mcu::esp::boot reads the partition table
    // into it; before the heap it panicked at every boot, dev.1158): a slot that started its trial before and was
    // not confirmed goes back to the slot before it now; one starting its trial arms the watchdog.
    let flash = helios_mcu::esp::boot(helios_mcu::esp::FlashStorage::new(peripherals.FLASH));

    helios_mcu::log!(
        "esp32-c3-lcd-1.47 boot: {}x{} @ {} MHz SPI | SRAM static={}B (FB={}B R8={}B) + heap={}B ({}K DRAM + {}K reclaimed)",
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

    let mut delay = Delay::new();
    let (fb, mem) = take_static_buffers();

    // 1. Onboard ESP32-C3 die temperature sensor (`TSENS`).
    let tsens = TemperatureSensor::new(peripherals.TSENS, TsensConfig::default()).ok();

    // 2. Shared I2C0 (`SCL=GPIO3`, `SDA=GPIO4`): CH32V003 IO expander (`0x24`) + QMI8658 6-axis IMU
    //    (`0x6B`, else `0x6A`).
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
        helios_mcu::log!("WARNING: CH32V003 (0x24) did NOT ACK on I2C0! Skipping EXIO init.");
        None
    };

    let mut imu = match Qmi8658::new(RefCellDevice::new(&i2c_bus), ImuConfig::new(ADDR_HIGH)) {
        Ok(mut dev) => {
            if dev.init(&mut delay).is_ok() {
                Some(dev)
            } else {
                let mut alt = Qmi8658::new(dev.release(), ImuConfig::new(ADDR_LOW))
                    .expect("QMI8658 0x6A config valid");
                alt.init(&mut delay).is_ok().then_some(alt)
            }
        }
        Err(_) => None,
    };
    if let Some(ref mut dev) = imu {
        let who = dev.who_am_i().unwrap_or(0);
        let rev = dev.revision_id().unwrap_or(0);
        // The first 250 Hz conversion after the soft reset and enable, before the core's first read.
        delay.delay_ms(50);
        helios_mcu::log!(
            "Lemnos QMI8658 ready @ 0x{:02x}: WHO_AM_I=0x{:02x} REV=0x{:02x}",
            dev.config().address,
            who,
            rev
        );
    } else {
        helios_mcu::log!("INFO: QMI8658 not detected on I2C0 (GPIO3/4)");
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
    //    HIGH->LOW around each init command, then hand owned `SpiDma` to `St7789DmaBlitter`.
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
        helios_mcu::log!(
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
    let blitter = St7789DmaBlitter::new(
        spi,
        None,
        lcd_dc,
        spi_descs,
        LCD_WIDTH,
        LCD_HEIGHT,
        LCD_X_OFFSET,
        LCD_Y_OFFSET,
    );

    // The settings a user chose, kept across a restart in the image's `nvs` partition.
    let (settings, slots) = helios_mcu::esp::board_flash(flash);
    let mut board = C3Board {
        screen: C3Screen {
            blitter,
            fb,
            expander,
            delay: Delay::new(),
        },
        tsens,
        imu,
        fusion: ComplementaryFixed::default(),
        boot_btn,
        serial: UsbSerialJtag::new(EspClock),
        delay,
    };
    let soc_temp = helios_mcu::Board::soc_temp_c_x10(&mut board);
    if soc_temp != DeviceStats::TEMP_NA {
        helios_mcu::log!(
            "ESP32-C3 TSENS ready: {}C",
            fmt_signed_tenths(soc_temp).as_str()
        );
    }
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
    helios_mcu::run(board, InlineExecutor, mem, Modules { vision }, link)
}
