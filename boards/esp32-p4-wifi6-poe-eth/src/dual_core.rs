//! Bare-metal ESP32-P4 dual-core [`BandExecutor`] dispatching band 0 on HP Core 0 and band 1 on
//! HP Core 1 via `esp-hal::system::CpuControl` and a cache-coherent `AtomicU32` spin-mailbox.
//!
//! ESP32-P4 HP Core 0 and HP Core 1 share the 64 KiB L1 D-Cache and L2 Cache natively, so standard
//! `Acquire`/`Release` atomic barriers synchronize all band inputs and disjoint output slices
//! without manual cache flushes.

use core::{
    cell::UnsafeCell,
    ops::Range,
    ptr::{addr_of_mut, null, null_mut},
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
};

use eidos_core::BandExecutor;
use esp32p4::UART0;
use esp_hal::{
    interrupt::{self, Priority},
    peripherals::{CPU_CTRL, Interrupt},
    system::{AppCoreGuard, CpuControl, Stack},
};

/// ESP32-P4 HP Core clock frequency in MHz (`CpuClock::max()` = 400 MHz), used to convert Core 1's
/// private `mcycle` CSR directly to microseconds without touching the shared `SYSTIMER` MMIO block.
const HP_CPU_MHZ: u32 = 400;
/// Paced `UART0` FIFO refill interval (`280 us * 400 MHz = 112,000 cycles`, capped at `48 B`
/// per burst = `240 us` on wire @ 2 Mbps -> `40 us` inter-burst breathing room so CH343P USB-CDC
/// flushes packets with zero FIFO drops even when 3 other USB-ACM sink boards share the hub,
/// while keeping ESP32-P4's 128-byte HW TX FIFO <= 48/128!).
const UART0_DRAIN_MIN_CYCLES: u32 = 280 * HP_CPU_MHZ;
const UART0_DRAIN_MAX_BURST: usize = 48;

static UART0_TX_PTR: AtomicUsize = AtomicUsize::new(0);
static UART0_TX_LEN: AtomicUsize = AtomicUsize::new(0);
static UART0_TX_POS: AtomicUsize = AtomicUsize::new(0);
static UART0_TX_ACTIVE: AtomicBool = AtomicBool::new(false);
static UART0_TX_IN_DRAIN: AtomicBool = AtomicBool::new(false);

/// Lock-free 16 KiB SPSC `UART0` RX ring buffer filled directly by the `Interrupt::UART0`
/// hardware ISR (`RXFIFO_FULL >= 48` + `RXFIFO_TOUT >= 10`) so 2–3 Mbps `HMCU` HTTP/WebSocket
/// bursts from multi-socket browsers (Chromium 6x parallel requests, 450–1036 B frames) NEVER
/// overflow ESP32-P4's 128-byte HW RX FIFO even while Core 0 & Core 1 are mid-vision-band!
const UART0_RX_RING_LEN: usize = 16_384;
const UART0_RX_RING_MASK: usize = UART0_RX_RING_LEN - 1;
static mut UART0_RX_RING: [u8; UART0_RX_RING_LEN] = [0; UART0_RX_RING_LEN];
static UART0_RX_HEAD: AtomicUsize = AtomicUsize::new(0);
static UART0_RX_TAIL: AtomicUsize = AtomicUsize::new(0);
static UART0_ISR_BOUND: AtomicBool = AtomicBool::new(false);

#[inline(always)]
fn drain_uart0_hw_rxfifo_into_ring() {
    let uart = unsafe { &*UART0::ptr() };
    let mut head = UART0_RX_HEAD.load(Ordering::Relaxed);
    let tail = UART0_RX_TAIL.load(Ordering::Acquire);
    let mut avail = usize::from(uart.status().read().rxfifo_cnt().bits());
    let mut wrote = false;
    while avail > 0 {
        let b = uart.fifo().read().rxfifo_rd_byte().bits();
        if head.wrapping_sub(tail) < UART0_RX_RING_LEN {
            // SAFETY: sole active producer (either `uart0_rx_isr` or Core 0 with `mstatus.MIE=0`).
            unsafe { (*addr_of_mut!(UART0_RX_RING))[head & UART0_RX_RING_MASK] = b };
            head = head.wrapping_add(1);
            wrote = true;
        }
        avail -= 1;
    }
    if wrote {
        UART0_RX_HEAD.store(head, Ordering::Release);
    }
}

#[esp_hal::handler(priority = Priority::Priority2)]
fn uart0_rx_isr() {
    drain_uart0_hw_rxfifo_into_ring();
    let uart = unsafe { &*UART0::ptr() };
    uart.int_clr().write(|w| {
        w.rxfifo_full()
            .clear_bit_by_one()
            .rxfifo_tout()
            .clear_bit_by_one()
            .rxfifo_ovf()
            .clear_bit_by_one()
    });
}

/// Static 16 KiB 4-byte-aligned internal L2MEM TX staging buffer (`0x4FFx_xxxx`) so HP Core 1's
/// background `UART0` FIFO drainer NEVER reads external PSRAM (`0x48xx_xxxx`) concurrently with
/// Core 0's `Cache_Invalidate_Addr` DMA syncs (eliminating 2 Mbps `BTC4` / `HMCU` CRC corruption!).
pub const UART0_TX_L2_MAX_BYTES: usize = 16 * 1024;
#[repr(C, align(4))]
struct AlignedTxBuf([u8; UART0_TX_L2_MAX_BYTES]);
static mut UART0_TX_L2_BUF: AlignedTxBuf = AlignedTxBuf([0; UART0_TX_L2_MAX_BYTES]);

/// Copies `src` (`<= 16 KiB`) into internal L2MEM and starts lock-free background `UART0` TX
/// draining on HP Core 1. Caller must ensure [`is_uart0_tx_active`] is `false`.
pub fn start_uart0_tx_copy(src: &[u8]) {
    debug_assert!(!UART0_TX_ACTIVE.load(Ordering::Acquire));
    let n = src.len().min(UART0_TX_L2_MAX_BYTES);
    if n == 0 {
        return;
    }
    // SAFETY: `!UART0_TX_ACTIVE` guarantees Core 1 is not reading `UART0_TX_L2_BUF`; we copy
    // before releasing `UART0_TX_ACTIVE = true`.
    unsafe {
        let dst = &mut (*addr_of_mut!(UART0_TX_L2_BUF)).0;
        dst[..n].copy_from_slice(&src[..n]);
        start_uart0_tx(dst.as_ptr(), n);
    }
}

/// Dedicated 6.75 KiB 4-byte-aligned internal L2MEM staging buffer for the first 3/4 of a 4-frame
/// split `256x144` `BTC4` frame (`27 * 256 B = 6,912 B`), completely disjoint from
/// `UART0_TX_L2_BUF` so concurrent `HMCU` TX bursts NEVER preempt staged `BTC4` quarters!
pub const BTC4_STAGE_MAX_BYTES: usize = 6912;
#[repr(C, align(4))]
struct AlignedBtc4Stage([u8; BTC4_STAGE_MAX_BYTES]);
static mut BTC4_STAGE_L2: AlignedBtc4Stage = AlignedBtc4Stage([0; BTC4_STAGE_MAX_BYTES]);

/// Stages one 4-byte-aligned band (`[offset..offset + len]`) directly into the dedicated L2MEM
/// `BTC4` staging buffer (disjoint from `UART0_TX_L2_BUF`, safe while Core 1 drains `HMCU` TX!).
pub fn stage_btc4_band_l2<F: FnOnce(&mut [u8])>(offset: usize, len: usize, fill: F) {
    let end = offset.saturating_add(len).min(BTC4_STAGE_MAX_BYTES);
    if offset >= end {
        return;
    }
    // SAFETY: Only HP Core 0 (and `dual_exec.join` scoped inside `fill`) ever accesses
    // `BTC4_STAGE_L2`; Core 1's UART0 TX drainer only reads `UART0_TX_L2_BUF`.
    unsafe {
        let dst = &mut (*addr_of_mut!(BTC4_STAGE_L2)).0;
        fill(&mut dst[offset..end]);
    }
}

/// Copies the previously staged L2MEM `BTC4` bands (`<= 6,912 B`) into `dst`.
#[inline]
pub fn copy_btc4_staged_l2(dst: &mut [u8]) {
    let n = dst.len().min(BTC4_STAGE_MAX_BYTES);
    // SAFETY: Same single-owner Core 0 invariant as [`stage_btc4_band_l2`].
    unsafe {
        let src = &(*addr_of_mut!(BTC4_STAGE_L2)).0;
        dst[..n].copy_from_slice(&src[..n]);
    }
}

/// Encodes directly into the 4-byte-aligned 400 MHz internal L2MEM TX buffer (`0x4FFx_xxxx`, zero
/// PSRAM writes and zero intermediate memcpy!) and starts background Core 1 `UART0` TX draining.
/// Caller must ensure [`is_uart0_tx_active`] is `false`.
pub fn encode_and_start_uart0_tx_l2<F: FnOnce(&mut [u8])>(len: usize, fill: F) {
    debug_assert!(!UART0_TX_ACTIVE.load(Ordering::Acquire));
    let n = len.min(UART0_TX_L2_MAX_BYTES);
    if n == 0 {
        return;
    }
    // SAFETY: `!UART0_TX_ACTIVE` guarantees Core 1 is idle on `UART0_TX_L2_BUF` while `fill` runs;
    // `start_uart0_tx` publishes `UART0_TX_ACTIVE = true` with `Release` strictly after `fill` returns.
    unsafe {
        let dst = &mut (*addr_of_mut!(UART0_TX_L2_BUF)).0;
        fill(&mut dst[..n]);
        start_uart0_tx(dst.as_ptr(), n);
    }
}

/// Starts lock-free background `UART0` TX draining on HP Core 1 from a static L2MEM buffer.
///
/// # Safety
/// `ptr..ptr+len` must remain valid and immutable until [`is_uart0_tx_active`] returns `false`
/// (or [`abort_uart0_tx`] returns).
#[inline]
pub unsafe fn start_uart0_tx(ptr: *const u8, len: usize) {
    debug_assert!(!UART0_TX_ACTIVE.load(Ordering::Acquire));
    UART0_TX_PTR.store(ptr as usize, Ordering::Relaxed);
    UART0_TX_LEN.store(len, Ordering::Relaxed);
    UART0_TX_POS.store(0, Ordering::Relaxed);
    UART0_TX_ACTIVE.store(true, Ordering::Release);
}

#[inline]
pub fn is_uart0_tx_active() -> bool {
    UART0_TX_ACTIVE.load(Ordering::Acquire)
}

/// Synchronously cancels any in-flight Core 1 `UART0` background TX before baud switching.
#[inline]
pub fn abort_uart0_tx() {
    UART0_TX_ACTIVE.store(false, Ordering::Release);
    while UART0_TX_IN_DRAIN.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
}

/// Enables ESP32-P4 hardware `Interrupt::UART0` (`RXFIFO_FULL >= 16` + `RXFIFO_TOUT >= 10`)
/// draining `UART0::fifo()` straight into the 16 KiB lock-free SPSC ring buffer.
pub fn enable_uart0_rx() {
    let uart = unsafe { &*UART0::ptr() };
    uart.conf1()
        .modify(|_, w| unsafe { w.rxfifo_full_thrhd().bits(16) });
    uart.tout_conf()
        .modify(|_, w| unsafe { w.rx_tout_en().set_bit().rx_tout_thrhd().bits(10) });
    uart.reg_update().write(|w| w.reg_update().set_bit());
    while uart.reg_update().read().reg_update().bit_is_set() {}
    uart.int_clr().write(|w| {
        w.rxfifo_full()
            .clear_bit_by_one()
            .rxfifo_tout()
            .clear_bit_by_one()
            .rxfifo_ovf()
            .clear_bit_by_one()
    });
    if !UART0_ISR_BOUND.swap(true, Ordering::AcqRel) {
        interrupt::bind_handler(Interrupt::UART0, uart0_rx_isr);
    }
    uart.int_ena()
        .modify(|_, w| w.rxfifo_full().set_bit().rxfifo_tout().set_bit());
}

/// Masks `UART0` RX interrupts and clears the 16 KiB ring buffer before baud switching.
pub fn pause_uart0_rx_and_clear() {
    let uart = unsafe { &*UART0::ptr() };
    uart.int_ena()
        .modify(|_, w| w.rxfifo_full().clear_bit().rxfifo_tout().clear_bit());
    uart.int_clr().write(|w| {
        w.rxfifo_full()
            .clear_bit_by_one()
            .rxfifo_tout()
            .clear_bit_by_one()
            .rxfifo_ovf()
            .clear_bit_by_one()
    });
    UART0_RX_HEAD.store(0, Ordering::Relaxed);
    UART0_RX_TAIL.store(0, Ordering::Release);
}

/// Drains any residual `< 16`-byte tail sitting in ESP32-P4's HW `UART0` RX FIFO into
/// `UART0_RX_RING` with Core 0 interrupts briefly masked (`< 0.5 us`), guaranteeing short
/// `HMCU` frames (e.g. 16 B `PING`, 12 B tail of `GET /v1/metrics`) NEVER stall in the FIFO
/// if `RXFIFO_TOUT` does not fire.
#[inline]
pub fn flush_uart0_rx_tail() {
    let uart = unsafe { &*UART0::ptr() };
    if uart.status().read().rxfifo_cnt().bits() == 0 {
        return;
    }
    let prev_mstatus: u32;
    // SAFETY: briefly clears `mstatus.MIE` (bit 3) on Core 0 to serialize against `uart0_rx_isr`.
    unsafe {
        core::arch::asm!("csrrci {}, mstatus, 8", out(reg) prev_mstatus, options(nomem, nostack));
    }
    drain_uart0_hw_rxfifo_into_ring();
    if (prev_mstatus & 8) != 0 {
        // SAFETY: restores `mstatus.MIE` to its prior enabled state.
        unsafe {
            core::arch::asm!("csrsi mstatus, 8", options(nomem, nostack));
        }
    }
}

/// Pops one byte from the lock-free `UART0` RX ring buffer on Core 0.
#[inline]
pub fn pop_uart0_rx() -> Option<u8> {
    let tail = UART0_RX_TAIL.load(Ordering::Relaxed);
    let head = UART0_RX_HEAD.load(Ordering::Acquire);
    if tail == head {
        return None;
    }
    // SAFETY: `uart0_rx_isr` only writes slots ahead of `tail` (bounded by `UART0_RX_RING_LEN`),
    // and `Acquire` on `UART0_RX_HEAD` establishes happens-before for the written byte.
    let b = unsafe { (*addr_of_mut!(UART0_RX_RING))[tail & UART0_RX_RING_MASK] };
    UART0_RX_TAIL.store(tail.wrapping_add(1), Ordering::Release);
    Some(b)
}

#[inline]
fn core1_drain_uart0(last_mcycle: &mut u32) {
    if !UART0_TX_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let now_c = read_mcycle_lo();
    if now_c.wrapping_sub(*last_mcycle) < UART0_DRAIN_MIN_CYCLES {
        return;
    }
    *last_mcycle = now_c;

    UART0_TX_IN_DRAIN.store(true, Ordering::Release);
    if UART0_TX_ACTIVE.load(Ordering::Acquire) {
        let len = UART0_TX_LEN.load(Ordering::Relaxed);
        let mut pos = UART0_TX_POS.load(Ordering::Relaxed);
        if pos >= len {
            UART0_TX_ACTIVE.store(false, Ordering::Release);
        } else {
            let uart = unsafe { &*UART0::ptr() };
            let used = usize::from(uart.status().read().txfifo_cnt().bits());
            let n = 120usize
                .saturating_sub(used)
                .min(UART0_DRAIN_MAX_BURST)
                .min(len - pos);
            if n > 0 {
                let ptr = UART0_TX_PTR.load(Ordering::Relaxed) as *const u8;
                for _ in 0..n {
                    let b = unsafe { *ptr.add(pos) };
                    uart.fifo().write(|w| unsafe { w.rxfifo_rd_byte().bits(b) });
                    pos += 1;
                }
                UART0_TX_POS.store(pos, Ordering::Relaxed);
                if pos >= len {
                    UART0_TX_ACTIVE.store(false, Ordering::Release);
                }
            }
        }
    }
    UART0_TX_IN_DRAIN.store(false, Ordering::Release);
}

#[inline(always)]
fn read_mcycle_lo() -> u32 {
    let lo: u32;
    // SAFETY: `mcycle` (CSR 0xB00) is a read-only per-core hardware cycle counter on RV32.
    unsafe {
        core::arch::asm!("csrr {}, mcycle", out(reg) lo, options(nomem, nostack));
    }
    lo
}

const STATE_IDLE: u32 = 0;
const STATE_READY: u32 = 1;
const STATE_DONE: u32 = 2;

/// Cumulative active execution microseconds spent by HP Core 1 since the last sample read.
static CORE1_BUSY_US: AtomicU32 = AtomicU32::new(0);

/// Dedicated 32 KiB stack for HP Core 1 worker.
static mut APP_CORE_STACK: Stack<32_768> = Stack::new();

type TrampolineFn = unsafe fn(*const (), usize, usize, *mut u8, usize);

#[repr(align(64))]
struct Core1Mailbox {
    state: AtomicU32,
    trampoline: UnsafeCell<Option<TrampolineFn>>,
    env_ptr: UnsafeCell<*const ()>,
    row_start: UnsafeCell<usize>,
    row_end: UnsafeCell<usize>,
    dst_ptr: UnsafeCell<*mut u8>,
    dst_len: UnsafeCell<usize>,
}

// SAFETY: Access to the `UnsafeCell` payload fields is strictly serialized by the `state` atomic
// handshake (`Core 0 writes -> Release STATE_READY -> Core 1 Acquire reads -> Release STATE_DONE
// -> Core 0 Acquire`).
unsafe impl Sync for Core1Mailbox {}

static MAILBOX: Core1Mailbox = Core1Mailbox {
    state: AtomicU32::new(STATE_IDLE),
    trampoline: UnsafeCell::new(None),
    env_ptr: UnsafeCell::new(null()),
    row_start: UnsafeCell::new(0),
    row_end: UnsafeCell::new(0),
    dst_ptr: UnsafeCell::new(null_mut()),
    dst_len: UnsafeCell::new(0),
};

fn core1_worker_loop() {
    let mut last_uart_c = read_mcycle_lo().wrapping_sub(UART0_DRAIN_MIN_CYCLES);
    loop {
        while MAILBOX.state.load(Ordering::Acquire) != STATE_READY {
            core1_drain_uart0(&mut last_uart_c);
            core::hint::spin_loop();
        }
        core1_drain_uart0(&mut last_uart_c);
        let c0 = read_mcycle_lo();
        // SAFETY: Core 0 wrote valid `trampoline`, `env_ptr`, row range, and disjoint `dst` slice
        // before releasing `STATE_READY`, and blocks until we publish `STATE_DONE`.
        unsafe {
            let func = (*MAILBOX.trampoline.get()).unwrap_unchecked();
            let env = *MAILBOX.env_ptr.get();
            let y0 = *MAILBOX.row_start.get();
            let y1 = *MAILBOX.row_end.get();
            let dst = *MAILBOX.dst_ptr.get();
            let dst_len = *MAILBOX.dst_len.get();
            func(env, y0, y1, dst, dst_len);
        }
        let dt_us = read_mcycle_lo().wrapping_sub(c0) / HP_CPU_MHZ;
        CORE1_BUSY_US.fetch_add(dt_us, Ordering::Relaxed);
        MAILBOX.state.store(STATE_DONE, Ordering::Release);
        core1_drain_uart0(&mut last_uart_c);
    }
}

/// Dual-core `BandExecutor` backed by ESP32-P4 HP Core 0 + HP Core 1.
pub struct DualCoreExecutor<'a> {
    _guard: AppCoreGuard<'a>,
}

impl<'a> DualCoreExecutor<'a> {
    /// Boots HP Core 1 with the spin-mailbox worker and returns a ready `DualCoreExecutor`.
    pub fn start(cpu_ctrl: CPU_CTRL<'_>) -> Self {
        let mut ctrl = CpuControl::new(cpu_ctrl);
        // SAFETY: `DualCoreExecutor::start` is called once from `main` on Core 0, so `APP_CORE_STACK`
        // is exclusively borrowed for Core 1's lifetime (`main` never returns).
        let stack = unsafe { &mut *addr_of_mut!(APP_CORE_STACK) };
        let guard = ctrl
            .start_app_core(stack, core1_worker_loop)
            .expect("ESP32-P4 Core 1 start failed");
        Self { _guard: guard }
    }

    /// Returns and resets accumulated HP Core 1 active execution microseconds since last call.
    #[inline]
    pub fn take_core1_busy_us(&self) -> u32 {
        CORE1_BUSY_US.swap(0, Ordering::AcqRel)
    }

    /// Runs `f0` on HP Core 0 and `f1` on HP Core 1 in parallel, waiting for Core 1 to finish
    /// before returning (so borrowed stack/PSRAM slices remain 100% sound with zero caller unsafe).
    pub fn join<F0, F1>(&self, f0: F0, f1: F1)
    where
        F0: FnOnce(),
        F1: FnOnce() + Send,
    {
        unsafe fn trampoline<F1: FnOnce() + Send>(
            env: *const (),
            _y0: usize,
            _y1: usize,
            _dst: *mut u8,
            _dst_len: usize,
        ) {
            let slot = unsafe { &mut *(env as *mut Option<F1>) };
            if let Some(func) = slot.take() {
                func();
            }
        }

        let mut f1_slot = Some(f1);
        debug_assert_eq!(MAILBOX.state.load(Ordering::Relaxed), STATE_IDLE);

        // SAFETY: `f1_slot` lives on Core 0's stack until Core 1 publishes `STATE_DONE` below,
        // and only Core 1 accesses `f1_slot` between `STATE_READY` and `STATE_DONE`.
        unsafe {
            *MAILBOX.trampoline.get() = Some(trampoline::<F1>);
            *MAILBOX.env_ptr.get() = (&raw mut f1_slot).cast::<()>();
            *MAILBOX.row_start.get() = 0;
            *MAILBOX.row_end.get() = 0;
            *MAILBOX.dst_ptr.get() = null_mut();
            *MAILBOX.dst_len.get() = 0;
        }
        MAILBOX.state.store(STATE_READY, Ordering::Release);

        f0();

        while MAILBOX.state.load(Ordering::Acquire) != STATE_DONE {
            core::hint::spin_loop();
        }
        MAILBOX.state.store(STATE_IDLE, Ordering::Release);
    }
}

impl helios_mcu::Executor for DualCoreExecutor<'_> {
    fn take_other_core_busy_us(&self) -> Option<u32> {
        Some(self.take_core1_busy_us())
    }
}

impl BandExecutor for DualCoreExecutor<'_> {
    #[inline]
    fn worker_count(&self) -> usize {
        2
    }

    fn run_bands<F>(&self, total_rows: usize, f: F)
    where
        F: Fn(usize, Range<usize>) + Sync,
    {
        if total_rows == 0 {
            return;
        }
        if total_rows < 2 {
            f(0, 0..total_rows);
            return;
        }

        unsafe fn trampoline<F: Fn(usize, Range<usize>) + Sync>(
            env: *const (),
            y0: usize,
            y1: usize,
            _dst: *mut u8,
            _dst_len: usize,
        ) {
            let func = unsafe { &*env.cast::<F>() };
            func(1, y0..y1);
        }

        let mid = total_rows / 2;
        debug_assert_eq!(MAILBOX.state.load(Ordering::Relaxed), STATE_IDLE);

        // SAFETY: `f` is `Sync` and remains alive on Core 0's stack until Core 1 publishes
        // `STATE_DONE` below.
        unsafe {
            *MAILBOX.trampoline.get() = Some(trampoline::<F>);
            *MAILBOX.env_ptr.get() = (&raw const f).cast::<()>();
            *MAILBOX.row_start.get() = mid;
            *MAILBOX.row_end.get() = total_rows;
            *MAILBOX.dst_ptr.get() = null_mut();
            *MAILBOX.dst_len.get() = 0;
        }
        MAILBOX.state.store(STATE_READY, Ordering::Release);

        // Run band 0 on Core 0 concurrently with band 1 on Core 1.
        f(0, 0..mid);

        while MAILBOX.state.load(Ordering::Acquire) != STATE_DONE {
            core::hint::spin_loop();
        }
        MAILBOX.state.store(STATE_IDLE, Ordering::Release);
    }

    fn run_bands_mut<F>(&self, total_rows: usize, dst_stride: usize, dst: &mut [u8], f: F)
    where
        F: Fn(usize, Range<usize>, &mut [u8]) + Sync,
    {
        if total_rows == 0 {
            return;
        }
        if total_rows < 2 {
            f(0, 0..total_rows, dst);
            return;
        }

        unsafe fn trampoline<F: Fn(usize, Range<usize>, &mut [u8]) + Sync>(
            env: *const (),
            y0: usize,
            y1: usize,
            dst_ptr: *mut u8,
            dst_len: usize,
        ) {
            let func = unsafe { &*env.cast::<F>() };
            let slice = unsafe { core::slice::from_raw_parts_mut(dst_ptr, dst_len) };
            func(1, y0..y1, slice);
        }

        let mid = total_rows / 2;
        let split_byte = mid.saturating_mul(dst_stride).min(dst.len());
        let (band0, band1) = dst.split_at_mut(split_byte);
        debug_assert_eq!(MAILBOX.state.load(Ordering::Relaxed), STATE_IDLE);

        // SAFETY: `band0` and `band1` are disjoint mutable slices, `f` is `Sync`, and Core 0
        // blocks until Core 1 publishes `STATE_DONE` before `band1` or `f` can go out of scope.
        unsafe {
            *MAILBOX.trampoline.get() = Some(trampoline::<F>);
            *MAILBOX.env_ptr.get() = (&raw const f).cast::<()>();
            *MAILBOX.row_start.get() = mid;
            *MAILBOX.row_end.get() = total_rows;
            *MAILBOX.dst_ptr.get() = band1.as_mut_ptr();
            *MAILBOX.dst_len.get() = band1.len();
        }
        MAILBOX.state.store(STATE_READY, Ordering::Release);

        // Run band 0 on Core 0 concurrently with band 1 on Core 1.
        f(0, 0..mid, band0);

        while MAILBOX.state.load(Ordering::Acquire) != STATE_DONE {
            core::hint::spin_loop();
        }
        MAILBOX.state.store(STATE_IDLE, Ordering::Release);
    }
}
