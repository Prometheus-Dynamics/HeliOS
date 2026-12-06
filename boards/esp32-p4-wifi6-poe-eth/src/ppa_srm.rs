//! Bare-metal ESP32-P4 Hardware `PPA` SRM (Scale-Rotate-Mirror) + `DMA2D` 2D-DMA blitter.
//!
//! Offloads `1280x720 UYVY` (PSRAM) -> `640x360 RGB565-LE` (PSRAM MIPI-DSI framebuffer) full-color
//! hardware scaling + YUV->RGB conversion directly on `DMA2D` (`0x5008_8000`) + `PPA` (`0x5008_7000`),
//! running asynchronously in parallel with dual-core Eidos tag detection at ~0% CPU cost and without
//! dirtying any CPU cache lines.
//!
//! Register addresses, bit shifts, descriptor layouts, and `32x32` Rev >= v3.0 macroblock `dscr_port`
//! sizing (`36x34` for YUV422) are transcribed verbatim from Espressif official ESP-IDF v5.5:
//! - `components/soc/esp32p4/register/soc/reg_base.h` (`DR_REG_PPA_BASE = 0x5008_7000`,
//!   `DR_REG_DMA2D_BASE = 0x5008_8000`)
//! - `components/soc/esp32p4/register/soc/dma2d_reg.h`
//! - `components/soc/esp32p4/include/soc/dma2d_channel.h` (`PPA_SRM_TX = 1`, `PPA_SRM_RX = 1`)
//! - `components/esp_hal_dma/include/hal/dma2d_types.h` (`PBYTE_2B0_PER_PIXEL = 3`)
//! - `components/esp_hal_ppa/esp32p4/include/hal/ppa_ll.h` (`RGB565 = 2`, `YUV422 = 9`, `UYVY = 0`)
//! - `components/esp_driver_ppa/src/ppa_srm.c`

use core::ptr::{read_volatile, write_volatile};

use helios_mcu::Clock;

use crate::csi::cache_writeback_l1;

#[inline]
fn ppa_regs() -> &'static esp32p4::ppa::RegisterBlock {
    unsafe { &*esp32p4::PPA::ptr() }
}

#[inline]
fn clkrst_regs() -> &'static esp32p4::hp_sys_clkrst::RegisterBlock {
    unsafe { &*esp32p4::HP_SYS_CLKRST::ptr() }
}

const DMA2D_BASE: usize = 0x5008_8000;

const DMA2D_OUT_CONF0_CH0: usize = DMA2D_BASE + 0x000;
const DMA2D_OUT_INT_CLR_CH0: usize = DMA2D_BASE + 0x010;
const DMA2D_OUT_LINK_CONF_CH0: usize = DMA2D_BASE + 0x01C;
const DMA2D_OUT_LINK_ADDR_CH0: usize = DMA2D_BASE + 0x020;
const DMA2D_OUT_PERI_SEL_CH0: usize = DMA2D_BASE + 0x038;
const DMA2D_OUT_DSCR_PORT_BLK_CH0: usize = DMA2D_BASE + 0x06C;

const DMA2D_IN_CONF0_CH0: usize = DMA2D_BASE + 0x500;
const DMA2D_IN_INT_RAW_CH0: usize = DMA2D_BASE + 0x504;
const DMA2D_IN_INT_CLR_CH0: usize = DMA2D_BASE + 0x510;
const DMA2D_IN_LINK_CONF_CH0: usize = DMA2D_BASE + 0x51C;
const DMA2D_IN_LINK_ADDR_CH0: usize = DMA2D_BASE + 0x520;
const DMA2D_IN_PERI_SEL_CH0: usize = DMA2D_BASE + 0x53C;

const OUT_EOF_MODE_BIT: u32 = 1 << 1;
const DSCR_BURST_EN_BIT: u32 = 1 << 2;
const MEM_BURST_LEN_SHIFT: u32 = 6; // 4 = 128B AXI bursts
const DSCR_PORT_EN_BIT: u32 = 1 << 11;
const PAGE_BOUND_EN_BIT: u32 = 1 << 12;
const CH_RST_BIT: u32 = 1 << 24;

const OUTLINK_START_BIT: u32 = 1 << 21;
const INLINK_START_BIT: u32 = 1 << 22;

const IN_SUC_EOF_BIT: u32 = 1 << 1;
const IN_ERR_EOF_BIT: u32 = 1 << 2;
const IN_DSCR_ERR_BIT: u32 = 1 << 3;

const PERI_SEL_PPA_SRM: u32 = 1;
const PBYTE_16BPP: u32 = 3;

const PPA_CM_RGB565: u8 = 2;
const PPA_CM_YUV422: u8 = 9;
const PPA_YUV422_ORDER_UYVY: u8 = 0;

/// 24-byte `DMA2D` 2D-descriptor, 64-byte aligned for clean L1 D-Cache line writeback.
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

    #[allow(clippy::too_many_arguments)]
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
        self.w0 = (block_h & 0x3FFF)
            | ((block_w & 0x3FFF) << 14)
            | (1 << 29)
            | (1 << 30)
            | (1 << 31);
        self.w1 = (pic_h & 0x3FFF) | ((pic_w & 0x3FFF) << 14) | ((pbyte & 0xF) << 28);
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

/// Bare-metal ESP32-P4 Hardware `PPA` SRM (`0.5x UYVY -> RGB565-LE`) engine.
pub struct PpaSrm {
    busy: bool,
}

impl PpaSrm {
    /// Enables `DMA2D` and `PPA` clocks, resets both peripherals cleanly, and configures `DMA2D`
    /// TX/RX channel 0 for `PPA SRM` (`32x32` Rev >= v3.0 macroblocks, 128-byte AXI bursts).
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
            write_volatile(DMA2D_OUT_DSCR_PORT_BLK_CH0 as *mut u32, 36 | (34 << 14));
            write_volatile(DMA2D_OUT_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);

            write_volatile(DMA2D_IN_CONF0_CH0 as *mut u32, in_base | CH_RST_BIT);
            write_volatile(DMA2D_IN_CONF0_CH0 as *mut u32, in_base);
            write_volatile(DMA2D_IN_PERI_SEL_CH0 as *mut u32, PERI_SEL_PPA_SRM);
            write_volatile(DMA2D_IN_INT_CLR_CH0 as *mut u32, 0xFFFF_FFFF);
        }

        let ppa = ppa_regs();
        ppa.sr_byte_order().modify(|_, w| {
            w.sr_rx_byte_swap_en().clear_bit();
            w.sr_rx_rgb_swap_en().clear_bit();
            w.sr_macro_bk_ro_bypass().clear_bit();
            w.sr_bk_size_sel().clear_bit() // 0 = 32x32 macroblock (ESP32-P4 Rev >= v3.0)
        });
        ppa.sr_color_mode().modify(|_, w| unsafe {
            w.sr_rx_cm().bits(PPA_CM_YUV422);
            w.sr_tx_cm().bits(PPA_CM_RGB565)
        });
        ppa.int_clr().write(|w| unsafe { w.bits(0xFFFF_FFFF) });

        Self { busy: false }
    }

    /// Kicks an asynchronous `0.5x` hardware YUV422 (`UYVY`, full-range BT.601) -> `RGB565-LE`
    /// scale+CSC blit directly from physical PSRAM `src_psram_phys` (`src_w x src_h`) into
    /// physical PSRAM framebuffer `dst_fb_phys_addr` (`dst_w x dst_h`) at `(dst_x, dst_y)`.
    ///
    /// Uses `2x` DMA2D row-stride vertical decimation (`ha_length = src_w * 2`, `scale_x = 0.5`,
    /// `scale_y = 1.0`), cutting PSRAM reads and macroblock count in half (~9 ms in hardware,
    /// overlapped completely with dual-core Eidos detection).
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
        let (tx_addr, rx_addr) = unsafe {
            let tx = &mut *core::ptr::addr_of_mut!(TX_DESC);
            let rx = &mut *core::ptr::addr_of_mut!(RX_DESC);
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
            w.yuv_rx_range().set_bit(); // FULL range [0..255]
            w.yuv2rgb_protocal().clear_bit(); // BT.601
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

    /// Waits for the in-flight `PPA SRM` transfer to complete (`IN_SUC_EOF`).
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
