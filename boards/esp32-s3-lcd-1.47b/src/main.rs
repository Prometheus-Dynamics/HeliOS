//! Thin hardware BSP for Waveshare ESP32-S3-LCD-1.47B (SKU 31501) driving the unified
//! `helios-mcu` Device Stats & Eidos Stretch-Ladder dashboard:
//!
//! - **Display:** 172x320 ST7789T SPI2 @ 40 MHz (`lemnos-driver-st7789` dirty-row
//!   `blit_window_strided` from a 110,080 B RGB565-BE PSRAM framebuffer).
//! - **Compute & Memory:** Dual-core Xtensa LX7 @ 240 MHz (`src/dual_core.rs` `BandExecutor`),
//!   192 KiB internal SRAM heap + 8 MB OPI PSRAM (4 MiB external heap + static 1080p bench,
//!   160x120 live scene, and 172x320 RGB565-BE framebuffer).
//! - **Sensors & Indicator:** `lemnos-driver-qmi8658` (`read_fixed` integer 6-axis + die temp),
//!   `lemnos-driver-orientation` (`ComplementaryFixed` zero-float roll/pitch), and
//!   `lemnos-driver-indicator` + `lemnos-driver-ws2812` over RMT `GPIO38`.
//! - **Vision & Telemetry:** `helios_mcu::{dashboard, vision}` + Daedalus `FpsMeter`,
//!   `RollingLogLinearHist<16>`, `CoreLoadTracker<2>`, and `SampleRing<u32, 48>`.

#![no_std]
#![no_main]

extern crate alloc;

mod dual_core;
mod pins;

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing,
};
use eidos_aruco::dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5};
use eidos_detectors::aruco::TrackedTagOutput;
use embedded_hal::delay::DelayNs;
use embedded_hal_bus::spi::ExclusiveDevice;
use esp_alloc::{HeapRegion, MemoryCapability};
use esp_backtrace as _;
use esp_hal::{
    Blocking,
    clock::CpuClock,
    delay::Delay,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    i2c::master::{Config as I2cConfig, I2c},
    peripherals::{LPWR, USB_DEVICE},
    psram::{Psram, PsramConfig},
    rmt::{Channel, PulseCode, Rmt, Tx, TxChannelConfig, TxChannelCreator},
    spi::{
        Mode,
        master::{Config as SpiConfig, Spi},
    },
    time::{Instant, Rate},
};
use esp_println::println;
use helios_mcu::{
    AtlasTelemetry, Clock,
    dashboard::{
        BoardCaps, DashboardSnapshot, PixelOrder, StageBar, draw_chrome, draw_r8_live_frame,
    },
    node_proto::{
        NodeActions, NodeProto, STREAM_BYTES, STREAM_H, STREAM_W, downsample_r8_to_80x60,
        emit_frame_r8_b64, execute_graph_r8,
    },
    vision::{
        BenchRow, BenchSuiteSpec, LiveStepReport, LiveTagRunner, run_bench_suite,
        run_bench_suite_coarse,
    },
};
use lemnos_contract_display::{Display, Result as LemnosResult, Window};
use lemnos_driver_indicator::pattern::{
    Kind as IndicatorKind, Pattern as IndicatorPattern, Rgb as IndicatorRgb, sample_rgb,
};
use lemnos_driver_orientation::fusion::ComplementaryFixed;
use lemnos_driver_qmi8658::{ADDR_HIGH, ADDR_LOW, ImuConfig, Qmi8658};
use lemnos_driver_st7789::{ColorOrder, PanelConfig, Rotation, St7789};
use lemnos_driver_ws2812::{Rgbw, StripConfig, Wire, encode_pulses};
use lemnos_hal::{CommandBus, SpiCommandBus};

use crate::{
    dual_core::DualCoreExecutor,
    pins::{
        IMU_I2C_FREQ_KHZ, LCD_HEIGHT, LCD_SPI_FREQ_MHZ, LCD_WIDTH, LCD_X_OFFSET, LCD_Y_OFFSET,
    },
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Internal SRAM heap size (192 KiB, leaving comfortable room for Core 0 + 16 KiB Core 1 stacks).
const SRAM_HEAP_BYTES: usize = 192 * 1024;
/// External 8 MB OPI PSRAM heap region (4 MiB).
const PSRAM_HEAP_BYTES: usize = 4 * 1024 * 1024;
const PSRAM_TOTAL_KB: u32 = 8192;

/// Display framebuffer geometry (`172 * 320 * 2 = 110,080 B`, 64-byte multiple).
const FB_STRIDE: usize = (LCD_WIDTH as usize) * 2;
const FB_BYTES: usize = FB_STRIDE * (LCD_HEIGHT as usize);

/// Startup Eidos Stretch-Ladder max resolution (`1920 * 1080 = 2,073,600 B`, 64-byte multiple).
const BENCH_1080P_BYTES: usize = 1920 * 1080;

/// Live moving-fiducial detection resolution (`160 * 120 = 19,200 B`, 64-byte multiple).
const LIVE_W: usize = 160;
const LIVE_H: usize = 120;
const LIVE_SCENE_BYTES: usize = LIVE_W * LIVE_H;

/// Total static buffers carved out of OPI PSRAM (`2,202,880 B` ~= 2,151 KiB; + 4 MiB heap =
/// `6,397,184 B` ~= 6.10 MiB < 8 MiB OPI PSRAM).
const PSRAM_STATIC_BYTES: usize = FB_BYTES + BENCH_1080P_BYTES + LIVE_SCENE_BYTES;

const BOARD_CAPS: BoardCaps = BoardCaps {
    board_name: "ESP32-S3 1.47B",
    chip_label: "240M 2C 8M PS",
    stream_label: "DET 160X120 R8",
    width: LCD_WIDTH as usize,
    height: LCD_HEIGHT as usize,
    order: PixelOrder::BigEndian,
    core_count: 2,
    sram_total_kb: (SRAM_HEAP_BYTES >> 10) as u32,
    psram_total_kb: PSRAM_TOTAL_KB,
    target_budget_us: 33_333,
};

/// Gentle WS2812 indicator patterns (solid green when tags locked, dim cyan when scanning).
const LED_LOCKED: IndicatorPattern = IndicatorPattern {
    kind: IndicatorKind::Solid,
    on: IndicatorRgb([0, 240, 80]),
    off: IndicatorRgb([0, 0, 0]),
    second: IndicatorRgb([0, 0, 0]),
    brightness: 40,
};
const LED_SCANNING: IndicatorPattern = IndicatorPattern {
    kind: IndicatorKind::Solid,
    on: IndicatorRgb([0, 180, 220]),
    off: IndicatorRgb([0, 0, 0]),
    second: IndicatorRgb([0, 0, 0]),
    brightness: 20,
};

struct EspClock;

impl Clock for EspClock {
    fn now_us(&self) -> u64 {
        Instant::now().duration_since_epoch().as_micros()
    }
}

/// Zero-alloc RMT WS2812B-0807 driver using `lemnos-driver-ws2812::encode_pulses` at 40 MHz
/// (`25 ns/tick`: T0 = 350 ns H / 850 ns L, T1 = 750 ns H / 450 ns L).
struct Ws2812Rmt<'d> {
    tx: Option<Channel<'d, Blocking, Tx>>,
    cfg: StripConfig,
    last: Option<Rgbw>,
}

impl<'d> Ws2812Rmt<'d> {
    fn new(tx: Channel<'d, Blocking, Tx>) -> Self {
        Self {
            tx: Some(tx),
            // Brightness scaling is already applied by `lemnos-driver-indicator::pattern`.
            cfg: StripConfig::new(1, Wire::Rgb),
            last: None,
        }
    }

    fn set_color(&mut self, color: Rgbw) {
        if self.last == Some(color) {
            return;
        }
        // 40 MHz RMT tick (80 MHz source / divider 2) -> 25 ns/tick.
        let t0 = PulseCode::new(Level::High, 14, Level::Low, 34); // 350 ns H, 850 ns L
        let t1 = PulseCode::new(Level::High, 30, Level::Low, 18); // 750 ns H, 450 ns L
        let mut raw = [0u32; 25];
        let written = encode_pulses(&self.cfg, &[color], t0.0, t1.0, &mut raw[..24]);
        debug_assert_eq!(written, 24);
        raw[24] = PulseCode::end_marker().0;
        let codes = raw.map(PulseCode);

        if let Some(ch) = self.tx.take() {
            match ch.transmit(&codes) {
                Ok(xfer) => match xfer.wait() {
                    Ok(ch_back) => {
                        self.tx = Some(ch_back);
                        self.last = Some(color);
                    }
                    Err((_, ch_back)) => self.tx = Some(ch_back),
                },
                Err((_, ch_back)) => self.tx = Some(ch_back),
            }
        }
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

fn log_bench_row(row: &BenchRow) {
    println!(
        "BENCH [{}] {} ({}x{}): full={}us ({}.{}F) | trk avg={}us ({}.{}F) p50={}us p90={}us p99={}us max={}us | err={}.{:02}px heap={}B",
        if row.ok { "PASS" } else { "FAIL" },
        row.label,
        row.width,
        row.height,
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
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    // Clear ROM download-mode flag if we bounced from composite USB (`303a:4001`) via `BOOT!`.
    LPWR::regs()
        .option1()
        .modify(|_, w| w.force_download_boot().clear_bit());

    // 192 KiB fast internal SRAM heap; 4 MiB external OPI PSRAM heap added after Psram::new.
    esp_alloc::heap_allocator!(size: 192 * 1024);

    let clock = EspClock;
    let boot_us = clock.now_us();
    let mut delay = Delay::new();

    println!("================================================================");
    println!(
        "esp32-s3-lcd-1.47b UNIFIED DASHBOARD: {}x{} @ {} MHz SPI | 2C 240MHz + 8MB OPI PSRAM",
        LCD_WIDTH, LCD_HEIGHT, LCD_SPI_FREQ_MHZ
    );
    println!("================================================================");

    // 1. Map 8 MB Octal PSRAM BEFORE booting Core 1 so DCache/MMU setup runs single-core.
    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    println!(
        "OPI PSRAM mapped: ptr={:p} size={} B ({} MB)",
        psram_ptr,
        psram_len,
        psram_len / (1024 * 1024)
    );
    let min_needed = PSRAM_STATIC_BYTES + PSRAM_HEAP_BYTES;
    assert!(
        psram_len >= min_needed,
        "8 MB OPI PSRAM required (got {} B, need {} B)",
        psram_len,
        min_needed
    );

    // SAFETY: `psram` lives for the remainder of `main` (which never returns), and every carved
    // slice is 64-byte-aligned and disjoint inside `psram_ptr..psram_ptr + psram_len`.
    let psram_buf: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(psram_ptr, psram_len) };
    let (fb, rest) = psram_buf.split_at_mut(FB_BYTES);
    let (bench_buf, rest) = rest.split_at_mut(BENCH_1080P_BYTES);
    let (mut live_scene_buf, rest) = rest.split_at_mut(LIVE_SCENE_BYTES);
    let (psram_heap, _) = rest.split_at_mut(PSRAM_HEAP_BYTES);

    // SAFETY: `psram_heap` is a disjoint `'static` slice in mapped external PSRAM.
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            psram_heap.as_mut_ptr(),
            psram_heap.len(),
            MemoryCapability::External.into(),
        ));
    }

    // 2. Boot Core 1 (APP_CPU) dual-core `BandExecutor` @ 240 MHz.
    let dual_exec = DualCoreExecutor::start(peripherals.CPU_CTRL);
    println!(
        "Heap ready: 192 KiB SRAM + 4 MiB OPI PSRAM (free={} B) | DualCoreExecutor ONLINE (2C @ 240 MHz)",
        esp_alloc::HEAP.free()
    );

    // 3. WS2812B-0807 onboard acrylic RGB LED on GPIO38 via RMT (40 MHz = 25 ns/tick).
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
    let mut rgb_led = Ws2812Rmt::new(rmt_tx);
    let [sr, sg, sb] = sample_rgb(&LED_SCANNING, None, 0, 0);
    rgb_led.set_color(Rgbw::new(sr, sg, sb, 0));

    // 4. QMI8658 6-axis IMU on I2C0 (SCL=GPIO47, SDA=GPIO48, 400 kHz, addr 0x6B fallback 0x6A).
    let i2c = I2c::new(
        peripherals.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(IMU_I2C_FREQ_KHZ)),
    )
    .expect("I2C0 config valid")
    .with_scl(peripherals.GPIO47)
    .with_sda(peripherals.GPIO48);

    let mut imu = match Qmi8658::new(i2c, ImuConfig::new(ADDR_HIGH)) {
        Ok(mut dev) => {
            if dev.init(&mut delay).is_ok() {
                Some(dev)
            } else {
                let bus = dev.release();
                let mut alt = Qmi8658::new(bus, ImuConfig::new(ADDR_LOW)).expect("0x6A valid");
                if alt.init(&mut delay).is_ok() {
                    Some(alt)
                } else {
                    None
                }
            }
        }
        Err(_) => None,
    };

    let mut imu_filter = ComplementaryFixed::default();
    let mut sensor_temp_c_x10: i16 = DeviceStats::TEMP_NA;
    let mut imu_roll_pitch_x10: Option<(i16, i16)> = None;
    if let Some(ref mut dev) = imu {
        let who = dev.who_am_i().unwrap_or(0);
        let rev = dev.revision_id().unwrap_or(0);
        delay.delay_ms(50);
        if let Ok(fixed) = dev.read_fixed() {
            sensor_temp_c_x10 = fixed.temp_c_x10;
            let att = imu_filter.update(fixed.accel_mg, fixed.gyro_mdps, 0);
            imu_roll_pitch_x10 = Some((att.roll_deg_x10, att.pitch_deg_x10));
            let ts = if fixed.temp_c_x10 < 0 { "-" } else { "" };
            let ta = fixed.temp_c_x10.unsigned_abs();
            let rs = if att.roll_deg_x10 < 0 { "-" } else { "" };
            let ra = att.roll_deg_x10.unsigned_abs();
            let ps = if att.pitch_deg_x10 < 0 { "-" } else { "" };
            let pa = att.pitch_deg_x10.unsigned_abs();
            println!(
                "Lemnos QMI8658 ready @ 0x{:02x}: WHO_AM_I=0x{:02x} REV=0x{:02x} | accel_mg={:?} gyro_mdps={:?} temp={}{}.{}C roll={}{}.{} pitch={}{}.{}",
                dev.config().address,
                who,
                rev,
                fixed.accel_mg,
                fixed.gyro_mdps,
                ts,
                ta / 10,
                ta % 10,
                rs,
                ra / 10,
                ra % 10,
                ps,
                pa / 10,
                pa % 10,
            );
        }
    } else {
        println!("WARNING: QMI8658 not detected on I2C0 (GPIO47/48)");
    }

    // 5. Backlight on GPIO46 (keep off until initial dashboard chrome is blitted) + ST7789T SPI2.
    let mut backlight = Output::new(peripherals.GPIO46, Level::Low, OutputConfig::default());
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
    let bus = SpiCommandBus::new(spi_dev, lcd_dc);

    let panel_cfg = PanelConfig::new(LCD_WIDTH, LCD_HEIGHT)
        .with_offset(LCD_X_OFFSET, LCD_Y_OFFSET)
        .with_color_order(ColorOrder::Rgb)
        .with_invert(true)
        .with_rotation(Rotation::Deg0);

    let mut display = St7789::new(bus, panel_cfg).expect("ST7789 panel config invalid");
    display
        .hard_reset(&mut lcd_rst, &mut delay)
        .expect("ST7789T hard reset failed");
    display.init(&mut delay).expect("ST7789T init failed");
    apply_waveshare_glass_tuning(&mut display).expect("Waveshare ST7789T glass tuning failed");

    let info = display.info().expect("Display::info failed");
    println!(
        "Lemnos ST7789T ready ({}x{}, {:?})",
        info.width, info.height, info.format
    );

    // 6. Startup Eidos Stretch-Ladder benchmarks across Core 0 + Core 1 @ 240 MHz.
    let bench_specs: [(BenchSuiteSpec, bool); 4] = [
        (
            BenchSuiteSpec {
                label: "480P 16H5",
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
                label: "480P AR4",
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
                label: "720P AR4",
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
                label: "1080P AR4",
                dict: &DICT_4X4_50,
                ids: [7, 22],
                width: 1920,
                height: 1080,
                cell_px: 30,
            },
            true,
        ),
    ];
    let mut bench_rows = [BenchRow::EMPTY; 4];
    let mut bbuf = bench_buf;
    for ((spec, coarse), row_slot) in bench_specs.into_iter().zip(bench_rows.iter_mut()) {
        let (recovered, row) = if coarse {
            run_bench_suite_coarse(&clock, &dual_exec, spec, bbuf, || esp_alloc::HEAP.used())
        } else {
            run_bench_suite(&clock, &dual_exec, spec, bbuf, || esp_alloc::HEAP.used())
        };
        bbuf = recovered;
        log_bench_row(&row);
        *row_slot = row;
    }

    // 7. Paint static dashboard chrome + verified Eidos Stretch-Ladder once, blit full screen, BL ON.
    draw_chrome(fb, &BOARD_CAPS, &bench_rows);
    display
        .blit_window_strided(Window::full(LCD_WIDTH, LCD_HEIGHT), fb, FB_STRIDE)
        .expect("initial ST7789 full blit failed");
    backlight.set_high();
    println!("Dashboard chrome painted & Backlight ON (GPIO46). Entering live 160x120 16H5 loop.");

    // 8. Live moving-tag runner + USB-serial vision node + Daedalus telemetry meters.
    // Reuse the idle 2.07 MB 1080p `bbuf` in PSRAM (zero extra RAM) for the `160x120` CV output.
    let rx_r8 = &mut bbuf[..LIVE_W * LIVE_H];

    let mut runner = LiveTagRunner::new(&DICT_APRILTAG_16H5, LIVE_W, LIVE_H, 5, [0, 7], true);
    let mut tag_out = TrackedTagOutput::default();

    let mut fps_meter = FpsMeter::with_ema_shift(2);
    let mut lat_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut core_load = CoreLoadTracker::<2>::with_ema_shift(2);
    let mut spark_ring = SampleRing::<u32, 48>::new();
    let mut spark_buf = [0u32; 48];

    // Clear Core 1 accumulator from startup benchmarks before entering the live loop.
    let _ = dual_exec.take_core1_busy_us();

    let mut frame_idx: u32 = 0;
    let mut seq: u32 = 0;
    let mut prev_frame_us = clock.now_us();
    let mut last_log_us = prev_frame_us;
    let mut last_imu_us = prev_frame_us;
    let mut last_draw_us: u32 = 0;
    let mut last_blt_us: u32 = 0;
    let mut prev_boot_pressed = boot_btn.is_low();

    let mut proto = NodeProto::new("esp32-s3-147b", "virtual", 4, 5);
    let mut raw_small = alloc::boxed::Box::new([0u8; STREAM_BYTES]);
    let mut stream_buf = alloc::boxed::Box::new([0u8; STREAM_BYTES]);
    let mut graph_scratch = alloc::boxed::Box::new([0u8; STREAM_BYTES]);

    println!(
        "[MCU-BOOT] board=esp32-s3-147b chip=esp32s3 fw={} res={}x{} heap_used={}KiB heap_free={}KiB",
        helios_mcu::FW_VERSION,
        LIVE_W,
        LIVE_H,
        esp_alloc::HEAP.used() / 1024,
        esp_alloc::HEAP.free() / 1024,
    );

    loop {
        let now = clock.now_us();
        let frame_period_us = now.saturating_sub(prev_frame_us).max(1) as u32;
        prev_frame_us = now;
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
            runner.set_dictionary(proto.cfg.family.dictionary(), false, 4);
        }
        if actions.mode_changed {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            runner.invalidate_bg();
        }
        if actions.emit_graph {
            println!("{}", proto.graph_json());
        }
        if actions.emit_cfg {
            println!("{}", proto.cfg);
        }

        // Optional BOOT button resets rolling latency histogram & IMU complementary filter.
        let boot_pressed = boot_btn.is_low();
        if boot_pressed && !prev_boot_pressed {
            lat_hist.reset();
            imu_filter.reset();
            println!("BOOT pressed: reset RollingLogLinearHist & ComplementaryFixed.");
        }
        prev_boot_pressed = boot_pressed;

        // Live zero-float QMI8658 fixed-point read + ComplementaryFixed roll/pitch fusion.
        if let Some(ref mut dev) = imu {
            let dt_us = now.saturating_sub(last_imu_us) as u32;
            if let Ok(fixed) = dev.read_fixed() {
                last_imu_us = now;
                sensor_temp_c_x10 = fixed.temp_c_x10;
                let att = imu_filter.update(fixed.accel_mg, fixed.gyro_mdps, dt_us);
                imu_roll_pitch_x10 = Some((att.roll_deg_x10, att.pitch_deg_x10));
            }
        }

        // Step live 160x120 AprilTag scene + dynamic `[GraphStage; 8]` pipeline.
        let live_n = LIVE_W * LIVE_H;
        let _ = &rx_r8;
        let has_px = proto.graph.has_pixel_ops();
        let has_tag = proto.graph.has_apriltag();
        let step_rep = if has_tag {
            let (recovered_scene, mut s) =
                runner.step(&clock, &dual_exec, live_scene_buf, &mut tag_out);
            live_scene_buf = recovered_scene;
            if has_px {
                let t_cv0 = clock.now_us();
                downsample_r8_to_80x60(&live_scene_buf[..live_n], LIVE_W, LIVE_H, &mut raw_small);
                let _ = execute_graph_r8(
                    &proto.graph,
                    &*raw_small,
                    &mut *stream_buf,
                    &mut *graph_scratch,
                    STREAM_W,
                    STREAM_H,
                );
                s.detect_us = s
                    .detect_us
                    .saturating_add(clock.now_us().saturating_sub(t_cv0) as u32);
            }
            s
        } else {
            tag_out.validated.kept.items.clear();
            tag_out.refined.items.clear();
            let render_us = runner.step_scene_only(&clock, live_scene_buf);
            let t_cv0 = clock.now_us();
            let features = if has_px {
                downsample_r8_to_80x60(&live_scene_buf[..live_n], LIVE_W, LIVE_H, &mut raw_small);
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

        // Drive WS2812 via user `SET led=r,g,b` override OR `lemnos-driver-indicator`.
        if proto.cfg.led_override {
            let [lr, lg, lb] = proto.cfg.led;
            rgb_led.set_color(Rgbw::new(lr, lg, lb, 0));
        } else {
            let elapsed_ms = now.saturating_sub(boot_us) / 1_000;
            let led_pat = if step_rep.detected_count > 0 {
                &LED_LOCKED
            } else {
                &LED_SCANNING
            };
            let [lr, lg, lb] = sample_rgb(led_pat, None, elapsed_ms, 0);
            rgb_led.set_color(Rgbw::new(lr, lg, lb, 0));
        }

        // Update Daedalus telemetry meters.
        let c1_busy_us = dual_exec.take_core1_busy_us();
        if frame_idx > 1 {
            let _ = fps_meter.tick_period(frame_period_us);
            let _ = lat_hist.record(frame_period_us);
            spark_ring.push(frame_period_us);
            let c0_active_us = step_rep
                .render_us
                .saturating_add(step_rep.detect_us)
                .saturating_add(last_draw_us)
                .saturating_add(last_blt_us);
            let _ = core_load.record_core(0, c0_active_us, frame_period_us);
            let _ = core_load.record_core(1, c1_busy_us, frame_period_us);
        }

        let redraw_telemetry = frame_idx <= 2 || frame_idx.is_multiple_of(4);
        let spark_n = if redraw_telemetry {
            spark_ring.copy_ordered_into(&mut spark_buf)
        } else {
            0
        };
        let spark_max_us = spark_ring
            .min_max()
            .map_or(BOARD_CAPS.target_budget_us, |(_, hi)| {
                hi.max(BOARD_CAPS.target_budget_us)
            });

        let sram_free = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
        let psram_heap_free = esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
        let sram_used = SRAM_HEAP_BYTES.saturating_sub(sram_free);
        let psram_heap_used = PSRAM_HEAP_BYTES.saturating_sub(psram_heap_free);
        let psram_total_used = PSRAM_STATIC_BYTES.saturating_add(psram_heap_used);

        let stages = [
            StageBar {
                label: "DET",
                us: step_rep.detect_us,
            },
            StageBar {
                label: "RND",
                us: step_rep.render_us.saturating_add(last_draw_us),
            },
            StageBar {
                label: "BLT",
                us: last_blt_us,
            },
        ];

        let c0_pm = core_load.core_permille(0).unwrap_or(0);
        let c1_pm = core_load.core_permille(1).unwrap_or(0);
        let snap = DashboardSnapshot {
            fps_x10: fps_meter.fps_x10(),
            avg_us: lat_hist.avg_us(),
            p50_us: lat_hist.p50_us(),
            p90_us: lat_hist.p90_us(),
            p99_us: lat_hist.p99_us(),
            max_us: lat_hist.max_us(),
            core_permille: [c0_pm, c1_pm],
            // ESP32-S3 lacks `soc_has_tsens` in `esp-hal` 1.2.3; QMI8658 supplies `sensor_temp_c_x10`.
            soc_temp_c_x10: DeviceStats::TEMP_NA,
            sensor_temp_c_x10,
            sram_used_kb: (sram_used >> 10) as u32,
            psram_used_kb: (psram_total_used >> 10) as u32,
            stages: &stages,
            spark_samples: &spark_buf[..spark_n],
            spark_max_us,
            detected_count: step_rep.detected_count,
            detected_ids: step_rep.detected_ids,
            is_full_search: step_rep.is_full_search,
            uptime_s: (now.saturating_sub(boot_us) / 1_000_000) as u32,
            frame_count: frame_idx,
            drop_count: 0,
            imu_roll_pitch_x10,
            rtc_hms: None,
            extra_line: Some(proto.graph.hud_label()),
            redraw_telemetry,
        };

        // Render live R8 viewport + overlays (+ Card 1 when dirty) into PSRAM FB.
        let (view_slice, view_w, view_h): (&[u8], usize, usize) = if has_px {
            (&*stream_buf, STREAM_W, STREAM_H)
        } else {
            (&live_scene_buf[..live_n], LIVE_W, LIVE_H)
        };
        let t_draw0 = clock.now_us();
        let (dirty_y0, dirty_y1) = draw_r8_live_frame(
            fb,
            &BOARD_CAPS,
            view_slice,
            view_w,
            view_h,
            &tag_out,
            &snap,
        );
        last_draw_us = clock.now_us().saturating_sub(t_draw0) as u32;

        // Push ONLY the modified rows `(dirty_y0..dirty_y1)` to ST7789 over SPI2.
        let t_blt0 = clock.now_us();
        let dirty_h = dirty_y1.saturating_sub(dirty_y0);
        if dirty_h > 0 {
            display
                .blit_window_strided(
                    Window::new(0, dirty_y0 as u16, LCD_WIDTH, dirty_h as u16),
                    fb,
                    FB_STRIDE,
                )
                .expect("ST7789 dirty blit failed");
        }
        last_blt_us = clock.now_us().saturating_sub(t_blt0) as u32;

        // On-demand `SNAP` / `STREAM ON` USB-serial frame emit (zero cost when idle).
        let now_stream = clock.now_us();
        if proto.should_emit_frame(now_stream) {
            if !has_px {
                downsample_r8_to_80x60(&live_scene_buf[..live_n], LIVE_W, LIVE_H, &mut stream_buf);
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

        if now.saturating_sub(last_log_us) >= 1_000_000 {
            last_log_us = now;
            seq = seq.wrapping_add(1);
            let tel = AtlasTelemetry {
                board: "esp32-s3-147b",
                chip: "esp32s3",
                seq,
                fps_x10: snap.fps_x10,
                avg_us: snap.avg_us,
                p50_us: snap.p50_us,
                p90_us: snap.p90_us,
                p99_us: snap.p99_us,
                max_us: snap.max_us,
                tags: step_rep.detected_count,
                heap_used_kb: esp_alloc::HEAP.used() / 1024,
                heap_free_kb: esp_alloc::HEAP.free() / 1024,
                sram_free_kb: Some(sram_free / 1024),
                psram_free_kb: Some(psram_heap_free / 1024),
                temp_c_x10: (sensor_temp_c_x10 != DeviceStats::TEMP_NA)
                    .then_some(sensor_temp_c_x10),
                imu_roll_pitch_x10,
                uptime_s: snap.uptime_s,
                cam: None,
            };
            println!("{tel}");
        }
    }
}
