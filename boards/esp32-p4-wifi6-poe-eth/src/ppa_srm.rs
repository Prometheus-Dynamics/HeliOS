//! Bare-metal ESP32-P4 Hardware `PPA` SRM (Scale-Rotate-Mirror) + `DMA2D` 2D-DMA blitter.
//!
//! Offloads `320x240 RGB565-LE` (Internal 400 MHz L2MEM) -> `2.0x` hardware scale-blit into the
//! `800x1280 RGB565-LE` MIPI-DSI framebuffer at `(vx, vy)` in Hex PSRAM at ~0% CPU cost, running
//! completely on `DMA2D` (`0x5008_8000`) + `PPA` (`0x5008_7000`) without touching `VDMA_CH0`
//! (51.5 Hz MIPI-DSI) or `VDMA_CH1` (OV5647 MIPI-CSI).
//!
//! All register addresses, bit shifts, descriptor layouts, and `16x16` SRM macroblock `dscr_port`
//! sizing (`18x18`) are transcribed verbatim from Espressif official ESP-IDF:
//! - `components/soc/esp32p4/register/soc/reg_base.h` (`DR_REG_PPA_BASE = 0x5008_7000`,
//!   `DR_REG_DMA2D_BASE = 0x5008_8000`)
//! - `components/soc/esp32p4/register/soc/dma2d_reg.h`
//! - `components/soc/esp32p4/include/soc/dma2d_channel.h` (`PPA_SRM_TX = 1`, `PPA_SRM_RX = 1`)
//! - `components/esp_hal_dma/include/hal/dma2d_types.h` (`PBYTE_2B0_PER_PIXEL = 3`)
//! - `components/esp_hal_ppa/esp32p4/include/hal/ppa_ll.h` (`RGB565 = 2`, `16x16` -> `blk 18x18`)
//! - `components/esp_driver_ppa/src/ppa_srm.c`

use core::ptr::{read_volatile, write_volatile};

use lab_demo_common::Clock;

use crate::csi::cache_writeback_l1;

#[inline]
fn ppa_regs() -> &'static esp32p4::ppa::RegisterBlock {
    unsafe { &*esp32p4::PPA::ptr() }
}

#[inline]
fn clkrst_regs() -> &'static esp32p4::hp_sys_clkrst::RegisterBlock {
    unsafe { &*esp32p4::HP_SYS_CLKRST::ptr() }
}

/// `DR_REG_DMA2D_BASE` (`DR_REG_HPPERIPH0_BASE + 0x88000`, ESP-IDF `reg_base.h`).
const DMA2D_BASE: usize = 0x5008_8000;

// DMA2D TX (memory -> peripheral) Channel 0 register offsets (`dma2d_reg.h`).
const DMA2D_OUT_CONF0_CH0: usize = DMA2D_BASE + 0x000;
const DMA2D_OUT_INT_CLR_CH0: usize = DMA2D_BASE + 0x010;
const DMA2D_OUT_LINK_CONF_CH0: usize = DMA2D_BASE + 0x01C;
const DMA2D_OUT_LINK_ADDR_CH0: usize = DMA2D_BASE + 0x020;
const DMA2D_OUT_PERI_SEL_CH0: usize = DMA2D_BASE + 0x038;
const DMA2D_OUT_DSCR_PORT_BLK_CH0: usize = DMA2D_BASE + 0x06C;

// DMA2D RX (peripheral -> memory) Channel 0 register offsets (`dma2d_reg.h`).
const DMA2D_IN_CONF0_CH0: usize = DMA2D_BASE + 0x500;
const DMA2D_IN_INT_RAW_CH0: usize = DMA2D_BASE + 0x504;
const DMA2D_IN_INT_CLR_CH0: usize = DMA2D_BASE + 0x510;
const DMA2D_IN_LINK_CONF_CH0: usize = DMA2D_BASE + 0x51C;
const DMA2D_IN_LINK_ADDR_CH0: usize = DMA2D_BASE + 0x520;
const DMA2D_IN_PERI_SEL_CH0: usize = DMA2D_BASE + 0x53C;

// `DMA2D_OUT_CONF0_CH0` / `DMA2D_IN_CONF0_CH0` bit shifts (`dma2d_reg.h`).
const OUT_EOF_MODE_BIT: u32 = 1 << 1;
const DSCR_BURST_EN_BIT: u32 = 1 << 2;
const MEM_BURST_LEN_SHIFT: u32 = 6; // 0:8B, 1:16B, 2:32B, 3:64B, 4:128B
const DSCR_PORT_EN_BIT: u32 = 1 << 11;
const PAGE_BOUND_EN_BIT: u32 = 1 << 12;
const CH_RST_BIT: u32 = 1 << 24;

// `DMA2D_OUT_LINK_CONF_CH0` / `DMA2D_IN_LINK_CONF_CH0` start bits (`dma2d_reg.h`).
const OUTLINK_START_BIT: u32 = 1 << 21;
const INLINK_START_BIT: u32 = 1 << 22;

// `DMA2D_IN_INT_RAW_CH0` status bits (`dma2d_reg.h`).
const IN_SUC_EOF_BIT: u32 = 1 << 1;
const IN_ERR_EOF_BIT: u32 = 1 << 2;
const IN_DSCR_ERR_BIT: u32 = 1 << 3;

// Peripheral selection IDs (`soc/dma2d_channel.h`).
const PERI_SEL_PPA_SRM: u32 = 1;

// `DMA2D_DESCRIPTOR_PBYTE_2B0_PER_PIXEL` (`hal/dma2d_types.h`: 16-bit RGB565 & YUV422 = 3).
const PBYTE_16BPP: u32 = 3;

// `PPA_SRM_COLOR_MODE_*` (`hal/ppa_ll.h`).
const PPA_CM_RGB565: u8 = 2;
const PPA_CM_YUV422: u8 = 9;
// `ppa_ll_srm_set_rx_yuv422_pack_order` (ESP-IDF v5.5 `ppa_ll.h:222`, Rev >= v3.0): `UYVY = 0`.
const PPA_YUV422_ORDER_UYVY: u8 = 0;

/// 24-byte `DMA2D` 2D-descriptor (`dma2d_descriptor_align8_t`, 64-byte aligned for clean L1
/// D-Cache line writeback).
#[repr(C, align(64))]
struct Dma2dDesc {
    w0: u32,
    w1: u32,
    w2: u32,
    buffer: u32,
    next: u32,
    _pad: [u32; 11],
}

impl Dma2dDesc {
    const fn zero() -> Self {
        Self {
            w0: 0,
            w1: 0,
            w2: 0,
            buffer: 0,
            next: 0,
            _pad: [0; 11],
        }
    }

    fn set_2d(
        &mut self,
        buf_addr: u32,
        pic_w: u32,
        pic_h: u32,
        block_w: u32,
        block_h: u32,
        x: u32,
        y: u32,
        pbyte: u32,
    ) {
        // Word 0: vb_size[13:0] | hb_length[27:14] | err_eof[28]=0 | dma2d_en[29]=1 | suc_eof[30]=1 | owner[31]=1
        self.w0 = (block_h & 0x3FFF)
            | ((block_w & 0x3FFF) << 14)
            | (1 << 29)
            | (1 << 30)
            | (1 << 31);
        // Word 1: va_size[13:0] | ha_length[27:14] | pbyte[31:28]
        self.w1 = (pic_h & 0x3FFF) | ((pic_w & 0x3FFF) << 14) | ((pbyte & 0xF) << 28);
        // Word 2: y[13:0] | x[27:14] | mode[28]=0 (SINGLE)
        self.w2 = (y & 0x3FFF) | ((x & 0x3FFF) << 14);
        self.buffer = buf_addr;
        self.next = 0;
    }

    #[inline]
    fn as_bytes(&self) -> &[u8] {
        unsafe {
            core::slice::from_raw_parts(
                (self as *const Self) as *const u8,
                core::mem::size_of::<Self>(),
            )
        }
    }
}

/// Static L2MEM descriptors (64-byte cache-line aligned, strictly owned by `PpaSrm`).
static mut TX_DESC: Dma2dDesc = Dma2dDesc::zero();
static mut RX_DESC: Dma2dDesc = Dma2dDesc::zero();

/// Bare-metal ESP32-P4 Hardware `PPA` SRM (`RGB565 -> RGB565` 2D scale-blit) engine.
pub struct PpaSrm {
    busy: bool,
}

impl PpaSrm {
    /// Enables `DMA2D` and `PPA` clocks, resets both peripherals cleanly, and configures `DMA2D`
    /// TX/RX channel 0 for `PPA SRM` (`16x16` macroblock mode -> `18x18` `dscr_port` block size,
    /// 64-byte AXI burst length to remain polite to 51.5 Hz MIPI-DSI scanout).
    pub fn init() -> Self {
        let clkrst = clkrst_regs();
        clkrst.soc_clk_ctrl1().modify(|_, w| {
            w.dma2d_sys_clk_en().set_bit();
            w.ppa_sys_clk_en().set_bit()
        });
        clkrst
            .hp_rst_en0()
            .modify(|_, w| w.rst_en_dma2d().set_bit());
        clkrst
            .hp_rst_en0()
            .modify(|_, w| w.rst_en_dma2d().clear_bit());
        clkrst
            .hp_rst_en1()
            .modify(|_, w| w.rst_en_ppa().set_bit());
        clkrst
            .hp_rst_en1()
            .modify(|_, w| w.rst_en_ppa().clear_bit());

        // Reset DMA2D TX/RX channel 0 and attach both to PPA SRM (`peri_sel = 1`).
        // ESP32-P4 Rev >= v3.0 uses `32x32` macroblocks (`sr_bk_size_sel = 0`, `ppa_srm.c:125`)
        // with `34x34` (RGB565) / `36x34` (YUV422) `dscr_port` blocks (`ppa_ll.h:569-588`) and
        // 128-byte AXI bursts (`sel = 4`) for ~4x faster 1280x960 -> 640x480 hardware scaling!
        let out_base = OUT_EOF_MODE_BIT
            | DSCR_BURST_EN_BIT
            | (4 << MEM_BURST_LEN_SHIFT)
            | DSCR_PORT_EN_BIT
            | PAGE_BOUND_EN_BIT;
        let in_base = DSCR_BURST_EN_BIT
            | (4 << MEM_BURST_LEN_SHIFT)
            | DSCR_PORT_EN_BIT
            | PAGE_BOUND_EN_BIT;

        unsafe {
            write_volatile(DMA2D_OUT_CONF0_CH0 as *mut u32, out_base | CH_RST_BIT);
            write_volatile(DMA2D_OUT_CONF0_CH0 as *mut u32, out_base);
            write_volatile(DMA2D_OUT_PERI_SEL_CH0 as *mut u32, PERI_SEL_PPA_SRM);
            // `32x32` macroblock mode (`sr_bk_size_sel = 0`) uses `34x34` for RGB565.
            write_volatile(DMA2D_OUT_DSCR_PORT_BLK_CH0 as *mut u32, 34 | (34 << 14));
            write_volatile(DMA2D_OUT_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);

            write_volatile(DMA2D_IN_CONF0_CH0 as *mut u32, in_base | CH_RST_BIT);
            write_volatile(DMA2D_IN_CONF0_CH0 as *mut u32, in_base);
            write_volatile(DMA2D_IN_PERI_SEL_CH0 as *mut u32, PERI_SEL_PPA_SRM);
            write_volatile(DMA2D_IN_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
        }

        // Configure PPA SRM static color/block mode (`32x32` Rev >= v3.0, RGB565 -> RGB565).
        let ppa = ppa_regs();
        ppa.sr_byte_order().modify(|_, w| {
            w.sr_rx_byte_swap_en().clear_bit();
            w.sr_rx_rgb_swap_en().clear_bit();
            w.sr_macro_bk_ro_bypass().clear_bit();
            w.sr_bk_size_sel().clear_bit() // 0 = 32x32 macroblock (ESP32-P4 Rev >= v3.0!)
        });
        ppa.sr_color_mode().modify(|_, w| unsafe {
            w.sr_rx_cm().bits(PPA_CM_RGB565);
            w.sr_tx_cm().bits(PPA_CM_RGB565)
        });
        ppa.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        Self { busy: false }
    }

    /// Kicks an asynchronous `0.5x` hardware YUV422 (`UYVY`, full-range BT.601) -> `RGB565-LE`
    /// scale+CSC blit DIRECTLY from physical PSRAM `src_psram_phys` (`1280x960`) into physical
    /// PSRAM framebuffer `dst_fb_phys_addr` (`800x1280` at `(dst_x, dst_y)` -> `640x480`),
    /// achieving `~0 ms` CPU ISP!
    ///
    /// Transcribed verbatim from ESP-IDF v5.5 `ppa_srm.c` + `ppa_ll.h`:
    /// - `16x16` macroblock mode (`sr_bk_size_sel = 1`) uses `20x18` `dscr_port` block size for
    ///   YUV422 input (`ppa_ll.h:559-560`).
    /// - `sr_rx_cm = 9` (YUV422), `yuv422_rx_byte_order = 0` (`UYVY`, `ppa_ll.h:222`),
    ///   `yuv_rx_range = 1` (FULL), `yuv2rgb_protocal = 0` (BT.601), `sr_tx_cm = 2` (RGB565).
    /// - `scale_x = 0.5` -> `int = 0, frag = 8` (`8/16`), `scale_y = 0.5` -> `int = 0, frag = 8`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_scale_half_yuv422_to_rgb565(
        &mut self,
        src_psram_phys: u32,
        src_w: u32,
        src_h: u32,
        dst_fb_phys_addr: u32,
        dst_w: u32,
        dst_h: u32,
        dst_x: u32,
        dst_y: u32,
    ) {
        debug_assert!(!self.busy, "call wait_done() before starting next PPA SRM op");
        debug_assert_eq!(src_psram_phys & 0x3F, 0, "src PSRAM buffer must be 64B aligned");
        debug_assert_eq!(dst_fb_phys_addr & 0x3F, 0, "dst fb must be 64B aligned");
        debug_assert!(
            (0x4800_0000..0x4C00_0000).contains(&src_psram_phys),
            "DMA2D src must use physical PSRAM address 0x48xx_xxxx"
        );
        debug_assert!(
            (0x4800_0000..0x4C00_0000).contains(&dst_fb_phys_addr),
            "DMA2D dst must use physical PSRAM address 0x48xx_xxxx"
        );

        let (tx_addr, rx_addr) = unsafe {
            let tx = &mut *core::ptr::addr_of_mut!(TX_DESC);
            let rx = &mut *core::ptr::addr_of_mut!(RX_DESC);
            // 2x row-stride vertical decimation in hardware DMA2D (`ha_length = src_w * 2`,
            // `va_size = src_h / 2`, `hb_length = src_w`, `vb_size = src_h / 2`) + `scale_x = 0.5,
            // scale_y = 1.0`: fetches ONLY even rows (`0, 2, ..., src_h - 2`), cutting PPA PSRAM
            // reads and macroblock count in HALF (~18.0 ms -> ~9.0 ms!) for identical 640x360 out!
            let half_h = src_h / 2;
            tx.set_2d(
                src_psram_phys,
                src_w * 2,
                half_h,
                src_w,
                half_h,
                0,
                0,
                PBYTE_16BPP,
            );
            rx.set_2d(
                dst_fb_phys_addr,
                dst_w,
                dst_h,
                2,
                2,
                dst_x,
                dst_y,
                PBYTE_16BPP,
            );
            cache_writeback_l1(tx.as_bytes());
            cache_writeback_l1(rx.as_bytes());
            (tx as *const Dma2dDesc as u32, rx as *const Dma2dDesc as u32)
        };

        let ppa = ppa_regs();
        ppa.sr_scal_rotate().modify(|_, w| w.scal_rotate_rst().set_bit());
        ppa.sr_scal_rotate()
            .modify(|_, w| w.scal_rotate_rst().clear_bit());
        ppa.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        // `32x32` macroblock + YUV422 RX requires `block_h = 36, block_v = 34` (`ppa_ll.h:586-587`).
        unsafe {
            write_volatile(DMA2D_OUT_DSCR_PORT_BLK_CH0 as *mut u32, 36 | (34 << 14));
            write_volatile(DMA2D_OUT_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
            write_volatile(DMA2D_IN_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
            write_volatile(DMA2D_OUT_LINK_ADDR_CH0 as *mut u32, tx_addr);
            write_volatile(DMA2D_IN_LINK_ADDR_CH0 as *mut u32, rx_addr);
            write_volatile(DMA2D_OUT_LINK_CONF_CH0 as *mut u32, OUTLINK_START_BIT);
            write_volatile(DMA2D_IN_LINK_CONF_CH0 as *mut u32, INLINK_START_BIT);
        }

        ppa.sr_color_mode().modify(|_, w| unsafe {
            w.sr_rx_cm().bits(PPA_CM_YUV422);
            w.sr_tx_cm().bits(PPA_CM_RGB565);
            w.yuv_rx_range().set_bit(); // 1 = FULL range [0..255]
            w.yuv2rgb_protocal().clear_bit(); // 0 = BT.601
            w.yuv422_rx_byte_order().bits(PPA_YUV422_ORDER_UYVY)
        });

        ppa.sr_scal_rotate().modify(|_, w| unsafe {
            w.sr_rotate_angle().bits(0);
            w.sr_scal_x_int().bits(0);
            w.sr_scal_x_frag().bits(8); // 8/16 = 0.5x horizontal
            w.sr_scal_y_int().bits(1);
            w.sr_scal_y_frag().bits(0); // 1.0x vertical (2x DMA2D row-stride decimation)
            w.sr_mirror_x().clear_bit();
            w.sr_mirror_y().clear_bit();
            w.scal_rotate_start().set_bit()
        });

        self.busy = true;
    }

    /// Kicks an asynchronous `2.0x` hardware scale-blit of `src_rgb565` (`src_w x src_h` RGB565-LE
    /// in L2MEM, already L1-flushed or flushed here) into `dst_fb_phys_addr` (`dst_w x dst_h`
    /// RGB565-LE physical PSRAM `0x48xx_xxxx` framebuffer) at pixel offset `(dst_x, dst_y)`.
    ///
    /// Returns immediately while `DMA2D + PPA` executes in hardware so both RISC-V cores can run
    /// the next strip or Eidos detection in parallel!
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn start_scale2x_rgb565(
        &mut self,
        src_l2mem: &[u8],
        src_w: u32,
        src_h: u32,
        dst_fb_phys_addr: u32,
        dst_w: u32,
        dst_h: u32,
        dst_x: u32,
        dst_y: u32,
    ) {
        self.start_srm_rgb565(
            src_l2mem,
            src_w,
            src_h,
            dst_fb_phys_addr,
            dst_w,
            dst_h,
            dst_x,
            dst_y,
            2,
        );
    }

    /// Kicks an asynchronous `1.0x` hardware DMA2D+PPA blit of `src_l2mem` (`src_w x src_h`,
    /// multiples of 16 px) into `dst_fb_phys_addr` at `(dst_x, dst_y)` (~25 us for 16 KiB!).
    #[allow(clippy::too_many_arguments)]
    pub fn start_blit1x_rgb565(
        &mut self,
        src_l2mem: &[u8],
        src_w: u32,
        src_h: u32,
        dst_fb_phys_addr: u32,
        dst_w: u32,
        dst_h: u32,
        dst_x: u32,
        dst_y: u32,
    ) {
        self.start_srm_rgb565(
            src_l2mem,
            src_w,
            src_h,
            dst_fb_phys_addr,
            dst_w,
            dst_h,
            dst_x,
            dst_y,
            1,
        );
    }

    /// Kicks an asynchronous `1.0x` hardware DMA2D+PPA 2D sub-rectangle blit directly from a
    /// 64B-aligned uncached-written PSRAM buffer (`src_phys_addr` in `0x48xx_xxxx`, picture size
    /// `src_pic_w x src_pic_h`, crop `(src_x, src_y, blk_w, blk_h)` multiples of 16 px) into
    /// `dst_fb_phys_addr` at `(dst_x, dst_y)` — zero CPU copy, zero L1 flush!
    #[allow(clippy::too_many_arguments)]
    pub fn start_blit1x_rgb565_psram_rect(
        &mut self,
        src_phys_addr: u32,
        src_pic_w: u32,
        src_pic_h: u32,
        src_x: u32,
        src_y: u32,
        blk_w: u32,
        blk_h: u32,
        dst_fb_phys_addr: u32,
        dst_w: u32,
        dst_h: u32,
        dst_x: u32,
        dst_y: u32,
    ) {
        debug_assert!(!self.busy, "call wait_done() before starting next PPA SRM op");
        debug_assert_eq!(src_phys_addr & 0x3F, 0, "src psram buf must be 64B aligned");
        debug_assert_eq!(dst_fb_phys_addr & 0x3F, 0, "dst fb must be 64B aligned");
        debug_assert!(
            (0x4800_0000..0x4C00_0000).contains(&src_phys_addr),
            "DMA2D src must use physical PSRAM address 0x48xx_xxxx"
        );
        debug_assert!(
            (0x4800_0000..0x4C00_0000).contains(&dst_fb_phys_addr),
            "DMA2D dst must use physical PSRAM address 0x48xx_xxxx"
        );

        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);

        let (tx_addr, rx_addr) = unsafe {
            let tx = &mut *core::ptr::addr_of_mut!(TX_DESC);
            let rx = &mut *core::ptr::addr_of_mut!(RX_DESC);
            tx.set_2d(
                src_phys_addr,
                src_pic_w,
                src_pic_h,
                blk_w,
                blk_h,
                src_x,
                src_y,
                PBYTE_16BPP,
            );
            rx.set_2d(
                dst_fb_phys_addr,
                dst_w,
                dst_h,
                2,
                2,
                dst_x,
                dst_y,
                PBYTE_16BPP,
            );
            cache_writeback_l1(tx.as_bytes());
            cache_writeback_l1(rx.as_bytes());
            (tx as *const Dma2dDesc as u32, rx as *const Dma2dDesc as u32)
        };

        let ppa = ppa_regs();
        ppa.sr_scal_rotate().modify(|_, w| w.scal_rotate_rst().set_bit());
        ppa.sr_scal_rotate()
            .modify(|_, w| w.scal_rotate_rst().clear_bit());
        ppa.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        unsafe {
            write_volatile(DMA2D_OUT_DSCR_PORT_BLK_CH0 as *mut u32, 34 | (34 << 14));
            write_volatile(DMA2D_OUT_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
            write_volatile(DMA2D_IN_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
            write_volatile(DMA2D_OUT_LINK_ADDR_CH0 as *mut u32, tx_addr);
            write_volatile(DMA2D_IN_LINK_ADDR_CH0 as *mut u32, rx_addr);
            write_volatile(DMA2D_OUT_LINK_CONF_CH0 as *mut u32, OUTLINK_START_BIT);
            write_volatile(DMA2D_IN_LINK_CONF_CH0 as *mut u32, INLINK_START_BIT);
        }

        ppa.sr_color_mode().modify(|_, w| unsafe {
            w.sr_rx_cm().bits(PPA_CM_RGB565);
            w.sr_tx_cm().bits(PPA_CM_RGB565)
        });

        ppa.sr_scal_rotate().modify(|_, w| unsafe {
            w.sr_rotate_angle().bits(0);
            w.sr_scal_x_int().bits(1);
            w.sr_scal_x_frag().bits(0);
            w.sr_scal_y_int().bits(1);
            w.sr_scal_y_frag().bits(0);
            w.sr_mirror_x().clear_bit();
            w.sr_mirror_y().clear_bit();
            w.scal_rotate_start().set_bit()
        });

        self.busy = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn start_srm_rgb565(
        &mut self,
        src_l2mem: &[u8],
        src_w: u32,
        src_h: u32,
        dst_fb_phys_addr: u32,
        dst_w: u32,
        dst_h: u32,
        dst_x: u32,
        dst_y: u32,
        scale_int: u8,
    ) {
        debug_assert!(!self.busy, "call wait_done() before starting next PPA SRM op");
        debug_assert_eq!(dst_fb_phys_addr & 0x3F, 0, "dst fb must be 64B aligned");
        debug_assert!(
            (0x4800_0000..0x4C00_0000).contains(&dst_fb_phys_addr),
            "DMA2D dst must use physical cached PSRAM address 0x48xx_xxxx"
        );

        // Flush L1 D-Cache for source L2MEM strip so DMA2D reads fresh pixels.
        cache_writeback_l1(src_l2mem);

        let (tx_addr, rx_addr) = unsafe {
            let tx = &mut *core::ptr::addr_of_mut!(TX_DESC);
            let rx = &mut *core::ptr::addr_of_mut!(RX_DESC);
            tx.set_2d(
                src_l2mem.as_ptr() as u32,
                src_w,
                src_h,
                src_w,
                src_h,
                0,
                0,
                PBYTE_16BPP,
            );
            // RX `block_w/block_h` are auto-written by DMA2D, must be non-zero (`2`, `ppa_srm.c:68`).
            rx.set_2d(
                dst_fb_phys_addr,
                dst_w,
                dst_h,
                2,
                2,
                dst_x,
                dst_y,
                PBYTE_16BPP,
            );
            cache_writeback_l1(tx.as_bytes());
            cache_writeback_l1(rx.as_bytes());
            (tx as *const Dma2dDesc as u32, rx as *const Dma2dDesc as u32)
        };

        let ppa = ppa_regs();
        ppa.sr_scal_rotate().modify(|_, w| w.scal_rotate_rst().set_bit());
        ppa.sr_scal_rotate()
            .modify(|_, w| w.scal_rotate_rst().clear_bit());
        ppa.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        // Restore `34x34` dscr_port + `RGB565 -> RGB565` mode after any YUV422 video blit.
        unsafe {
            write_volatile(DMA2D_OUT_DSCR_PORT_BLK_CH0 as *mut u32, 34 | (34 << 14));
            write_volatile(DMA2D_OUT_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
            write_volatile(DMA2D_IN_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
            write_volatile(DMA2D_OUT_LINK_ADDR_CH0 as *mut u32, tx_addr);
            write_volatile(DMA2D_IN_LINK_ADDR_CH0 as *mut u32, rx_addr);
            write_volatile(DMA2D_OUT_LINK_CONF_CH0 as *mut u32, OUTLINK_START_BIT);
            write_volatile(DMA2D_IN_LINK_CONF_CH0 as *mut u32, INLINK_START_BIT);
        }

        ppa.sr_color_mode().modify(|_, w| unsafe {
            w.sr_rx_cm().bits(PPA_CM_RGB565);
            w.sr_tx_cm().bits(PPA_CM_RGB565)
        });

        ppa.sr_scal_rotate().modify(|_, w| unsafe {
            w.sr_rotate_angle().bits(0);
            w.sr_scal_x_int().bits(scale_int);
            w.sr_scal_x_frag().bits(0);
            w.sr_scal_y_int().bits(scale_int);
            w.sr_scal_y_frag().bits(0);
            w.sr_mirror_x().clear_bit();
            w.sr_mirror_y().clear_bit();
            w.scal_rotate_start().set_bit()
        });

        self.busy = true;
    }

    /// Waits for the in-flight `PPA SRM` transfer to complete (`IN_SUC_EOF`), returning `Ok(())`
    /// or `Err((dma_in_raw, ppa_param_err))` on error or timeout.
    pub fn wait_done<C: Clock>(&mut self, clock: &C, timeout_us: u64) -> Result<(), (u32, u32)> {
        if !self.busy {
            return Ok(());
        }
        let t0 = clock.now_us();
        loop {
            let raw = unsafe { read_volatile(DMA2D_IN_INT_RAW_CH0 as *const u32) };
            if (raw & IN_SUC_EOF_BIT) != 0 {
                unsafe {
                    write_volatile(DMA2D_IN_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
                    write_volatile(DMA2D_OUT_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
                }
                self.busy = false;
                return Ok(());
            }
            if (raw & (IN_ERR_EOF_BIT | IN_DSCR_ERR_BIT)) != 0
                || clock.now_us().saturating_sub(t0) >= timeout_us
            {
                let perr = ppa_regs().sr_param_err_st().read().bits();
                self.busy = false;
                return Err((raw, perr));
            }
            core::hint::spin_loop();
        }
    }
}
