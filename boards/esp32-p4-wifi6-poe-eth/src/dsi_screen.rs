//! The 10.1-DSI-TOUCH-A panel as the core's triple-buffered [`Screen`]: three RGB565-LE framebuffers in PSRAM,
//! scanned in turn by `VDMA_CH0` through the MIPI-DSI bridge. A frame drawn into the back buffer is written
//! back from the cache and committed; the bridge shows it from the next frame on.

use embedded_hal::i2c::I2c as _;
use embedded_hal_bus::i2c::RefCellDevice;
use esp_hal::{Blocking, i2c::master::I2c, mipi_dsi::dpi::DsiDpi, peripherals::MIPI_DSI_BRIDGE};
use helios_mcu::{Clock, Screen, esp::EspClock};

use crate::csi::{cache_invalidate_psram, cache_writeback_psram, with_cache_sync_lock};
use crate::jd9365::{LCD_HEIGHT, LCD_WIDTH};
use crate::ppa_srm::PpaSrm;

/// Bytes per RGB565 scanline.
const ROW_BYTES: usize = LCD_WIDTH * 2;
/// The longest wait for a vertical sync, so a stalled bridge never hangs the loop (a frame is ~16 ms).
const VSYNC_TIMEOUT_US: u64 = 50_000;
/// The panel's I2C controller, which holds the backlight.
const PANEL_MCU_ADDR: u8 = 0x45;
/// Its backlight register, and the level it is lit at (~80 %).
const BACKLIGHT_REG: u8 = 0x96;
const BACKLIGHT_ON: u8 = 0xD0;

fn clear_vsync() {
    MIPI_DSI_BRIDGE::regs()
        .int_clr()
        .write(|w| w.vsync().clear_bit_by_one());
}

/// The panel's I2C controller's bus: I2C0, which the panel shares with the camera.
pub type PanelBus<'d> = RefCellDevice<'d, I2c<'d, Blocking>>;

/// The panel's framebuffers, the DMA that scans them, the hardware 2D PPA SRM scaler, and the
/// panel's I2C controller when it answered.
pub struct DsiScreen<'d> {
    dpi: DsiDpi<'d>,
    ppa: PpaSrm,
    panel_i2c: Option<PanelBus<'d>>,
    /// A commit no vertical sync has followed yet.
    latch_pending: bool,
    /// Whether the CPU wrote into the current back buffer (overlays, chrome, or fallback blit).
    cpu_dirty: bool,
    /// Vertical syncs that did not come in time.
    vsync_timeouts: u32,
}

impl<'d> DsiScreen<'d> {
    /// Takes the running DPI (three framebuffers) and the bus of the panel's controller, initializes
    /// hardware `DMA2D + PPA SRM`, and turns the backlight off until the first frames are drawn.
    pub fn new(dpi: DsiDpi<'d>, panel_i2c: Option<PanelBus<'d>>) -> Self {
        let mut screen = Self {
            dpi,
            ppa: PpaSrm::init(),
            panel_i2c,
            latch_pending: false,
            cpu_dirty: false,
            vsync_timeouts: 0,
        };
        screen.set_backlight(0);
        screen
    }

    fn writeback_rows(&mut self, y0: usize, y1: usize) {
        let y0 = y0.min(LCD_HEIGHT);
        let y1 = y1.min(LCD_HEIGHT);
        if y0 < y1 {
            cache_writeback_psram(&self.dpi.framebuffer_mut()[y0 * ROW_BYTES..y1 * ROW_BYTES]);
        }
    }

    fn invalidate_rows(&mut self, y0: usize, y1: usize) {
        let y0 = y0.min(LCD_HEIGHT);
        let y1 = y1.min(LCD_HEIGHT);
        if y0 < y1 {
            cache_invalidate_psram(&self.dpi.framebuffer_mut()[y0 * ROW_BYTES..y1 * ROW_BYTES]);
        }
    }

    fn wait_vsync_bounded(&mut self) {
        let clock = EspClock;
        let t0 = clock.now_us();
        let bridge = MIPI_DSI_BRIDGE::regs();
        while !bridge.int_raw().read().vsync().bit_is_set() {
            if clock.now_us().saturating_sub(t0) >= VSYNC_TIMEOUT_US {
                if self.vsync_timeouts.is_multiple_of(1024) {
                    helios_mcu::log!(
                        "[MCU] DSI: no vertical sync in {VSYNC_TIMEOUT_US} us (timeouts={})",
                        self.vsync_timeouts + 1
                    );
                }
                self.vsync_timeouts = self.vsync_timeouts.wrapping_add(1);
                break;
            }
            core::hint::spin_loop();
        }
        clear_vsync();
        self.latch_pending = false;
    }
}

impl Screen for DsiScreen<'_> {
    const BUFFERS: usize = 3;

    fn back_buffer(&mut self) -> &mut [u8] {
        self.cpu_dirty = true;
        self.dpi.framebuffer_mut()
    }

    fn blit_rows_sync(&mut self, y0: usize, y1: usize) {
        self.writeback_rows(y0, y1);
    }

    fn start_hw_blit_viewport(
        &mut self,
        src: &[u8],
        src_w: usize,
        src_h: usize,
        bytes_per_px: usize,
        vx: usize,
        vy: usize,
        vw: usize,
        vh: usize,
    ) -> bool {
        if bytes_per_px != 2 || src_w != vw * 2 || src_h != vh * 2 || src_w == 0 || src_h == 0 {
            return false;
        }
        let src_phys = src.as_ptr() as u32;
        let dst_phys = self.dpi.framebuffer_mut().as_ptr() as u32;
        let in_psram = |a: u32| (0x4800_0000..0x4C00_0000).contains(&a) && (a & 0x3F) == 0;
        if !in_psram(src_phys) || !in_psram(dst_phys) {
            return false;
        }
        self.ppa.start_scale_half_yuv422_to_rgb565(
            src_phys,
            src_w as u32,
            src_h as u32,
            dst_phys,
            LCD_WIDTH as u32,
            LCD_HEIGHT as u32,
            vx as u32,
            vy as u32,
        );
        true
    }

    fn finish_hw_blit_viewport(&mut self) -> bool {
        self.ppa.wait_done(&EspClock, 25_000).is_ok()
    }

    fn present(&mut self, y0: usize, y1: usize) {
        let bridge = MIPI_DSI_BRIDGE::regs();
        if self.latch_pending && bridge.int_raw().read().vsync().bit_is_set() {
            clear_vsync();
            self.latch_pending = false;
        }
        let full_screen = y0 == 0 && y1 >= LCD_HEIGHT;
        if full_screen && self.latch_pending {
            // Boot-time full-screen chrome pass: wait bounded for VSYNC so all 3 buffers latch.
            self.wait_vsync_bounded();
        }
        if !self.latch_pending {
            if self.cpu_dirty {
                // Flush CPU-drawn rows (boot chrome, overlays, or fallback blit) and drop them
                // from L1+L2 so future hardware DMA2D/PPA writes never race stale CPU cache lines.
                self.writeback_rows(y0, y1);
                self.invalidate_rows(y0, y1);
                self.cpu_dirty = false;
            }
            clear_vsync();
            with_cache_sync_lock(|| self.dpi.commit());
            self.latch_pending = true;
        }
    }

    fn wait_pending(&mut self) {
        // Non-blocking VSYNC check: the 63.6 Hz OV5647 camera loop never stalls waiting on the
        // 60 Hz MIPI-DSI bridge. If a VSYNC has fired since the last commit, clear `latch_pending`
        // so the next `present` advances the triple-buffer chain; otherwise keep drawing cleanly.
        if self.latch_pending
            && MIPI_DSI_BRIDGE::regs()
                .int_raw()
                .read()
                .vsync()
                .bit_is_set()
        {
            clear_vsync();
            self.latch_pending = false;
        }
    }

    fn set_backlight(&mut self, level: u8) {
        if let Some(i2c) = self.panel_i2c.as_mut() {
            // The panel MCU's level, scaled from the one it is lit at.
            let level = (u16::from(BACKLIGHT_ON) * u16::from(level.min(100)) / 100) as u8;
            let _ = i2c.write(PANEL_MCU_ADDR, &[BACKLIGHT_REG, level]);
        }
    }
}
