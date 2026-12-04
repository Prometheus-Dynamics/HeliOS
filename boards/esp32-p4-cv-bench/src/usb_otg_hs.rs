#![allow(dead_code)]

//! Bare-metal ESP32-P4 USB 2.0 High-Speed OTG Host driver (`USB_HS` @ `0x5000_0000`,
//! Synopsys DWC2 v4.30a + internal UTMI PHY) + UVC 1.x descriptor parser & live frame capture.
//!
//! Register sequences verified against:
//! - Waveshare `ESP32-P4-WIFI6-POE-ETH-Schematic.pdf` (`U2` DIO7003HEST5 `EN` pulled to `VCC_5V`
//!   via `R2 = 10K` -> USB-A `J2` `VBUS_OUT` is always-on 5 V).
//! - Espressif ESP-IDF `components/esp_hal_usb/esp32p4/include/hal/{usb_utmi_ll.h,usb_dwc_ll.h}`
//!   and `components/esp_hal_usb/{usb_utmi_hal.c,usb_dwc_hal.c}` (including ESP32-P4 rev v3+
//!   software D+/D- 15k pulldown enable in `LP_SYS.hp_usb_otghs_phy_ctrl` and IDF-9953
//!   `HP_SYS.usbotg20_ctrl.otg_suspendm = 1`).

use alloc::{string::String, vec, vec::Vec};
use core::ptr::{addr_of_mut, read_volatile, write_volatile};

use esp32p4::{HP_SYS, HP_SYS_CLKRST, LP_AON_CLKRST, LP_SYS};
use esp_println::println;
use lab_demo_common::{Clock, esp::EspClock};

const DWC2_BASE: usize = 0x5000_0000;

// Global DWC2 registers
const GOTGCTL: usize = 0x000;
const GAHBCFG: usize = 0x008;
const GUSBCFG: usize = 0x00C;
const GRSTCTL: usize = 0x010;
const GINTSTS: usize = 0x014;
const GINTMSK: usize = 0x018;
const GRXFSIZ: usize = 0x024;
const GNPTXFSIZ: usize = 0x028;
const GSNPSID: usize = 0x040;
const GHWCFG2: usize = 0x048;
const GHWCFG3: usize = 0x04C;
const GHWCFG4: usize = 0x050;
const HPTXFSIZ: usize = 0x100;

// Host mode registers
const HCFG: usize = 0x400;
const HFNUM: usize = 0x408;
const HAINTMSK: usize = 0x418;
const HPRT: usize = 0x440;
const HC_BASE: usize = 0x500;
const HC_STRIDE: usize = 0x20;
const HCCHAR_OFF: usize = 0x00;
const HCSPLT_OFF: usize = 0x04;
const HCINT_OFF: usize = 0x08;
const HCINTMSK_OFF: usize = 0x0C;
const HCTSIZ_OFF: usize = 0x10;
const HCDMA_OFF: usize = 0x14;

const PCGCCTL: usize = 0xE00;

// HPRT W1C bits that must be masked out on RMW
const HPRT_W1C_MASK: u32 = (1 << 1) | (1 << 2) | (1 << 3) | (1 << 5);

// HCINT bits
const HCINT_XFERCOMPL: u32 = 1 << 0;
const HCINT_CHHLTD: u32 = 1 << 1;
const HCINT_AHBERR: u32 = 1 << 2;
const HCINT_STALL: u32 = 1 << 3;
const HCINT_NAK: u32 = 1 << 4;
const HCINT_ACK: u32 = 1 << 5;
const HCINT_NYET: u32 = 1 << 6;
const HCINT_XACTERR: u32 = 1 << 7;
const HCINT_BBLERR: u32 = 1 << 8;
const HCINT_FRMOVRUN: u32 = 1 << 9;
const HCINT_DATATGLERR: u32 = 1 << 10;

// PID encodings in HCTSIZ[30:29]
const PID_DATA0: u32 = 0;
const PID_DATA1: u32 = 2;
const PID_SETUP: u32 = 3;

// EP types in HCCHAR[19:18]
const EPTYPE_CTRL: u32 = 0;
const EPTYPE_ISOC: u32 = 1;
const EPTYPE_BULK: u32 = 2;

const CACHE_MAP_L1_DCACHE: u32 = 1 << 4;
const CACHE_MAP_L2_CACHE: u32 = 1 << 5;

/// 64-byte aligned internal L2MEM DMA buffer for USB control/isoc/bulk transactions.
#[repr(C, align(64))]
struct AlignedDmaBuf<const N: usize>([u8; N]);

static mut DMA_SETUP_BUF: AlignedDmaBuf<64> = AlignedDmaBuf([0; 64]);
static mut DMA_DATA_BUF: AlignedDmaBuf<16384> = AlignedDmaBuf([0; 16384]);

#[inline(always)]
fn reg_read(off: usize) -> u32 {
    unsafe { read_volatile((DWC2_BASE + off) as *const u32) }
}

#[inline(always)]
fn reg_write(off: usize, val: u32) {
    unsafe { write_volatile((DWC2_BASE + off) as *mut u32, val) }
}

fn cache_wb(ptr: *const u8, len: usize) {
    unsafe extern "C" {
        fn Cache_WriteBack_Addr(bus: u32, addr: u32, size: u32);
    }
    let aligned_len = (len.max(64) + 63) & !63;
    unsafe {
        Cache_WriteBack_Addr(
            CACHE_MAP_L1_DCACHE | CACHE_MAP_L2_CACHE,
            ptr as u32,
            aligned_len as u32,
        );
    }
}

fn cache_inv(ptr: *mut u8, len: usize) {
    unsafe extern "C" {
        fn Cache_Invalidate_Addr(bus: u32, addr: u32, size: u32);
    }
    let aligned_len = (len.max(64) + 63) & !63;
    unsafe {
        Cache_Invalidate_Addr(
            CACHE_MAP_L1_DCACHE | CACHE_MAP_L2_CACHE,
            ptr as u32,
            aligned_len as u32,
        );
    }
}

fn delay_us(us: u64) {
    let clk = EspClock;
    let t0 = clk.now_us();
    while clk.now_us().wrapping_sub(t0) < us {
        core::hint::spin_loop();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbSpeed {
    High,
    Full,
    Low,
}

impl UsbSpeed {
    pub fn as_str(self) -> &'static str {
        match self {
            UsbSpeed::High => "High-Speed (480 Mbps)",
            UsbSpeed::Full => "Full-Speed (12 Mbps)",
            UsbSpeed::Low => "Low-Speed (1.5 Mbps)",
        }
    }
}

#[derive(Debug, Clone)]
pub struct UvcFrameDesc {
    pub frame_index: u8,
    pub width: u16,
    pub height: u16,
    pub default_interval_100ns: u32,
    pub intervals_100ns: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct UvcFormatDesc {
    pub format_index: u8,
    pub is_mjpeg: bool,
    pub fourcc: [u8; 4],
    pub bpp: u8,
    pub frames: Vec<UvcFrameDesc>,
}

#[derive(Debug, Clone)]
pub struct UvcAltEndpoint {
    pub alt_setting: u8,
    pub ep_addr: u8,
    pub bm_attributes: u8,
    pub raw_mps: u16,
    pub mps: u16,
    pub mc: u8,
}

#[derive(Debug, Clone)]
pub struct UvcStreamInfo {
    pub vs_iface: u8,
    pub formats: Vec<UvcFormatDesc>,
    pub endpoints: Vec<UvcAltEndpoint>,
}

#[derive(Debug, Clone)]
pub struct EnumeratedUsbDevice {
    pub addr: u8,
    pub speed: UsbSpeed,
    pub vid: u16,
    pub pid: u16,
    pub bcd_usb: u16,
    pub dev_class: u8,
    pub dev_subclass: u8,
    pub dev_protocol: u8,
    pub ep0_mps: u16,
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
    pub num_configs: u8,
    pub uvc_streams: Vec<UvcStreamInfo>,
    pub raw_config_len: usize,
}

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct UvcCaptureStats {
    pub width: u16,
    pub height: u16,
    pub is_mjpeg: bool,
    pub ep_is_isoc: bool,
    pub mps: u16,
    pub mc: u8,
    pub frames_captured: u32,
    pub total_payload_bytes: u64,
    pub elapsed_us: u64,
    pub steady_elapsed_us: u64,
    pub steady_frames: u32,
    pub steady_bytes: u64,
    pub first_frame_bytes: usize,
    pub last_frame_bytes: usize,
    pub max_frame_bytes: usize,
    pub pkts_ok: u32,
    pub pkts_err: u32,
    pub pkts_zero: u32,
}

pub struct UsbOtgHsHost {
    pub root_speed: UsbSpeed,
    pub num_channels: usize,
    pub dfifo_words: u32,
}

impl UsbOtgHsHost {
    /// Powers up ESP32-P4's UTMI High-Speed PHY + DWC2 core in Host Buffer-DMA mode and
    /// waits for a USB device connection on the USB-A OTG port (`J2`).
    pub fn init_and_connect(timeout_ms: u32) -> Result<Self, &'static str> {
        // 1. Enable UTMI PHY + USB_OTG20 clocks and pulse resets (ESP-IDF usb_utmi_ll.h)
        let hp_clkrst = unsafe { &*HP_SYS_CLKRST::ptr() };
        let lp_clkrst = unsafe { &*LP_AON_CLKRST::ptr() };
        let hp_sys = unsafe { &*HP_SYS::ptr() };
        let lp_sys = unsafe { &*LP_SYS::ptr() };

        hp_clkrst
            .soc_clk_ctrl1()
            .modify(|_, w| w.usb_otg20_sys_clk_en().set_bit());
        lp_clkrst
            .lp_aonclkrst_hp_usb_clkrst_ctrl1()
            .modify(|_, w| w.lp_aonclkrst_usb_otg20_phyref_clk_en().set_bit());

        // Reset pulse on OTG20 controller + UTMI PHY
        lp_clkrst.lp_aonclkrst_hp_usb_clkrst_ctrl1().modify(|_, w| {
            w.lp_aonclkrst_rst_en_usb_otg20()
                .set_bit()
                .lp_aonclkrst_rst_en_usb_otg20_phy()
                .set_bit()
        });
        delay_us(20);
        lp_clkrst.lp_aonclkrst_hp_usb_clkrst_ctrl1().modify(|_, w| {
            w.lp_aonclkrst_rst_en_usb_otg20_phy()
                .clear_bit()
                .lp_aonclkrst_rst_en_usb_otg20()
                .clear_bit()
        });
        delay_us(500);

        // Ensure USB OTG20 internal memory is powered up
        hp_sys
            .usb20otg_mem_ctrl()
            .modify(|_, w| w.reg_usb20_mem_clk_force_on().set_bit());

        // IDF-9953: enable precise VBUS / DCONN detection (`sys_otg_suspendm = 1`)
        hp_sys
            .usbotg20_ctrl()
            .modify(|_, w| w.otg_suspendm().set_bit());

        // ESP32-P4 v3+: software-controlled 15k D+/D- pulldown resistors for USB Host mode
        lp_sys.hp_usb_otghs_phy_ctrl().modify(|_, w| {
            w.hp_utmiotg_dppulldown()
                .set_bit()
                .hp_utmiotg_dmpulldown()
                .set_bit()
        });

        // UTMI PHY FC_06 register (`0x5009_C018`, from esp-hal esp32p4.rs & usb_utmi_ll.h)
        const USB_UTMI_FC_06: usize = 0x5009_C000 + 6 * 4;
        unsafe {
            let v = read_volatile(USB_UTMI_FC_06 as *const u32);
            write_volatile(USB_UTMI_FC_06 as *mut u32, v | (1 << 3) | (1 << 0));
        }
        delay_us(1000);

        // Clear boot PHY suspend state (ESP-IDF usb_dwc_hal.c ESP32-P4 quirk)
        reg_write(GOTGCTL, reg_read(GOTGCTL) & !(1 << 6)); // BvalidOvEn = 0
        reg_write(PCGCCTL, reg_read(PCGCCTL) & !1); // StopPclk = 0
        delay_us(1000);

        let snpsid = reg_read(GSNPSID);
        let ghwcfg2 = reg_read(GHWCFG2);
        let ghwcfg3 = reg_read(GHWCFG3);
        let ghwcfg4 = reg_read(GHWCFG4);
        let num_channels = (((ghwcfg2 >> 14) & 0xF) as usize) + 1;
        let dfifo_words = (ghwcfg3 >> 16) & 0xFFFF;
        println!(
            "[USB-HS] DWC2 GSNPSID={:#010x} GHWCFG2={:#010x} GHWCFG3={:#010x} GHWCFG4={:#010x} ch={} dfifo={}w ({}B)",
            snpsid,
            ghwcfg2,
            ghwcfg3,
            ghwcfg4,
            num_channels,
            dfifo_words,
            dfifo_words * 4
        );
        if (snpsid & 0xFFFF_0000) != 0x4F54_0000 {
            return Err("unexpected DWC2 GSNPSID");
        }

        // Core soft reset (DWC2 v4.30a uses synchronous reset: poll !CSftRst || CSftRstDone (bit 29),
        // then clear CSftRst and W1C CSftRstDone!)
        let mut wait = 0u32;
        while (reg_read(GRSTCTL) & (1 << 31)) == 0 {
            delay_us(10);
            wait += 1;
            if wait > 10_000 {
                return Err("DWC2 AHBIdle timeout pre-reset");
            }
        }
        reg_write(GRSTCTL, 1);
        wait = 0;
        loop {
            let r = reg_read(GRSTCTL);
            if (r & 1) == 0 || (r & (1 << 29)) != 0 {
                // Clear CSftRst (bit 0) and W1C CSftRstDone (bit 29)
                reg_write(GRSTCTL, r & !1);
                break;
            }
            delay_us(10);
            wait += 1;
            if wait > 10_000 {
                println!("[USB-HS] GRSTCTL stuck at {:#010x}", r);
                return Err("DWC2 core soft reset timeout");
            }
        }
        while (reg_read(GRSTCTL) & (1 << 31)) == 0 {
            delay_us(10);
        }
        delay_us(5_000);

        // Re-clear suspend bits after core soft reset
        reg_write(GOTGCTL, reg_read(GOTGCTL) & !(1 << 6));
        reg_write(PCGCCTL, 0);

        // GAHBCFG: Buffer DMA enabled, SINGLE burst (hbstlen=0), global intr masked (we poll)
        reg_write(GAHBCFG, 1 << 5);

        // GUSBCFG: 16-bit UTMI+ HS PHY, toutcal=5, ForceHstMode=1
        let mut gusbcfg = reg_read(GUSBCFG);
        gusbcfg &= !((0x7) | (1 << 4) | (1 << 6) | (1 << 8) | (1 << 9) | (1 << 30));
        gusbcfg |= 5 | (1 << 3) | (1 << 29);
        reg_write(GUSBCFG, gusbcfg);
        delay_us(50_000); // >=25ms required by DWC2 after ForceHstMode

        let gintsts = reg_read(GINTSTS);
        println!(
            "[USB-HS] GINTSTS={:#010x} (CurMod={}) GUSBCFG={:#010x} PHY_ST={:#010x}",
            gintsts,
            gintsts & 1,
            reg_read(GUSBCFG),
            hp_sys.usb_otghs_phy_st().read().bits()
        );
        if (gintsts & 1) == 0 {
            return Err("DWC2 did not enter Host mode");
        }

        // Mask all global & host channel interrupts (pure polling mode)
        reg_write(GINTMSK, 0);
        reg_write(HAINTMSK, 0);
        reg_write(GINTSTS, 0xFFFF_FFFF);

        // HCFG: HS/FS/LS supported (FSLSSupp=0), Buffer DMA (DescDMA=0), FSLSPclkSel=0
        reg_write(HCFG, 0);

        // Configure FIFOs: maximize RX FIFO for HS UVC Isochronous/Bulk packets
        let rx_words = (dfifo_words * 3 / 4).min(768);
        let nptx_words = ((dfifo_words - rx_words) / 2).max(64);
        let ptx_words = (dfifo_words - rx_words - nptx_words).max(64);
        reg_write(GRXFSIZ, rx_words);
        reg_write(GNPTXFSIZ, (nptx_words << 16) | rx_words);
        reg_write(HPTXFSIZ, (ptx_words << 16) | (rx_words + nptx_words));

        // Flush RX & all TX FIFOs
        reg_write(GRSTCTL, (0x10 << 6) | (1 << 5) | (1 << 4));
        wait = 0;
        while (reg_read(GRSTCTL) & ((1 << 5) | (1 << 4))) != 0 {
            delay_us(10);
            wait += 1;
            if wait > 10_000 {
                return Err("DWC2 FIFO flush timeout");
            }
        }
        delay_us(1_000);

        // Power on root host port (PrtPwr = bit 12)
        let hprt = reg_read(HPRT) & !HPRT_W1C_MASK;
        reg_write(HPRT, hprt | (1 << 12));
        delay_us(50_000);

        // Wait for device connection (PrtConnSts = bit 0)
        let clk = EspClock;
        let t0 = clk.now_us();
        let timeout_us = u64::from(timeout_ms) * 1000;
        loop {
            let h = reg_read(HPRT);
            if (h & 1) != 0 {
                println!("[USB-HS] Device connected! HPRT={:#010x}", h);
                break;
            }
            if clk.now_us().wrapping_sub(t0) >= timeout_us {
                println!(
                    "[USB-HS] No device detected after {}ms (HPRT={:#010x} GOTGCTL={:#010x} PHY_ST={:#010x})",
                    timeout_ms,
                    h,
                    reg_read(GOTGCTL),
                    hp_sys.usb_otghs_phy_st().read().bits()
                );
                return Err("no USB device connected on USB-A OTG port");
            }
            delay_us(10_000);
        }

        // Clear PrtConnDet (bit 1)
        let h = (reg_read(HPRT) & !HPRT_W1C_MASK) | (1 << 1);
        reg_write(HPRT, h);
        delay_us(100_000); // Debounce 100 ms

        // Reset root port (60 ms reset pulse -> USB 2.0 HS chirp handshake!)
        let root_speed = Self::reset_root_port()?;
        println!("[USB-HS] Root port enabled: speed={}", root_speed.as_str());

        Ok(Self {
            root_speed,
            num_channels,
            dfifo_words,
        })
    }

    fn reset_root_port() -> Result<UsbSpeed, &'static str> {
        let h = reg_read(HPRT) & !HPRT_W1C_MASK;
        reg_write(HPRT, h | (1 << 8)); // PrtRst = 1
        delay_us(60_000);
        let h = reg_read(HPRT) & !HPRT_W1C_MASK & !(1 << 8);
        reg_write(HPRT, h); // PrtRst = 0
        delay_us(50_000);

        let h = reg_read(HPRT);
        // Clear PrtEnChng (bit 3) if set
        if (h & (1 << 3)) != 0 {
            reg_write(HPRT, (h & !HPRT_W1C_MASK) | (1 << 3));
        }
        println!("[USB-HS] Post-reset HPRT={:#010x}", h);
        if (h & (1 << 2)) == 0 {
            return Err("root port did not enable after reset");
        }
        let spd = match (h >> 17) & 3 {
            0 => UsbSpeed::High,
            1 => UsbSpeed::Full,
            2 => UsbSpeed::Low,
            _ => return Err("unknown USB port speed"),
        };
        Ok(spd)
    }

    #[inline(always)]
    fn hc_read(ch: usize, off: usize) -> u32 {
        reg_read(HC_BASE + ch * HC_STRIDE + off)
    }

    #[inline(always)]
    fn hc_write(ch: usize, off: usize, val: u32) {
        reg_write(HC_BASE + ch * HC_STRIDE + off, val)
    }

    fn halt_channel(ch: usize) {
        let hcchar = Self::hc_read(ch, HCCHAR_OFF);
        if (hcchar & (1 << 31)) != 0 {
            Self::hc_write(ch, HCCHAR_OFF, hcchar | (1 << 30));
            let clk = EspClock;
            let t0 = clk.now_us();
            while (Self::hc_read(ch, HCCHAR_OFF) & (1 << 31)) != 0 {
                if clk.now_us().wrapping_sub(t0) > 20_000 {
                    break;
                }
                core::hint::spin_loop();
            }
        }
        Self::hc_write(ch, HCINT_OFF, 0xFFFF_FFFF);
    }

    /// Executes a single Buffer-DMA transaction on host channel `ch` (with automatic NAK retry
    /// for control/bulk transfers). Returns `(hcint, bytes_transferred, next_pid)`.
    #[allow(clippy::too_many_arguments)]
    fn run_channel_xfer(
        &self,
        ch: usize,
        dev_addr: u8,
        ep_num: u8,
        is_in: bool,
        ep_type: u32,
        mps: u16,
        mc: u8,
        pid: u32,
        buf_ptr: *mut u8,
        xfer_len: usize,
        is_ls: bool,
        split_reg: u32,
        timeout_us: u64,
    ) -> Result<(u32, usize, u32), &'static str> {
        let pkt_cnt = if xfer_len == 0 {
            1u32
        } else {
            (xfer_len as u32).div_ceil(u32::from(mps))
        };
        let dma_len = if is_in && xfer_len > 0 {
            (pkt_cnt as usize) * usize::from(mps)
        } else {
            xfer_len
        };

        let clk = EspClock;
        let t_start = clk.now_us();
        let mut cur_pid = pid;

        loop {
            if !is_in && dma_len > 0 {
                cache_wb(buf_ptr, dma_len);
            } else if is_in && dma_len > 0 {
                cache_inv(buf_ptr, dma_len);
            }

            Self::hc_write(ch, HCINT_OFF, 0xFFFF_FFFF);
            Self::hc_write(ch, HCINTMSK_OFF, HCINT_CHHLTD);
            Self::hc_write(ch, HCSPLT_OFF, split_reg);

            let hctsiz = (dma_len as u32 & 0x7FFFF) | ((pkt_cnt & 0x3FF) << 19) | (cur_pid << 29);
            Self::hc_write(ch, HCTSIZ_OFF, hctsiz);
            Self::hc_write(ch, HCDMA_OFF, buf_ptr as u32);

            let odd_frm = if ep_type == EPTYPE_ISOC {
                ((reg_read(HFNUM) & 1) ^ 1) << 29
            } else {
                0
            };
            let hcchar = (u32::from(mps) & 0x7FF)
                | ((u32::from(ep_num) & 0xF) << 11)
                | (u32::from(is_in) << 15)
                | (u32::from(is_ls) << 17)
                | ((ep_type & 3) << 18)
                | ((u32::from(mc.clamp(1, 3)) & 3) << 20)
                | ((u32::from(dev_addr) & 0x7F) << 22)
                | odd_frm
                | (1 << 31); // ChEna
            Self::hc_write(ch, HCCHAR_OFF, hcchar);

            // Wait for ChHltd
            loop {
                let hcint = Self::hc_read(ch, HCINT_OFF);
                if (hcint & HCINT_CHHLTD) != 0 {
                    Self::hc_write(ch, HCINT_OFF, hcint);
                    let rem = Self::hc_read(ch, HCTSIZ_OFF);
                    let rem_bytes = (rem & 0x7FFFF) as usize;
                    let next_pid = (rem >> 29) & 3;
                    let transferred = dma_len.saturating_sub(rem_bytes);

                    if is_in && transferred > 0 {
                        cache_inv(buf_ptr, dma_len);
                    }

                    if (hcint & HCINT_XFERCOMPL) != 0 {
                        return Ok((hcint, transferred, next_pid));
                    }
                    if (hcint & HCINT_STALL) != 0 {
                        return Err("USB STALL");
                    }
                    if (hcint & HCINT_BBLERR) != 0 {
                        return Err("USB BBLERR");
                    }
                    if (hcint & HCINT_AHBERR) != 0 {
                        return Err("USB AHBERR");
                    }
                    if ep_type == EPTYPE_ISOC {
                        // Isochronous: return immediately even on XactErr / FrmOvrun
                        return Ok((hcint, transferred, next_pid));
                    }
                    if (hcint & (HCINT_NAK | HCINT_NYET)) != 0
                        && (hcint & (HCINT_XACTERR | HCINT_DATATGLERR)) == 0
                    {
                        cur_pid = next_pid;
                        if clk.now_us().wrapping_sub(t_start) >= timeout_us {
                            return Err("USB NAK timeout");
                        }
                        delay_us(50);
                        break; // retry
                    }
                    if (hcint & HCINT_XACTERR) != 0 {
                        if clk.now_us().wrapping_sub(t_start) >= timeout_us {
                            return Err("USB XactErr");
                        }
                        delay_us(200);
                        break; // retry
                    }
                    // For unknown halt reason, check timeout
                    if clk.now_us().wrapping_sub(t_start) >= timeout_us {
                        return Err("USB channel halt error");
                    }
                    delay_us(100);
                    break;
                }
                if clk.now_us().wrapping_sub(t_start) >= timeout_us {
                    Self::halt_channel(ch);
                    return Err("USB transfer timeout");
                }
                core::hint::spin_loop();
            }
        }
    }

    /// Full USB Control Transfer (SETUP -> optional DATA IN/OUT -> STATUS).
    #[allow(clippy::too_many_arguments)]
    pub fn control_transfer(
        &self,
        dev_addr: u8,
        ep0_mps: u16,
        bm_req_type: u8,
        b_request: u8,
        w_value: u16,
        w_index: u16,
        data: Option<&mut [u8]>,
        split_reg: u32,
        is_ls: bool,
    ) -> Result<usize, &'static str> {
        let is_in = (bm_req_type & 0x80) != 0;
        let w_length = data.as_ref().map_or(0u16, |d| d.len() as u16);

        let setup_pkt = [
            bm_req_type,
            b_request,
            (w_value & 0xFF) as u8,
            (w_value >> 8) as u8,
            (w_index & 0xFF) as u8,
            (w_index >> 8) as u8,
            (w_length & 0xFF) as u8,
            (w_length >> 8) as u8,
        ];
        let setup_ptr = unsafe {
            let dst = &mut (*addr_of_mut!(DMA_SETUP_BUF)).0;
            dst[..8].copy_from_slice(&setup_pkt);
            dst.as_mut_ptr()
        };

        // 1. SETUP stage (OUT, PID=SETUP, 8 bytes)
        self.run_channel_xfer(
            0,
            dev_addr,
            0,
            false,
            EPTYPE_CTRL,
            ep0_mps,
            1,
            PID_SETUP,
            setup_ptr,
            8,
            is_ls,
            split_reg,
            500_000,
        )?;

        // 2. Optional DATA stage (PID=DATA1)
        let mut received = 0usize;
        if let Some(buf) = data
            && !buf.is_empty()
        {
            if buf.len() > 16384 {
                return Err("control data > 16KB");
            }
            let data_ptr = unsafe { (*addr_of_mut!(DMA_DATA_BUF)).0.as_mut_ptr() };
            if !is_in {
                unsafe {
                    core::ptr::copy_nonoverlapping(buf.as_ptr(), data_ptr, buf.len());
                }
            }
            let (_hcint, xfer, _pid) = self.run_channel_xfer(
                0,
                dev_addr,
                0,
                is_in,
                EPTYPE_CTRL,
                ep0_mps,
                1,
                PID_DATA1,
                data_ptr,
                buf.len(),
                is_ls,
                split_reg,
                500_000,
            )?;
            received = xfer.min(buf.len());
            if is_in {
                unsafe {
                    core::ptr::copy_nonoverlapping(data_ptr, buf.as_mut_ptr(), received);
                }
            }
        }

        // 3. STATUS stage (opposite direction, 0 bytes, PID=DATA1)
        let status_in = !is_in || w_length == 0;
        let dummy_ptr = unsafe { (*addr_of_mut!(DMA_SETUP_BUF)).0.as_mut_ptr() };
        self.run_channel_xfer(
            0,
            dev_addr,
            0,
            status_in,
            EPTYPE_CTRL,
            ep0_mps,
            1,
            PID_DATA1,
            dummy_ptr,
            0,
            is_ls,
            split_reg,
            500_000,
        )?;

        Ok(received)
    }

    fn get_string_desc(&self, dev_addr: u8, ep0_mps: u16, idx: u8) -> String {
        if idx == 0 {
            return String::new();
        }
        let mut buf = [0u8; 128];
        let Ok(n) = self.control_transfer(
            dev_addr,
            ep0_mps,
            0x80,
            6,
            (3u16 << 8) | u16::from(idx),
            0x0409,
            Some(&mut buf),
            0,
            false,
        ) else {
            return String::new();
        };
        if n < 2 || buf[1] != 3 {
            return String::new();
        }
        let usable = usize::from(buf[0]).min(n);
        let mut out = String::new();
        let mut i = 2;
        while i + 1 < usable {
            let ch = u16::from_le_bytes([buf[i], buf[i + 1]]);
            if (0x20..=0x7E).contains(&ch) {
                out.push(ch as u8 as char);
            }
            i += 2;
        }
        out
    }

    /// Enumerates a newly-reset device at address 0, assigns `new_addr`, reads full config +
    /// string descriptors, parses all UVC VideoStreaming descriptors, and calls SET_CONFIGURATION(1).
    pub fn enumerate_device(
        &self,
        new_addr: u8,
        speed: UsbSpeed,
    ) -> Result<(EnumeratedUsbDevice, Vec<u8>), &'static str> {
        let init_mps = match speed {
            UsbSpeed::High => 64,
            UsbSpeed::Full => 64,
            UsbSpeed::Low => 8,
        };
        let is_ls = speed == UsbSpeed::Low;

        // First read 8 bytes of device descriptor to get exact bMaxPacketSize0
        let mut dev8 = [0u8; 8];
        self.control_transfer(0, init_mps, 0x80, 6, 0x0100, 0, Some(&mut dev8), 0, is_ls)?;
        let ep0_mps = u16::from(dev8[7]).max(8);

        // Assign USB address
        self.control_transfer(0, ep0_mps, 0x00, 5, u16::from(new_addr), 0, None, 0, is_ls)?;
        delay_us(10_000);

        // Read full 18-byte device descriptor
        let mut dev = [0u8; 18];
        self.control_transfer(
            new_addr,
            ep0_mps,
            0x80,
            6,
            0x0100,
            0,
            Some(&mut dev),
            0,
            is_ls,
        )?;
        let bcd_usb = u16::from_le_bytes([dev[2], dev[3]]);
        let dev_class = dev[4];
        let dev_subclass = dev[5];
        let dev_protocol = dev[6];
        let vid = u16::from_le_bytes([dev[8], dev[9]]);
        let pid = u16::from_le_bytes([dev[10], dev[11]]);
        let i_mfg = dev[14];
        let i_prod = dev[15];
        let i_ser = dev[16];
        let num_configs = dev[17];

        let manufacturer = self.get_string_desc(new_addr, ep0_mps, i_mfg);
        let product = self.get_string_desc(new_addr, ep0_mps, i_prod);
        let serial = self.get_string_desc(new_addr, ep0_mps, i_ser);

        // Read 9-byte config header to discover wTotalLength
        let mut cfg9 = [0u8; 9];
        self.control_transfer(
            new_addr,
            ep0_mps,
            0x80,
            6,
            0x0200,
            0,
            Some(&mut cfg9),
            0,
            is_ls,
        )?;
        let total_len = usize::from(u16::from_le_bytes([cfg9[2], cfg9[3]])).min(8192);
        let cfg_val = cfg9[5];

        let mut cfg_buf = vec![0u8; total_len];
        let got = self.control_transfer(
            new_addr,
            ep0_mps,
            0x80,
            6,
            0x0200,
            0,
            Some(&mut cfg_buf),
            0,
            is_ls,
        )?;
        cfg_buf.truncate(got);

        // Activate configuration
        self.control_transfer(
            new_addr,
            ep0_mps,
            0x00,
            9,
            u16::from(cfg_val),
            0,
            None,
            0,
            is_ls,
        )?;
        delay_us(20_000);

        let uvc_streams = parse_uvc_config_descriptors(&cfg_buf);

        Ok((
            EnumeratedUsbDevice {
                addr: new_addr,
                speed,
                vid,
                pid,
                bcd_usb,
                dev_class,
                dev_subclass,
                dev_protocol,
                ep0_mps,
                manufacturer,
                product,
                serial,
                num_configs,
                uvc_streams,
                raw_config_len: cfg_buf.len(),
            },
            cfg_buf,
        ))
    }

    /// If the root device is a USB Hub (`dev_class == 0x09`), powers and probes all hub ports,
    /// resetting each connected downstream device one by one and enumerating it!
    pub fn enumerate_hub_children(
        &self,
        hub: &EnumeratedUsbDevice,
    ) -> Vec<EnumeratedUsbDevice> {
        let mut children = Vec::new();
        // GET_HUB_DESCRIPTOR (bmRequestType=0xA0, bRequest=6, wValue=0x2900)
        let mut hub_desc = [0u8; 16];
        let Ok(n) = self.control_transfer(
            hub.addr,
            hub.ep0_mps,
            0xA0,
            6,
            0x2900,
            0,
            Some(&mut hub_desc),
            0,
            false,
        ) else {
            println!("[USB-HUB] GET_HUB_DESCRIPTOR failed");
            return children;
        };
        let num_ports = if n >= 3 { hub_desc[2] } else { 0 };
        let pwr_on_2ms = if n >= 6 { hub_desc[5] } else { 50 };
        println!(
            "[USB-HUB] Hub addr={} has {} downstream ports (bPwrOn2PwrGood={}ms)",
            hub.addr,
            num_ports,
            u32::from(pwr_on_2ms) * 2
        );

        // Power on all ports: SET_PORT_FEATURE(PORT_POWER = 8)
        for port in 1..=num_ports {
            let _ = self.control_transfer(
                hub.addr,
                hub.ep0_mps,
                0x23,
                3,
                8, // PORT_POWER
                u16::from(port),
                None,
                0,
                false,
            );
        }
        delay_us((u64::from(pwr_on_2ms) * 2000).max(200_000));

        let mut next_addr = hub.addr + 1;
        for port in 1..=num_ports {
            let mut st = [0u8; 4];
            if self
                .control_transfer(
                    hub.addr,
                    hub.ep0_mps,
                    0xA3,
                    0, // GET_STATUS
                    0,
                    u16::from(port),
                    Some(&mut st),
                    0,
                    false,
                )
                .is_err()
            {
                continue;
            }
            let port_status = u16::from_le_bytes([st[0], st[1]]);
            let port_change = u16::from_le_bytes([st[2], st[3]]);
            println!(
                "[USB-HUB] Port {}: status={:#06x} change={:#06x} (connected={})",
                port,
                port_status,
                port_change,
                (port_status & 1) != 0
            );
            if (port_status & 1) == 0 {
                continue;
            }
            // Clear C_PORT_CONNECTION (16)
            let _ = self.control_transfer(
                hub.addr,
                hub.ep0_mps,
                0x23,
                1,
                16,
                u16::from(port),
                None,
                0,
                false,
            );
            // Reset port: SET_PORT_FEATURE(PORT_RESET = 4)
            let _ = self.control_transfer(
                hub.addr,
                hub.ep0_mps,
                0x23,
                3,
                4,
                u16::from(port),
                None,
                0,
                false,
            );
            delay_us(100_000);
            // Clear C_PORT_RESET (20)
            let _ = self.control_transfer(
                hub.addr,
                hub.ep0_mps,
                0x23,
                1,
                20,
                u16::from(port),
                None,
                0,
                false,
            );
            delay_us(20_000);
            // Re-read status to determine port speed (bit 10 = HS, bit 9 = LS)
            if self
                .control_transfer(
                    hub.addr,
                    hub.ep0_mps,
                    0xA3,
                    0,
                    0,
                    u16::from(port),
                    Some(&mut st),
                    0,
                    false,
                )
                .is_ok()
            {
                let ps = u16::from_le_bytes([st[0], st[1]]);
                let spd = if (ps & (1 << 10)) != 0 {
                    UsbSpeed::High
                } else if (ps & (1 << 9)) != 0 {
                    UsbSpeed::Low
                } else {
                    UsbSpeed::Full
                };
                println!(
                    "[USB-HUB] Port {} post-reset status={:#06x} speed={}",
                    port,
                    ps,
                    spd.as_str()
                );
                if spd == UsbSpeed::High {
                    match self.enumerate_device(next_addr, spd) {
                        Ok((dev, _cfg)) => {
                            children.push(dev);
                            next_addr += 1;
                        }
                        Err(e) => {
                            println!("[USB-HUB] Port {} enumerate error: {}", port, e);
                        }
                    }
                } else {
                    println!(
                        "[USB-HUB] Port {} is {} behind HS hub (needs TT split xfers)",
                        port,
                        spd.as_str()
                    );
                }
            }
        }
        children
    }

    /// Negotiates UVC `VS_PROBE_CONTROL` / `VS_COMMIT_CONTROL`, activates the selected
    /// VideoStreaming alternate setting, and captures `target_frames` live frames into `frame_out`
    /// (last complete frame stored in `frame_out`, truncated to `frame_out.len()`).
    #[allow(clippy::too_many_arguments)]
    pub fn uvc_capture_frames(
        &self,
        dev: &EnumeratedUsbDevice,
        stream: &UvcStreamInfo,
        format: &UvcFormatDesc,
        frame: &UvcFrameDesc,
        target_frames: u32,
        max_duration_ms: u32,
        frame_out: &mut [u8],
    ) -> Result<UvcCaptureStats, &'static str> {
        let vs_iface = u16::from(stream.vs_iface);

        // Build 26-byte UVC 1.0/1.1 Video Probe and Commit Controls payload
        let mut probe = [0u8; 26];
        probe[0..2].copy_from_slice(&1u16.to_le_bytes()); // bmHint: dwFrameInterval
        probe[2] = format.format_index;
        probe[3] = frame.frame_index;
        probe[4..8].copy_from_slice(&frame.default_interval_100ns.to_le_bytes());

        // VS_PROBE_CONTROL (CS=0x01 << 8 = 0x0100) SET_CUR (0x01)
        self.control_transfer(
            dev.addr,
            dev.ep0_mps,
            0x21,
            0x01,
            0x0100,
            vs_iface,
            Some(&mut probe),
            0,
            false,
        )?;
        // VS_PROBE_CONTROL GET_CUR (0x81)
        let mut probe_resp = [0u8; 26];
        let got = self.control_transfer(
            dev.addr,
            dev.ep0_mps,
            0xA1,
            0x81,
            0x0100,
            vs_iface,
            Some(&mut probe_resp),
            0,
            false,
        )?;
        let max_video_frame = u32::from_le_bytes([
            probe_resp[18],
            probe_resp[19],
            probe_resp[20],
            probe_resp[21],
        ]);
        let max_payload_xfer = u32::from_le_bytes([
            probe_resp[22],
            probe_resp[23],
            probe_resp[24],
            probe_resp[25],
        ]);
        println!(
            "[UVC] PROBE_GET_CUR ({}B): fmt={} frm={} int={} maxFrame={}B maxPayload={}B",
            got,
            probe_resp[2],
            probe_resp[3],
            u32::from_le_bytes([probe_resp[4], probe_resp[5], probe_resp[6], probe_resp[7]]),
            max_video_frame,
            max_payload_xfer
        );

        // VS_COMMIT_CONTROL (CS=0x02 << 8 = 0x0200) SET_CUR (0x01)
        self.control_transfer(
            dev.addr,
            dev.ep0_mps,
            0x21,
            0x01,
            0x0200,
            vs_iface,
            Some(&mut probe_resp[..got]),
            0,
            false,
        )?;

        // Pick best endpoint matching max_payload_xfer (smallest alt >= max_payload_xfer, else largest)
        let mut chosen: Option<&UvcAltEndpoint> = None;
        for ep in &stream.endpoints {
            let cap = u32::from(ep.mps) * u32::from(ep.mc);
            if (ep.bm_attributes & 3) == 2 {
                // Bulk streaming EP
                chosen = Some(ep);
                break;
            }
            if cap >= max_payload_xfer && max_payload_xfer > 0 {
                if let Some(prev) = chosen {
                    let prev_cap = u32::from(prev.mps) * u32::from(prev.mc);
                    if cap < prev_cap {
                        chosen = Some(ep);
                    }
                } else {
                    chosen = Some(ep);
                }
            }
        }
        if chosen.is_none() {
            chosen = stream
                .endpoints
                .iter()
                .max_by_key(|ep| u32::from(ep.mps) * u32::from(ep.mc));
        }
        let ep = chosen.ok_or("no UVC VideoStreaming endpoint")?;
        let ep_is_isoc = (ep.bm_attributes & 3) == 1;
        let ep_num = ep.ep_addr & 0x0F;

        println!(
            "[UVC] Selected iface={} alt={} ep={:#04x} ({}) mps={} mc={} ({} B/uframe)",
            stream.vs_iface,
            ep.alt_setting,
            ep.ep_addr,
            if ep_is_isoc { "ISOC" } else { "BULK" },
            ep.mps,
            ep.mc,
            u32::from(ep.mps) * u32::from(ep.mc)
        );

        // SET_INTERFACE(vs_iface, alt_setting)
        if ep.alt_setting != 0 {
            self.control_transfer(
                dev.addr,
                dev.ep0_mps,
                0x01,
                11, // SET_INTERFACE
                u16::from(ep.alt_setting),
                vs_iface,
                None,
                0,
                false,
            )?;
        }

        let clk = EspClock;
        let t0 = clk.now_us();
        let deadline = t0 + u64::from(max_duration_ms) * 1000;
        let dma_ptr = unsafe { (*addr_of_mut!(DMA_DATA_BUF)).0.as_mut_ptr() };

        let mut synced = false;
        let mut cur_fid: u8 = 0xFF;
        let mut cur_frame_bytes = 0usize;
        let mut frames_captured = 0u32;
        let mut total_payload_bytes = 0u64;
        let mut t_first_done = 0u64;
        let mut t_last_done = 0u64;
        let mut steady_bytes = 0u64;
        let mut first_frame_bytes = 0usize;
        let mut last_frame_bytes = 0usize;
        let mut max_frame_bytes = 0usize;
        let mut pkts_ok = 0u32;
        let mut pkts_err = 0u32;
        let mut pkts_zero = 0u32;
        let mut bulk_pid = PID_DATA0;

        let req_len = if ep_is_isoc {
            usize::from(ep.mps) * usize::from(ep.mc)
        } else {
            usize::from(ep.mps) * 8 // 4 KiB bursts for Bulk
        };

        while frames_captured < target_frames && clk.now_us() < deadline {
            let res = self.run_channel_xfer(
                1,
                dev.addr,
                ep_num,
                true,
                if ep_is_isoc { EPTYPE_ISOC } else { EPTYPE_BULK },
                ep.mps,
                if ep_is_isoc { ep.mc } else { 1 },
                if ep_is_isoc { PID_DATA0 } else { bulk_pid },
                dma_ptr,
                req_len,
                false,
                0,
                50_000,
            );
            let (hcint, got_bytes, next_pid) = match res {
                Ok(v) => v,
                Err(_) => {
                    pkts_err += 1;
                    continue;
                }
            };
            if !ep_is_isoc {
                bulk_pid = next_pid;
            }
            if (hcint & (HCINT_XACTERR | HCINT_FRMOVRUN | HCINT_BBLERR)) != 0 {
                pkts_err += 1;
                continue;
            }
            if got_bytes == 0 {
                pkts_zero += 1;
                continue;
            }
            pkts_ok += 1;

            let pkt = unsafe { core::slice::from_raw_parts(dma_ptr, got_bytes) };
            if pkt.len() < 2 {
                continue;
            }
            let hlen = usize::from(pkt[0]);
            let bfh = pkt[1];
            if hlen < 2 || hlen > pkt.len() {
                pkts_err += 1;
                continue;
            }
            let fid = bfh & 1;
            let eof = (bfh & 2) != 0;
            let err = (bfh & 0x40) != 0;
            let payload = &pkt[hlen..];

            if err {
                pkts_err += 1;
                cur_frame_bytes = 0;
                synced = false;
                continue;
            }

            if !synced {
                if cur_fid == 0xFF {
                    cur_fid = fid;
                    continue;
                } else if fid != cur_fid {
                    synced = true;
                    cur_fid = fid;
                    cur_frame_bytes = 0;
                } else {
                    continue;
                }
            } else if fid != cur_fid {
                if cur_frame_bytes > 0 {
                    let now = clk.now_us();
                    frames_captured += 1;
                    total_payload_bytes += cur_frame_bytes as u64;
                    if frames_captured == 1 {
                        t_first_done = now;
                        first_frame_bytes = cur_frame_bytes;
                    } else {
                        steady_bytes += cur_frame_bytes as u64;
                    }
                    t_last_done = now;
                    last_frame_bytes = cur_frame_bytes;
                    max_frame_bytes = max_frame_bytes.max(cur_frame_bytes);
                }
                cur_fid = fid;
                cur_frame_bytes = 0;
                if frames_captured >= target_frames {
                    break;
                }
            }

            if !payload.is_empty() {
                let copy_start = cur_frame_bytes;
                if copy_start < frame_out.len() {
                    let can_copy = payload.len().min(frame_out.len() - copy_start);
                    frame_out[copy_start..copy_start + can_copy]
                        .copy_from_slice(&payload[..can_copy]);
                }
                cur_frame_bytes += payload.len();
            }

            if eof && synced && cur_frame_bytes > 0 {
                let now = clk.now_us();
                frames_captured += 1;
                total_payload_bytes += cur_frame_bytes as u64;
                if frames_captured == 1 {
                    t_first_done = now;
                    first_frame_bytes = cur_frame_bytes;
                } else {
                    steady_bytes += cur_frame_bytes as u64;
                }
                t_last_done = now;
                last_frame_bytes = cur_frame_bytes;
                max_frame_bytes = max_frame_bytes.max(cur_frame_bytes);
                cur_frame_bytes = 0;
                // Stay synced: next packet with `fid != cur_fid` will start the next frame cleanly
                // without dropping its payload!
                synced = false;
            }
        }

        let elapsed_us = clk.now_us().wrapping_sub(t0);
        let steady_frames = frames_captured.saturating_sub(1);
        let steady_elapsed_us = if steady_frames > 0 {
            t_last_done.wrapping_sub(t_first_done)
        } else {
            0
        };

        // Stop streaming: SET_INTERFACE(vs_iface, 0)
        if ep.alt_setting != 0 {
            let _ = self.control_transfer(
                dev.addr,
                dev.ep0_mps,
                0x01,
                11,
                0,
                vs_iface,
                None,
                0,
                false,
            );
        }

        Ok(UvcCaptureStats {
            width: frame.width,
            height: frame.height,
            is_mjpeg: format.is_mjpeg,
            ep_is_isoc,
            mps: ep.mps,
            mc: ep.mc,
            frames_captured,
            total_payload_bytes,
            elapsed_us,
            steady_elapsed_us,
            steady_frames,
            steady_bytes,
            first_frame_bytes,
            last_frame_bytes,
            max_frame_bytes,
            pkts_ok,
            pkts_err,
            pkts_zero,
        })
    }
}

/// Parses USB Configuration Descriptors for all UVC VideoStreaming (`class=0x0E, subclass=0x02`)
/// interfaces, formats, frame resolutions/FPS, and endpoints.
fn parse_uvc_config_descriptors(cfg: &[u8]) -> Vec<UvcStreamInfo> {
    let mut streams: Vec<UvcStreamInfo> = Vec::new();
    let mut cur_iface_class: u8 = 0;
    let mut cur_iface_subclass: u8 = 0;
    let mut cur_iface_num: u8 = 0;
    let mut cur_alt: u8 = 0;

    let mut off = 0usize;
    while off + 2 <= cfg.len() {
        let len = usize::from(cfg[off]);
        let dtype = cfg[off + 1];
        if len < 2 || off + len > cfg.len() {
            break;
        }
        let d = &cfg[off..off + len];
        match dtype {
            // Interface descriptor
            0x04 if len >= 9 => {
                cur_iface_num = d[2];
                cur_alt = d[3];
                cur_iface_class = d[5];
                cur_iface_subclass = d[6];
                println!(
                    "  [DESC] IFACE num={} alt={} eps={} class={:#04x} sub={:#04x} proto={:#04x}",
                    d[2], d[3], d[4], d[5], d[6], d[7]
                );
                if cur_iface_class == 0x0E && cur_iface_subclass == 0x02 {
                    if !streams.iter().any(|s| s.vs_iface == cur_iface_num) {
                        streams.push(UvcStreamInfo {
                            vs_iface: cur_iface_num,
                            formats: Vec::new(),
                            endpoints: Vec::new(),
                        });
                    }
                }
            }
            // Endpoint descriptor
            0x05 if len >= 7 => {
                let ep_addr = d[2];
                let bm_attr = d[3];
                let raw_mps = u16::from_le_bytes([d[4], d[5]]);
                let mps = raw_mps & 0x07FF;
                let mc = (((raw_mps >> 11) & 3) + 1) as u8;
                if cur_iface_class == 0x0E && cur_iface_subclass == 0x02 {
                    if let Some(st) = streams.iter_mut().find(|s| s.vs_iface == cur_iface_num) {
                        st.endpoints.push(UvcAltEndpoint {
                            alt_setting: cur_alt,
                            ep_addr,
                            bm_attributes: bm_attr,
                            raw_mps,
                            mps,
                            mc,
                        });
                    }
                }
            }
            // Class-specific Interface descriptor (CS_INTERFACE = 0x24)
            0x24 if len >= 3 && cur_iface_class == 0x0E && cur_iface_subclass == 0x02 => {
                let subtype = d[2];
                if let Some(st) = streams.iter_mut().find(|s| s.vs_iface == cur_iface_num) {
                    match subtype {
                        // VS_FORMAT_UNCOMPRESSED (0x04)
                        0x04 if len >= 27 => {
                            let fourcc = [d[5], d[6], d[7], d[8]];
                            st.formats.push(UvcFormatDesc {
                                format_index: d[3],
                                is_mjpeg: false,
                                fourcc,
                                bpp: d[21],
                                frames: Vec::new(),
                            });
                        }
                        // VS_FORMAT_MJPEG (0x06)
                        0x06 if len >= 11 => {
                            st.formats.push(UvcFormatDesc {
                                format_index: d[3],
                                is_mjpeg: true,
                                fourcc: *b"MJPG",
                                bpp: 0,
                                frames: Vec::new(),
                            });
                        }
                        // VS_FRAME_UNCOMPRESSED (0x05) or VS_FRAME_MJPEG (0x07)
                        0x05 | 0x07 if len >= 26 => {
                            let frame_index = d[3];
                            let width = u16::from_le_bytes([d[5], d[6]]);
                            let height = u16::from_le_bytes([d[7], d[8]]);
                            let default_iv = u32::from_le_bytes([d[21], d[22], d[23], d[24]]);
                            let iv_type = d[25];
                            let mut intervals = Vec::new();
                            if iv_type == 0 && len >= 38 {
                                // Continuous: min, max, step
                                intervals.push(u32::from_le_bytes([d[26], d[27], d[28], d[29]]));
                                intervals.push(u32::from_le_bytes([d[30], d[31], d[32], d[33]]));
                            } else {
                                for k in 0..usize::from(iv_type) {
                                    let p = 26 + k * 4;
                                    if p + 4 <= len {
                                        intervals.push(u32::from_le_bytes([
                                            d[p],
                                            d[p + 1],
                                            d[p + 2],
                                            d[p + 3],
                                        ]));
                                    }
                                }
                            }
                            if let Some(fmt) = st.formats.last_mut() {
                                fmt.frames.push(UvcFrameDesc {
                                    frame_index,
                                    width,
                                    height,
                                    default_interval_100ns: default_iv,
                                    intervals_100ns: intervals,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        off += len;
    }

    streams
}

pub fn print_device_summary(dev: &EnumeratedUsbDevice) {
    println!("----------------------------------------------------------------");
    println!(
        "[USB-DEV] addr={} speed={} VID={:04x} PID={:04x} bcdUSB={:04x} class={:02x}/{:02x}/{:02x} ep0_mps={} cfg_len={}B",
        dev.addr,
        dev.speed.as_str(),
        dev.vid,
        dev.pid,
        dev.bcd_usb,
        dev.dev_class,
        dev.dev_subclass,
        dev.dev_protocol,
        dev.ep0_mps,
        dev.raw_config_len
    );
    println!(
        "[USB-DEV] Manufacturer='{}' Product='{}' Serial='{}'",
        dev.manufacturer, dev.product, dev.serial
    );
    println!(
        "[USB-DEV] UVC VideoStreaming interfaces: {}",
        dev.uvc_streams.len()
    );
    for st in &dev.uvc_streams {
        println!(
            "  [UVC-VS] iface={} formats={} endpoints={}",
            st.vs_iface,
            st.formats.len(),
            st.endpoints.len()
        );
        for fmt in &st.formats {
            let fcc = core::str::from_utf8(&fmt.fourcc).unwrap_or("????");
            println!(
                "    Format #{}: {} (mjpeg={}, bpp={})",
                fmt.format_index, fcc, fmt.is_mjpeg, fmt.bpp
            );
            for fr in &fmt.frames {
                let def_fps = if fr.default_interval_100ns > 0 {
                    10_000_000 / fr.default_interval_100ns
                } else {
                    0
                };
                print_frame_line(fr, def_fps);
            }
        }
        for ep in &st.endpoints {
            let et = match ep.bm_attributes & 3 {
                1 => "ISOC",
                2 => "BULK",
                3 => "INTR",
                _ => "CTRL",
            };
            println!(
                "    Alt {}: EP {:#04x} {} mps={} x {} ({} B/uframe)",
                ep.alt_setting,
                ep.ep_addr,
                et,
                ep.mps,
                ep.mc,
                u32::from(ep.mps) * u32::from(ep.mc)
            );
        }
    }
    println!("----------------------------------------------------------------");
}

fn print_frame_line(fr: &UvcFrameDesc, def_fps: u32) {
    let mut fps_list = Vec::new();
    for &iv in &fr.intervals_100ns {
        if iv > 0 {
            fps_list.push(10_000_000 / iv);
        }
    }
    println!(
        "      Frame #{}: {}x{} default={}fps all_fps={:?}",
        fr.frame_index, fr.width, fr.height, def_fps, fps_list
    );
}
