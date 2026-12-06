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

use eidos_aruco::dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5};
use embedded_hal_bus::spi::ExclusiveDevice;
use esp_alloc::{HeapRegion, MemoryCapability};
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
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
    esp::{EspClock, UsbSerialJtag, Ws2812Rmt},
    vision::{BenchSuiteSpec, LiveTagRunner},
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

/// Internal SRAM heap (192 KiB, leaving room for Core 0's stack and Core 1's 16 KiB one).
const SRAM_HEAP_BYTES: usize = 192 * 1024;
/// The heap in OPI PSRAM (4 MiB).
const PSRAM_HEAP_BYTES: usize = 4 * 1024 * 1024;
const PSRAM_TOTAL_KB: u32 = 8192;

/// Framebuffer geometry (`172 * 320 * 2 = 110,080 B`, a multiple of 64).
const FB_STRIDE: usize = (LCD_WIDTH as usize) * 2;
const FB_BYTES: usize = FB_STRIDE * (LCD_HEIGHT as usize);

/// The scene: the startup benchmarks' frames up to 1080p (`1920 * 1080 = 2,073,600 B`, a multiple of 64), then
/// the live frame and the pipeline's buffers.
const SCENE_BYTES: usize = 1920 * 1080;

/// Live moving-tag detection resolution.
const LIVE_W: usize = 160;
const LIVE_H: usize = 120;
const LIVE_CELL_PX: usize = 5;
const _: () = assert!(Memory::scene_bytes(LIVE_W, LIVE_H) <= SCENE_BYTES);

/// The static buffers carved out of PSRAM (`2,183,680 B`; with the heap `6,377,984 B` of the 8 MiB).
const PSRAM_STATIC_BYTES: usize = FB_BYTES + SCENE_BYTES;

/// The startup Stretch-Ladder; 720p and 1080p take the coarse search.
static BENCH: [BenchSuiteSpec; 4] = [
    BenchSuiteSpec {
        label: "480P 16H5",
        dict: &DICT_APRILTAG_16H5,
        ids: [0, 7],
        width: 640,
        height: 480,
        cell_px: 13,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "480P AR4",
        dict: &DICT_4X4_50,
        ids: [0, 7],
        width: 640,
        height: 480,
        cell_px: 13,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "720P AR4",
        dict: &DICT_4X4_50,
        ids: [0, 7],
        width: 1280,
        height: 720,
        cell_px: 20,
        coarse: true,
    },
    BenchSuiteSpec {
        label: "1080P AR4",
        dict: &DICT_4X4_50,
        ids: [7, 22],
        width: 1920,
        height: 1080,
        cell_px: 30,
        coarse: true,
    },
];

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
    Box::new(LiveTagRunner::new(
        &DICT_APRILTAG_16H5,
        LIVE_W,
        LIVE_H,
        LIVE_CELL_PX,
        [0, 7],
        true,
    ))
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

    // 192 KiB internal SRAM heap; the 4 MiB PSRAM heap is added once PSRAM is mapped.
    esp_alloc::heap_allocator!(size: SRAM_HEAP_BYTES);

    // The firmware slot's trial, first thing once the heap is up (helios_mcu::esp::boot reads the partition table
    // into it; before the heap it panicked at every boot, dev.1158): a slot that started its trial before and was
    // not confirmed goes back to the slot before it now; one starting its trial arms the watchdog.
    // The other core is parked while the flash is written.
    let flash = helios_mcu::esp::boot(helios_mcu::esp::FlashStorage::new(peripherals.FLASH).multicore_auto_park());

    let mut delay = Delay::new();
    helios_mcu::log!(
        "esp32-s3-lcd-1.47b boot ({}x{} ST7789T @ {} MHz SPI | 2C 240 MHz + 8 MB OPI PSRAM)",
        LCD_WIDTH, LCD_HEIGHT, LCD_SPI_FREQ_MHZ
    );

    // 1. Map the 8 MB octal PSRAM before Core 1 starts, so the cache and MMU setup runs on one core.
    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    let min_needed = PSRAM_STATIC_BYTES + PSRAM_HEAP_BYTES;
    assert!(
        psram_len >= min_needed,
        "8 MB OPI PSRAM required (got {psram_len} B, need {min_needed} B)"
    );
    // SAFETY: `psram` lives for the rest of `main` (which never returns), and every carved slice is
    // 64-byte-aligned and disjoint inside `psram_ptr..psram_ptr + psram_len`.
    let psram_buf: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(psram_ptr, psram_len) };
    let (fb, rest) = psram_buf.split_at_mut(FB_BYTES);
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
    let mem = Memory { scene };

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

    // 5. ST7789T on SPI2; the backlight (GPIO46) stays off until the dashboard's first paint.
    let backlight = helios_mcu::esp::PwmBacklight::new(peripherals.LEDC, peripherals.GPIO46, false)
        .expect("the LEDC takes the backlight's timer and channel");
    let lcd_cs = Output::new(peripherals.GPIO42, Level::High, OutputConfig::default());
    let lcd_dc = Output::new(peripherals.GPIO41, Level::High, OutputConfig::default());
    let mut lcd_rst = Output::new(peripherals.GPIO39, Level::High, OutputConfig::default());
    let boot_btn = Input::new(
        peripherals.GPIO0,
        InputConfig::default().with_pull(Pull::Up),
    );
    let spi = Spi::new(
        peripherals.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_mhz(LCD_SPI_FREQ_MHZ))
            .with_mode(Mode::_0),
    )
    .expect("SPI2 config valid")
    .with_sck(peripherals.GPIO40)
    .with_mosi(peripherals.GPIO45);
    let spi_dev = ExclusiveDevice::new_no_delay(spi, lcd_cs).expect("CS pin init failed");
    let panel_cfg = PanelConfig::new(LCD_WIDTH, LCD_HEIGHT)
        .with_offset(LCD_X_OFFSET, LCD_Y_OFFSET)
        .with_color_order(ColorOrder::Rgb)
        .with_invert(true)
        .with_rotation(Rotation::Deg0);
    let mut display = St7789::new(SpiCommandBus::new(spi_dev, lcd_dc), panel_cfg)
        .expect("ST7789 panel config invalid");
    display
        .hard_reset(&mut lcd_rst, &mut delay)
        .expect("ST7789T hard reset failed");
    display.init(&mut delay).expect("ST7789T init failed");
    apply_waveshare_glass_tuning(&mut display).expect("Waveshare ST7789T glass tuning failed");
    let info = display.info().expect("Display::info failed");
    helios_mcu::log!(
        "Lemnos ST7789T ready ({}x{}, {:?})",
        info.width, info.height, info.format
    );

    // The settings a user chose, kept across a restart in the image's `nvs` partition.
    let (settings, slots) = helios_mcu::esp::board_flash(flash);
    let mut board = S3Board {
        screen: S3Screen::new(display, fb, backlight),
        led,
        imu,
        fusion: ComplementaryFixed::default(),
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
    helios_mcu::run(board, exec, mem, Modules { vision }, link)
}
