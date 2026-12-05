//! The ST7701S panel as the core's double-buffered [`Screen`]: two RGB565-LE framebuffers in PSRAM, each with a
//! circular GDMA descriptor chain in internal SRAM, scanned continuously by `LCD_CAM` in DPI mode. A frame drawn
//! into the back buffer is written back from the cache and shown by pointing the DMA at its chain at the start
//! of the next vertical blanking.

use esp_hal::{
    Blocking,
    dma::{
        BurstConfig, DmaDescriptor, DmaDescriptorFlags, DmaTxBuffer, ExternalBurstConfig,
        Preparation, aligned::DmaAlignedMut,
    },
    gpio::Output,
    lcd_cam::lcd::dpi::{Dpi, DpiTransfer},
    peripherals::{DMA, LCD_CAM},
};
use helios_mcu::Screen;

use crate::pins::{FRAME_BYTES, LCD_HEIGHT, LCD_WIDTH};

/// Bytes per RGB565 scanline (`320 * 2 = 640 B = 10 * 64 B`, so every row starts on a cache line).
const ROW_BYTES: usize = LCD_WIDTH * 2;
/// Bytes per DMA descriptor (`<= 4092 B`, a multiple of 64 B for `ExternalBurstConfig::Size64`):
/// `524,800 = 130 * 4032 + 640`, so 131 descriptors.
const CHUNK_BYTES: usize = 4032;
pub const NUM_DESCS: usize = FRAME_BYTES.div_ceil(CHUNK_BYTES);

/// The head of a circular descriptor chain over a PSRAM framebuffer, handed to `Dpi::send(true, ...)`
/// (`accesses_psram`, 64-byte bursts, `check_owner = Some(false)` so the GDMA loops forever).
pub struct CircularPsramStart {
    start: *mut DmaDescriptor,
}

// SAFETY: `start` points to a `'static` internal-SRAM descriptor array whose buffer pointers
// target a `'static` 64-byte-aligned PSRAM framebuffer that outlives the transfer.
unsafe impl DmaTxBuffer for CircularPsramStart {
    type View = ();
    type Final = ();

    fn prepare(&mut self) -> Preparation {
        Preparation {
            start: self.start,
            accesses_psram: true,
            burst_transfer: BurstConfig::from(ExternalBurstConfig::Size64),
            check_owner: Some(false),
            auto_write_back: false,
        }
    }

    fn into_view(self) -> Self::View {}

    fn from_view(_view: Self::View) -> Self::Final {}
}

/// Fills a circular descriptor chain covering `FRAME_BYTES` from `fb_ptr` (the last one's `next` is the
/// first, with `suc_eof` set).
fn init_circular_chain(descs: &mut [DmaDescriptor; NUM_DESCS], fb_ptr: *mut u8) {
    let head_ptr = descs.as_mut_ptr();
    let mut offset = 0usize;
    for (i, slot) in descs.iter_mut().enumerate() {
        let len = (FRAME_BYTES - offset).min(CHUNK_BYTES);
        let is_last = i + 1 == NUM_DESCS;
        let mut flags = DmaDescriptorFlags(0);
        flags.set_size(len as u16);
        flags.set_length(len as u16);
        flags.set_suc_eof(is_last);
        flags.set_owner(true);
        *slot = DmaDescriptor {
            flags,
            // SAFETY: `offset + len <= FRAME_BYTES` within the mapped PSRAM framebuffer.
            buffer: unsafe { fb_ptr.add(offset) },
            next: if is_last {
                head_ptr
            } else {
                // SAFETY: `i + 1 < NUM_DESCS`.
                unsafe { head_ptr.add(i + 1) }
            },
        };
        offset += len;
    }
    debug_assert_eq!(offset, FRAME_BYTES);
}

fn clear_vsync() {
    LCD_CAM::regs()
        .lc_dma_int_clr()
        .write(|w| w.lcd_vsync_int_clr().set_bit());
}

/// Waits for the next vertical sync (after clearing a pending one).
fn wait_next_vsync() {
    clear_vsync();
    while LCD_CAM::regs()
        .lc_dma_int_raw()
        .read()
        .lcd_vsync_int_raw()
        .bit_is_clear()
    {
        core::hint::spin_loop();
    }
    clear_vsync();
}

/// Writes rows `y0..y1` of a 64-byte-aligned PSRAM framebuffer back from the cache.
fn writeback_rows(fb: &mut [u8], y0: usize, y1: usize) {
    let y0 = y0.min(LCD_HEIGHT);
    let y1 = y1.min(LCD_HEIGHT);
    if y0 < y1 {
        DmaAlignedMut::new(&mut fb[y0 * ROW_BYTES..y1 * ROW_BYTES])
            .expect("framebuffer rows are 64-byte aligned")
            .writeback();
    }
}

/// Points GDMA CH0 at `head` and resets `LCD_CAM`'s async FIFO, at the start of vertical blanking (60 lines,
/// ~2.9 ms before the first active line), as ESP-IDF's `esp_lcd_panel_rgb.c` does (`gdma_reset` +
/// `lcd_ll_fifo_reset` + `gdma_start`). PCLK, HSYNC and VSYNC keep running, so a transient PSRAM underrun can
/// never shift the frame.
fn restart_dma_at(head: *mut DmaDescriptor) {
    let ch = DMA::regs().ch(0);
    ch.out_link().modify(|_, w| w.outlink_stop().set_bit());
    ch.out_conf0().modify(|_, w| w.out_rst().set_bit());
    ch.out_conf0().modify(|_, w| w.out_rst().clear_bit());
    LCD_CAM::regs()
        .lcd_misc()
        .modify(|_, w| w.lcd_afifo_reset().set_bit());
    let addr20 = (head as u32) & 0x000f_ffff;
    // SAFETY: the low 20 bits of an internal-SRAM descriptor address, as the field takes.
    ch.out_link()
        .modify(|_, w| unsafe { w.outlink_addr().bits(addr20) });
    ch.out_link().modify(|_, w| w.outlink_start().set_bit());
}

/// The panel's two framebuffers and the DMA that scans them; the backlight is active low.
pub struct DpiScreen<'d> {
    fbs: [&'static mut [u8]; 2],
    heads: [*mut DmaDescriptor; 2],
    front: usize,
    flip_pending: bool,
    _transfer: DpiTransfer<'d, CircularPsramStart, Blocking>,
    backlight: Output<'d>,
}

impl<'d> DpiScreen<'d> {
    /// Starts the continuous DMA on buffer 0, aligned to a vertical sync, with the backlight left off. Each
    /// framebuffer is `FRAME_BYTES`, 64-byte aligned, in PSRAM.
    pub fn start(
        dpi: Dpi<'d, Blocking>,
        fbs: [&'static mut [u8]; 2],
        descs: [&'static mut [DmaDescriptor; NUM_DESCS]; 2],
        backlight: Output<'d>,
    ) -> Self {
        let [desc_a, desc_b] = descs;
        init_circular_chain(desc_a, fbs[0].as_mut_ptr());
        init_circular_chain(desc_b, fbs[1].as_mut_ptr());
        let heads = [desc_a.as_mut_ptr(), desc_b.as_mut_ptr()];
        clear_vsync();
        let transfer = dpi
            .send(true, CircularPsramStart { start: heads[0] })
            .map_err(|(err, _, _)| err)
            .expect("continuous circular DPI DMA send failed");
        // The panel's GDMA channel gets the highest arbitration priority on PSRAM.
        // SAFETY: 9 is the highest priority the field takes.
        DMA::regs()
            .ch(0)
            .out_pri()
            .write(|w| unsafe { w.tx_pri().bits(9) });
        wait_next_vsync();
        restart_dma_at(heads[0]);
        Self {
            fbs,
            heads,
            front: 0,
            flip_pending: false,
            _transfer: transfer,
            backlight,
        }
    }
}

impl Screen for DpiScreen<'_> {
    const BUFFERS: usize = 2;

    fn back_buffer(&mut self) -> &mut [u8] {
        self.fbs[1 - self.front]
    }

    fn blit_rows_sync(&mut self, y0: usize, y1: usize) {
        writeback_rows(self.fbs[1 - self.front], y0, y1);
    }

    fn present(&mut self, y0: usize, y1: usize) {
        writeback_rows(self.fbs[1 - self.front], y0, y1);
        self.flip_pending = true;
    }

    fn wait_pending(&mut self) {
        if self.flip_pending {
            let back = 1 - self.front;
            wait_next_vsync();
            restart_dma_at(self.heads[back]);
            self.front = back;
            self.flip_pending = false;
        }
    }

    fn set_backlight(&mut self, on: bool) {
        if on {
            self.backlight.set_low();
        } else {
            self.backlight.set_high();
        }
    }
}
