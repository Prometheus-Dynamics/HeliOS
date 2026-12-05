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
    sync::atomic::{AtomicU32, Ordering},
};

use eidos_core::BandExecutor;
use esp_hal::{
    peripherals::CPU_CTRL,
    system::{AppCoreGuard, CpuControl, Stack},
};

/// ESP32-P4 HP Core clock frequency in MHz (`CpuClock::max()` = 400 MHz), used to convert Core 1's
/// private `mcycle` CSR directly to microseconds without touching the shared `SYSTIMER` MMIO block.
const HP_CPU_MHZ: u32 = 400;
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
    loop {
        while MAILBOX.state.load(Ordering::Acquire) != STATE_READY {
            core::hint::spin_loop();
        }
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
    #[cfg(feature = "hires-probe")]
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
