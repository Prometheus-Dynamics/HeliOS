//! HeliOS on the Waveshare ESP32-S3-LCD-1.47B (SKU 31501): its pins, its memory and its drivers. The rest is
//! the HeliOS core (`helios_mcu::run`).
//!
//! Hardware:
//! - SoC: ESP32-S3, dual-core Xtensa LX7 @ 240 MHz (`src/dual_core.rs` runs Eidos's bands on both), 8 MB OPI
//!   PSRAM holding the framebuffer, the scene and a 4 MiB heap beside the 192 KiB internal one
//! - Display: 1.47" 172x320 ST7789T over 40 MHz SPI2, rows sent by the CPU from the PSRAM framebuffer
//! - Status LED: WS2812B-0807 on `GPIO38` via RMT ch0
//! - IMU: QMI8658 on I2C0 (`lemnos-driver-qmi8658`, fused by `lemnos-driver-orientation`); it gives the
//!   board's temperature too, since esp-hal has no TSENS for the S3

#![no_std]
#![no_main]

extern crate alloc;

mod board;
mod dual_core;
mod pins;

use alloc::boxed::Box;
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, Ordering},
};

use eidos_aruco::dictionaries::DICT_APRILTAG_16H5;
use embedded_hal::spi::{Operation, SpiBus, SpiDevice};
use esp_alloc::{HeapRegion, MemoryCapability};
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
    dma::{DmaDescriptor, DmaRxBuf, DmaTxBuf, aligned::DmaAlignedMut},
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    i2c::master::{Config as I2cConfig, I2c},
    peripherals::LPWR,
    psram::{Psram, PsramConfig},
    rmt::{Rmt, TxChannelConfig, TxChannelCreator},
    spi::{
        Mode,
        master::{Config as SpiConfig, Spi},
    },
    time::Rate,
};
use helios_mcu::{
    Memory, Modules, Vision,
    esp::{EspClock, SPI_DMA_DESCS, St7789DmaBlitter, UsbSerialJtag, Ws2812Rmt},
    vision::LiveTagRunner,
};
use lemnos_contract_display::{Display, Result as LemnosResult};
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_qmi8658::{ADDR_HIGH, ADDR_LOW, ImuConfig, Qmi8658};
use lemnos_driver_st7789::{ColorOrder, PanelConfig, Rotation, St7789};
use lemnos_driver_ws2812::Rgbw;
use lemnos_hal::{CommandBus, SpiCommandBus};

use crate::board::{S3Board, S3Screen};
use crate::dual_core::DualCoreExecutor;
use crate::pins::{
    IMU_I2C_FREQ_KHZ, LCD_HEIGHT, LCD_SPI_FREQ_MHZ, LCD_WIDTH, LCD_X_OFFSET, LCD_Y_OFFSET,
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Internal SRAM heap (`68 KiB` primary `.bss` + `64 KiB` bootloader-reclaimed `dram2_seg` =
/// `132 KiB` total fast internal SRAM heap so 100% of OrionLink + Eidos hot buffers stay in SRAM
/// instead of spilling to external OPI PSRAM).
const SRAM_HEAP_PRIMARY_BYTES: usize = 68 * 1024;
const SRAM_HEAP_RECLAIMED_BYTES: usize = 64 * 1024;
const SRAM_HEAP_BYTES: usize = SRAM_HEAP_PRIMARY_BYTES + SRAM_HEAP_RECLAIMED_BYTES;
/// The heap in OPI PSRAM (4 MiB).
const PSRAM_HEAP_BYTES: usize = 4 * 1024 * 1024;
const PSRAM_TOTAL_KB: u32 = 8192;

/// Framebuffer geometry (`172 * 320 * 2 = 110,080 B` in fast internal SRAM for zero-copy SPI2 GDMA).
const FB_STRIDE: usize = (LCD_WIDTH as usize) * 2;
const FB_BYTES: usize = FB_STRIDE * (LCD_HEIGHT as usize);

/// Live moving-tag detection resolution.
const LIVE_W: usize = 160;
const LIVE_H: usize = 120;
const LIVE_CELL_PX: usize = 5;
const SCENE_BYTES: usize = Memory::scene_bytes(LIVE_W, LIVE_H);
const STATIC_SRAM_BYTES: usize = FB_BYTES + SCENE_BYTES;

#[repr(align(16))]
struct SyncBuf<const N: usize>(UnsafeCell<[u8; N]>);
unsafe impl<const N: usize> Sync for SyncBuf<N> {}

static FB_BUF: SyncBuf<FB_BYTES> = SyncBuf(UnsafeCell::new([0u8; FB_BYTES]));
static SCENE_BUF: SyncBuf<SCENE_BYTES> = SyncBuf(UnsafeCell::new([0u8; SCENE_BYTES]));
static BUFS_TAKEN: AtomicBool = AtomicBool::new(false);

fn take_static_buffers() -> (&'static mut [u8], Memory) {
    assert!(
        !BUFS_TAKEN.swap(true, Ordering::AcqRel),
        "static buffers already claimed"
    );
    // SAFETY: guarded by `BUFS_TAKEN`, executed once on Core 0 before Core 1 starts.
    unsafe {
        (
            core::slice::from_raw_parts_mut(FB_BUF.0.get().cast::<u8>(), FB_BYTES),
            Memory {
                scene: core::slice::from_raw_parts_mut(SCENE_BUF.0.get().cast::<u8>(), SCENE_BYTES),
            },
        )
    }
}

/// Borrowed `SpiDevice` adapter for one-time `St7789::init` so `Spi`, `CS`, and `DC` remain
/// owned for zero-copy Hardware SPI2 GDMA overlapped viewport transfers afterwards.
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

/// Applies Waveshare's ST7789T 1.47" glass-specific porch, VCOM, power, and gamma
/// registers on top of Lemnos's generic ST7789 init sequence.
///
/// Source: `waveshareteam/ESP32-S3-LCD-1.47B` ->
/// `examples/arduino/examples/LCD_Image/Display_ST7789.cpp` (with `RAMCTRL`
/// set to `[0x00, 0xF0]` for big-endian `Rgb565Be` wire order matching Lemnos/Styx).
fn apply_waveshare_glass_tuning<B: CommandBus>(display: &mut St7789<B>) -> LemnosResult<()> {
    display.write_command(0xB0, &[0x00, 0xF0])?; // RAMCTRL: MSB first (Rgb565Be)
    display.write_command(0xB2, &[0x0C, 0x0C, 0x00, 0x33, 0x33])?; // PORCTRL
    display.write_command(0xB7, &[0x35])?; // GCTRL
    display.write_command(0xBB, &[0x35])?; // VCOMS
    display.write_command(0xC0, &[0x2C])?; // LCMCTRL
    display.write_command(0xC2, &[0x01])?; // VDVVRHEN
    display.write_command(0xC3, &[0x13])?; // VRHS
    display.write_command(0xC4, &[0x20])?; // VDVS
    display.write_command(0xC6, &[0x0F])?; // FRCTRL2
    display.write_command(0xD0, &[0xA4, 0xA1])?; // PWCTRL1
    display.write_command(0xD6, &[0xA1])?;
    display.write_command(
        0xE0, // PVGAMCTRL
        &[
            0xF0, 0x00, 0x04, 0x04, 0x04, 0x05, 0x29, 0x33, 0x3E, 0x38, 0x12, 0x12, 0x28, 0x30,
        ],
    )?;
    display.write_command(
        0xE1, // NVGAMCTRL
        &[
            0xF0, 0x07, 0x0A, 0x0D, 0x0B, 0x07, 0x28, 0x33, 0x3E, 0x36, 0x14, 0x14, 0x29, 0x32,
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
            [0, 7],
            true,
        )
        .with_discovery_slices(6),
    )
}

/// Brings the QMI8658 up at 0x6B, else at 0x6A; `None` when neither answers.
fn init_imu<'d>(
    i2c: I2c<'d, esp_hal::Blocking>,
    delay: &mut Delay,
) -> Option<Qmi8658<I2c<'d, esp_hal::Blocking>>> {
    let mut dev = Qmi8658::new(i2c, ImuConfig::new(ADDR_HIGH)).ok()?;
    if dev.init(delay).is_ok() {
        return Some(dev);
    }
    let mut alt = Qmi8658::new(dev.release(), ImuConfig::new(ADDR_LOW)).ok()?;
    alt.init(delay).is_ok().then_some(alt)
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    // Clear the ROM download-mode flag in case the board bounced here from composite USB (`303a:4001`).
    LPWR::regs()
        .option1()
        .modify(|_, w| w.force_download_boot().clear_bit());

    // 132 KiB internal SRAM heap (68 KiB primary + 64 KiB reclaimed dram2_seg); the 4 MiB PSRAM
    // heap is added once PSRAM is mapped.
    esp_alloc::heap_allocator!(size: SRAM_HEAP_PRIMARY_BYTES);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: SRAM_HEAP_RECLAIMED_BYTES);

    // The firmware slot's trial, first thing once the heap is up (helios_mcu::esp::boot reads the partition table
    // into it; before the heap it panicked at every boot, dev.1158): a slot that started its trial before and was
    // not confirmed goes back to the slot before it now; one starting its trial arms the watchdog.
    // The other core is parked while the flash is written.
    let flash = helios_mcu::esp::boot(
        helios_mcu::esp::FlashStorage::new(peripherals.FLASH).multicore_auto_park(),
    );

    let mut delay = Delay::new();
    helios_mcu::log!(
        "esp32-s3-lcd-1.47b boot ({}x{} ST7789T @ {} MHz SPI | 2C 240 MHz + 8 MB OPI PSRAM)",
        LCD_WIDTH,
        LCD_HEIGHT,
        LCD_SPI_FREQ_MHZ
    );

    // 1. Map the 8 MB octal PSRAM before Core 1 starts, so the cache and MMU setup runs on one core.
    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    assert!(
        psram_len >= PSRAM_HEAP_BYTES,
        "8 MB OPI PSRAM required (got {psram_len} B, need {PSRAM_HEAP_BYTES} B)"
    );
    // SAFETY: `psram` lives for the rest of `main` (which never returns).
    let psram_heap: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(psram_ptr, PSRAM_HEAP_BYTES) };
    // SAFETY: `psram_heap` is a disjoint `'static` slice of mapped PSRAM.
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            psram_heap.as_mut_ptr(),
            psram_heap.len(),
            MemoryCapability::External.into(),
        ));
    }
    let (fb, mem) = take_static_buffers();

    // 2. Core 1 (APP_CPU) takes half of each of Eidos's band runs.
    let exec = DualCoreExecutor::start(peripherals.CPU_CTRL);
    helios_mcu::log!(
        "PSRAM mapped ({psram_len} B), heap free {} B, Core 1 online",
        esp_alloc::HEAP.free()
    );

    // 3. WS2812B-0807 status LED on GPIO38 via RMT ch0 (80 MHz / 2 = 40 MHz = 25 ns/tick).
    let rmt = Rmt::new(peripherals.RMT, Rate::from_mhz(80)).expect("RMT 80 MHz init failed");
    let rmt_tx_cfg = TxChannelConfig::default()
        .with_clk_divider(2)
        .with_idle_output_level(Level::Low)
        .with_idle_output(true);
    let rmt_tx = rmt
        .channel0
        .configure_tx(&rmt_tx_cfg)
        .expect("RMT TX channel0 config valid")
        .with_pin(peripherals.GPIO38);
    let mut led = Ws2812Rmt::new(rmt_tx);
    led.set_color(Rgbw::rgb(0xFF9000)); // Soft amber while the startup benchmarks run

    // 4. QMI8658 IMU on I2C0 (SCL=GPIO47, SDA=GPIO48, 400 kHz, 0x6B else 0x6A).
    let i2c = I2c::new(
        peripherals.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(IMU_I2C_FREQ_KHZ)),
    )
    .expect("I2C0 config valid")
    .with_scl(peripherals.GPIO47)
    .with_sda(peripherals.GPIO48);
    let mut imu = init_imu(i2c, &mut delay);
    match imu.as_mut() {
        Some(dev) => helios_mcu::log!(
            "QMI8658 ready @ 0x{:02x}: WHO_AM_I=0x{:02x} REV=0x{:02x}",
            dev.config().address,
            dev.who_am_i().unwrap_or(0),
            dev.revision_id().unwrap_or(0)
        ),
        None => helios_mcu::log!("WARNING: QMI8658 not found on I2C0 (GPIO47/48)"),
    }

    // 5. ST7789T on SPI2 with Hardware GDMA (`DMA_CH0`); backlight stays off until first paint.
    let backlight = helios_mcu::esp::PwmBacklight::new(peripherals.LEDC, peripherals.GPIO46, false)
        .expect("the LEDC takes the backlight's timer and channel");
    let mut lcd_cs = Output::new(peripherals.GPIO42, Level::High, OutputConfig::default());
    let mut lcd_dc = Output::new(peripherals.GPIO41, Level::High, OutputConfig::default());
    let mut lcd_rst = Output::new(peripherals.GPIO39, Level::High, OutputConfig::default());
    let boot_btn = Input::new(
        peripherals.GPIO0,
        InputConfig::default().with_pull(Pull::Up),
    );
    let mut spi = Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(LCD_SPI_FREQ_MHZ))
            .with_mode(Mode::_0),
    )
    .expect("SPI2 config valid")
    .with_sck(peripherals.GPIO40)
    .with_mosi(peripherals.GPIO45);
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
        let mut display = St7789::new(SpiCommandBus::new(spi_dev, &mut lcd_dc), panel_cfg)
            .expect("ST7789 panel config invalid");
        display
            .hard_reset(&mut lcd_rst, &mut delay)
            .expect("ST7789T hard reset failed");
        display.init(&mut delay).expect("ST7789T init failed");
        apply_waveshare_glass_tuning(&mut display).expect("Waveshare ST7789T glass tuning failed");
        let info = display.info().expect("Display::info failed");
        helios_mcu::log!(
            "Lemnos ST7789T ready ({}x{}, {:?}) | SPI2 GDMA overlap @ {} MHz",
            info.width,
            info.height,
            info.format,
            LCD_SPI_FREQ_MHZ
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
    // SAFETY: `main` runs once; exclusive `&'static mut` ownership of the TX descriptor chain.
    let spi_descs = unsafe { &mut *core::ptr::addr_of_mut!(SPI_DMA_DESC_ARR) };
    let blitter = St7789DmaBlitter::new(
        spi,
        Some(lcd_cs),
        lcd_dc,
        spi_descs,
        LCD_WIDTH,
        LCD_HEIGHT,
        LCD_X_OFFSET,
        LCD_Y_OFFSET,
    );

    // The settings a user chose, kept across a restart in the image's `nvs` partition.
    let (settings, slots) = helios_mcu::esp::board_flash(flash);
    let mut board = S3Board {
        screen: S3Screen::new(blitter, fb, backlight),
        led,
        imu,
        fusion: ComplementaryFixed::default(),
        boot_btn,
        serial: UsbSerialJtag::new(EspClock),
        delay,
    };
    let vision = Vision {
        bench: &[],
        runner: alloc_live_runner,
        live_w: LIVE_W,
        live_h: LIVE_H,
        camera: "virtual",
        stream_hz: (4, 5),
    };
    // The board's Orion link keeps the settings, whichever loop serves it.
    let mut link = helios_mcu::OrionLink::for_board(&mut board, settings);
    link.keep_slots_in(slots);
    helios_mcu::run(board, exec, mem, Modules { vision }, link)
}
