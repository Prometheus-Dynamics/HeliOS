//! Bare-metal ESP32-S3 dual-core [`BandExecutor`] dispatching band 0 on Core 0 (PRO_CPU) and
//! band 1 on Core 1 (APP_CPU) @ 240 MHz via `esp-hal::system::CpuControl` and a cache-coherent
//! `AtomicU32` spin-mailbox.
//!
//! Both Xtensa LX7 cores on ESP32-S3 share internal SRAM directly and share the single unified
//! external-memory DCache for Octal PSRAM, so standard `Acquire`/`Release` atomic ordering
//! (`MEMW` / `S32C1I`) synchronizes all band inputs and disjoint output slices across both cores.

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
    time::Instant,
};

const STATE_IDLE: u32 = 0;
const STATE_READY: u32 = 1;
const STATE_DONE: u32 = 2;

/// Cumulative active execution microseconds spent by Core 1 since the last sample read.
static CORE1_BUSY_US: AtomicU32 = AtomicU32::new(0);

/// Dedicated 16 KiB stack in internal SRAM for the Core 1 worker loop.
static mut APP_CORE_STACK: Stack<16_384> = Stack::new();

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
        let t0 = Instant::now().duration_since_epoch().as_micros();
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
        let dt = Instant::now()
            .duration_since_epoch()
            .as_micros()
            .saturating_sub(t0) as u32;
        CORE1_BUSY_US.fetch_add(dt, Ordering::Relaxed);
        MAILBOX.state.store(STATE_DONE, Ordering::Release);
    }
}

/// Dual-core `BandExecutor` backed by ESP32-S3 Xtensa LX7 Core 0 + Core 1 @ 240 MHz.
pub struct DualCoreExecutor<'a> {
    _guard: AppCoreGuard<'a>,
}

impl<'a> DualCoreExecutor<'a> {
    /// Boots Core 1 with the spin-mailbox worker and returns a ready `DualCoreExecutor`.
    pub fn start(cpu_ctrl: CPU_CTRL<'_>) -> Self {
        let mut ctrl = CpuControl::new(cpu_ctrl);
        // SAFETY: `DualCoreExecutor::start` is called once from `main` on Core 0, so
        // `APP_CORE_STACK` is exclusively borrowed for Core 1's lifetime (`main` never returns).
        let stack = unsafe { &mut *addr_of_mut!(APP_CORE_STACK) };
        let guard = ctrl
            .start_app_core(stack, core1_worker_loop)
            .expect("ESP32-S3 Core 1 start failed");
        Self { _guard: guard }
    }

    /// Returns and resets accumulated Core 1 active execution microseconds since last call.
    #[inline]
    pub fn take_core1_busy_us(&self) -> u32 {
        CORE1_BUSY_US.swap(0, Ordering::AcqRel)
    }

    /// Runs `fa` on Core 0 and `fb` on Core 1 concurrently, returning once both complete.
    pub fn join<A, B>(&self, fa: A, fb: B)
    where
        A: FnOnce(),
        B: FnOnce() + Send,
    {
        unsafe fn trampoline<B: FnOnce() + Send>(
            env: *const (),
            _y0: usize,
            _y1: usize,
            _dst: *mut u8,
            _dst_len: usize,
        ) {
            let slot = unsafe { &mut *env.cast::<Option<B>>().cast_mut() };
            if let Some(func) = slot.take() {
                func();
            }
        }

        let mut slot = Some(fb);
        debug_assert_eq!(MAILBOX.state.load(Ordering::Relaxed), STATE_IDLE);

        // SAFETY: `slot` lives on Core 0's stack until Core 1 publishes `STATE_DONE` below, and
        // `B: Send` is moved exclusively into Core 1 via `slot.take()`.
        unsafe {
            *MAILBOX.trampoline.get() = Some(trampoline::<B>);
            *MAILBOX.env_ptr.get() = (&raw mut slot).cast::<()>();
            *MAILBOX.row_start.get() = 0;
            *MAILBOX.row_end.get() = 0;
            *MAILBOX.dst_ptr.get() = null_mut();
            *MAILBOX.dst_len.get() = 0;
        }
        MAILBOX.state.store(STATE_READY, Ordering::Release);

        fa();

        while MAILBOX.state.load(Ordering::Acquire) != STATE_DONE {
            core::hint::spin_loop();
        }
        MAILBOX.state.store(STATE_IDLE, Ordering::Relaxed);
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
        MAILBOX.state.store(STATE_IDLE, Ordering::Relaxed);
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
        MAILBOX.state.store(STATE_IDLE, Ordering::Relaxed);
    }
}
