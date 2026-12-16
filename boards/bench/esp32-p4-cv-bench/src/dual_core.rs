//! Lightweight dual-core executor for ESP32-P4 (`HP Core 0` + `HP Core 1`) supporting both:
//! - `eidos_core::BandExecutor` (for `TrackedTagDetector` and `FastDetector::detect_with_executor`)
//! - General 2-way fork-join (`run_both_cores`) for 2-core stereo disparity and 2-core
//!   camera-parallel multi-camera AprilTag benchmarks.
//!
//! Also enables ESP32-P4 PIE 128-bit SIMD (`CSR 0x7F2 = 1`) on BOTH HP cores.

use core::{
    ops::Range,
    ptr::null_mut,
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
};

use eidos_core::BandExecutor;
use esp_hal::{
    peripherals::CPU_CTRL,
    system::{AppCoreGuard, CpuControl, Stack},
};

/// Enables ESP32-P4 PIE 128-bit vector coprocessor (`CSR_PIE_STATE_REG = 0x7F2`, state `1` = Initial)
/// on the calling HP RISC-V core.
#[inline]
pub fn enable_pie_on_this_core() {
    // SAFETY: ESP32-P4 HP cores implement CSR 0x7F2 (ESP-IDF `riscv/csr_pie.h`).
    unsafe {
        core::arch::asm!("csrw 0x7f2, {val}", val = in(reg) 1usize, options(nomem, nostack));
    }
}

/// 64 KiB Core 1 stack in internal L2MEM (plenty for Eidos `TrackedTagDetector` + `StereoBm`).
static mut CORE1_STACK: Stack<65536> = Stack::new();

static CORE1_READY: AtomicBool = AtomicBool::new(false);
static JOB_EPOCH: AtomicU32 = AtomicU32::new(0);
static JOB_DONE: AtomicU32 = AtomicU32::new(0);
static JOB_FN: AtomicUsize = AtomicUsize::new(0);
static JOB_ARG: AtomicUsize = AtomicUsize::new(0);
static JOB_START: AtomicUsize = AtomicUsize::new(0);
static JOB_END: AtomicUsize = AtomicUsize::new(0);
static JOB_PTR: AtomicUsize = AtomicUsize::new(0);
static JOB_LEN: AtomicUsize = AtomicUsize::new(0);

fn core1_entry() {
    enable_pie_on_this_core();
    CORE1_READY.store(true, Ordering::Release);
    let mut last_epoch = 0u32;
    loop {
        let ep = JOB_EPOCH.load(Ordering::Acquire);
        if ep != last_epoch {
            last_epoch = ep;
            let fn_addr = JOB_FN.load(Ordering::Relaxed);
            let arg = JOB_ARG.load(Ordering::Relaxed);
            let start = JOB_START.load(Ordering::Relaxed);
            let end = JOB_END.load(Ordering::Relaxed);
            let ptr = JOB_PTR.load(Ordering::Relaxed) as *mut u8;
            let len = JOB_LEN.load(Ordering::Relaxed);
            if fn_addr != 0 {
                let trampoline: unsafe fn(usize, Range<usize>, *mut u8, usize) =
                    unsafe { core::mem::transmute(fn_addr) };
                unsafe { trampoline(arg, start..end, ptr, len) };
            }
            JOB_DONE.store(ep, Ordering::Release);
        } else {
            core::hint::spin_loop();
        }
    }
}

pub struct BenchDualCore {
    _guard: AppCoreGuard<'static>,
}

impl BenchDualCore {
    pub fn start(cpu_ctrl: CPU_CTRL<'static>) -> Self {
        enable_pie_on_this_core();
        let mut ctrl = CpuControl::new(cpu_ctrl);
        let stack: &'static mut Stack<65536> =
            unsafe { &mut *core::ptr::addr_of_mut!(CORE1_STACK) };
        let guard = ctrl
            .start_app_core(stack, core1_entry)
            .expect("failed to start ESP32-P4 HP Core 1");
        while !CORE1_READY.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        Self { _guard: guard }
    }

    /// Runs `f0()` on HP Core 0 and `f1()` on HP Core 1 simultaneously and joins both.
    pub fn run_both_cores<F0, F1>(&self, f0: F0, mut f1: F1)
    where
        F0: FnOnce(),
        F1: FnMut() + Send,
    {
        unsafe fn call_f1<F: FnMut()>(arg: usize, _r: Range<usize>, _p: *mut u8, _l: usize) {
            let f = unsafe { &mut *(arg as *mut F) };
            f();
        }
        let next_ep = JOB_EPOCH.load(Ordering::Relaxed).wrapping_add(1).max(1);
        JOB_FN.store(call_f1::<F1> as *const () as usize, Ordering::Relaxed);
        JOB_ARG.store((&mut f1 as *mut F1) as usize, Ordering::Relaxed);
        JOB_START.store(0, Ordering::Relaxed);
        JOB_END.store(0, Ordering::Relaxed);
        JOB_PTR.store(0, Ordering::Relaxed);
        JOB_LEN.store(0, Ordering::Relaxed);
        JOB_EPOCH.store(next_ep, Ordering::Release);

        f0();

        while JOB_DONE.load(Ordering::Acquire) != next_ep {
            core::hint::spin_loop();
        }
        JOB_FN.store(0, Ordering::Relaxed);
        JOB_ARG.store(null_mut::<u8>() as usize, Ordering::Relaxed);
    }
}

impl BandExecutor for BenchDualCore {
    fn worker_count(&self) -> usize {
        2
    }

    fn run_bands<F>(&self, total_rows: usize, f: F)
    where
        F: Fn(usize, Range<usize>) + Sync,
    {
        if total_rows <= 1 {
            f(0, 0..total_rows);
            return;
        }
        unsafe fn call_band<F: Fn(usize, Range<usize>)>(
            arg: usize,
            r: Range<usize>,
            _p: *mut u8,
            _l: usize,
        ) {
            let f = unsafe { &*(arg as *const F) };
            f(1, r);
        }
        let mid = total_rows / 2;
        let next_ep = JOB_EPOCH.load(Ordering::Relaxed).wrapping_add(1).max(1);
        JOB_FN.store(call_band::<F> as *const () as usize, Ordering::Relaxed);
        JOB_ARG.store((&f as *const F) as usize, Ordering::Relaxed);
        JOB_START.store(mid, Ordering::Relaxed);
        JOB_END.store(total_rows, Ordering::Relaxed);
        JOB_PTR.store(0, Ordering::Relaxed);
        JOB_LEN.store(0, Ordering::Relaxed);
        JOB_EPOCH.store(next_ep, Ordering::Release);

        f(0, 0..mid);

        while JOB_DONE.load(Ordering::Acquire) != next_ep {
            core::hint::spin_loop();
        }
        JOB_FN.store(0, Ordering::Relaxed);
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
        unsafe fn call_band_mut<F: Fn(usize, Range<usize>, &mut [u8]) + Sync>(
            arg: usize,
            r: Range<usize>,
            ptr: *mut u8,
            len: usize,
        ) {
            let f = unsafe { &*(arg as *const F) };
            let slice = unsafe { core::slice::from_raw_parts_mut(ptr, len) };
            f(1, r, slice);
        }
        let mid = total_rows / 2;
        let split_byte = mid * dst_stride;
        let (top, bot) = dst.split_at_mut(split_byte);
        let next_ep = JOB_EPOCH.load(Ordering::Relaxed).wrapping_add(1).max(1);
        JOB_FN.store(call_band_mut::<F> as *const () as usize, Ordering::Relaxed);
        JOB_ARG.store((&f as *const F) as usize, Ordering::Relaxed);
        JOB_START.store(mid, Ordering::Relaxed);
        JOB_END.store(total_rows, Ordering::Relaxed);
        JOB_PTR.store(bot.as_mut_ptr() as usize, Ordering::Relaxed);
        JOB_LEN.store(bot.len(), Ordering::Relaxed);
        JOB_EPOCH.store(next_ep, Ordering::Release);

        f(0, 0..mid, top);

        while JOB_DONE.load(Ordering::Acquire) != next_ep {
            core::hint::spin_loop();
        }
        JOB_FN.store(0, Ordering::Relaxed);
    }
}
