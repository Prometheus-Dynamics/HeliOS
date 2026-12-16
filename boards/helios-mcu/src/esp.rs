//! Opt-in shared ESP-HAL / Waveshare board hardware adapters deduplicated across board crates.
//!
//! Every item is feature-gated so `helios-mcu` stays zero-HAL by default (host-testable)
//! and each board enables only the adapters its chip supports.

#[cfg(feature = "esp-clock")]
mod clock_impl {
    use esp_hal::time::Instant;

    use crate::Clock;

    /// Zero-sized monotonic microsecond [`Clock`] backed by `esp_hal::time::Instant`.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct EspClock;

    impl Clock for EspClock {
        #[inline]
        fn now_us(&self) -> u64 {
            Instant::now().duration_since_epoch().as_micros()
        }
    }
}

#[cfg(feature = "esp-clock")]
pub use clock_impl::EspClock;

#[cfg(feature = "esp-spi-dma")]
mod spi_dma_impl {
    use esp_hal::{
        Blocking,
        dma::{BurstConfig, DmaDescriptor, DmaDescriptorFlags, DmaTxBuffer, Preparation},
        gpio::Output,
        spi::master::{SpiDma, SpiDmaTransfer},
    };

    /// 12-descriptor GDMA TX chain (`<= 49,104 B` in one Hardware SPI2 DMA transaction — covers
    /// an entire `172x120` `41,280 B` 1:1 preview band in a single non-blocking async DMA burst).
    pub const SPI_DMA_DESCS: usize = 12;
    pub const SPI_DMA_MAX_BYTES: usize = SPI_DMA_DESCS * 4092;

    /// Zero-copy DMA descriptor chain over a contiguous row band in a static framebuffer.
    pub struct FbBandTxBuf {
        descs: &'static mut [DmaDescriptor; SPI_DMA_DESCS],
        ptr: *const u8,
        len: usize,
    }

    // SAFETY: `descs` lives for `'static` in internal SRAM and `ptr..ptr+len` points into a
    // `'static` framebuffer slice that is never mutated while an async transfer is in flight.
    unsafe impl DmaTxBuffer for FbBandTxBuf {
        type View = ();
        type Final = ();

        fn prepare(&mut self) -> Preparation {
            let mut off = 0usize;
            let mut i = 0usize;
            while off < self.len && i < SPI_DMA_DESCS {
                let chunk = (self.len - off).min(4092);
                let is_last = off + chunk >= self.len;
                let mut flags = DmaDescriptorFlags(0);
                flags.set_size(chunk as u16);
                flags.set_length(chunk as u16);
                flags.set_suc_eof(is_last);
                flags.set_owner(true);
                self.descs[i] = DmaDescriptor {
                    flags,
                    // SAFETY: `off + chunk <= self.len` inside the caller's framebuffer.
                    buffer: unsafe { self.ptr.add(off) as *mut u8 },
                    next: if is_last {
                        core::ptr::null_mut()
                    } else {
                        // SAFETY: `i + 1 < SPI_DMA_DESCS`.
                        unsafe { self.descs.as_mut_ptr().add(i + 1) }
                    },
                };
                off += chunk;
                i += 1;
            }
            Preparation {
                start: self.descs.as_mut_ptr(),
                #[cfg(feature = "esp-spi-dma-psram")]
                accesses_psram: false,
                burst_transfer: BurstConfig::default(),
                check_owner: Some(false),
                auto_write_back: false,
            }
        }

        fn into_view(self) -> Self::View {}
        fn from_view(_view: Self::View) -> Self::Final {}
    }

    enum SpiState<'d> {
        Idle(
            SpiDma<'d, Blocking>,
            &'static mut [DmaDescriptor; SPI_DMA_DESCS],
        ),
        Busy(SpiDmaTransfer<'d, Blocking, FbBandTxBuf>),
        Taken,
    }

    /// Zero-copy non-blocking Hardware SPI GDMA row blitter for ST7789 panels (`0 B` extra FB RAM).
    ///
    /// Supports both direct GPIO `CS` (`cs: Some(...)`, e.g. ESP32-C5) and external/held-low `CS`
    /// (`cs: None`, e.g. ESP32-C3 with CH32V003 EXIO0 holding `LCD_CS` LOW).
    pub struct St7789DmaBlitter<'d> {
        state: SpiState<'d>,
        cs: Option<Output<'d>>,
        dc: Output<'d>,
        width: u16,
        height: u16,
        x_offset: u16,
        y_offset: u16,
    }

    impl<'d> St7789DmaBlitter<'d> {
        #[allow(clippy::too_many_arguments)]
        pub fn new(
            spi: SpiDma<'d, Blocking>,
            cs: Option<Output<'d>>,
            dc: Output<'d>,
            descs: &'static mut [DmaDescriptor; SPI_DMA_DESCS],
            width: u16,
            height: u16,
            x_offset: u16,
            y_offset: u16,
        ) -> Self {
            Self {
                state: SpiState::Idle(spi, descs),
                cs,
                dc,
                width,
                height,
                x_offset,
                y_offset,
            }
        }

        /// Waits for any in-flight Hardware SPI GDMA viewport transfer and releases `CS` if present.
        #[inline]
        pub fn wait_pending(&mut self) {
            if matches!(self.state, SpiState::Busy(_)) {
                let state = core::mem::replace(&mut self.state, SpiState::Taken);
                if let SpiState::Busy(tx) = state {
                    let (spi, buf) = tx.wait();
                    if let Some(cs) = self.cs.as_mut() {
                        cs.set_high();
                    }
                    self.state = SpiState::Idle(spi, buf.descs);
                }
            }
        }

        #[inline]
        fn send_cmd_and_params(
            spi: &mut SpiDma<'d, Blocking>,
            cs: &mut Option<Output<'d>>,
            dc: &mut Output<'d>,
            cmd: u8,
            params: &[u8],
        ) {
            if let Some(cs_pin) = cs.as_mut() {
                cs_pin.set_low();
            }
            dc.set_low();
            let _ = spi.write(&[cmd]);
            if !params.is_empty() {
                dc.set_high();
                let _ = spi.write(params);
            }
            if let Some(cs_pin) = cs.as_mut() {
                cs_pin.set_high();
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn set_row_window(
            spi: &mut SpiDma<'d, Blocking>,
            cs: &mut Option<Output<'d>>,
            dc: &mut Output<'d>,
            x_offset: u16,
            y_offset: u16,
            width: u16,
            y0: usize,
            y1: usize,
        ) {
            let x0 = x_offset;
            let x1 = x_offset + width - 1;
            let yr0 = y_offset + y0 as u16;
            let yr1 = y_offset + (y1 - 1) as u16;
            Self::send_cmd_and_params(
                spi,
                cs,
                dc,
                0x2A,
                &[(x0 >> 8) as u8, x0 as u8, (x1 >> 8) as u8, x1 as u8],
            );
            Self::send_cmd_and_params(
                spi,
                cs,
                dc,
                0x2B,
                &[(yr0 >> 8) as u8, yr0 as u8, (yr1 >> 8) as u8, yr1 as u8],
            );
        }

        /// Synchronously DMA-blits `fb[y0..y1]` (automatically chunking if `> 32,736 B`).
        pub fn blit_rows_sync(&mut self, fb: &[u8], y0: usize, y1: usize) {
            let y0 = y0.min(usize::from(self.height));
            let y1 = y1.min(usize::from(self.height));
            if y1 <= y0 {
                return;
            }
            self.wait_pending();
            let row_stride = usize::from(self.width) * 2;
            let max_rows = SPI_DMA_MAX_BYTES / row_stride;
            let mut cur = y0;
            while cur < y1 {
                let next = (cur + max_rows).min(y1);
                self.start_rows_async(fb, cur, next);
                self.wait_pending();
                cur = next;
            }
        }

        /// Kicks a non-blocking Hardware SPI GDMA transfer of the tail (`<= 32,736 B`) of `fb[y0..y1]`.
        pub fn start_rows_async(&mut self, fb: &[u8], y0: usize, y1: usize) {
            let y0 = y0.min(usize::from(self.height));
            let y1 = y1.min(usize::from(self.height));
            if y1 <= y0 {
                return;
            }
            let row_stride = usize::from(self.width) * 2;
            let max_rows = SPI_DMA_MAX_BYTES / row_stride;
            let async_y0 = if y1 - y0 > max_rows {
                let split = y1 - max_rows;
                self.blit_rows_sync(fb, y0, split);
                split
            } else {
                y0
            };
            let byte_start = async_y0 * row_stride;
            let byte_len = (y1 - async_y0) * row_stride;
            self.wait_pending();
            let state = core::mem::replace(&mut self.state, SpiState::Taken);
            let (mut spi, descs) = match state {
                SpiState::Idle(spi, descs) => (spi, descs),
                _ => unreachable!(),
            };
            Self::set_row_window(
                &mut spi,
                &mut self.cs,
                &mut self.dc,
                self.x_offset,
                self.y_offset,
                self.width,
                async_y0,
                y1,
            );
            if let Some(cs_pin) = self.cs.as_mut() {
                cs_pin.set_low();
            }
            self.dc.set_low();
            let _ = spi.write(&[0x2C]); // RAMWR
            self.dc.set_high();
            let tx_buf = FbBandTxBuf {
                descs,
                // SAFETY: `byte_start + byte_len <= fb.len()`.
                ptr: unsafe { fb.as_ptr().add(byte_start) },
                len: byte_len,
            };
            match spi.write_buffer(byte_len, tx_buf) {
                Ok(transfer) => {
                    self.state = SpiState::Busy(transfer);
                }
                Err((_, spi, buf)) => {
                    if let Some(cs_pin) = self.cs.as_mut() {
                        cs_pin.set_high();
                    }
                    self.state = SpiState::Idle(spi, buf.descs);
                }
            }
        }
    }
}

#[cfg(feature = "esp-spi-dma")]
pub use spi_dma_impl::{FbBandTxBuf, SPI_DMA_DESCS, SPI_DMA_MAX_BYTES, St7789DmaBlitter};

#[cfg(feature = "esp-spi-dma")]
mod st7789_screen_impl {
    use esp_hal::gpio::Output;

    use super::St7789DmaBlitter;
    use crate::board::Screen;

    /// An ST7789 panel on the DMA blitter, its framebuffer and its backlight on a GPIO (on or off, so lit at any
    /// level above 0): the core's [`Screen`].
    pub struct St7789Screen<'d> {
        pub blitter: St7789DmaBlitter<'d>,
        pub fb: &'static mut [u8],
        pub backlight: Output<'d>,
    }

    impl Screen for St7789Screen<'_> {
        fn back_buffer(&mut self) -> &mut [u8] {
            self.fb
        }

        fn blit_rows_sync(&mut self, y0: usize, y1: usize) {
            self.blitter.blit_rows_sync(self.fb, y0, y1);
        }

        fn present(&mut self, y0: usize, y1: usize) {
            self.blitter.start_rows_async(self.fb, y0, y1);
        }

        fn wait_pending(&mut self) {
            self.blitter.wait_pending();
        }

        fn set_backlight(&mut self, level: u8) {
            if level > 0 {
                self.backlight.set_high();
            } else {
                self.backlight.set_low();
            }
        }
    }
}

#[cfg(feature = "esp-spi-dma")]
pub use st7789_screen_impl::St7789Screen;

#[cfg(feature = "esp-usb-serial-jtag")]
mod usb_serial_jtag_impl {
    use core::sync::atomic::{AtomicPtr, Ordering};

    use alloc::boxed::Box;
    use esp_hal::interrupt::{InterruptHandler, Priority, bind_handler};
    use esp_hal::peripherals::{Interrupt, USB_DEVICE};

    use crate::Clock;
    use crate::serial::ByteRing;

    /// The most bytes waiting for the loop: past the longest frame the link takes (`orion::RX`, 4608), so a slot
    /// install's chunk comes in one pass.
    const RX_RING: usize = 8192;

    /// What the host sent, moved out of the 64-byte OUT FIFO by the port's interrupt as each packet comes. Read
    /// only by the loop, the FIFO gave the link 64 bytes a pass: a 4 KB frame (a slot install's chunk) took 64
    /// passes, 0.74 s on the C3 and 1.6 s on the S3-3.16. A full ring leaves the bytes in the FIFO, where the USB
    /// holds the host back (it is never lost).
    ///
    /// On the heap, not in `.bss`: a RISC-V board's stack is the RAM `.bss` leaves, and the C3's is 24 KB. A 4 KB
    /// ring in `.bss` cut it to 20 KB, and a slot install's call then ran past it: a reset with no panic.
    static RX: AtomicPtr<ByteRing<RX_RING>> = AtomicPtr::new(core::ptr::null_mut());

    fn ring() -> Option<&'static ByteRing<RX_RING>> {
        // SAFETY: set once, in `UsbSerialJtag::new`, to a leaked box: valid for the program's life.
        unsafe { RX.load(Ordering::Acquire).as_ref() }
    }

    /// Moves what waits in the OUT FIFO to the ring, as far as it has room. The interrupt and the loop both call
    /// it, never at once.
    fn pump() {
        let Some(rx) = ring() else {
            return;
        };
        critical_section::with(|_| {
            let usb = USB_DEVICE::regs();
            while rx.len() < RX_RING
                && usb
                    .ep1_conf()
                    .read()
                    .serial_out_ep_data_avail()
                    .bit_is_set()
            {
                rx.push(&[usb.ep1().read().rdwr_byte().bits()]);
            }
        });
    }

    extern "C" fn usb_interrupt() {
        // Cleared first: a packet that comes while the pump runs raises it again.
        USB_DEVICE::regs()
            .int_clr()
            .write(|w| w.serial_out_recv_pkt().clear_bit_by_one());
        pump();
    }

    /// The chip's USB serial/JTAG port. What the host sends goes to a ring at the USB's pace (its interrupt);
    /// writes go straight to the 64-byte hardware IN FIFO, only what it accepts now (strictly 0 us non-blocking so
    /// USB backpressure never stalls the vision loop; `OrionLink::tx` buffers remaining bytes across ticks).
    pub struct UsbSerialJtag<C: Clock> {
        _clock: C,
    }

    impl<C: Clock> UsbSerialJtag<C> {
        /// The port, its receive interrupt bound on this core.
        pub fn new(clock: C) -> Self {
            if ring().is_none() {
                // Made in place on the heap (an 8 KB value through the stack would cost the stack it spares). A
                // ring of zeros is an empty ring: its bytes are plain bytes and its counters are 0.
                // SAFETY: every field of `ByteRing` is valid all zeros.
                let rx: &'static ByteRing<RX_RING> =
                    Box::leak(unsafe { Box::<ByteRing<RX_RING>>::new_zeroed().assume_init() });
                RX.store((rx as *const ByteRing<RX_RING>).cast_mut(), Ordering::Release);
            }
            let usb = USB_DEVICE::regs();
            usb.int_clr()
                .write(|w| w.serial_out_recv_pkt().clear_bit_by_one());
            usb.int_ena()
                .modify(|_, w| w.serial_out_recv_pkt().set_bit());
            bind_handler(
                Interrupt::USB_DEVICE,
                InterruptHandler::new(usb_interrupt, Priority::Priority1),
            );
            Self { _clock: clock }
        }

        /// Reads what the host sent, up to `buf.len()` bytes, without waiting. Pumps first, so a byte that raised
        /// no interrupt still comes.
        pub fn read(&mut self, buf: &mut [u8]) -> usize {
            pump();
            ring().map_or(0, |rx| rx.pop(buf))
        }

        /// Writes what the 64-byte hardware IN FIFO currently accepts without blocking; returns the
        /// number of bytes taken. A full 64-byte packet auto-commits in hardware; `wr_done` is only
        /// pulsed when committing a partial (`1..63 B`) packet so no spurious ZLP/stall is emitted.
        pub fn write(&mut self, bytes: &[u8]) -> usize {
            let usb = USB_DEVICE::regs();
            let free = || usb.ep1_conf().read().serial_in_ep_data_free().bit_is_set();
            let mut n = 0;
            let mut queued = false;
            while n < bytes.len() && free() {
                // SAFETY: any byte is a valid value of the FIFO's data field.
                usb.ep1().write(|w| unsafe { w.rdwr_byte().bits(bytes[n]) });
                n += 1;
                queued = true;
            }
            if queued && free() {
                usb.ep1_conf().write(|w| w.wr_done().set_bit());
            }
            n
        }
    }
}

#[cfg(feature = "esp-usb-serial-jtag")]
pub use usb_serial_jtag_impl::UsbSerialJtag;

/// The chip itself: who it is and how it restarts.
#[cfg(feature = "esp-system")]
pub mod system {
    /// The chip's factory MAC address, from its eFuses, as a number: unique to the chip.
    pub fn chip_id() -> u64 {
        esp_hal::efuse::base_mac_address()
            .as_bytes()
            .iter()
            .fold(0u64, |id, &b| (id << 8) | u64::from(b))
    }

    /// Restarts the chip.
    pub fn restart() -> ! {
        esp_hal::system::software_reset()
    }
}

/// A panic: its text (the message, where, and the backtrace's addresses) goes in a record that the restart leaves
/// in the chip's RTC fast memory, and out on the port the board prints on; then the board restarts. Orion keeps the
/// printed text as the port's `last_fault`; the next boot takes the record ([`take`], in `OrionLink::new`), says
/// it in the journal and serves it as the board's `last_panic` for that whole boot.
#[cfg(feature = "esp-panic")]
pub mod panic {
    use core::fmt::Write;
    use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

    use alloc::string::String;

    use crate::panic_record::PanicRecord;

    // SAFETY: a record is plain words and bytes; any bit pattern is a value, which `PanicRecord::take` checks.
    unsafe impl esp_hal::Persistable for PanicRecord {}

    #[esp_hal::ram(unstable(rtc_fast, persistent))]
    static mut RECORD: PanicRecord = PanicRecord::empty();

    /// What runs before the text is printed (the board's port stops its interrupt, so the text goes out alone).
    static BEFORE_TEXT: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
    static PANICKING: AtomicBool = AtomicBool::new(false);

    /// Runs `f` before a panic's text is printed.
    pub fn before_text(f: fn()) {
        BEFORE_TEXT.store(f as *mut (), Ordering::Release);
    }

    /// The text of the panic that ended the boot before, once; `None` after a power-on or a clean restart.
    pub fn take() -> Option<String> {
        // SAFETY: the record is touched by the boot's start (here, once, before the loops run) and by the
        // panic handler, which ends the boot.
        unsafe { (*core::ptr::addr_of_mut!(RECORD)).take() }
    }

    #[panic_handler]
    fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
        // A panic while the text is made (or on the other core meanwhile) restarts at once. A load and a store: the
        // C3 has no atomic swap, and two cores panicking in the same instant only print twice.
        if PANICKING.load(Ordering::Acquire) {
            super::system::restart();
        }
        PANICKING.store(true, Ordering::Release);
        let before = BEFORE_TEXT.load(Ordering::Acquire);
        if !before.is_null() {
            // SAFETY: only `before_text` stores here, and only a `fn()`.
            let f: fn() = unsafe { core::mem::transmute(before) };
            f();
        }
        // SAFETY: the one panic that got here is the record's only user from now on.
        let record = unsafe { &mut *core::ptr::addr_of_mut!(RECORD) };
        let mut w = record.writer();
        let _ = write!(w, "{info}\nbacktrace:");
        let backtrace = esp_backtrace::Backtrace::capture();
        for frame in crate::panic_record::up_to_entry(backtrace.frames(), |f| f.program_counter()) {
            let _ = write!(w, " 0x{:x}", frame.program_counter());
        }
        w.seal();
        esp_println::println!(
            "\n====================== PANIC ======================\n{}\n",
            record.text()
        );
        // esp-println waits for each write to leave the port; the wait lets the host read the last of it.
        esp_hal::delay::Delay::new().delay_millis(200);
        super::system::restart()
    }
}

/// The heaps as the journal tells them: each one's free bytes and its largest free block,
/// plus stable Rust 1.100 `core::alloc::Allocator` adapters for deterministic Internal SRAM vs
/// External PSRAM placement (`Vec<T, InternalRamAlloc>` / `Vec<T, PsramAlloc>`).
#[cfg(feature = "esp-memory")]
pub mod memory {
    use alloc::string::String;
    use core::alloc::{AllocError, Allocator, GlobalAlloc, Layout};
    use core::ptr::NonNull;

    use esp_alloc::{HEAP, MemoryCapability};

    /// Zero-sized `core::alloc::Allocator` targeting fast internal SRAM (`MemoryCapability::Internal`).
    #[derive(Clone, Copy, Debug, Default)]
    pub struct InternalRamAlloc;

    /// Zero-sized `core::alloc::Allocator` targeting external PSRAM (`MemoryCapability::External`).
    #[derive(Clone, Copy, Debug, Default)]
    pub struct PsramAlloc;

    #[inline]
    fn alloc_with_cap(cap: MemoryCapability, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(NonNull::slice_from_raw_parts(layout.dangling_ptr(), 0));
        }
        // SAFETY: `layout.size() > 0`, and `HEAP.alloc_caps` returns either null or a valid
        // `layout`-aligned pointer owned by `esp_alloc::HEAP`.
        let ptr = unsafe { HEAP.alloc_caps(cap.into(), layout) };
        let non_null = NonNull::new(ptr).ok_or(AllocError)?;
        Ok(NonNull::slice_from_raw_parts(non_null, layout.size()))
    }

    unsafe impl Allocator for InternalRamAlloc {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            alloc_with_cap(MemoryCapability::Internal, layout)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            if layout.size() != 0 {
                // SAFETY: `ptr` was allocated from `HEAP` with `layout`.
                unsafe { HEAP.dealloc(ptr.as_ptr(), layout) };
            }
        }
    }

    unsafe impl Allocator for PsramAlloc {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            alloc_with_cap(MemoryCapability::External, layout)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            if layout.size() != 0 {
                // SAFETY: `ptr` was allocated from `HEAP` with `layout`.
                unsafe { HEAP.dealloc(ptr.as_ptr(), layout) };
            }
        }
    }

    /// The largest block of `caps` memory the heap gives now: found by asking for blocks, halving the step,
    /// each one given back at once. For a journal line now and then, not for a loop.
    fn largest_block(caps: MemoryCapability, free: usize) -> usize {
        let (mut fits, mut step) = (0usize, free.next_power_of_two());
        while step >= 16 {
            let size = fits + step;
            if size <= free
                && let Ok(layout) = Layout::from_size_align(size, 4)
            {
                // SAFETY: a block asked for with `layout` is given back with the same `layout` at once.
                let block = unsafe { HEAP.alloc_caps(caps.into(), layout) };
                if !block.is_null() {
                    unsafe { HEAP.dealloc(block, layout) };
                    fits = size;
                }
            }
            step /= 2;
        }
        fits
    }

    /// `internal 11 KiB free (largest 9 KiB), psram 12288 KiB free (largest 12280 KiB)`; a board without PSRAM
    /// leaves it out.
    pub fn note() -> String {
        let mut out = String::new();
        let mut buf = core::fmt::NumBuffer::new();
        for (name, caps) in [
            ("internal", MemoryCapability::Internal),
            ("psram", MemoryCapability::External),
        ] {
            let free = HEAP.free_caps(caps.into());
            if free == 0 && matches!(caps, MemoryCapability::External) {
                continue;
            }
            if !out.is_empty() {
                out.push_str(", ");
            }
            out.push_str(name);
            out.push(' ');
            out.push_str((free / 1024).format_into(&mut buf));
            out.push_str(" KiB free (largest ");
            out.push_str((largest_block(caps, free) / 1024).format_into(&mut buf));
            out.push_str(" KiB)");
        }
        out
    }
}

#[cfg(feature = "esp-ws2812")]
mod ws2812_impl {
    use esp_hal::{
        Blocking,
        gpio::Level,
        rmt::{Channel, PulseCode, Tx},
    };
    use lemnos_driver_ws2812::{Rgbw, StripConfig, Wire, encode_pulses};

    /// Zero-alloc RMT WS2812B-0807 driver using `lemnos-driver-ws2812::encode_pulses` at 40 MHz
    /// (`25 ns/tick`: T0 = 350/850 ns, T1 = 750/450 ns).
    pub struct Ws2812Rmt<'d> {
        tx: Option<Channel<'d, Blocking, Tx>>,
        cfg: StripConfig,
        last: Option<Rgbw>,
    }

    impl<'d> Ws2812Rmt<'d> {
        pub fn new(tx: Channel<'d, Blocking, Tx>) -> Self {
            Self::with_brightness(tx, 28)
        }

        pub fn with_brightness(tx: Channel<'d, Blocking, Tx>, brightness: u8) -> Self {
            Self {
                tx: Some(tx),
                cfg: StripConfig::new(1, Wire::Rgb).with_brightness(brightness),
                last: None,
            }
        }

        pub fn set_color(&mut self, color: Rgbw) {
            if self.last == Some(color) {
                return;
            }
            let t0 = PulseCode::new(Level::High, 14, Level::Low, 34); // 350 ns H, 850 ns L
            let t1 = PulseCode::new(Level::High, 30, Level::Low, 18); // 750 ns H, 450 ns L
            let mut raw = [0u32; 25];
            let _written = encode_pulses(&self.cfg, &[color], t0.0, t1.0, &mut raw[..24]);
            debug_assert_eq!(_written, 24);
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
}

#[cfg(feature = "esp-ws2812")]
pub use ws2812_impl::Ws2812Rmt;

#[cfg(feature = "esp-ledc")]
mod pwm_backlight_impl {
    use alloc::boxed::Box;

    use esp_hal::gpio::DriveMode;
    use esp_hal::gpio::interconnect::PeripheralOutput;
    use esp_hal::ledc::channel::{self, ChannelIFace};
    use esp_hal::ledc::timer::{self, TimerIFace};
    use esp_hal::ledc::{LSGlobalClkSource, Ledc, LowSpeed};
    use esp_hal::peripherals::LEDC;
    use esp_hal::time::Rate;

    /// A screen backlight dimmed by the LEDC's PWM: low-speed timer 0 at 20 kHz (above hearing, so the panel does
    /// not whine) with 8-bit duty, channel 0. An active-low backlight takes the inverse duty.
    pub struct PwmBacklight {
        channel: channel::Channel<'static, LowSpeed>,
        active_low: bool,
    }

    impl PwmBacklight {
        /// The backlight on `pin`, off. `None` when the LEDC refuses the timer or the channel.
        pub fn new(
            ledc: LEDC<'static>,
            pin: impl PeripheralOutput<'static>,
            active_low: bool,
        ) -> Option<Self> {
            let mut ledc = Ledc::new(ledc);
            ledc.set_global_slow_clock(LSGlobalClkSource::APBClk);
            let mut timer = ledc.timer::<LowSpeed>(timer::Number::Timer0);
            timer
                .configure(timer::config::Config {
                    duty: timer::config::Duty::Duty8Bit,
                    clock_source: timer::LSClockSource::APBClk,
                    frequency: Rate::from_khz(20),
                })
                .ok()?;
            // The channel holds the timer for as long as the board runs.
            let timer: &'static timer::Timer<'static, LowSpeed> = Box::leak(Box::new(timer));
            let mut channel = ledc.channel(channel::Number::Channel0, pin);
            channel
                .configure(channel::config::Config {
                    timer,
                    duty_pct: if active_low { 100 } else { 0 },
                    drive_mode: DriveMode::PushPull,
                })
                .ok()?;
            Some(Self {
                channel,
                active_low,
            })
        }

        /// At `level` percent (0 off, 100 full).
        pub fn set(&mut self, level: u8) {
            let level = level.min(100);
            let duty = if self.active_low { 100 - level } else { level };
            let _ = self.channel.set_duty(duty);
        }
    }
}

#[cfg(feature = "esp-ledc")]
pub use pwm_backlight_impl::PwmBacklight;

#[cfg(feature = "esp-flash")]
mod flash_impl {
    use alloc::boxed::Box;
    use alloc::rc::Rc;
    use alloc::string::{String, ToString};
    use core::cell::RefCell;
    use core::sync::atomic::{AtomicBool, Ordering};

    use esp_bootloader_esp_idf::ota::OtaImageState;
    use esp_bootloader_esp_idf::ota_updater::OtaUpdater;
    use esp_bootloader_esp_idf::partitions::{
        self, AppPartitionSubType, DataPartitionSubType, PARTITION_TABLE_MAX_LEN, PartitionType,
    };
    use esp_hal::rtc_cntl::{Rtc, Rwdt, RwdtStage};
    use esp_storage::FlashStorage;

    use crate::slots::{self, Layout, Slot, SlotStore, Trial};
    use crate::stored::{SectorFlash, SettingsStore, Stored};

    /// The chip's flash, shared by the settings store and the slots (one loop uses both).
    type Shared = Rc<RefCell<FlashStorage<'static>>>;

    /// Two sectors of the chip's flash, from `base`.
    pub struct EspFlash {
        flash: Shared,
        base: u32,
    }

    impl SectorFlash for EspFlash {
        const SECTOR: u32 = FlashStorage::SECTOR_SIZE;

        fn read(&mut self, offset: u32, buf: &mut [u8]) -> bool {
            self.flash
                .borrow_mut()
                .read(self.base + offset, buf)
                .is_ok()
        }

        fn rewrite_sector(&mut self, offset: u32, bytes: &[u8]) -> bool {
            let at = self.base + offset;
            let mut flash = self.flash.borrow_mut();
            flash.erase(at, at + Self::SECTOR).is_ok() && flash.write_nor(at, bytes).is_ok()
        }
    }

    /// How long a slot on trial may go without the link's loop running before the chip resets (and the boot after
    /// goes back to the other slot): longer than any board's bring-up.
    const TRIAL_WATCHDOG_MS: u64 = 30_000;
    /// The slot running is on trial and the watchdog armed.
    static ON_TRIAL: AtomicBool = AtomicBool::new(false);

    /// The RTC watchdog. esp-hal reaches it through `Rtc`, which takes the RTC timer peripheral; the trial's step
    /// runs before the board's main hands its peripherals out and the link feeds it long after, so the peripheral is
    /// taken here. Nothing else on these boards uses the RTC timer or its watchdog.
    fn rwdt() -> Rwdt {
        // SAFETY: the RTC watchdog's registers are touched by this module alone (see above), and `Rtc` holds no
        // state of its own: it is the peripheral and the two watchdog handles.
        Rtc::new(unsafe { esp_hal::peripherals::RTC_TIMER::steal() }).rwdt
    }

    /// The trial's step at boot ([`slots::boot_step`]), with nothing but the flash and the heap: a board calls it
    /// first thing once its heap is set up (the step reads the partition table into the heap; called before, it
    /// panicked at every boot, dev.1158), after `esp_hal::init` (which turns every watchdog off) and before any
    /// driver. A slot booting on trial for the first time is put on trial with the RTC watchdog armed, which the
    /// link's loop feeds; a slot that boots still on trial was never confirmed (it panicked, hung, or was reset
    /// first), so it is marked failed and the chip restarts in the slot before. What runs before this (the
    /// bootloader, `esp_hal::init` and the heap's setup) is the window a failed image is not caught in
    /// (boards/README.md). An image without A/B slots passes straight through.
    pub fn boot(flash: FlashStorage<'static>) -> FlashStorage<'static> {
        let shared: Shared = Rc::new(RefCell::new(flash));
        let step = slots::boot_step(&mut EspSlots {
            flash: shared.clone(),
        });
        if let slots::AtBoot::Back(_) = step {
            esp_hal::system::software_reset();
        }
        match Rc::try_unwrap(shared) {
            Ok(flash) => flash.into_inner(),
            Err(_) => unreachable!("the boot step let go of the flash"),
        }
    }

    /// Arms the trial's watchdog: the RTC watchdog, which survives a panic's reset and which `esp_hal::init` does
    /// not leave running.
    fn arm_trial_watchdog() {
        let mut watchdog = rwdt();
        watchdog.set_timeout(
            RwdtStage::Stage0,
            esp_hal::time::Duration::from_millis(TRIAL_WATCHDOG_MS),
        );
        watchdog.enable();
        ON_TRIAL.store(true, Ordering::Relaxed);
    }

    /// The link's loop ran: a slot on trial is not hung.
    pub fn feed_trial_watchdog() {
        if ON_TRIAL.load(Ordering::Relaxed) {
            rwdt().feed();
        }
    }

    /// The board's flash as its link keeps it: the settings store, in the first two sectors of the image's `nvs`
    /// data partition (nothing else on the board uses it), `None` when the partition table has no `nvs` of two
    /// sectors or more; and the slots, which say themselves when the image has none. `flash` is the chip's flash
    /// as [`boot`] gave it back, made to park the other core during a write on a dual-core chip
    /// (`FlashStorage::multicore_auto_park`). The board gives both to its Orion link ([`crate::OrionLink::new`],
    /// [`crate::OrionLink::keep_slots_in`]).
    pub fn board_flash(
        flash: FlashStorage<'static>,
    ) -> (Option<Box<dyn SettingsStore>>, Box<dyn SlotStore>) {
        let flash: Shared = Rc::new(RefCell::new(flash));
        let settings = {
            let mut guard = flash.borrow_mut();
            let mut table = [0u8; PARTITION_TABLE_MAX_LEN];
            partitions::read_partition_table(&mut guard, &mut table)
                .ok()
                .and_then(|pt| {
                    pt.find_partition(PartitionType::Data(DataPartitionSubType::Nvs))
                        .ok()?
                })
                .filter(|nvs| nvs.len() >= 2 * FlashStorage::SECTOR_SIZE)
                .map(|nvs| nvs.offset())
        }
        .map(|base| {
            Box::new(Stored::new(EspFlash {
                flash: flash.clone(),
                base,
            })) as Box<dyn SettingsStore>
        });
        (settings, Box::new(EspSlots { flash }))
    }

    /// The image's `ota_0` and `ota_1`, and its `otadata`.
    struct EspSlots {
        flash: Shared,
    }

    const SUBTYPES: [AppPartitionSubType; 2] =
        [AppPartitionSubType::Ota0, AppPartitionSubType::Ota1];

    impl EspSlots {
        /// Runs `f` on the image's `otadata`; `false` when it has none or a write failed.
        fn with_ota(
            &mut self,
            f: impl FnOnce(&mut OtaUpdater<'_, 'static>) -> Result<(), partitions::Error>,
        ) -> bool {
            let mut flash = self.flash.borrow_mut();
            let mut table = [0u8; PARTITION_TABLE_MAX_LEN];
            OtaUpdater::new(&mut flash, &mut table)
                .and_then(|mut ota| f(&mut ota))
                .is_ok()
        }

        fn select(&mut self, slot: usize, state: OtaImageState) -> bool {
            self.with_ota(|ota| {
                ota.ota_data()?.set_current_app_partition(SUBTYPES[slot])?;
                ota.set_current_ota_state(state)
            })
        }
    }

    impl SlotStore for EspSlots {
        fn layout(&mut self) -> Result<Layout, String> {
            const NONE: &str = "this image has no A/B slots (its partition table has no otadata and two OTA app partitions): flash an A/B image over USB, through Atlas";
            let mut flash = self.flash.borrow_mut();
            let mut region = [0u8; slots::TABLE_MAX];
            if flash.read(slots::TABLE_OFFSET, &mut region).is_err() {
                return Err("the partition table could not be read".to_string());
            }
            let mut table = [0u8; PARTITION_TABLE_MAX_LEN];
            let (selected, trial) = {
                let mut ota =
                    OtaUpdater::new(&mut flash, &mut table).map_err(|_| NONE.to_string())?;
                let selected = match ota.selected_partition() {
                    Ok(AppPartitionSubType::Ota1) => 1,
                    _ => 0,
                };
                let trial = match ota.current_ota_state() {
                    Ok(OtaImageState::New) => Trial::Waiting,
                    Ok(OtaImageState::PendingVerify) => Trial::OnTrial,
                    _ => Trial::Kept,
                };
                (selected, trial)
            };
            let pt = partitions::read_partition_table(&mut flash, &mut table)
                .map_err(|_| NONE.to_string())?;
            let mut found = [Slot { offset: 0, len: 0 }; 2];
            for (i, subtype) in SUBTYPES.iter().enumerate() {
                let part = pt
                    .find_partition(PartitionType::App(*subtype))
                    .ok()
                    .flatten()
                    .ok_or(NONE)?;
                found[i] = Slot {
                    offset: part.offset(),
                    len: part.len(),
                };
            }
            let running = pt
                .booted_partition()
                .ok()
                .flatten()
                .and_then(|booted| found.iter().position(|s| s.offset == booted.offset()))
                .unwrap_or(selected);
            let mut head = [0u8; 14];
            let _ = flash.read(found[running].offset, &mut head);
            Ok(Layout {
                table: region.to_vec(),
                slots: found,
                running,
                selected,
                trial,
                chip_id: u16::from_le_bytes([head[12], head[13]]),
            })
        }

        fn read(&mut self, at: u32, buf: &mut [u8]) -> bool {
            self.flash.borrow_mut().read(at, buf).is_ok()
        }

        fn rewrite_sector(&mut self, at: u32, bytes: &[u8]) -> bool {
            let mut flash = self.flash.borrow_mut();
            flash.erase(at, at + slots::SECTOR).is_ok()
                && (bytes.is_empty() || flash.write_nor(at, bytes).is_ok())
        }

        fn boot_on_trial(&mut self, slot: usize) -> bool {
            self.select(slot, OtaImageState::New)
        }

        fn boot_kept(&mut self, slot: usize) -> bool {
            self.select(slot, OtaImageState::Valid)
        }

        fn confirm(&mut self) -> bool {
            let kept = self.with_ota(|ota| ota.set_current_ota_state(OtaImageState::Valid));
            // The flag is set and cleared on the link's core only, so a load and a store do (the C3 has no swap).
            if kept && ON_TRIAL.load(Ordering::Relaxed) {
                ON_TRIAL.store(false, Ordering::Relaxed);
                rwdt().disable();
            }
            kept
        }

        fn fail_selected(&mut self) -> bool {
            self.with_ota(|ota| ota.set_current_ota_state(OtaImageState::Invalid))
        }

        fn start_trial(&mut self) -> bool {
            let started =
                self.with_ota(|ota| ota.set_current_ota_state(OtaImageState::PendingVerify));
            if started {
                arm_trial_watchdog();
            }
            started
        }
    }
}

#[cfg(feature = "esp-flash")]
pub use esp_storage::FlashStorage;
#[cfg(feature = "esp-flash")]
pub use flash_impl::{EspFlash, board_flash, boot, feed_trial_watchdog};

#[cfg(feature = "st7789-tuning")]
mod st7789_tuning_impl {
    use lemnos_contract_display::Result as LemnosResult;
    use lemnos_driver_st7789::St7789;
    use lemnos_hal::CommandBus;

    /// Applies Waveshare's ST7789V3 1.47" glass-specific porch, VCOM, power, and gamma registers
    /// on top of Lemnos's generic ST7789 init sequence.
    ///
    /// Source: `waveshareteam/esp32-c5-lcd-1.47` ->
    /// `libraries/GFX_Library_for_Arduino/src/display/Arduino_ST7789.h`.
    pub fn apply_waveshare_glass_tuning<B: CommandBus>(
        display: &mut St7789<B>,
    ) -> LemnosResult<()> {
        display.write_command(0xB0, &[0x00, 0xF0])?; // RAMCTRL: MSB first
        display.write_command(0xB2, &[0x0C, 0x0C, 0x00, 0x33, 0x33])?; // PORCTRL
        display.write_command(0xB7, &[0x35])?; // GCTRL
        display.write_command(0xBB, &[0x19])?; // VCOMS
        display.write_command(0xC0, &[0x2C])?; // LCMCTRL
        display.write_command(0xC2, &[0x01])?; // VDVVRHEN
        display.write_command(0xC3, &[0x12])?; // VRHS
        display.write_command(0xC4, &[0x20])?; // VDVS
        display.write_command(0xC6, &[0x0F])?; // FRCTRL2
        display.write_command(0xD0, &[0xA4, 0xA1])?; // PWCTRL1
        display.write_command(
            0xE0, // PVGAMCTRL
            &[
                0xF0, 0x09, 0x13, 0x12, 0x12, 0x2B, 0x3C, 0x44, 0x4B, 0x1B, 0x18, 0x17, 0x1D, 0x21,
            ],
        )?;
        display.write_command(
            0xE1, // NVGAMCTRL
            &[
                0xF0, 0x09, 0x13, 0x0C, 0x0D, 0x27, 0x3B, 0x44, 0x4D, 0x0B, 0x17, 0x17, 0x1D, 0x21,
            ],
        )?;
        Ok(())
    }
}

#[cfg(feature = "st7789-tuning")]
pub use st7789_tuning_impl::apply_waveshare_glass_tuning;
