//! The Waveshare ESP32-P4-WIFI6-POE-ETH with the `10.1-DSI-TOUCH-A` panel (800x1280 JD9365DA over 2-lane
//! MIPI-DSI) and an OV5647 on its MIPI-CSI port, running the HeliOS core loop (`helios_mcu::run`) as
//! [`board::P4Board`] with a triple-buffered [`dsi_screen::DsiScreen`] and all three modules: the screen, the
//! vision, and the camera ([`camera::Ov5647Camera`], 1280x720 UYVY through the chip's inline ISP). Without the
//! camera (absent, or its self-check failed) the pipeline runs on the rendered scene.
//!
//! Sources (see `coord/boards.md`):
//! - Schematic: `ESP32-P4-WIFI6-POE-ETH-Schematic.pdf`
//!   - Shared MIPI-DSI (`J1`) / MIPI-CSI (`J3`) / `ES8311` (`U10`) I2C0 bus:
//!     `ESP_I2C_SCL = GPIO8`, `ESP_I2C_SDA = GPIO7` (2.2 kOhm pull-ups)
//!   - Type-C UART0 via CH343P: `TX = GPIO37`, `RX = GPIO38` (`esp-println` feature `"uart"`)
//!   - Stacked 32 MB 16-line DDR Hex PSRAM (`ESP32-P4NRW32`) @ 250 MHz (`MPLL 500 MHz / 2`)
//! - Display driver: `waveshare/esp_lcd_jd9365_10_1` v2.0.0 + `waveshare/esp32_p4_platform` v2.0.1
//! - Camera sensor driver: `lemnos-driver-ov5647` (`no_std`, SCCB over I2C0 `0x36`, ID `0x5647`).
//! - MIPI-CSI RX: `src/csi.rs` (upstream Espressif `esp-idf` v5.5 `mipi_csi_hal.c` +
//!   `esp_cam_ctlr_csi.c` + `dw_gdma_ll.h` over `esp32p4` 0.3.0 PAC + `VDMA_CH1`).
//! - Auto exposure and white balance: `styx_simd::isp::ae_awb`.
//! - Fiducial tracking: `eidos-aruco` + `eidos-detectors` (`TrackedTagDetector`, `AprilTag16h5`).

#![no_std]
#![no_main]

extern crate alloc;

mod board;
mod camera;
mod csi;
mod dsi_screen;
mod dual_core;
#[cfg(any(feature = "hires-probe", feature = "clip-capture"))]
mod hires_and_clip;
mod jd9365;

use alloc::{boxed::Box, vec::Vec};
use core::cell::RefCell;

use daedalus_cpu::chip::DeviceStats;
use eidos_aruco::dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5, DICT_APRILTAG_36H11};
use embedded_hal::{delay::DelayNs, i2c::I2c as EhI2c};
use embedded_hal_bus::i2c::RefCellDevice;
use esp32p4::{LP_PERI, LP_TSENS};
use esp_alloc::{HeapRegion, MemoryCapability};
use esp_backtrace as _;
use esp_hal::{
    Blocking,
    clock::CpuClock,
    delay::Delay,
    i2c::master::{Config as I2cConfig, I2c, SoftwareTimeout},
    mipi_dsi::{Config as MipiDsiConfig, DataLanes, MipiDsi},
    peripherals::{MIPI_DSI_BRIDGE, MIPI_DSI_HOST, VDMA},
    psram::{Psram, PsramConfig},
    time::{Duration, Instant, Rate},
};
use helios_mcu::{
    Clock, Identity, Memory, Modules, OrionLink, Vision,
    dashboard::{BoardCaps, PixelOrder, draw_chrome},
    esp::EspClock,
    vision::{BenchSuiteSpec, LiveTagRunner},
};
use lemnos_driver_ov5647::Ov5647;
use styx_format::{FourCc, MediaFormat, Resolution, plane_sizes};

use crate::{
    board::{LinkDelay, P4Board, Uart0, serve_link},
    camera::{BYTES_CAM_UYVY, CamBus, H_CAM, OV5647_720P_RAW8_LANE_MBPS, Ov5647Camera, W_CAM, camera_tracker},
    csi::{MipiCsiRx, cache_invalidate_psram, cache_writeback_psram},
    dsi_screen::DsiScreen,
    dual_core::DualCoreExecutor,
    jd9365::{
        DSI_LANE_BIT_RATE_MBPS, FRAME_BYTES, LCD_HEIGHT, LCD_WIDTH, dpi_config_rgb565,
        init_10_1_dsi_touch_a_traced,
    },
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Exact 5:2 SWAR downsample constants kept for optional clip-replay.
#[cfg(feature = "clip-replay")]
const W_QVGA: usize = 320;
#[cfg(feature = "clip-replay")]
const H_QVGA: usize = 240;

const W_480P: usize = 640;
const H_480P: usize = 480;
#[cfg(feature = "clip-capture")]
const BYTES_480P: usize = W_480P * H_480P;

const W_720P: usize = 1280;
const H_720P: usize = 720;

const W_1080P: usize = 1920;
const H_1080P: usize = 1080;
const BYTES_1080P: usize = W_1080P * H_1080P;

const I2C_FREQ_KHZ: u32 = 100;
/// `216 KiB` primary L2MEM heap + `64 KiB` bootloader-reclaimed `dram2_seg` (`0x4ffa_dfc0..0x4ffb_efc0`)
/// = `280 KiB` internal 400 MHz L2MEM heap (leaving `48.7 KiB` internal L2MEM for `.rwtext.hot` +
/// `71.1 KiB` Core 0 `.stack` while keeping 100% of Eidos's ~254 KiB hot buffers on-chip!).
const L2_HEAP_BYTES: usize = (216 + 64) * 1024;
const PSRAM_HEAP_BYTES: usize = 12 * 1024 * 1024;
const PSRAM_STATIC_BYTES: usize = 3 * FRAME_BYTES + 2 * BYTES_CAM_UYVY + BYTES_1080P;
const PSRAM_TOTAL_KB: u32 = 32 * 1024;

const BOARD_CAPS: BoardCaps = BoardCaps {
    board_name: "ESP32-P4 10.1",
    chip_label: "400M 2C 32M PS",
    stream_label: "SYN 640X480 16H5",
    width: LCD_WIDTH,
    height: LCD_HEIGHT,
    order: PixelOrder::LittleEndian,
    core_count: 2,
    sram_total_kb: (L2_HEAP_BYTES >> 10) as u32,
    psram_total_kb: PSRAM_TOTAL_KB,
    target_budget_us: 15_724,
};

/// The startup benchmarks: 480p full searches, 720p and 1080p coarse.
static BENCH: [BenchSuiteSpec; 7] = [
    BenchSuiteSpec {
        label: "480P 16H5",
        dict: &DICT_APRILTAG_16H5,
        ids: [0, 7],
        width: W_480P,
        height: H_480P,
        cell_px: 13,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "480P AR4",
        dict: &DICT_4X4_50,
        ids: [7, 22],
        width: W_480P,
        height: H_480P,
        cell_px: 13,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "480P 36H11",
        dict: &DICT_APRILTAG_36H11,
        ids: [3, 11],
        width: W_480P,
        height: H_480P,
        cell_px: 11,
        coarse: false,
    },
    BenchSuiteSpec {
        label: "720P AR4",
        dict: &DICT_4X4_50,
        ids: [7, 22],
        width: W_720P,
        height: H_720P,
        cell_px: 20,
        coarse: true,
    },
    BenchSuiteSpec {
        label: "720P 36H11",
        dict: &DICT_APRILTAG_36H11,
        ids: [3, 11],
        width: W_720P,
        height: H_720P,
        cell_px: 18,
        coarse: true,
    },
    BenchSuiteSpec {
        label: "1080P AR4",
        dict: &DICT_4X4_50,
        ids: [7, 22],
        width: W_1080P,
        height: H_1080P,
        cell_px: 30,
        coarse: true,
    },
    BenchSuiteSpec {
        label: "1080P 36H11",
        dict: &DICT_APRILTAG_36H11,
        ids: [3, 11],
        width: W_1080P,
        height: H_1080P,
        cell_px: 26,
        coarse: true,
    },
];

fn read_reg8<I: EhI2c>(i2c: &mut I, addr: u8, reg: u8) -> Option<u8> {
    let mut b = [0u8; 1];
    i2c.write_read(addr, &[reg], &mut b).ok().map(|()| b[0])
}

fn read_reg16_be<I: EhI2c>(i2c: &mut I, addr: u8, reg: u16) -> Option<[u8; 2]> {
    let mut b = [0u8; 2];
    i2c.write_read(addr, &reg.to_be_bytes(), &mut b)
        .ok()
        .map(|()| b)
}

fn read_reg16_n<I: EhI2c, const N: usize>(i2c: &mut I, addr: u8, reg: u16) -> Option<[u8; N]> {
    let mut b = [0u8; N];
    i2c.write_read(addr, &reg.to_be_bytes(), &mut b)
        .ok()
        .map(|()| b)
}

fn probe_i2c_device<I: EhI2c>(i2c: &mut I, addr: u8) {
    match addr {
        0x18 => {
            let id1 = read_reg8(i2c, addr, 0xFD);
            let id2 = read_reg8(i2c, addr, 0xFE);
            let ver = read_reg8(i2c, addr, 0xFF);
            helios_mcu::log!(
                "    -> ES8311 audio codec: ID1={:?} ID2={:?} VER={:?}",
                id1, id2, ver
            );
        }
        0x36 => {
            if let Some([hi, lo]) = read_reg16_be(i2c, addr, 0x300A) {
                helios_mcu::log!(
                    "    -> OV5647 camera sensor: reg 0x300A..0B = 0x{:02x}{:02x}",
                    hi, lo
                );
            }
        }
        0x45 => {
            let r80 = read_reg8(i2c, addr, 0x80);
            let r81 = read_reg8(i2c, addr, 0x81);
            let r82 = read_reg8(i2c, addr, 0x82);
            let r85 = read_reg8(i2c, addr, 0x85);
            helios_mcu::log!(
                "    -> Waveshare DSI MCU: reg80={:?} reg81={:?} reg82={:?} reg85={:?}",
                r80, r81, r82, r85
            );
        }
        0x14 | 0x5D => {
            if let Some(hdr) = read_reg16_n::<_, 10>(i2c, addr, 0x8140) {
                let s = core::str::from_utf8(&hdr[..4]).unwrap_or("?");
                let fw = u16::from_le_bytes([hdr[4], hdr[5]]);
                helios_mcu::log!("    -> GT9xx touch: product={:?} fw={:#06x}", s, fw);
            }
        }
        _ => {
            let r00 = read_reg8(i2c, addr, 0x00);
            helios_mcu::log!("    -> generic I2C device: reg8(0x00)={:?}", r00);
        }
    }
}

fn scan_i2c_bus<I: EhI2c>(i2c: &mut I, delay: &mut Delay, label: &str) -> Vec<u8> {
    helios_mcu::log!(
        "I2C0 scan [{}] (SCL=GPIO8, SDA=GPIO7, {} kHz, 0x08..=0x77):",
        label, I2C_FREQ_KHZ
    );
    let mut found_addrs = Vec::<u8>::new();
    for addr in 0x08u8..=0x77 {
        let mut dummy = [0u8; 1];
        let ack = i2c.write(addr, &[]).is_ok() || i2c.read(addr, &mut dummy).is_ok();
        if ack {
            found_addrs.push(addr);
            helios_mcu::log!("  I2C ACK at 0x{:02x}", addr);
            probe_i2c_device(i2c, addr);
            delay.delay_ms(2);
        }
    }
    helios_mcu::log!(
        "I2C0 scan [{}] complete: {} device(s) found: {:02x?}",
        label,
        found_addrs.len(),
        found_addrs
    );
    found_addrs
}

/// Timeout-bounded MIPI-DSI DCS BTA read (assumes `MipiDsi::dbi(0)` has set LP command mode).
fn dcs_read_bounded(cmd: u8, out: &mut [u8], timeout_us: u64) -> Result<usize, (u32, u32, u32)> {
    const DT_SET_MAX_RETURN_PKT: u8 = 0x37;
    const DT_DCS_READ_0: u8 = 0x06;

    let h = MIPI_DSI_HOST::regs();
    let max_ret = out.len() as u16;
    let t0 = Instant::now().duration_since_epoch().as_micros();

    let _ = h.int_st0().read().bits();
    let _ = h.int_st1().read().bits();

    while h.cmd_pkt_status().read().gen_cmd_full().bit_is_set() {
        if Instant::now().duration_since_epoch().as_micros().saturating_sub(t0) > timeout_us {
            return Err((
                h.cmd_pkt_status().read().bits(),
                h.int_st0().read().bits(),
                h.int_st1().read().bits(),
            ));
        }
    }
    h.gen_hdr().write(|w| unsafe {
        w.gen_vc().bits(0);
        w.gen_dt().bits(DT_SET_MAX_RETURN_PKT);
        w.gen_wc_lsbyte().bits((max_ret & 0xFF) as u8);
        w.gen_wc_msbyte().bits((max_ret >> 8) as u8)
    });

    h.mode_cfg().modify(|_, w| w.cmd_video_mode().set_bit());
    h.pckhdl_cfg().modify(|_, w| w.bta_en().set_bit());
    h.gen_vcid().modify(|_, w| unsafe { w.rx().bits(0) });

    while h.cmd_pkt_status().read().gen_cmd_full().bit_is_set() {
        if Instant::now().duration_since_epoch().as_micros().saturating_sub(t0) > timeout_us {
            return Err((
                h.cmd_pkt_status().read().bits(),
                h.int_st0().read().bits(),
                h.int_st1().read().bits(),
            ));
        }
    }
    h.gen_hdr().write(|w| unsafe {
        w.gen_vc().bits(0);
        w.gen_dt().bits(DT_DCS_READ_0);
        w.gen_wc_lsbyte().bits(cmd);
        w.gen_wc_msbyte().bits(0)
    });

    while h.cmd_pkt_status().read().gen_rd_cmd_busy().bit_is_set() {
        if Instant::now().duration_since_epoch().as_micros().saturating_sub(t0) > timeout_us {
            return Err((
                h.cmd_pkt_status().read().bits(),
                h.int_st0().read().bits(),
                h.int_st1().read().bits(),
            ));
        }
    }
    while h.cmd_pkt_status().read().gen_pld_r_empty().bit_is_set() {
        if Instant::now().duration_since_epoch().as_micros().saturating_sub(t0) > timeout_us {
            return Err((
                h.cmd_pkt_status().read().bits(),
                h.int_st0().read().bits(),
                h.int_st1().read().bits(),
            ));
        }
    }

    let mut count = 0usize;
    while !h.cmd_pkt_status().read().gen_pld_r_empty().bit_is_set() {
        let word = h.gen_pld_data().read().bits();
        for i in 0..4 {
            if count < out.len() {
                out[count] = ((word >> (8 * i)) & 0xFF) as u8;
                count += 1;
            }
        }
    }
    Ok(count)
}

/// Powers up ESP32-P4's onboard `LP_TSENS` (`0x5012_F000`, `clk_div = 6`, `-10..80 C` default
/// range per `esp-idf` v5.5 `components/hal/esp32p4/include/hal/temperature_sensor_ll.h`).
fn init_p4_tsens() {
    // SAFETY: `LP_PERI` and `LP_TSENS` are exclusively configured here for die temp readback.
    unsafe {
        let lp_peri = &*LP_PERI::ptr();
        lp_peri.clk_en().modify(|_, w| w.ck_en_lp_tsens().set_bit());
        let tsens = &*LP_TSENS::ptr();
        tsens.clk_conf().modify(|_, w| w.clk_en().set_bit());
        tsens.ctrl().modify(|_, w| {
            w.clk_div().bits(6);
            w.power_up_force().set_bit();
            w.power_up().set_bit()
        });
    }
}

/// Reads ESP32-P4 die temperature in tenths of degrees Celsius (`temp_c_x10`, e.g. `435` = `43.5 C`)
/// from `LP_TSENS.CTRL.OUT` using Espressif's integer transfer function (`offset = -1`,
/// `C = 0.4386 * raw - (-1) * 27.88 - 20.52 = 0.4386 * raw + 7.36`).
fn read_p4_temp_c_x10() -> i16 {
    // SAFETY: read-only access to `LP_TSENS.CTRL`.
    let ctrl = unsafe { (&*LP_TSENS::ptr()).ctrl().read() };
    let raw = i32::from(ctrl.out().bits());
    if raw == 0 && !ctrl.ready().bit_is_set() {
        return DeviceStats::TEMP_NA;
    }
    // `raw * 4386 + 73600` in 1/10_000 C -> divide by 1000 for 1/10 C.
    let c_x10 = (raw * 4386 + 73_600 + 500) / 1000;
    c_x10.clamp(-400, 1250) as i16
}

/// Drains any stale pending VSYNC flag that fired while the CPU was rendering, then waits for
/// one FRESH VSYNC edge with a hard timeout so a stalled `VDMA_CH0` / DSI bridge can NEVER hang
/// the firmware indefinitely. Returns `true` if VSYNC fired within `timeout_us`.
#[inline]
fn wait_fresh_vsync_bounded(clock: &EspClock, timeout_us: u64) -> bool {
    wait_fresh_vsync_with_poll(clock, timeout_us, || {})
}

#[inline]
fn wait_fresh_vsync_with_poll<F: FnMut()>(
    clock: &EspClock,
    timeout_us: u64,
    mut on_idle: F,
) -> bool {
    let brg = MIPI_DSI_BRIDGE::regs();
    brg.int_clr().write(|w| w.vsync().clear_bit_by_one());
    let t0 = clock.now_us();
    while !brg.int_raw().read().vsync().bit_is_set() {
        on_idle();
        if clock.now_us().saturating_sub(t0) >= timeout_us {
            return false;
        }
    }
    brg.int_clr().write(|w| w.vsync().clear_bit_by_one());
    true
}

/// Logs live MIPI-DSI Bridge, Host, and VDMA_CH0 health registers (checking for FIFO underrun
/// or channel stall). Clears `underrun` after reading so subsequent calls detect fresh underruns.
fn log_dsi_diag(tag: &str) {
    let brg = MIPI_DSI_BRIDGE::regs();
    let host = MIPI_DSI_HOST::regs();
    let dma = VDMA::regs();
    let raw = brg.int_raw().read();
    let underrun = raw.underrun().bit_is_set();
    let vsync = raw.vsync().bit_is_set();
    let st0 = host.int_st0().read().bits();
    let st1 = host.int_st1().read().bits();
    let chen0 = dma.chen0().read().bits();
    let ch0_st = dma.ch(0).status0().read().bits();
    if underrun {
        brg.int_clr().write(|w| w.underrun().clear_bit_by_one());
    }
    helios_mcu::log!(
        "DSI DIAG [{}]: underrun={} vsync={} host_st=({:#x},{:#x}) vdma_chen0={:#x} ch0_st={:#x}",
        tag, underrun, vsync, st0, st1, chen0, ch0_st
    );
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    // 216 KiB primary L2MEM heap + 64 KiB bootloader-reclaimed `dram2_seg` (`280 KiB` total
    // internal 400 MHz L2MEM heap, leaving `48.7 KiB` for `.rwtext.hot` + `71.1 KiB` stack).
    esp_alloc::heap_allocator!(size: 216 * 1024);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);

    // The firmware slot's trial, first thing once the heap is up (helios_mcu::esp::boot reads the partition table
    // into it; before the heap it panicked at every boot, dev.1158): a slot that started its trial before and was
    // not confirmed goes back to the slot before it now; one starting its trial arms the watchdog.
    // The other core is parked while the flash is written.
    let flash = helios_mcu::esp::boot(helios_mcu::esp::FlashStorage::new(peripherals.FLASH).multicore_auto_park());

    let clock = EspClock;
    let mut delay = Delay::new();
    let dual_exec = DualCoreExecutor::start(peripherals.CPU_CTRL);

    helios_mcu::log!("================================================================");
    helios_mcu::log!("esp32-p4-wifi6-poe-eth: HeliOS core, screen + vision + camera (OV5647, inline ISP)");
    helios_mcu::log!("================================================================");

    // 1. Map 32 MB 16-line DDR Hex PSRAM via `PsramConfig::default()` (`MHZ_250` = MPLL 500/2).
    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    helios_mcu::log!(
        "Hex PSRAM mapped: ptr={:p} size={} B ({} MB) @ 250 MHz",
        psram_ptr,
        psram_len,
        psram_len / (1024 * 1024)
    );

    let min_needed = 3 * FRAME_BYTES + 2 * BYTES_CAM_UYVY + BYTES_1080P + PSRAM_HEAP_BYTES;
    assert!(
        psram_len >= min_needed,
        "32 MB Hex PSRAM required (got {} B, need {} B)",
        psram_len,
        min_needed
    );

    // SAFETY: `psram` lives for the rest of `main` (which never returns), and every slice is
    // 64-byte-aligned and disjoint inside `psram_ptr..psram_ptr + psram_len`.
    let psram_buf: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(psram_ptr, psram_len) };

    // Triple-buffered 800x1280 RGB565 framebuffers (`fb_a`, `fb_b`, `fb_c`) + double-buffered
    // `1280x720` HD `YUV422 UYVY` inline HW-ISP buffers (`1,843,200 B` = exact 3600 x 512 B
    // MIPI-CSI DMA bursts!).
    let (fb_a, rest) = psram_buf.split_at_mut(FRAME_BYTES);
    let (fb_b, rest) = rest.split_at_mut(FRAME_BYTES);
    let (fb_c, rest) = rest.split_at_mut(FRAME_BYTES);
    let (csi_buf_a, rest) = rest.split_at_mut(BYTES_CAM_UYVY);
    let (csi_buf_b, rest) = rest.split_at_mut(BYTES_CAM_UYVY);
    #[cfg_attr(not(feature = "clip-replay"), allow(unused_mut))]
    let (mut bench_buf, rest) = rest.split_at_mut(BYTES_1080P);
    let (psram_heap, psram_tail) = rest.split_at_mut(PSRAM_HEAP_BYTES);
    let psram_hires = psram_tail;
    #[cfg(not(feature = "hires-probe"))]
    let _ = psram_hires;

    // SAFETY: `psram_heap` is a disjoint `'static` slice in mapped external PSRAM.
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            psram_heap.as_mut_ptr(),
            psram_heap.len(),
            MemoryCapability::External.into(),
        ));
    }
    helios_mcu::log!(
        "Heap ready: 280 KiB L2MEM (216K + 64K dram2) + 12 MiB Hex PSRAM (free={} B) | Dual-core BandExecutor ONLINE (Core 0 + Core 1 @ 400 MHz)",
        esp_alloc::HEAP.free()
    );

    // The settings a user chose, kept across a restart in the image's `nvs` partition. The link keeps them from
    // here on, through the bring-up and into the core's loop.
    let (settings, slots) = helios_mcu::esp::board_flash(flash);
    // The board's Orion link on UART0, from here on: Orion closes a port that says nothing for 3 s, so boot
    // serves it between its steps, and whichever loop runs takes it over. UART0's interrupt moves its bytes.
    Uart0::start();
    helios_mcu::esp::panic::before_text(Uart0::stop);
    let mut link = OrionLink::new(Identity {
        board: <P4Board as helios_mcu::Board>::ID,
        shown: BOARD_CAPS.board_name,
        chip: <P4Board as helios_mcu::Board>::CHIP,
        chip_id: helios_mcu::esp::system::chip_id(),
        modules: helios_mcu::MODULES,
        can_restart: <P4Board as helios_mcu::Board>::CAN_RESTART,
    }, settings);
    link.keep_slots_in(slots);
    serve_link(&mut link);

    // 2. Scan shared I2C0 bus (SCL=GPIO8, SDA=GPIO7, 100 kHz, 20 ms transaction timeout so an I2C
    //    bus glitch can never hang the live camera loop).
    let mut i2c = I2c::new(
        peripherals.I2C0,
        I2cConfig::default()
            .with_frequency(Rate::from_khz(I2C_FREQ_KHZ))
            .with_software_timeout(SoftwareTimeout::Transaction(Duration::from_millis(20))),
    )
    .expect("I2C0 config valid")
    .with_scl(peripherals.GPIO8)
    .with_sda(peripherals.GPIO7);

    let initial_addrs = scan_i2c_bus(&mut i2c, &mut delay, "boot");
    serve_link(&mut link);
    let dsi_mcu_present = initial_addrs.contains(&0x45);
    let ov5647_present = initial_addrs.contains(&0x36);
    if dsi_mcu_present {
        // Log pre-reset 0x45 regs (`0x94..=0x97`), then run Waveshare 10.1-DSI-TOUCH-A
        // power-on / reset sequence (`0x96=0x00`, `0x95=0x11 -> 20ms -> 0x17 -> 120ms`).
        // Cold-boot dump verified `0x95=0x00` holds JD9365 powered off (`RDDID`/`RDDPM` dead).
        let r94 = read_reg8(&mut i2c, 0x45, 0x94);
        let r95 = read_reg8(&mut i2c, 0x45, 0x95);
        let r96 = read_reg8(&mut i2c, 0x45, 0x96);
        let r97 = read_reg8(&mut i2c, 0x45, 0x97);
        helios_mcu::log!(
            "0x45 pre-init: 94={:02x?} 95={:02x?} 96={:02x?} 97={:02x?}",
            r94, r95, r96, r97
        );
        // The waits serve the link (`LinkDelay`): boot holds it no longer than a frame anywhere.
        let mut wait = LinkDelay::new(&mut link);
        let _ = i2c.write(0x45, &[0x96, 0x00]);
        wait.delay_ms(10);
        let rst_lo = i2c.write(0x45, &[0x95, 0x11]).is_ok();
        wait.delay_ms(20);
        let rst_hi = i2c.write(0x45, &[0x95, 0x17]).is_ok();
        wait.delay_ms(120);
        helios_mcu::log!(
            "10.1-DSI-TOUCH-A 0x45 HW reset (0x95: 0x11->0x17) ack=({},{})",
            rst_lo, rst_hi
        );
    }

    serve_link(&mut link);

    // 3. The panel's Styx format (the startup benchmarks run in the core, `Vision::bench`).
    let disp_res =
        Resolution::new(LCD_WIDTH as u32, LCD_HEIGHT as u32).expect("non-zero 800x1280");
    let disp_fmt = MediaFormat::with_defaults(FourCc::RGBP, disp_res);
    let disp_planes = plane_sizes(
        FourCc::RGBP,
        LCD_WIDTH as u32,
        LCD_HEIGHT as u32,
        None,
        None,
    )
    .expect("RGBP plane geometry valid");
    helios_mcu::log!(
        "Styx display fmt: {:?} ({} B/frame)",
        disp_fmt, disp_planes[0].len
    );

    // Proof 2 (opt-in `--features clip-replay`): unthrottled real OV5647 BTC4X4 clip replay
    // (ZERO synthetic pixels!) verified against the CRC-32C fixtures packaged by Gaia.
    #[cfg(feature = "clip-replay")]
    {
        use helios_mcu::vision::run_btc4_clip_replay;
        const CLIP_QVGA: &[u8] =
            include_bytes!("../../fixtures/clips/ov5647_wall_qvga_btc4/frames.bin");
        const CLIP_480P: &[u8] =
            include_bytes!("../../fixtures/clips/ov5647_wall_480p_btc4/frames.bin");
        helios_mcu::log!("=== PROOF 2: REAL OV5647 WALL-TAG BTC4 CLIP REPLAY (ZERO SYNTHETIC PIXELS) ===");
        let (b1, r_qvga) = run_btc4_clip_replay(
            &clock,
            &dual_exec,
            &DICT_APRILTAG_16H5,
            CLIP_QVGA,
            W_QVGA,
            H_QVGA,
            8,
            8,
            false,
            bench_buf,
        );
        bench_buf = b1;
        helios_mcu::log!(
            "PROOF2 OV5647_WALL_QVGA 320x240 (8 real frames x8): full={}us dec={}us | det AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | hits={}/{} relock_hits={} tags={} {:?}",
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
            W_480P,
            H_480P,
            4,
            12,
            false,
            bench_buf,
        );
        bench_buf = b2;
        helios_mcu::log!(
            "PROOF2 OV5647_WALL_480P 640x480 (4 real frames x12): full={}us dec={}us | det AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | hits={}/{} relock_hits={} tags={} {:?}",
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

    serve_link(&mut link);

    // 4. The dashboard's chrome on all 3 framebuffers before the DSI video starts, so the panel never shows what
    //    the PSRAM held; the core paints them again with the benchmarks' rows. Then 2-lane MIPI-DSI, first, so
    //    `LDO_VO3` (the shared 2.5 V MIPI D-PHY rail) and `VDMA_CH0` are on before the CSI front end.
    for fb in [&mut *fb_a, &mut *fb_b, &mut *fb_c] {
        draw_chrome(fb, &BOARD_CAPS, &[]);
        // A framebuffer is 2 MB of PSRAM: the link between them.
        serve_link(&mut link);
    }

    // Use `MipiDsiConfig::default()` (`force_clock_lane_hs = false` = MIPI_DSI_CLOCK_NON_CONTINUOUS)
    // and default `vid_mode_cfg` (do NOT clear `lp_hbp_en` / `lp_hfp_en`), proven rock-solid on
    // Waveshare `10.1-DSI-TOUCH-A` (JD9365DA) via the 4s VPG/PSRAM hardware isolation test!
    let mut dsi = MipiDsi::new(
        peripherals.MIPI_DSI,
        peripherals.VDMA_CH0,
        MipiDsiConfig::default()
            .with_num_data_lanes(DataLanes::_2)
            .with_lane_bit_rate_mbps(DSI_LANE_BIT_RATE_MBPS),
    )
    .expect("MIPI-DSI 2-lane 1200 Mbps init failed");
    serve_link(&mut link);

    {
        let mut dbi = dsi.dbi(0);
        let log_pm = |stage: &str| {
            let mut pm = [0u8; 1];
            let mut sm = [0u8; 1];
            let r_pm = dcs_read_bounded(0x0A, &mut pm, 50_000).ok().map(|_| pm[0]);
            let r_sm = dcs_read_bounded(0x0E, &mut sm, 50_000).ok().map(|_| sm[0]);
            helios_mcu::log!(
                "JD9365 [{}]: RDDPM(0x0A)={:02x?} RDDSM(0x0E)={:02x?}",
                stage, r_pm, r_sm
            );
        };
        let mut id = [0u8; 3];
        if let Ok(n) = dcs_read_bounded(0x04, &mut id, 50_000) {
            helios_mcu::log!("JD9365 DCS RDDID(0x04): {:02x?} ({} B)", &id[..n], n);
        }
        log_pm("pre-init");
        // The panel's init waits (its sleep-out among them) serve the link.
        init_10_1_dsi_touch_a_traced(&mut dbi, &mut LinkDelay::new(&mut link), log_pm);
    }
    serve_link(&mut link);

    // Phase 1 of MIPI-CSI (clocks + D-PHY + ISP RAW8 bypass + Bridge) runs BEFORE `dsi.dpi()` starts HS video
    // scanout so no clock or reset pulse ever disturbs active MIPI-DSI video.
    let csi_fe = if ov5647_present {
        Some(MipiCsiRx::init_front_end(
            2,
            W_CAM as u32,
            H_CAM as u32,
            OV5647_720P_RAW8_LANE_MBPS,
        ))
    } else {
        None
    };
    serve_link(&mut link);

    cache_writeback_psram(fb_a);
    cache_writeback_psram(fb_b);
    cache_writeback_psram(fb_c);
    // And drop their lines from the caches: the screen writes back what it draws before each commit.
    cache_invalidate_psram(fb_a);
    cache_invalidate_psram(fb_b);
    cache_invalidate_psram(fb_c);
    serve_link(&mut link);
    let dpi = dsi
        .dpi(dpi_config_rgb565(), &[fb_a, fb_b, fb_c])
        .expect("MIPI-DSI DPI VDMA start failed");
    let _ = wait_fresh_vsync_bounded(&clock, 100_000);
    serve_link(&mut link);
    let _ = wait_fresh_vsync_bounded(&clock, 100_000);
    serve_link(&mut link);
    log_dsi_diag("post-dpi");
    serve_link(&mut link);

    // 5. The die's temperature sensor, then the camera when the sensor answers and its checks pass: the core's
    //    pipeline then runs on its frames. The panel's controller and the camera share I2C0 from here on.
    init_p4_tsens();
    let bus: &'static RefCell<I2c<'static, Blocking>> = Box::leak(Box::new(RefCell::new(i2c)));
    let camera = csi_fe.and_then(|front_end| {
        #[allow(unused_variables)]
        let before_live = |cam: &mut Ov5647<CamBus>, csi: &mut MipiCsiRx<'static>, buf: &mut [u8]| {
            #[cfg(feature = "hires-probe")]
            hires_and_clip::run_hires_live_probe(cam, csi, &mut delay, &clock, &dual_exec, psram_hires);
            #[cfg(feature = "clip-capture")]
            hires_and_clip::run_ov5647_clip_capture(cam, csi, &clock, &dual_exec, &mut buf[..BYTES_480P]);
        };
        Ov5647Camera::bring_up(
            bus,
            peripherals.VDMA_CH1,
            front_end,
            [csi_buf_a, csi_buf_b],
            &mut link,
            before_live,
        )
    });
    if camera.is_none() {
        helios_mcu::log!("No camera: the pipeline runs on the rendered 640x480 scene");
    }

    // The HeliOS core loop, the camera as its camera module (or the rendered scene in the PSRAM the benchmarks
    // use, without one).
    let board = P4Board {
        screen: DsiScreen::new(dpi, dsi_mcu_present.then(|| RefCellDevice::new(bus))),
        delay,
    };
    let mem = Memory { scene: bench_buf };
    let vision = Vision {
        bench: &BENCH,
        runner: if camera.is_some() { alloc_camera_runner } else { alloc_live_runner },
        live_w: W_480P,
        live_h: H_480P,
        camera: "virtual",
        stream_hz: (1, 2),
        source: camera.map(|camera| Box::new(camera) as Box<dyn helios_mcu::Camera>),
    };
    helios_mcu::run(board, dual_exec, mem, Modules { vision }, link)
}

/// The live runner on the rendered scene.
#[inline(never)]
fn alloc_live_runner() -> Box<LiveTagRunner> {
    Box::new(LiveTagRunner::new(
        &DICT_APRILTAG_16H5,
        W_480P,
        H_480P,
        14,
        [0, 7],
        true,
    ))
}

/// The live runner on the camera's frames: the detector tuned for them ([`camera_tracker`]).
#[inline(never)]
fn alloc_camera_runner() -> Box<LiveTagRunner> {
    Box::new(alloc_live_runner().with_tracker(camera_tracker(&DICT_APRILTAG_16H5)))
}
