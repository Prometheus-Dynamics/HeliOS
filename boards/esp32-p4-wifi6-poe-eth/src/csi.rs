//! Bare-metal 2-lane MIPI-CSI RAW8 receiver for ESP32-P4 via `esp32p4` 0.3.0 PAC (`MIPI_CSI_HOST`,
//! `MIPI_CSI_BRIDGE`, `HP_SYS_CLKRST`, and `VDMA` channel 1 in polled contiguous `P2M_SRC` mode).
//!
//! All register sequences, clock selects, D-PHY HS frequency range codes, bridge FIFO thresholds,
//! and DW-GDMA (`VDMA`) handshake/flow-control encodings are transcribed verbatim from upstream
//! Espressif `esp-idf` v5.5:
//! - `components/hal/esp32p4/include/hal/mipi_csi_ll.h`
//! - `components/hal/esp32p4/include/hal/mipi_csi_brg_ll.h`
//! - `components/hal/esp32p4/include/hal/mipi_csi_host_ll.h`
//! - `components/hal/esp32p4/include/hal/mipi_csi_phy_ll.h`
//! - `components/hal/mipi_csi_hal.c`
//! - `components/soc/esp32p4/mipi_csi_periph.c`
//! - `components/soc/esp32p4/register/soc/reg_base.h` (`MIPI_CSI_BRG_MEM_BASE = 0x5010_4000`)
//! - `components/esp_driver_cam/csi/src/esp_cam_ctlr_csi.c`
//! - `components/hal/esp32p4/include/hal/dw_gdma_ll.h`
//!
//! Coexistence with `esp-hal::mipi_dsi`:
//! - `MipiDsi::new` + `DsiDpi` already powers up the shared 2.5 V MIPI D-PHY rail (`LDO_VO3` /
//!   `ext_ldo_p0_0p2a`) and resets/enables `VDMA` (`VDMA_CH0` with an ISR).
//! - This driver MUST be initialized AFTER `DsiDpi` starts, uses `VDMA_CH1` exclusively without
//!   resetting `VDMA`, and keeps `intsignal_enable0 = 0` (polled `intstatus0`) so it never
//!   interferes with `VDMA_CH0`'s DSI interrupt handler.

use esp_hal::{
    interrupt::Priority,
    peripherals::{HP_SYS_CLKRST, VDMA, VDMA_CH1},
    sync::RawPriorityLimitedMutex,
};
use esp32p4::{ISP, MIPI_CSI_BRIDGE, MIPI_CSI_HOST};
use helios_mcu::Clock;

/// Serializes ESP32-P4 ROM cache-sync calls (`Cache_Invalidate_Addr` / `Cache_WriteBack_Addr`)
/// against `esp-hal`'s 51.5 Hz `vdma_block_done_isr`, which also invokes `Cache_WriteBack_Addr` on
/// `LLI_STORAGE` (`0x4ff4_3300`). The ESP32-P4 hardware cache-sync registers
/// (`CACHE_SYNC_ADDR_REG` / `CACHE_SYNC_SIZE_REG` / `CACHE_SYNC_CTRL_REG`) are global and
/// non-reentrant: if `vdma_block_done_isr` preempts `Cache_Invalidate_Addr(psram, 307200)` mid-
/// setup, the ISR overwrites `CACHE_SYNC_ADDR_REG` with `&LLI_STORAGE` (L2MEM) and the resumed
/// invalidate wipes 307 KiB of dirty L1 D-Cache lines across `APP_CORE_STACK`, `L2_HEAP`, and
/// `MAILBOX`! Chunking into 16 KiB IRQ-masked slices keeps max IRQ latency to ~4 us while making
/// cache-sync register clobbering impossible.
static CACHE_SYNC_LOCK: RawPriorityLimitedMutex = RawPriorityLimitedMutex::new(Priority::max());

/// 16 KiB (256 x 64 B cache lines, ~4 us) chunk size for IRQ-safe cache syncs.
const CACHE_SYNC_CHUNK_BYTES: usize = 16 * 1024;

#[inline]
fn csi_host() -> &'static esp32p4::mipi_csi_host::RegisterBlock {
    // SAFETY: ESP32-P4 MIPI_CSI_HOST MMIO block (`0x5009_F000`) is owned exclusively by `MipiCsiRx`.
    unsafe { &*MIPI_CSI_HOST::ptr() }
}

#[inline]
fn csi_brg() -> &'static esp32p4::mipi_csi_bridge::RegisterBlock {
    // SAFETY: ESP32-P4 MIPI_CSI_BRIDGE MMIO block (`0x5009_F800`) is owned exclusively by `MipiCsiRx`.
    unsafe { &*MIPI_CSI_BRIDGE::ptr() }
}

#[inline]
fn isp_regs() -> &'static esp32p4::isp::RegisterBlock {
    // SAFETY: ESP32-P4 ISP MMIO block is configured in RAW8 bypass mode exclusively by `MipiCsiRx`.
    unsafe { &*ISP::ptr() }
}

/// Fixed read source address for CSI bridge pixel FIFO (`esp-idf` v5.5 `soc/reg_base.h`).
const MIPI_CSI_BRG_MEM_BASE: u32 = 0x5010_4000;

/// DW-GDMA master ports (`esp-idf` v5.5 `hal/dw_gdma_ll.h`).
const PORT_MIPI_CSI: u8 = 0;
const PORT_MEMORY: u8 = 1;

/// DW-GDMA hardware handshake peripheral ID for CSI (`DW_GDMA_LL_HW_HANDSHAKE_PERIPH_CSI = 1`).
const HANDSHAKE_PERIPH_CSI: u8 = 1;

/// DW-GDMA transfer flow: Peripheral -> Memory, source peripheral is flow controller
/// (`DW_GDMA_LL_FLOW_P2M_SRC = 4`).
const FLOW_P2M_SRC: u8 = 4;

/// DW-GDMA channel index dedicated to MIPI-CSI RX (`VDMA_CH1`).
const CSI_VDMA_CH: usize = 1;

/// ESP32-P4 cache bus bitmask for external PSRAM (`esp-hal` `soc/esp32p4/mod.rs`).
const CACHE_MAP_L1_DCACHE: u32 = 1 << 4;
const CACHE_MAP_L2_CACHE: u32 = 1 << 5;

/// `esp-idf` v5.5 `components/soc/esp32p4/mipi_csi_periph.c` (`soc_mipi_csi_phy_pll_ranges`).
const CSI_PHY_HS_FREQ_RANGES: &[(u32, u32, u8)] = &[
    (90, 99, 0x00),
    (100, 109, 0x10),
    (110, 129, 0x20),
    (130, 139, 0x01),
    (140, 149, 0x11),
    (150, 169, 0x21),
    (170, 179, 0x02),
    (180, 199, 0x12),
    (200, 219, 0x22),
    (220, 239, 0x03),
    (240, 249, 0x13),
    (250, 269, 0x23),
    (270, 299, 0x04),
    (300, 329, 0x14),
    (330, 359, 0x05),
    (360, 399, 0x15),
    (400, 449, 0x25),
    (450, 499, 0x06),
    (500, 549, 0x16),
    (550, 599, 0x07),
    (600, 649, 0x17),
    (650, 699, 0x08),
    (700, 749, 0x18),
    (750, 799, 0x09),
    (800, 849, 0x19),
    (850, 899, 0x29),
    (900, 949, 0x39),
    (950, 999, 0x0A),
    (1000, 1049, 0x1A),
    (1050, 1099, 0x2A),
    (1100, 1149, 0x3A),
    (1150, 1199, 0x0B),
    (1200, 1249, 0x1B),
    (1250, 1299, 0x2B),
    (1300, 1349, 0x3B),
    (1350, 1399, 0x0C),
    (1400, 1449, 0x1C),
    (1450, 1500, 0x2C),
];

fn lookup_hs_freq_sel(lane_bit_rate_mbps: u32) -> u8 {
    for &(start, end, code) in CSI_PHY_HS_FREQ_RANGES {
        if lane_bit_rate_mbps >= start && lane_bit_rate_mbps <= end {
            return code;
        }
    }
    // Clamp to nearest end of table.
    if lane_bit_rate_mbps < 90 { 0x00 } else { 0x2C }
}

/// Runs `f` with `CACHE_SYNC_LOCK` held (local IRQs masked via ESP32-P4 Zcmp-safe
/// `SingleCoreInterruptLock`) so `vdma_block_done_isr` cannot preempt non-reentrant ROM cache
/// sync calls (such as `DsiDpi::commit()`'s internal `Cache_WriteBack_Addr`).
#[inline]
pub fn with_cache_sync_lock<R>(f: impl FnOnce() -> R) -> R {
    CACHE_SYNC_LOCK.lock(f)
}

/// Writes back dirty L1+L2 cache lines for an external PSRAM buffer in 16 KiB IRQ-safe chunks so
/// no stale CPU lines evict on top of incoming CSI DMA data and `vdma_block_done_isr` can never
/// preempt `Cache_WriteBack_Addr`.
pub fn cache_writeback_psram(buf: &[u8]) {
    unsafe extern "C" {
        fn Cache_WriteBack_Addr(bus: u32, addr: u32, size: u32);
    }
    let mut addr = buf.as_ptr() as usize;
    let mut rem = buf.len();
    while rem > 0 {
        let chunk = rem.min(CACHE_SYNC_CHUNK_BYTES);
        CACHE_SYNC_LOCK.lock(|| unsafe {
            Cache_WriteBack_Addr(
                CACHE_MAP_L1_DCACHE | CACHE_MAP_L2_CACHE,
                addr as u32,
                chunk as u32,
            );
        });
        addr += chunk;
        rem -= chunk;
    }
}

/// Writes back L1 D-Cache lines ONLY for an internal L2MEM buffer (`0x4FF0_0000..`) in 16 KiB
/// IRQ-safe chunks so `DMA2D` / `PPA` reads fresh CPU writes from L2MEM.
pub fn cache_writeback_l1(buf: &[u8]) {
    unsafe extern "C" {
        fn Cache_WriteBack_Addr(bus: u32, addr: u32, size: u32);
    }
    let mut addr = buf.as_ptr() as usize;
    let mut rem = buf.len();
    while rem > 0 {
        let chunk = rem.min(CACHE_SYNC_CHUNK_BYTES);
        CACHE_SYNC_LOCK.lock(|| unsafe {
            Cache_WriteBack_Addr(CACHE_MAP_L1_DCACHE, addr as u32, chunk as u32);
        });
        addr += chunk;
        rem -= chunk;
    }
}

/// Invalidates L1+L2 cache lines for an external PSRAM buffer in 16 KiB IRQ-safe chunks after CSI
/// DMA completes so the CPU reads fresh camera pixels from PSRAM without ever risking
/// `vdma_block_done_isr` clobbering `CACHE_SYNC_ADDR_REG` onto L2MEM.
pub fn cache_invalidate_psram(buf: &[u8]) {
    unsafe extern "C" {
        fn Cache_Invalidate_Addr(bus: u32, addr: u32, size: u32);
    }
    let mut addr = buf.as_ptr() as usize;
    let mut rem = buf.len();
    while rem > 0 {
        let chunk = rem.min(CACHE_SYNC_CHUNK_BYTES);
        CACHE_SYNC_LOCK.lock(|| unsafe {
            Cache_Invalidate_Addr(
                CACHE_MAP_L1_DCACHE | CACHE_MAP_L2_CACHE,
                addr as u32,
                chunk as u32,
            );
        });
        addr += chunk;
        rem -= chunk;
    }
}

/// Snapshot of MIPI-CSI Host, Bridge, and VDMA channel 1 status registers for bring-up & debugging.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct CsiDiag {
    pub phy_rx: u32,
    pub phy_stopstate: u32,
    pub int_st_main: u32,
    pub int_st_phy_fatal: u32,
    pub int_st_pkt_fatal: u32,
    pub int_st_bndry_frame_fatal: u32,
    pub int_st_seq_frame_fatal: u32,
    pub int_st_pld_crc_fatal: u32,
    pub int_st_ecc_corrected: u32,
    pub int_st_phy: u32,
    pub int_st_data_id: u32,
    pub brg_int_raw: u32,
    pub brg_buf_flow: u32,
    pub brg_host_cm: u32,
    pub brg_csi_en: u32,
    pub dma_intstat: u32,
    pub dma_status0: u32,
    pub dma_chen0: u32,
}

/// Bare-metal 2-lane MIPI-CSI RAW8 capture controller backed by `VDMA_CH1`.
pub struct MipiCsiRx<'d> {
    _vdma_ch1: VDMA_CH1<'d>,
    frame_bytes: usize,
    hs_freq_sel: u8,
}

impl<'d> MipiCsiRx<'d> {
    /// Phase 1 (call BEFORE `DsiDpi` starts HS video mode): initializes `HP_SYS_CLKRST`,
    /// `MIPI_CSI_HOST` + D-PHY, `ISP` (RAW8 bypass), and `MIPI_CSI_BRIDGE` so zero clock/reset
    /// pulses ever disturb an active MIPI-DSI video stream. Returns `(frame_bytes, hs_freq_sel)`.
    pub fn init_front_end(
        lanes: u8,
        width: u32,
        height: u32,
        lane_bit_rate_mbps: u32,
    ) -> (usize, u8) {
        assert!(
            (1..=2).contains(&lanes),
            "ESP32-P4 MIPI-CSI supports 1 or 2 lanes"
        );
        let frame_bytes = (width as usize) * (height as usize);
        assert!(
            frame_bytes.is_multiple_of(8),
            "frame bytes must be 64-bit aligned"
        );

        // 1. Enable & reset CSI host + bridge + D-PHY config clocks (`mipi_csi_ll.h`).
        let clkrst = HP_SYS_CLKRST::regs();
        clkrst
            .soc_clk_ctrl1()
            .modify(|_, w| w.csi_host_sys_clk_en().clear_bit());
        clkrst
            .soc_clk_ctrl1()
            .modify(|_, w| w.csi_host_sys_clk_en().set_bit());
        clkrst
            .hp_rst_en0()
            .modify(|_, w| w.rst_en_csi_host().set_bit());
        clkrst
            .hp_rst_en0()
            .modify(|_, w| w.rst_en_csi_host().clear_bit());

        clkrst
            .soc_clk_ctrl1()
            .modify(|_, w| w.csi_brg_sys_clk_en().set_bit());
        clkrst
            .hp_rst_en0()
            .modify(|_, w| w.rst_en_csi_brg().set_bit());
        clkrst
            .hp_rst_en0()
            .modify(|_, w| w.rst_en_csi_brg().clear_bit());

        let brg = csi_brg();
        brg.host_ctrl().modify(|_, w| w.csi_enableclk().set_bit());

        // PHY config clock source = 0 (`MIPI_CSI_PHY_CLK_SRC_PLL_F20M`).
        clkrst
            .peri_clk_ctrl03()
            .modify(|_, w| unsafe { w.mipi_csi_dphy_clk_src_sel().bits(0) });
        clkrst
            .peri_clk_ctrl03()
            .modify(|_, w| w.mipi_csi_dphy_cfg_clk_en().clear_bit());
        clkrst
            .peri_clk_ctrl03()
            .modify(|_, w| w.mipi_csi_dphy_cfg_clk_en().set_bit());

        // 2. Reset CSI D-PHY + Host, program HS frequency range (`0x44`), release resets
        //    (`mipi_csi_hal.c`).
        let host = csi_host();
        host.phy_shutdownz()
            .write(|w| w.phy_shutdownz().clear_bit());
        host.dphy_rstz().write(|w| w.dphy_rstz().clear_bit());
        host.csi2_resetn().write(|w| w.csi2_resetn().clear_bit());

        // Reset PHY test interface to defaults.
        phy_write_reg_addr(0x00);
        phy_write_clock(0, true);
        phy_write_clock(0, false);

        let hs_freq_sel = lookup_hs_freq_sel(lane_bit_rate_mbps);
        phy_write_reg(0x44, hs_freq_sel << 1);

        host.phy_shutdownz().write(|w| w.phy_shutdownz().set_bit());
        host.dphy_rstz().write(|w| w.dphy_rstz().set_bit());
        host.csi2_resetn().write(|w| w.csi2_resetn().set_bit());

        host.n_lanes()
            .write(|w| unsafe { w.n_lanes().bits(lanes - 1) });
        // `vcx = 1` disables virtual channel extension (`mipi_csi_host_ll.h`).
        host.vc_extension().write(|w| w.vcx().set_bit());
        host.scrambling().write(|w| w.scramble_enable().clear_bit());

        // 3. Configure ISP input gate in RAW8 bypass mode (`esp-idf` `isp_core.c` + `isp_ll.h` +
        //    `esp_video_csi_device.c`):
        //    On ESP32-P4, `MIPI_CSI_HOST` feeds `MIPI_CSI_BRIDGE` through the ISP input block,
        //    whose reset default (`ISP.CNTL = 0x4000_2442`) has `MIPI_DATA_EN = 0` and `ISP_EN = 1`.
        //    Enabling the ISP clock, opening `mipi_data_en = 1`, setting `isp_en = 0` (bypass),
        //    and setting `hadr_num = ceil(width * 8 / 32) - 1` lets unmodified RAW8 pass straight
        //    from `MIPI_CSI_HOST` -> `MIPI_CSI_BRIDGE` -> `VDMA_CH1` -> PSRAM!
        clkrst
            .peri_clk_ctrl25()
            .modify(|_, w| unsafe { w.isp_clk_src_sel().bits(1).isp_clk_en().set_bit() });
        clkrst
            .peri_clk_ctrl26()
            .modify(|_, w| unsafe { w.isp_clk_div_num().bits(0) });
        clkrst.hp_rst_en0().modify(|_, w| w.rst_en_isp().set_bit());
        clkrst
            .hp_rst_en0()
            .modify(|_, w| w.rst_en_isp().clear_bit());

        let isp = isp_regs();
        isp.clk_en().modify(|_, w| w.clk_en().set_bit());
        isp.cntl().modify(|_, w| unsafe {
            w.mipi_data_en().set_bit();
            w.isp_en().clear_bit();
            w.isp_in_src().bits(0); // CSI HOST
            w.isp_data_type().bits(0); // RAW8
            w.isp_out_type().bits(0); // RAW8
            w.byte_endian_order().clear_bit()
        });
        let isp_hadr = ((width * 8).div_ceil(32) - 1) as u16;
        let isp_vadr = (height - 1) as u16;
        isp.frame_cfg().modify(|_, w| unsafe {
            w.hadr_num().bits(isp_hadr);
            w.vadr_num().bits(isp_vadr);
            w.bayer_mode().bits(0); // BGGR
            w.hsync_start_exist().clear_bit();
            w.hsync_end_exist().clear_bit()
        });

        // 4. Configure MIPI-CSI Bridge (`mipi_csi_hal.c` + `esp_cam_ctlr_csi.c`, including
        //    ESP32-P4 rev >= v3.0 `host_cm_ctrl` color-conversion bypass).
        brg.clk_en().modify(|_, w| w.clk_en().set_bit());
        brg.csi_en().modify(|_, w| w.csi_brig_en().clear_bit());
        brg.frame_cfg().modify(|_, w| unsafe {
            w.hadr_num().bits(width as u16);
            w.vadr_num().bits(height as u16);
            w.has_hsync_e().clear_bit()
        });
        brg.buf_flow_ctl()
            .modify(|_, w| unsafe { w.csi_buf_afull_thrd().bits(960) });
        brg.data_type_cfg().modify(|_, w| unsafe {
            w.data_type_min().bits(0x12);
            w.data_type_max().bits(0x2F)
        });
        brg.endian_mode()
            .modify(|_, w| w.byte_endian_order().clear_bit());
        brg.dma_req_cfg()
            .modify(|_, w| unsafe { w.dma_burst_len().bits(512) });
        brg.host_cm_ctrl().modify(|_, w| {
            w.csi_host_cm_en().set_bit();
            w.csi_host_cm_bypass().set_bit();
            w.csi_host_cm_lane_num().bit(lanes == 2)
        });
        brg.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        (frame_bytes, hs_freq_sel)
    }

    /// Phase 2 (call AFTER `DsiDpi` starts `VDMA`): attaches `VDMA_CH1` ONLY without touching
    /// `HP_SYS_CLKRST`, `ISP`, D-PHY, or `VDMA` global reset.
    pub fn attach_vdma(vdma_ch1: VDMA_CH1<'d>, frame_bytes: usize, hs_freq_sel: u8) -> Self {
        let dma = VDMA::regs();
        let ch = dma.ch(CSI_VDMA_CH);

        // Ensure channel 1 is disabled before modifying `CFG`.
        unsafe { dma.chen0().write(|w| w.bits(0x0100 << CSI_VDMA_CH)) };

        // Contiguous single-block mode (`0`) for both src and dst.
        ch.cfg0().write(|w| unsafe {
            w.ch1_src_multblk_type().bits(0);
            w.ch1_dst_multblk_type().bits(0)
        });

        // P2M with CSI bridge as flow controller (`tt_fc = 4`), HW handshake, `src_per = 1` (CSI),
        // priority = 0 (strictly below `VDMA_CH0` DSI priority = 1 so display scanout never
        // starves!), and `osr_lmt = 1` for polite PSRAM sharing.
        ch.cfg1().write(|w| unsafe {
            w.ch1_tt_fc().bits(FLOW_P2M_SRC);
            w.ch1_hs_sel_src().clear_bit();
            w.ch1_hs_sel_dst().clear_bit();
            w.ch1_src_per().bits(HANDSHAKE_PERIPH_CSI);
            w.ch1_ch_prior().bits(0);
            w.ch1_src_osr_lmt().bits(2);
            w.ch1_dst_osr_lmt().bits(2)
        });

        ch.sstatar0()
            .write(|w| unsafe { w.ch1_sstatar0().bits(MIPI_CSI_BRG_MEM_BASE) });
        ch.sstatar1().write(|w| unsafe { w.bits(0) });
        ch.dstatar0().write(|w| unsafe { w.bits(0) });
        ch.dstatar1().write(|w| unsafe { w.bits(0) });

        // Enable status latching in `intstatus0`, but disable interrupt propagation (`intsignal = 0`)
        // so we poll cleanly without colliding with `VDMA_CH0`'s DSI ISR!
        ch.intstatus_enable0()
            .write(|w| unsafe { w.bits(0xFFFF_FFFF) });
        ch.intsignal_enable0().write(|w| unsafe { w.bits(0) });
        ch.intclear0().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        Self {
            _vdma_ch1: vdma_ch1,
            frame_bytes,
            hs_freq_sel,
        }
    }

    /// The programmed D-PHY `hs_freq_range_sel` code written to PHY reg `0x44`.
    pub const fn hs_freq_sel(&self) -> u8 {
        self.hs_freq_sel
    }

    /// Re-programs the D-PHY HS frequency range (`0x44`) while resetting PHY + Host.
    #[allow(dead_code)]
    pub fn set_lane_bit_rate_mbps(&mut self, lane_bit_rate_mbps: u32, lanes: u8) {
        let host = csi_host();
        host.phy_shutdownz()
            .write(|w| w.phy_shutdownz().clear_bit());
        host.dphy_rstz().write(|w| w.dphy_rstz().clear_bit());
        host.csi2_resetn().write(|w| w.csi2_resetn().clear_bit());

        phy_write_reg_addr(0x00);
        phy_write_clock(0, true);
        phy_write_clock(0, false);

        self.hs_freq_sel = lookup_hs_freq_sel(lane_bit_rate_mbps);
        phy_write_reg(0x44, self.hs_freq_sel << 1);

        host.phy_shutdownz().write(|w| w.phy_shutdownz().set_bit());
        host.dphy_rstz().write(|w| w.dphy_rstz().set_bit());
        host.csi2_resetn().write(|w| w.csi2_resetn().set_bit());
        host.n_lanes()
            .write(|w| unsafe { w.n_lanes().bits(lanes - 1) });
        host.vc_extension().write(|w| w.vcx().set_bit());
        host.scrambling().write(|w| w.scramble_enable().clear_bit());
    }

    /// Reconfigures active `ISP`, `MIPI_CSI_BRIDGE`, and `MIPI_CSI_HOST` D-PHY HS frequency range
    /// for a new RAW8 sensor resolution/bitrate (e.g. `1296x972 @ 408 Mbps` or `1920x1080 @ 408
    /// Mbps`) WITHOUT resetting `VDMA`, `HP_SYS_CLKRST`, or disturbing active `MIPI_DSI` scanout.
    #[allow(dead_code)]
    pub fn reconfigure_mode(
        &mut self,
        width: u32,
        height: u32,
        lane_bit_rate_mbps: u32,
        lanes: u8,
    ) {
        let frame_bytes = (width as usize) * (height as usize);
        assert!(
            frame_bytes.is_multiple_of(8),
            "frame bytes must be 64-bit aligned"
        );

        self.stop();
        self.set_lane_bit_rate_mbps(lane_bit_rate_mbps, lanes);

        let brg = csi_brg();
        brg.csi_en().modify(|_, w| w.csi_brig_rst().set_bit());
        brg.csi_en().modify(|_, w| w.csi_brig_rst().clear_bit());

        let isp = isp_regs();
        isp.cntl().modify(|_, w| unsafe {
            w.mipi_data_en().set_bit();
            w.isp_en().clear_bit();
            w.isp_in_src().bits(0);
            w.isp_data_type().bits(0);
            w.isp_out_type().bits(0);
            w.byte_endian_order().clear_bit()
        });
        let isp_hadr = ((width * 8).div_ceil(32) - 1) as u16;
        let isp_vadr = (height - 1) as u16;
        isp.frame_cfg().modify(|_, w| unsafe {
            w.hadr_num().bits(isp_hadr);
            w.vadr_num().bits(isp_vadr);
            w.bayer_mode().bits(0); // BGGR
            w.hsync_start_exist().clear_bit();
            w.hsync_end_exist().clear_bit()
        });

        brg.frame_cfg().modify(|_, w| unsafe {
            w.hadr_num().bits(width as u16);
            w.vadr_num().bits(height as u16);
            w.has_hsync_e().clear_bit()
        });
        brg.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        self.frame_bytes = frame_bytes;
    }

    /// Reconfigures the ESP32-P4 MIPI-CSI pipeline into **Inline Silicon Hardware ISP** mode:
    /// `OV5647 RAW8 BGGR -> ISP (Demosaic + WBG + sRGB Gamma + RGB2YUV BT.601 Full) -> YUV422
    /// packed UYVY (2 B/px) -> MIPI_CSI_BRIDGE -> VDMA_CH1 -> PSRAM`, cutting CPU ISP to `~0 ms`!
    ///
    /// Every register bit, active-ISP `hadr_num = width - 1` rule, 16-segment gamma packing, and
    /// shadow-register update is transcribed verbatim from upstream Espressif `esp-idf` v5.5:
    /// - `components/esp_driver_isp/src/isp_core.c`
    /// - `components/hal/esp32p4/include/hal/isp_ll.h`
    /// - `components/esp_driver_isp/src/{isp_demosaic.c, isp_gamma.c, isp_wbg.c}`
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn reconfigure_isp_yuv422(
        &mut self,
        width: u32,
        height: u32,
        lane_bit_rate_mbps: u32,
        lanes: u8,
        gamma_y_16: &[u8; 16],
        wb_gains_q8: [u16; 3],
        enable_wbg_gamma: bool,
    ) {
        self.stop();
        // Program D-PHY + CSI_HOST BEFORE resetting/enabling ISP (matches ESP-IDF
        // `esp_cam_new_csi_ctlr` -> `esp_isp_new_processor` -> `esp_isp_enable` order so
        // PHY/Host reset never glitches the active ISP IDI input!).
        self.set_lane_bit_rate_mbps(lane_bit_rate_mbps, lanes);
        self.reset_isp_yuv422_only(
            width,
            height,
            lanes,
            gamma_y_16,
            wb_gains_q8,
            enable_wbg_gamma,
        );
    }

    /// Resets and configures ONLY the inline `ISP` + `MIPI_CSI_BRIDGE` for `YUV422 UYVY` without
    /// touching `D-PHY` or `MIPI_DSI`. Also used to self-heal if a transient sensor glitch ever
    /// stalls the ISP async FIFO.
    pub fn reset_isp_yuv422_only(
        &mut self,
        width: u32,
        height: u32,
        lanes: u8,
        gamma_y_16: &[u8; 16],
        wb_gains_q8: [u16; 3],
        enable_wbg_gamma: bool,
    ) {
        let frame_bytes = (width as usize) * (height as usize) * 2;
        assert!(
            frame_bytes.is_multiple_of(8),
            "YUV422 frame bytes must be 64-bit aligned"
        );

        self.stop();

        let brg = csi_brg();
        brg.csi_en().modify(|_, w| w.csi_brig_rst().set_bit());
        brg.csi_en().modify(|_, w| w.csi_brig_rst().clear_bit());

        // Reset ISP cleanly without disturbing `MIPI_DSI` or `VDMA_CH0`.
        // Ensure `REF_240M` root gate is enabled and clock ISP at 240 MHz (`PLL240 / 1`,
        // matching upstream ESP-IDF `esp_video_csi_device.c:359`!).
        let clkrst = HP_SYS_CLKRST::regs();
        clkrst
            .ref_clk_ctrl1()
            .modify(|_, w| w.ref_240m_clk_en().set_bit());
        clkrst
            .peri_clk_ctrl25()
            .modify(|_, w| unsafe { w.isp_clk_src_sel().bits(1).isp_clk_en().set_bit() });
        clkrst
            .peri_clk_ctrl26()
            .modify(|_, w| unsafe { w.isp_clk_div_num().bits(0) }); // 240 MHz (PLL240 / 1)
        clkrst.hp_rst_en0().modify(|_, w| w.rst_en_isp().set_bit());
        clkrst
            .hp_rst_en0()
            .modify(|_, w| w.rst_en_isp().clear_bit());

        let isp = isp_regs();
        // `isp_ll_init`: clear control, clear/mask interrupts, enable main ISP clock (submodules
        // default to `AUTO` clock gating).
        isp.cntl().write(|w| unsafe { w.bits(0) });
        isp.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });
        isp.int_ena().write(|w| unsafe { w.bits(0) });
        isp.clk_en().modify(|_, w| w.clk_en().set_bit());

        // Configure core input/output format while `isp_en = 0`, `wbg_en = 0`, `gamma_en = 0`
        // (matching ESP-IDF `isp_core.c` -> `isp_gamma.c` -> `isp_wbg.c` configure-then-enable order!).
        isp.cntl().modify(|_, w| unsafe {
            w.mipi_data_en().set_bit();
            w.isp_en().clear_bit();
            w.isp_in_src().bits(0); // CSI HOST
            w.isp_data_type().bits(0); // RAW8
            w.isp_out_type().bits(1); // YUV422 (packed UYVY)
            w.demosaic_en().set_bit();
            w.wbg_en().clear_bit();
            w.gamma_en().clear_bit();
            w.rgb2yuv_en().set_bit();
            w.yuv2rgb_en().clear_bit();
            w.byte_endian_order().clear_bit()
        });

        // CRITICAL (`isp_core.c:185`): when `isp_en = 1`, `hadr_num = width - 1` (pixels, NOT
        // 32-bit IDI words as in bypass mode!).
        isp.frame_cfg().modify(|_, w| unsafe {
            w.hadr_num().bits((width - 1) as u16);
            w.vadr_num().bits((height - 1) as u16);
            w.bayer_mode().bits(0); // BGGR
            w.hsync_start_exist().clear_bit();
            w.hsync_end_exist().clear_bit()
        });

        // BT.601 full-range `[0..255]` for maximum Eidos tag contrast and matching PPA SRM config.
        isp.yuv_format().modify(|_, w| {
            w.yuv_mode().clear_bit(); // 0 = BT.601
            w.yuv_range().clear_bit() // 0 = FULL range [0..255]
        });

        // Demosaic gradient threshold (`0x10` = 1.0 in 2.4 fixed-point, clean edge interpolation).
        isp.demosaic_grad_ratio()
            .write(|w| unsafe { w.demosaic_grad_ratio().bits(0x10) });

        if enable_wbg_gamma {
            // Program 16-segment hardware sRGB gamma curve identically on R, G, B (`isp_ll.h:2688`).
            // Uniform x-step = 16 -> `power = log2(16) = 4` repeated 8x per register = `0x0092_4924`.
            const GAMMA_X_UNIFORM_16: u32 = 0x0092_4924;
            let pack_y = |a: u8, b: u8, c: u8, d: u8| -> u32 {
                (u32::from(a) << 24) | (u32::from(b) << 16) | (u32::from(c) << 8) | u32::from(d)
            };
            let y1 = pack_y(gamma_y_16[0], gamma_y_16[1], gamma_y_16[2], gamma_y_16[3]);
            let y2 = pack_y(gamma_y_16[4], gamma_y_16[5], gamma_y_16[6], gamma_y_16[7]);
            let y3 = pack_y(gamma_y_16[8], gamma_y_16[9], gamma_y_16[10], gamma_y_16[11]);
            let y4 = pack_y(
                gamma_y_16[12],
                gamma_y_16[13],
                gamma_y_16[14],
                gamma_y_16[15],
            );
            unsafe {
                isp.gamma_rx1().write(|w| w.bits(GAMMA_X_UNIFORM_16));
                isp.gamma_rx2().write(|w| w.bits(GAMMA_X_UNIFORM_16));
                isp.gamma_ry1().write(|w| w.bits(y1));
                isp.gamma_ry2().write(|w| w.bits(y2));
                isp.gamma_ry3().write(|w| w.bits(y3));
                isp.gamma_ry4().write(|w| w.bits(y4));

                isp.gamma_gx1().write(|w| w.bits(GAMMA_X_UNIFORM_16));
                isp.gamma_gx2().write(|w| w.bits(GAMMA_X_UNIFORM_16));
                isp.gamma_gy1().write(|w| w.bits(y1));
                isp.gamma_gy2().write(|w| w.bits(y2));
                isp.gamma_gy3().write(|w| w.bits(y3));
                isp.gamma_gy4().write(|w| w.bits(y4));

                isp.gamma_bx1().write(|w| w.bits(GAMMA_X_UNIFORM_16));
                isp.gamma_bx2().write(|w| w.bits(GAMMA_X_UNIFORM_16));
                isp.gamma_by1().write(|w| w.bits(y1));
                isp.gamma_by2().write(|w| w.bits(y2));
                isp.gamma_by3().write(|w| w.bits(y3));
                isp.gamma_by4().write(|w| w.bits(y4));
            }
            isp.gamma_ctrl().modify(|_, w| w.gamma_update().set_bit());
            for _ in 0..10_000 {
                if !isp.gamma_ctrl().read().gamma_update().bit_is_set() {
                    break;
                }
                core::hint::spin_loop();
            }
            // Clear `DIG-820` spurious `gamma_xcoord_err` bit latched on gamma update (`isp_ll.h:97`).
            isp.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

            // Program initial hardware White Balance Gain (`WBG`, 4.8 fixed-point: `256 == 1.0x`),
            // apply directly with shadow disabled first, then switch to `UPDATE_ONLY_NEXT_VSYNC` (`2`).
            isp.shadow_reg_ctrl()
                .modify(|_, w| unsafe { w.shadow_update_sel().bits(0) });
            isp.wbg_coef_r()
                .write(|w| unsafe { w.wbg_r().bits(wb_gains_q8[0].min(0x0FFF)) });
            isp.wbg_coef_g()
                .write(|w| unsafe { w.wbg_g().bits(wb_gains_q8[1].min(0x0FFF)) });
            isp.wbg_coef_b()
                .write(|w| unsafe { w.wbg_b().bits(wb_gains_q8[2].min(0x0FFF)) });
            isp.shadow_reg_ctrl()
                .modify(|_, w| unsafe { w.shadow_update_sel().bits(2) });

            isp.cntl().modify(|_, w| {
                w.wbg_en().set_bit();
                w.gamma_en().set_bit()
            });
        } else {
            isp.shadow_reg_ctrl()
                .modify(|_, w| unsafe { w.shadow_update_sel().bits(2) });
        }

        // Enable inline ISP pipeline (`esp_isp_enable`).
        isp.cntl().modify(|_, w| w.isp_en().set_bit());

        // CSI Bridge stays in pixel dimensions (`1280 x 960`) with Rev >= v3 color-conv bypass.
        brg.frame_cfg().modify(|_, w| unsafe {
            w.hadr_num().bits(width as u16);
            w.vadr_num().bits(height as u16);
            w.has_hsync_e().clear_bit()
        });
        brg.host_cm_ctrl().modify(|_, w| {
            w.csi_host_cm_en().set_bit();
            w.csi_host_cm_bypass().set_bit();
            w.csi_host_cm_lane_num().bit(lanes == 2)
        });
        brg.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        self.frame_bytes = frame_bytes;
    }

    /// Updates ESP32-P4 hardware `ISP::WBG` RGB gains (`4.8` fixed-point, `256 == 1.0x`, max
    /// `4095 == 15.996x`) cleanly latched on the next sensor VSYNC via `SHADOW_REG_CTRL`.
    #[inline]
    pub fn set_isp_wb_gains_q8(&self, gains_q8: [u16; 3]) {
        let isp = isp_regs();
        isp.wbg_coef_r()
            .write(|w| unsafe { w.wbg_r().bits(gains_q8[0].min(0x0FFF)) });
        isp.wbg_coef_g()
            .write(|w| unsafe { w.wbg_g().bits(gains_q8[1].min(0x0FFF)) });
        isp.wbg_coef_b()
            .write(|w| unsafe { w.wbg_b().bits(gains_q8[2].min(0x0FFF)) });
        isp.shadow_reg_ctrl()
            .modify(|_, w| w.wbg_update().set_bit());
    }

    /// Reads and clears latched `ISP::INT_RAW` error/status bits (for bring-up diagnostics).
    #[inline]
    pub fn take_isp_int_raw(&self) -> u32 {
        let isp = isp_regs();
        let raw = isp.int_raw().read().bits();
        if raw != 0 {
            isp.int_clr().write(|w| unsafe { w.bits(raw) });
        }
        raw
    }

    /// Returns `(isp_cntl, isp_frame_cfg, isp_clk_en, peri_clk_ctrl25, peri_clk_ctrl26)` for
    /// bring-up diagnostics.
    #[inline]
    pub fn isp_reg_snapshot(&self) -> (u32, u32, u32, u32, u32) {
        let isp = isp_regs();
        let clkrst = HP_SYS_CLKRST::regs();
        (
            isp.cntl().read().bits(),
            isp.frame_cfg().read().bits(),
            isp.clk_en().read().bits(),
            clkrst.peri_clk_ctrl25().read().bits(),
            clkrst.peri_clk_ctrl26().read().bits(),
        )
    }

    /// Pulses `ISP::CNTL.isp_en` `0 -> 1` + clears `ISP::INT_RAW` to recover cleanly if an
    /// upstream sensor glitch or stop ever caused an ISP async FIFO overflow.
    #[inline]
    pub fn pulse_isp_enable(&self) {
        let isp = isp_regs();
        if isp.cntl().read().isp_en().bit_is_set() {
            isp.cntl().modify(|_, w| w.isp_en().clear_bit());
            isp.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });
            isp.cntl().modify(|_, w| w.isp_en().set_bit());
        }
    }

    /// Arms `VDMA_CH1` to capture one clean VSYNC-aligned `frame_bytes` RAW8 frame into
    /// 64B-aligned PSRAM buffer `dst_psram`. Resets the CSI bridge FIFO if the bridge was
    /// stopped so no stale/partial FIFO bytes can prematurely trigger `LAST`.
    pub fn arm_capture(&mut self, dst_psram: &mut [u8]) {
        assert!(dst_psram.len() >= self.frame_bytes);
        let dst_addr = dst_psram.as_mut_ptr() as u32;
        assert_eq!(
            dst_addr & 0x3F,
            0,
            "CSI PSRAM buffer must be 64-byte aligned"
        );

        let brg = csi_brg();
        let dma = VDMA::regs();
        let ch = dma.ch(CSI_VDMA_CH);

        // Ensure clean FIFO + idle DMA channel before arming a new frame.
        brg.csi_en().modify(|_, w| w.csi_brig_en().clear_bit());
        unsafe { dma.chen0().write(|w| w.bits(0x0100 << CSI_VDMA_CH)) };
        brg.csi_en().modify(|_, w| w.csi_brig_rst().set_bit());
        brg.csi_en().modify(|_, w| w.csi_brig_rst().clear_bit());
        self.pulse_isp_enable();
        brg.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        ch.intclear0().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        ch.sar0()
            .write(|w| unsafe { w.ch1_sar0().bits(MIPI_CSI_BRG_MEM_BASE) });
        ch.sar1().write(|w| unsafe { w.bits(0) });
        ch.dar0().write(|w| unsafe { w.ch1_dar0().bits(dst_addr) });
        ch.dar1().write(|w| unsafe { w.bits(0) });
        ch.block_ts0()
            .write(|w| unsafe { w.ch1_block_ts().bits(((self.frame_bytes / 8) - 1) as u32) });

        // `CTL0`: sms=CSI(0), dms=MEM(1), sinc=FIXED(1), dinc=INC(0), width=64-bit(3),
        // `msize=8` (512 items, matching `CSI_BRG.dma_burst_len=512` per ESP-IDF).
        ch.ctl0().write(|w| unsafe {
            w.ch1_sms().bit(PORT_MIPI_CSI != 0);
            w.ch1_dms().bit(PORT_MEMORY != 0);
            w.ch1_sinc().set_bit();
            w.ch1_dinc().clear_bit();
            w.ch1_src_tr_width().bits(3);
            w.ch1_dst_tr_width().bits(3);
            w.ch1_src_msize().bits(8);
            w.ch1_dst_msize().bits(8)
        });

        // `CTL1`: arlen_en=1, arlen=16, awlen_en=1, awlen=16, status writeback disabled.
        ch.ctl1().write(|w| unsafe {
            w.ch1_arlen_en().set_bit();
            w.ch1_arlen().bits(16);
            w.ch1_awlen_en().set_bit();
            w.ch1_awlen().bits(16);
            w.ch1_src_stat_en().clear_bit();
            w.ch1_dst_stat_en().clear_bit()
        });

        // Enable `VDMA_CH1` (bit 1 + write-enable bit 9 = 0x0202).
        unsafe { dma.chen0().write(|w| w.bits(0x0101 << CSI_VDMA_CH)) };

        // Enable CSI bridge (`csi_brig_en = 1`) — begins capturing on the next Frame Start.
        brg.csi_en().modify(|_, w| w.csi_brig_en().set_bit());
    }

    /// Returns `Some((intstatus0, completed_qwords))` when `VDMA_CH1` finishes the frame transfer
    /// (`DMA_TFR_DONE`), stopping the CSI bridge immediately to prevent FIFO overrun while the
    /// CPU processes the frame.
    pub fn poll_done(&mut self) -> Option<(u32, u32)> {
        let ch = VDMA::regs().ch(CSI_VDMA_CH);
        let st = ch.intstatus0().read().bits();
        if (st & (1 << 1)) != 0 {
            let qwords = ch.status0().read().ch1_cmpltd_blk_tfr_size().bits();
            csi_brg()
                .csi_en()
                .modify(|_, w| w.csi_brig_en().clear_bit());
            ch.intclear0().write(|w| unsafe { w.bits(st) });
            Some((st, qwords))
        } else {
            None
        }
    }

    /// Polls until `DMA_TFR_DONE` or `timeout_us` elapses, returning `(intstatus0, qwords)`.
    #[allow(dead_code)]
    pub fn wait_capture<C: Clock>(
        &mut self,
        clock: &C,
        timeout_us: u64,
    ) -> Result<(u32, u32), CsiDiag> {
        self.wait_capture_with_poll(clock, timeout_us, || {})
    }

    /// Waits for an armed CSI transfer while invoking `on_idle` on each poll iteration
    /// (used to keep high-baud `UART0` TX saturated while waiting for sensor VSYNC).
    pub fn wait_capture_with_poll<C: Clock, F: FnMut()>(
        &mut self,
        clock: &C,
        timeout_us: u64,
        mut on_idle: F,
    ) -> Result<(u32, u32), CsiDiag> {
        let t0 = clock.now_us();
        loop {
            on_idle();
            if let Some(done) = self.poll_done() {
                return Ok(done);
            }
            if clock.now_us().saturating_sub(t0) >= timeout_us {
                return Err(self.diag());
            }
        }
    }

    /// Captures one guaranteed full-size frame (retrying automatically if `FLOW_P2M_SRC` ended a
    /// partial mid-frame transfer early). Returns `(intstatus0, completed_qwords)`.
    #[allow(dead_code)]
    pub fn capture_full_frame<C: Clock>(
        &mut self,
        clock: &C,
        dst_psram: &mut [u8],
        timeout_us: u64,
    ) -> Result<(u32, u32), CsiDiag> {
        self.arm_capture(dst_psram);
        self.finish_full_frame(clock, dst_psram, timeout_us)
    }

    /// Waits for an ALREADY-ARMED transfer into `dst_psram` to finish; if the transfer was armed
    /// mid-scan and produced a partial frame (`qwords < expected_qwords`), automatically re-arms
    /// and waits for the next full VSYNC-aligned frame. Enables double-buffered DMA overlapped
    /// with CPU ISP + Eidos detection.
    pub fn finish_full_frame<C: Clock>(
        &mut self,
        clock: &C,
        dst_psram: &mut [u8],
        timeout_us: u64,
    ) -> Result<(u32, u32), CsiDiag> {
        self.finish_full_frame_with_poll(clock, dst_psram, timeout_us, || {})
    }

    /// Same as [`Self::finish_full_frame`], invoking `on_idle` repeatedly while waiting.
    pub fn finish_full_frame_with_poll<C: Clock, F: FnMut()>(
        &mut self,
        clock: &C,
        dst_psram: &mut [u8],
        timeout_us: u64,
        mut on_idle: F,
    ) -> Result<(u32, u32), CsiDiag> {
        let expected_qwords = ((self.frame_bytes / 8) - 1) as u32;
        let t_start = clock.now_us();
        loop {
            let elapsed = clock.now_us().saturating_sub(t_start);
            let rem = timeout_us.saturating_sub(elapsed).max(1);
            let (st, qwords) = self.wait_capture_with_poll(clock, rem, &mut on_idle)?;
            if qwords >= expected_qwords {
                return Ok((st, qwords));
            }
            if clock.now_us().saturating_sub(t_start) >= timeout_us {
                return Err(self.diag());
            }
            self.arm_capture(dst_psram);
        }
    }

    /// Disables the CSI bridge and `VDMA_CH1`.
    pub fn stop(&mut self) {
        csi_brg()
            .csi_en()
            .modify(|_, w| w.csi_brig_en().clear_bit());
        unsafe {
            VDMA::regs()
                .chen0()
                .write(|w| w.bits(0x0100 << CSI_VDMA_CH))
        };
    }

    /// Automatic stall recovery: stops `VDMA_CH1`, resets `MIPI_CSI_BRIDGE` FIFO and clears
    /// latched fatal CSI host/bridge status flags without touching `MIPI_DSI` or `VDMA_CH0`.
    #[allow(dead_code)]
    pub fn recover_bridge(&mut self) {
        let brg = csi_brg();
        let dma = VDMA::regs();
        let ch = dma.ch(CSI_VDMA_CH);
        brg.csi_en().modify(|_, w| w.csi_brig_en().clear_bit());
        unsafe { dma.chen0().write(|w| w.bits(0x0100 << CSI_VDMA_CH)) };
        brg.csi_en().modify(|_, w| w.csi_brig_rst().set_bit());
        brg.csi_en().modify(|_, w| w.csi_brig_rst().clear_bit());
        self.pulse_isp_enable();
        brg.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });
        ch.intclear0().write(|w| unsafe { w.bits(0xFFFF_FFFF) });
        // Reading host fatal status registers clears latched CSI-2 error bits.
        let host = csi_host();
        let _ = host.int_st_phy_fatal().read().bits();
        let _ = host.int_st_pkt_fatal().read().bits();
        let _ = host.int_st_bndry_frame_fatal().read().bits();
        let _ = host.int_st_seq_frame_fatal().read().bits();
        let _ = host.int_st_pld_crc_fatal().read().bits();
    }

    /// Reads current MIPI-CSI Host, Bridge, and VDMA channel 1 diagnostic registers.
    pub fn diag(&self) -> CsiDiag {
        let host = csi_host();
        let brg = csi_brg();
        let dma = VDMA::regs();
        let ch = dma.ch(CSI_VDMA_CH);
        CsiDiag {
            phy_rx: host.phy_rx().read().bits(),
            phy_stopstate: host.phy_stopstate().read().bits(),
            int_st_main: host.int_st_main().read().bits(),
            int_st_phy_fatal: host.int_st_phy_fatal().read().bits(),
            int_st_pkt_fatal: host.int_st_pkt_fatal().read().bits(),
            int_st_bndry_frame_fatal: host.int_st_bndry_frame_fatal().read().bits(),
            int_st_seq_frame_fatal: host.int_st_seq_frame_fatal().read().bits(),
            int_st_pld_crc_fatal: host.int_st_pld_crc_fatal().read().bits(),
            int_st_ecc_corrected: host.int_st_ecc_corrected().read().bits(),
            int_st_phy: host.int_st_phy().read().bits(),
            int_st_data_id: host.int_st_data_id().read().bits(),
            brg_int_raw: brg.int_raw().read().bits(),
            brg_buf_flow: brg.buf_flow_ctl().read().bits(),
            brg_host_cm: brg.host_cm_ctrl().read().bits(),
            brg_csi_en: brg.csi_en().read().bits(),
            dma_intstat: ch.intstatus0().read().bits(),
            dma_status0: ch.status0().read().bits(),
            dma_chen0: dma.chen0().read().bits(),
        }
    }
}

#[inline]
fn phy_write_clock(clock_level: u32, clear: bool) {
    let val = (clock_level << 1) | u32::from(clear);
    csi_host()
        .phy_test_ctrl0()
        .write(|w| unsafe { w.bits(val) });
}

#[inline]
fn phy_write_reg_addr(reg_addr: u8) {
    csi_host()
        .phy_test_ctrl1()
        .write(|w| unsafe { w.bits((1 << 16) | u32::from(reg_addr)) });
}

#[inline]
fn phy_write_reg_val(reg_val: u8) {
    csi_host()
        .phy_test_ctrl1()
        .write(|w| unsafe { w.bits(u32::from(reg_val)) });
}

/// Bit-bangs one D-PHY register write (`mipi_csi_hal.c::s_mipi_csi_hal_phy_write_register`).
fn phy_write_reg(reg_addr: u8, reg_val: u8) {
    phy_write_clock(0, false);
    phy_write_reg_addr(reg_addr);
    phy_write_clock(1, false);
    phy_write_clock(0, false);
    phy_write_reg_val(reg_val);
    phy_write_clock(1, false);
    phy_write_clock(0, false);
}
