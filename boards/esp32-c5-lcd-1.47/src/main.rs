//! HeliOS on the Waveshare ESP32-C5-LCD-1.47 (SKU 34961): its pins, its memory and its drivers. The rest is
//! the HeliOS core (`helios_mcu::run`).
//!
//! Hardware:
//! - SoC: ESP32-C5FH4 (240 MHz single-core RV32IMAC, 384 KiB HP SRAM, no PSRAM, 4 MB Flash)
//! - Display: 1.47" 172x320 ST7789V3 IPS over 40 MHz SPI2 (direct GPIO, RGB565-BE)
//! - Status LED: WS2812B-0807 on `GPIO8` via RMT ch0 (`lemnos-driver-ws2812`)
//! - Die Temp: Hardware TSENS via `PCR` + `APB_SARADC` registers (same register map as ESP32-C6)
//!
//! Vision runs Eidos with `DICT_APRILTAG_16H5` only, so the unused dictionaries dead-strip.

#![no_std]
#![no_main]

extern crate alloc;

mod board;
mod pins;

use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use daedalus_cpu::chip::DeviceStats;
use eidos_aruco::dictionaries::DICT_APRILTAG_16H5;
use eidos_core::InlineExecutor;
use embedded_hal::spi::{Operation, SpiBus, SpiDevice};
use esp_alloc as _;
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
    dma::{DmaDescriptor, DmaRxBuf, DmaTxBuf, aligned::DmaAlignedMut},
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    ram,
    rmt::{Rmt, TxChannelConfig, TxChannelCreator},
    spi::{
        Mode,
        master::{Config as SpiConfig, Spi},
    },
    time::Rate,
};
use helios_mcu::{
    Memory, Modules, Vision,
    esp::{
        EspClock, SPI_DMA_DESCS, St7789DmaBlitter, St7789Screen, UsbSerialJtag, Ws2812Rmt,
        apply_waveshare_glass_tuning,
    },
    vision::{BenchSuiteSpec, LiveTagRunner},
};
use lemnos_contract_display::Display;
use lemnos_driver_st7789::{ColorOrder, PanelConfig, Rotation, St7789};
use lemnos_driver_ws2812::Rgbw;
use lemnos_hal::SpiCommandBus;

use crate::board::{C5Board, C5Tsens};
use crate::pins::{LCD_HEIGHT, LCD_SPI_FREQ_MHZ, LCD_WIDTH, LCD_X_OFFSET, LCD_Y_OFFSET};

esp_bootloader_esp_idf::esp_app_desc!();

/// Framebuffer geometry (`172 * 320 * 2 = 110_080 B` RGB565-BE in internal SRAM).
const FB_WIDTH: usize = LCD_WIDTH as usize;
const FB_HEIGHT: usize = LCD_HEIGHT as usize;
const FB_STRIDE: usize = FB_WIDTH * 2;
const FB_BYTES: usize = FB_STRIDE * FB_HEIGHT;

/// Shared R8 scene buffer (`40_960 B` = `40.0 KiB`, sized for live P4 `256x144` `36,864 B`
/// BTC4 in-place RX + `4 KiB` headroom) reused for startup Stretch-Ladder (`128x96`, `160x120`,
/// `256x144`) and the native `160x120` moving-tag detector loop, whose tail holds the pipeline's buffers.
const SCENE_BYTES: usize = 40 * 1024;

/// Live moving-tag detection resolution: `160x120` (1:1 native for the `172x320` LCD viewport),
/// freeing `+35 KiB` static SRAM + `~65 KiB` detector heap on zero-PSRAM ESP32-C5 so noisy live
/// P4 frames + concurrent `HMCU` WebUI traffic never OOM.
const LIVE_W: usize = 160;
const LIVE_H: usize = 120;
const LIVE_CELL_PX: usize = 5;
const _: () = assert!(Memory::scene_bytes(LIVE_W, LIVE_H) <= SCENE_BYTES);

/// Internal HP SRAM budget (384 KiB = `393_216 B` total, 0 PSRAM):
/// `110_080 B` FB (`107.5 KiB`) + `40_960 B` scene (`40.0 KiB`) + `106_496 B` main DRAM heap
/// (`104 KiB`) + `65_536 B` bootloader-reclaimed `dram2_seg` heap (`64 KiB`) = **`168 KiB` total
/// heap**, preserving **`~28 KiB` `.stack`** in main DRAM with `> 130 KiB` live headroom for
/// `TrackedTagDetector`.
const STATIC_SRAM_BYTES: usize = FB_BYTES + SCENE_BYTES;
const HEAP_DRAM_BYTES: usize = 104 * 1024;
const HEAP_RECLAIMED_BYTES: usize = 64 * 1024;
const HEAP_BYTES: usize = HEAP_DRAM_BYTES + HEAP_RECLAIMED_BYTES;

/// The startup Stretch-Ladder (`DICT_APRILTAG_16H5` only, so the other dictionaries dead-strip).
static BENCH: [BenchSuiteSpec; 3] = [
    BenchSuiteSpec {
        label: "96P  16H5",
        dict: &DICT_APRILTAG_16H5,
        ids: [0, 7],
        width: 128,
        height: 96,
        cell_px: 4,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "160P 16H5",
        dict: &DICT_APRILTAG_16H5,
        ids: [0, 7],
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

/// The framebuffer and the scene.
fn take_static_buffers() -> (&'static mut [u8], Memory) {
    assert!(
        !BUFS_TAKEN.swap(true, Ordering::AcqRel),
        "static buffers already claimed"
    );
    // SAFETY: guarded by `BUFS_TAKEN`, executed once on single-core boot.
    unsafe {
        (
            core::slice::from_raw_parts_mut(FB_BUF.0.get().cast::<u8>(), FB_BYTES),
            Memory {
                scene: core::slice::from_raw_parts_mut(SCENE_BUF.0.get().cast::<u8>(), SCENE_BYTES),
            },
        )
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

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    // 168 KiB internal SRAM heap (104 KiB main DRAM + 64 KiB bootloader-reclaimed `dram2_seg`).
    esp_alloc::heap_allocator!(size: HEAP_DRAM_BYTES);
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: HEAP_RECLAIMED_BYTES);

    // The firmware slot's trial, first thing once the heap is up (helios_mcu::esp::boot reads the partition table
    // into it; before the heap it panicked at every boot, dev.1158): a slot that started its trial before and was
    // not confirmed goes back to the slot before it now; one starting its trial arms the watchdog.
    let flash = helios_mcu::esp::boot(helios_mcu::esp::FlashStorage::new(peripherals.FLASH));

    helios_mcu::log!(
        "esp32-c5-lcd-1.47 boot (240 MHz RV32IMAC, 384 KiB SRAM, {}x{} ST7789V3 @ {} MHz SPI | FB={}B R8={}B heap={}B)",
        LCD_WIDTH, LCD_HEIGHT, LCD_SPI_FREQ_MHZ, FB_BYTES, SCENE_BYTES, HEAP_BYTES
    );

    let mut delay = Delay::new();
    let (fb, mem) = take_static_buffers();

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
        helios_mcu::log!(
            "TSENS ready: raw={} temp={}.{}C",
            tsens_raw,
            init_temp_c_x10 / 10,
            (init_temp_c_x10 % 10).abs()
        );
    } else {
        helios_mcu::log!("TSENS unavailable (raw={}); reporting TEMP_NA", tsens_raw);
    }

    // 3. ST7789V3 172x320 SPI2 display (backlight off until initial dashboard chrome is painted).
    let backlight = Output::new(peripherals.GPIO10, Level::Low, OutputConfig::default());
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
        apply_waveshare_glass_tuning(&mut display).expect("Waveshare ST7789V3 glass tuning failed");
        let info = display.info().expect("Display::info failed");
        helios_mcu::log!(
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
    let mut board = C5Board {
        screen: St7789Screen {
            blitter,
            fb,
            backlight,
        },
        led: rgb_led,
        tsens,
        boot_btn,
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
    helios_mcu::run(board, InlineExecutor, mem, Modules { vision }, link)
}
