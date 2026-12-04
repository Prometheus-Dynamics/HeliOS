//! Thin hardware BSP for Waveshare ESP32-S3-LCD-1.47B (SKU 31501) driving the unified
//! `lab-demo-common` Device Stats & Eidos Stretch-Ladder dashboard + **100% On-Chip USB-OTG
//! Composite (`CDC-NCM` Ethernet + `CDC-ACM` Serial) `helios-mcu` Web Server (`bundled-ui-full`)**:
//!
//! - **Core 0 (`PRO_CPU`, bare-metal):** 172x320 ST7789T SPI2 @ 40 MHz, QMI8658 6-axis IMU +
//!   `ComplementaryFixed` orientation, WS2812B-0807 RMT indicator (`GPIO38`), and Eidos
//!   `SequentialExecutor` (`160x120` moving-fiducial tracking or live `BTC4` camera RX).
//! - **Core 1 (`APP_CPU`, `esp-rtos::start_on_second_core_only`):** `USB_FS` (`GPIO20` D+,
//!   `GPIO19` D-) composite `CDC-NCM` + `CDC-ACM`, deterministic `lemnos-contract-net-link`
//!   `10.42.<octet>.1/30` IPv4 identity, zero-`sudo` `#![no_std]` DHCPv4 server (UDP `67->68`,
//!   no Router/DNS options), 4 concurrent TCP `:80` `helios-mcu` HTTP/WS/MJPEG workers serving
//!   `bundled-ui-full` + Styx `#![no_std]` `r8_to_jpeg`, and zero-button ROM download recovery
//!   (`1200`-baud line coding, `b"BOOT!"` over CDC-ACM, or 2 s `GPIO0` hold).

#![no_std]
#![no_main]

extern crate alloc;

mod pins;
mod usb_net;

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing,
};
use eidos_aruco::dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5};
use eidos_core::InlineExecutor;
use eidos_detectors::aruco::{TrackedTagDetector, TrackedTagOutput};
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
    psram::{Psram, PsramConfig},
    rmt::{Channel, PulseCode, Rmt, Tx, TxChannelConfig, TxChannelCreator},
    spi::{
        Mode,
        master::{Config as SpiConfig, Spi},
    },
    time::{Instant, Rate},
};
use helios_mcu::{
    engine::{LoopLatency, PipelineLatency, TagObservation},
    node::SystemMetrics,
};
use lab_demo_common::{
    Clock,
    dashboard::{
        BoardCaps, DashboardSnapshot, PixelOrder, StageBar, draw_chrome, draw_r8_live_frame,
    },
    vision::{
        BenchRow, BenchSuiteSpec, LiveTagRunner, decode_and_detect_btc4, run_bench_suite,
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
    pins::{
        IMU_I2C_FREQ_KHZ, LCD_HEIGHT, LCD_SPI_FREQ_MHZ, LCD_WIDTH, LCD_X_OFFSET, LCD_Y_OFFSET,
    },
    usb_net::{log_fmt, log_line},
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Internal SRAM heap (`128 KiB` primary + `64 KiB` bootloader-reclaimed `dram2_seg` = `192 KiB`,
/// leaving generous DRAM headroom for `.rwtext.hot` IRAM + Core 1's 16 KiB stack + `embassy-usb`!).
const SRAM_HEAP_BYTES: usize = (128 + 64) * 1024;
/// External 8 MB OPI PSRAM heap region (4 MiB).
const PSRAM_HEAP_BYTES: usize = 4 * 1024 * 1024;
const PSRAM_TOTAL_KB: u32 = 8192;

/// Display framebuffer geometry (`172 * 320 * 2 = 110,080 B`, 64-byte multiple).
const FB_STRIDE: usize = (LCD_WIDTH as usize) * 2;
const FB_BYTES: usize = FB_STRIDE * (LCD_HEIGHT as usize);

/// Startup Eidos Stretch-Ladder max resolution (`1920 * 1080 = 2,073,600 B`, 64-byte multiple).
const BENCH_1080P_BYTES: usize = 1920 * 1080;

/// Live moving-fiducial detection resolution: true `1280x720` (720p HD) carved from the idle
/// `2,073,600 B` `bench_buf` in 8 MB Octal PSRAM (zero extra PSRAM!), downscaled 8:1 into the
/// full-width `160x90` 16:9 Compact viewport.
const LIVE_W: usize = 1280;
const LIVE_H: usize = 720;
const LIVE_CELL_PX: usize = 24;

/// Total static buffers carved out of OPI PSRAM (`2,183,680 B` ~= 2,132 KiB; + 4 MiB heap =
/// `6,377,984 B` ~= 6.08 MiB < 8 MiB OPI PSRAM).
const PSRAM_STATIC_BYTES: usize = FB_BYTES + BENCH_1080P_BYTES;

const BOARD_CAPS: BoardCaps = BoardCaps {
    board_name: "ESP32-S3 1.47B",
    chip_label: "240M NCM 8M PS",
    stream_label: "DET 1280X720 720P",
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
            cfg: StripConfig::new(1, Wire::Rgb),
            last: None,
        }
    }

    fn set_color(&mut self, color: Rgbw) {
        if self.last == Some(color) {
            return;
        }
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
    log_fmt(format_args!(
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
    ));
}

fn collect_tag_observations(out: &TrackedTagOutput, dst: &mut [TagObservation; 16]) -> usize {
    let n = out
        .validated
        .kept
        .items
        .len()
        .min(out.refined.items.len())
        .min(dst.len());
    for i in 0..n {
        let d = &out.validated.kept.items[i];
        let r = &out.refined.items[i];
        let mut corners_x10 = [(0i32, 0i32); 4];
        for ci in 0..4 {
            corners_x10[ci] = ((r.corners[ci].x * 10.0) as i32, (r.corners[ci].y * 10.0) as i32);
        }
        dst[i] = TagObservation {
            id: d.id,
            hamming: d.hamming_distance,
            rotation: d.rotation,
            corners_x10,
            translation_mm: None,
            quat_x1000: None,
        };
    }
    n
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    usb_net::clear_download_boot_flag();

    // 128 KiB primary SRAM heap + 64 KiB bootloader-reclaimed `dram2_seg` (`192 KiB` internal SRAM);
    // 4 MiB external OPI PSRAM heap added after Psram::new.
    esp_alloc::heap_allocator!(size: 128 * 1024);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);

    let clock = EspClock;
    let boot_us = clock.now_us();
    let mut delay = Delay::new();

    log_line("================================================================");
    log_fmt(format_args!(
        "esp32-s3-lcd-1.47b USB-NCM + HELIOS-MCU: {}x{} @ {} MHz SPI | 240MHz + 8MB OPI PSRAM",
        LCD_WIDTH, LCD_HEIGHT, LCD_SPI_FREQ_MHZ
    ));
    log_line("================================================================");

    // 1. Map 8 MB Octal PSRAM BEFORE booting Core 1 so DCache/MMU setup runs single-core.
    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    log_fmt(format_args!(
        "OPI PSRAM mapped: ptr={:p} size={} B ({} MB)",
        psram_ptr,
        psram_len,
        psram_len / (1024 * 1024)
    ));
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
    let (psram_heap, _) = rest.split_at_mut(PSRAM_HEAP_BYTES);

    // SAFETY: `psram_heap` is a disjoint `'static` slice in mapped external PSRAM.
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            psram_heap.as_mut_ptr(),
            psram_heap.len(),
            MemoryCapability::External.into(),
        ));
    }

    // 2. Launch dedicated Core 1 (`APP_CPU`) USB-OTG Composite CDC-NCM + CDC-ACM + DHCPv4 + HTTP :80.
    // Core 0 stays 100% bare-metal and NEVER invokes any `esp-rtos` / `embassy` API.
    let net_info = usb_net::start_usb_net_on_core1(
        peripherals.CPU_CTRL,
        peripherals.FROM_CPU_INTR1,
        peripherals.TIMG0,
        peripherals.USB_FS,
        peripherals.GPIO20,
        peripherals.GPIO19,
        LIVE_W as u16,
        LIVE_H as u16,
    );
    log_fmt(format_args!(
        "Heap ready: 128 KiB SRAM + 4 MiB OPI PSRAM (free={} B) | Core 1 USB-NCM ONLINE ({})",
        esp_alloc::HEAP.free(),
        net_info.ip_label
    ));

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
            log_fmt(format_args!(
                "Lemnos QMI8658 ready @ 0x{:02x}: WHO_AM_I=0x{:02x} REV=0x{:02x} | temp={}.{}C",
                dev.config().address,
                who,
                rev,
                fixed.temp_c_x10 / 10,
                fixed.temp_c_x10.unsigned_abs() % 10,
            ));
        }
    } else {
        log_line("WARNING: QMI8658 not detected on I2C0 (GPIO47/48)");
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
    log_fmt(format_args!(
        "Lemnos ST7789T ready ({}x{}, {:?})",
        info.width, info.height, info.format
    ));

    // 6. Startup Eidos Stretch-Ladder benchmarks on Core 0 (`InlineExecutor`) while Core 1
    //    is already serving USB CDC-NCM + DHCPv4 + HTTP :80!
    let seq_exec = InlineExecutor;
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
            run_bench_suite_coarse(&clock, &seq_exec, spec, bbuf, || esp_alloc::HEAP.used())
        } else {
            run_bench_suite(&clock, &seq_exec, spec, bbuf, || esp_alloc::HEAP.used())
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
    log_line("Dashboard chrome painted & Backlight ON (GPIO46). Entering live loop.");

    // 8. Live 1280x720 (720p) moving-tag runner + live USB CDC-ACM BTC4 camera RX.
    let (rx_payload, rx_rest) = bbuf.split_at_mut(76_800);
    let (rx_r8_slice, rx_rest) = rx_rest.split_at_mut(307_200);
    let mut rx_r8 = rx_r8_slice;
    let mut live_scene_buf = &mut rx_rest[..LIVE_W * LIVE_H];

    let mut runner = LiveTagRunner::new_coarse(
        &DICT_APRILTAG_16H5,
        LIVE_W,
        LIVE_H,
        LIVE_CELL_PX,
        [0, 7],
        true,
        8,
    );
    let mut tag_out = TrackedTagOutput::default();
    for _ in 0..8 {
        let (back, _) = runner.step(&clock, &seq_exec, live_scene_buf, &mut tag_out);
        live_scene_buf = back;
    }
    let mut live_rx_tracker = TrackedTagDetector::new_fast(&DICT_APRILTAG_16H5);
    let mut live_rx_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut last_live_rx_us: u64 = 0;

    let mut fps_meter = FpsMeter::with_ema_shift(2);
    let mut lat_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut det_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut core_load = CoreLoadTracker::<2>::with_ema_shift(2);
    let mut spark_ring = SampleRing::<u32, 48>::new();
    let mut spark_buf = [0u32; 48];
    let mut obs_buf = [TagObservation::default(); 16];

    let mut frame_idx: u32 = 0;
    let mut prev_frame_us = clock.now_us();
    let mut last_imu_us = prev_frame_us;
    let mut last_draw_us: u32 = 0;
    let mut last_blt_us: u32 = 0;
    let mut boot_down_since_us: Option<u64> = None;

    loop {
        // Optional physical `GPIO0` BOOT button: short press resets stats; >= 2 s hold reboots
        // straight into ROM download mode (alongside 1200-baud and `BOOT!` over CDC-ACM).
        let now_btn = clock.now_us();
        if boot_btn.is_low() {
            match boot_down_since_us {
                None => {
                    boot_down_since_us = Some(now_btn);
                    lat_hist.reset();
                    det_hist.reset();
                    imu_filter.reset();
                    log_line("BOOT pressed: reset histogram & IMU filter (hold 2s for ROM download)");
                }
                Some(t0) if now_btn.saturating_sub(t0) >= 2_000_000 => {
                    usb_net::reboot_to_rom_download();
                }
                _ => {}
            }
        } else {
            boot_down_since_us = None;
        }

        // Check Core 1 CDC-ACM mailbox for live P4 OV5647 `BTC4` camera frames.
        if let Some((meta, frames_ok, crc_errors)) = usb_net::take_pending_btc4(rx_payload) {
            let rx_now = clock.now_us();
            last_live_rx_us = rx_now;
            let frame_period_us = rx_now.saturating_sub(prev_frame_us).max(1) as u32;
            prev_frame_us = rx_now;
            frame_idx = frame_idx.wrapping_add(1);

            let w = usize::from(meta.width);
            let h = usize::from(meta.height);
            let (rx_back, rx_rep) = decode_and_detect_btc4(
                &clock,
                &seq_exec,
                &mut live_rx_tracker,
                &rx_payload[..meta.payload_len],
                w,
                h,
                rx_r8,
                &mut tag_out,
            );
            rx_r8 = rx_back;
            let _ = live_rx_hist.record(rx_rep.detect_us);

            let elapsed_ms = rx_now.saturating_sub(boot_us) / 1_000;
            let led_pat = if rx_rep.detected_count > 0 {
                &LED_LOCKED
            } else {
                &LED_SCANNING
            };
            let [lr, lg, lb] = sample_rgb(led_pat, None, elapsed_ms, 0);
            rgb_led.set_color(Rgbw::new(lr, lg, lb, 0));

            let _ = fps_meter.tick_period(frame_period_us);
            let _ = lat_hist.record(frame_period_us);
            spark_ring.push(rx_rep.detect_us);
            let c0_active_us = rx_rep
                .decode_us
                .saturating_add(rx_rep.detect_us)
                .saturating_add(last_draw_us)
                .saturating_add(last_blt_us);
            let _ = core_load.record_core(0, c0_active_us, frame_period_us);
            let _ = core_load.record_core(1, 0, frame_period_us);

            let spark_n = spark_ring.copy_ordered_into(&mut spark_buf);
            let spark_max_us = spark_ring
                .min_max()
                .map_or(BOARD_CAPS.target_budget_us, |(_, hi)| {
                    hi.max(BOARD_CAPS.target_budget_us)
                });
            let sram_free = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
            let psram_heap_free = esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
            let sram_used = SRAM_HEAP_BYTES.saturating_sub(sram_free);
            let psram_total_used =
                PSRAM_STATIC_BYTES.saturating_add(PSRAM_HEAP_BYTES.saturating_sub(psram_heap_free));
            let c0_pm = core_load.core_permille(0).unwrap_or(0);
            let uptime_s = (rx_now.saturating_sub(boot_us) / 1_000_000) as u32;

            // Publish telemetry & live grayscale preview to Core 1 `helios-mcu` HTTP/WS server.
            let obs_n = collect_tag_observations(&tag_out, &mut obs_buf);
            let metrics = SystemMetrics {
                at_ms: elapsed_ms,
                uptime_s,
                core_permille: [c0_pm, if usb_net::is_link_up() { 150 } else { 20 }],
                core_count: 2,
                sram_total_bytes: SRAM_HEAP_BYTES as u32,
                sram_used_bytes: sram_used as u32,
                psram_total_bytes: PSRAM_TOTAL_KB * 1024,
                psram_used_bytes: psram_total_used as u32,
                temp_c_x10: (sensor_temp_c_x10 != DeviceStats::TEMP_NA).then_some(sensor_temp_c_x10),
                orion_peers_ready: u16::from(usb_net::is_link_up()),
                orion_revision: 1,
            };
            let latency = PipelineLatency {
                fps_x10: fps_meter.fps_x10(),
                det_avg_us: live_rx_hist.avg_us(),
                det_p50_us: live_rx_hist.p50_us(),
                det_p90_us: live_rx_hist.p90_us(),
                det_p99_us: live_rx_hist.p99_us(),
                det_max_us: live_rx_hist.max_us(),
                loop_avg_us: lat_hist.avg_us(),
                isp_us: rx_rep.decode_us,
                ticks_processed: frames_ok,
                ticks_failed: crc_errors,
            };
            let loop_latency = LoopLatency {
                avg_us: lat_hist.avg_us(),
                p50_us: lat_hist.p50_us(),
                p90_us: lat_hist.p90_us(),
                p99_us: lat_hist.p99_us(),
                max_us: lat_hist.max_us(),
            };
            usb_net::publish_telemetry_and_preview(
                metrics,
                rx_now.saturating_mul(1_000),
                latency,
                loop_latency,
                &obs_buf[..obs_n],
                &rx_r8[..w * h],
                meta.width,
                meta.height,
            );

            let stages = [
                StageBar {
                    label: "DET",
                    us: rx_rep.detect_us,
                },
                StageBar {
                    label: "DEC",
                    us: rx_rep.decode_us.saturating_add(last_draw_us),
                },
                StageBar {
                    label: "BLT",
                    us: last_blt_us,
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
                core_permille: [c0_pm, if usb_net::is_link_up() { 150 } else { 20 }],
                soc_temp_c_x10: DeviceStats::TEMP_NA,
                sensor_temp_c_x10,
                sram_used_kb: (sram_used >> 10) as u32,
                psram_used_kb: (psram_total_used >> 10) as u32,
                stages: &stages,
                spark_samples: &spark_buf[..spark_n],
                spark_max_us,
                detected_count: rx_rep.detected_count,
                detected_ids: ids4,
                is_full_search: rx_rep.is_full_search,
                uptime_s,
                frame_count: frames_ok,
                drop_count: crc_errors,
                imu_roll_pitch_x10,
                rtc_hms: None,
                extra_line: Some(net_info.live_ip_label),
                redraw_telemetry: true,
            };

            let t_draw0 = clock.now_us();
            let (dirty_y0, dirty_y1) =
                draw_r8_live_frame(fb, &BOARD_CAPS, &rx_r8[..w * h], w, h, &tag_out, &snap);
            last_draw_us = clock.now_us().saturating_sub(t_draw0) as u32;

            let t_blt0 = clock.now_us();
            let dirty_h = dirty_y1.saturating_sub(dirty_y0);
            if dirty_h > 0 {
                display
                    .blit_window_strided(
                        Window::new(0, dirty_y0 as u16, LCD_WIDTH, dirty_h as u16),
                        fb,
                        FB_STRIDE,
                    )
                    .expect("ST7789 live RX blit failed");
            }
            last_blt_us = clock.now_us().saturating_sub(t_blt0) as u32;

            if frame_idx.is_multiple_of(15) {
                log_fmt(format_args!(
                    "[LIVE-RX] seq={} {}x{} ok={} err={} | dec={}us det={}us | AVG={}us P50={}us P90={}us P99={}us MAX={}us | tags={} {:?} | ncm={} dhcp={} http={}",
                    meta.seq,
                    meta.width,
                    meta.height,
                    frames_ok,
                    crc_errors,
                    rx_rep.decode_us,
                    rx_rep.detect_us,
                    live_rx_hist.avg_us(),
                    live_rx_hist.p50_us(),
                    live_rx_hist.p90_us(),
                    live_rx_hist.p99_us(),
                    live_rx_hist.max_us(),
                    rx_rep.detected_count,
                    &rx_rep.detected_ids[..rx_rep.detected_count.min(6)],
                    u8::from(usb_net::is_link_up()),
                    usb_net::dhcp_leases(),
                    usb_net::http_requests(),
                ));
            }
            continue;
        }

        if last_live_rx_us != 0 && clock.now_us().saturating_sub(last_live_rx_us) < 12_000_000 {
            continue;
        }

        let now = clock.now_us();
        let frame_period_us = now.saturating_sub(prev_frame_us).max(1) as u32;
        prev_frame_us = now;
        frame_idx = frame_idx.wrapping_add(1);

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

        // Step live 160x120 AprilTag 16h5 scene + Core 0 SequentialExecutor TrackedTagDetector.
        let (recovered_scene, step_rep) =
            runner.step(&clock, &seq_exec, live_scene_buf, &mut tag_out);
        live_scene_buf = recovered_scene;

        let elapsed_ms = now.saturating_sub(boot_us) / 1_000;
        let led_pat = if step_rep.detected_count > 0 {
            &LED_LOCKED
        } else {
            &LED_SCANNING
        };
        let [lr, lg, lb] = sample_rgb(led_pat, None, elapsed_ms, 0);
        rgb_led.set_color(Rgbw::new(lr, lg, lb, 0));

        if frame_idx > 1 {
            let _ = fps_meter.tick_period(frame_period_us);
            let _ = lat_hist.record(frame_period_us);
            let _ = det_hist.record(step_rep.detect_us);
            spark_ring.push(frame_period_us);
            let c0_active_us = step_rep
                .render_us
                .saturating_add(step_rep.detect_us)
                .saturating_add(last_draw_us)
                .saturating_add(last_blt_us);
            let _ = core_load.record_core(0, c0_active_us, frame_period_us);
            let _ = core_load.record_core(1, 0, frame_period_us);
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

        let c0_pm = core_load.core_permille(0).unwrap_or(0);
        let c1_pm = if usb_net::is_link_up() { 120 } else { 20 };
        let uptime_s = (now.saturating_sub(boot_us) / 1_000_000) as u32;

        // Publish live telemetry, tags, and 160x120 preview frame to Core 1 `helios-mcu`.
        let obs_n = collect_tag_observations(&tag_out, &mut obs_buf);
        let metrics = SystemMetrics {
            at_ms: elapsed_ms,
            uptime_s,
            core_permille: [c0_pm, c1_pm],
            core_count: 2,
            sram_total_bytes: SRAM_HEAP_BYTES as u32,
            sram_used_bytes: sram_used as u32,
            psram_total_bytes: PSRAM_TOTAL_KB * 1024,
            psram_used_bytes: psram_total_used as u32,
            temp_c_x10: (sensor_temp_c_x10 != DeviceStats::TEMP_NA).then_some(sensor_temp_c_x10),
            orion_peers_ready: u16::from(usb_net::is_link_up()),
            orion_revision: 1,
        };
        let latency = PipelineLatency {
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
        };
        let loop_latency = LoopLatency {
            avg_us: lat_hist.avg_us(),
            p50_us: lat_hist.p50_us(),
            p90_us: lat_hist.p90_us(),
            p99_us: lat_hist.p99_us(),
            max_us: lat_hist.max_us(),
        };
        usb_net::publish_telemetry_and_preview(
            metrics,
            now.saturating_mul(1_000),
            latency,
            loop_latency,
            &obs_buf[..obs_n],
            live_scene_buf,
            LIVE_W as u16,
            LIVE_H as u16,
        );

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

        let snap = DashboardSnapshot {
            fps_x10: fps_meter.fps_x10(),
            avg_us: lat_hist.avg_us(),
            p50_us: lat_hist.p50_us(),
            p90_us: lat_hist.p90_us(),
            p99_us: lat_hist.p99_us(),
            max_us: lat_hist.max_us(),
            core_permille: [c0_pm, c1_pm],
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
            uptime_s,
            frame_count: frame_idx,
            drop_count: 0,
            imu_roll_pitch_x10,
            rtc_hms: None,
            extra_line: Some(net_info.ip_label),
            redraw_telemetry,
        };

        let t_draw0 = clock.now_us();
        let (dirty_y0, dirty_y1) = draw_r8_live_frame(
            fb,
            &BOARD_CAPS,
            live_scene_buf,
            LIVE_W,
            LIVE_H,
            &tag_out,
            &snap,
        );
        last_draw_us = clock.now_us().saturating_sub(t_draw0) as u32;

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

        if frame_idx.is_multiple_of(30) {
            let (roll_x10, pitch_x10) = imu_roll_pitch_x10.unwrap_or((0, 0));
            log_fmt(format_args!(
                "dash: f={} fps={}.{} avg={}us p50={}us p90={}us p99={}us max={}us | sr={}/{}K ps={}/{}K | imu_t={}.{}C r={}.{} p={}.{} | det={}us blt={}us | tags={} {:?} | {} ncm={} dhcp={} http={}",
                frame_idx,
                snap.fps_x10 / 10,
                snap.fps_x10 % 10,
                snap.avg_us,
                snap.p50_us,
                snap.p90_us,
                snap.p99_us,
                snap.max_us,
                snap.sram_used_kb,
                BOARD_CAPS.sram_total_kb,
                snap.psram_used_kb,
                BOARD_CAPS.psram_total_kb,
                sensor_temp_c_x10 / 10,
                sensor_temp_c_x10.unsigned_abs() % 10,
                roll_x10 / 10,
                roll_x10.unsigned_abs() % 10,
                pitch_x10 / 10,
                pitch_x10.unsigned_abs() % 10,
                step_rep.detect_us,
                last_blt_us,
                step_rep.detected_count,
                &step_rep.detected_ids[..step_rep.detected_count.min(4)],
                net_info.ip_label,
                u8::from(usb_net::is_link_up()),
                usb_net::dhcp_leases(),
                usb_net::http_requests(),
            ));
        }
    }
}
