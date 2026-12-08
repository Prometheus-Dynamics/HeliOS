//! ESP32-P4 rev v3.2 Hardware PIE 128-bit SIMD (`XEspV2.2`) Full-Pipeline Separable 5x5 Box
//! Stereo Disparity Engine (1-core & 2-core, Scalar reference vs Full PIE 128-bit SIMD).
//!
//! Every hot stage runs in 128-bit PIE SIMD on 16-byte-aligned static L2MEM scratch (zero heap
//! allocations, zero PSRAM spills):
//! 1. `pie_absdiff_widen_row_u8_to_u16`: unaligned `|L - R|` (16 px/iter) + `esp.vzip.8` widen to
//!    16-bit in-register.
//! 2. `pie_hsum5_shift3_u16`: 5-tap horizontal box sum via `esp.movx.w.sar.bytes` + `esp.src.q` +
//!    `esp.vadd.u16` (8 px/iter), pre-scaled `<< 3` (max `25*255*8 = 51,000 < 65,535`, zero overflow!).
//! 3. `pie_vsum_prime5_and_argmin_u16` & `pie_vsum_step_and_argmin_u16`: fused vertical 5-row ring
//!    update (`vsum = vsum - old + new`) + packed `(cost_q << shift) | d` branchless 8-pixel hardware
//!    argmin via single-cycle `esp.vmin.u16`!
//! 4. Post-tile exact 5x5 subpixel parabola refinement `(c_{d-1}, c_d, c_{d+1})` computed ONCE per
//!    winning pixel instead of across all `D` disparities.
//!
//! All instruction encodings verified directly against Espressif official `binutils-gdb`
//! (`esp-gdb-17.1`): `include/opcode/esp/{riscv-opc_xespv2p2.h,riscv_xespv2p2.h}` &
//! `opcodes/esp/match_opcode_xespv2p2.c`.

use alloc::vec;
use core::arch::asm;
use core::cell::UnsafeCell;

use esp_println::println;

use crate::dual_core::BenchDualCore;

/// Encodes `Xera0` for registers `x8..x15` (`s0, s1, a0..a5`) and `x24..x31` (`s8..s11, t3..t6`).
const fn enc_xera0(reg_num: u32) -> u32 {
    let low3 = reg_num & 7;
    let bit4 = (reg_num >> 4) & 1;
    (bit4 << 18) | (low3 << 15)
}

const fn enc_qw(q: u32) -> u32 {
    ((q & 3) << 24) | (((q >> 2) & 1) << 19)
}

const fn enc_vld_128_ip_0(qu: u32, reg_num: u32) -> u32 {
    0x0310_001f | ((qu & 7) << 10) | enc_xera0(reg_num)
}

const fn enc_vld_128_ip_16(qu: u32, reg_num: u32) -> u32 {
    0x0310_001f | ((qu & 7) << 10) | enc_xera0(reg_num) | (1 << 7)
}

const fn enc_vst_128_ip_16(qu: u32, reg_num: u32) -> u32 {
    0x8310_001f | ((qu & 7) << 10) | enc_xera0(reg_num) | (1 << 7)
}

const fn enc_ld_128_usar_ip_16(qu: u32, reg_num: u32) -> u32 {
    0x03a0_001f | ((qu & 7) << 10) | enc_xera0(reg_num) | (1 << 8)
}

const fn enc_vldbc_16_ip_0(qu: u32, reg_num: u32) -> u32 {
    0x0390_001f | ((qu & 7) << 10) | enc_xera0(reg_num)
}

const fn enc_movx_w_sar_bytes(reg_num: u32) -> u32 {
    0x98c0_201b | enc_xera0(reg_num)
}

const fn enc_src_q(qz: u32, qw: u32, qy: u32) -> u32 {
    0x8000_401b | ((qz & 7) << 7) | enc_qw(qw) | ((qy & 7) << 26)
}

const fn enc_vmax_u8(qz: u32, qx: u32, qy: u32) -> u32 {
    0x0340_181f | ((qz & 7) << 7) | ((qx & 7) << 29) | ((qy & 7) << 26)
}

const fn enc_vmin_u8(qz: u32, qx: u32, qy: u32) -> u32 {
    0x0340_981f | ((qz & 7) << 7) | ((qx & 7) << 29) | ((qy & 7) << 26)
}

const fn enc_vsub_u8(qv: u32, qx: u32, qy: u32) -> u32 {
    0x0280_271b | ((qv & 7) << 20) | ((qx & 7) << 29) | ((qy & 7) << 26)
}

const fn enc_vadd_u16(qv: u32, qx: u32, qy: u32) -> u32 {
    0x0284_231b | ((qv & 7) << 20) | ((qx & 7) << 29) | ((qy & 7) << 26)
}

const fn enc_vsub_u16(qv: u32, qx: u32, qy: u32) -> u32 {
    0x0284_271b | ((qv & 7) << 20) | ((qx & 7) << 29) | ((qy & 7) << 26)
}

const fn enc_vmin_u16(qz: u32, qx: u32, qy: u32) -> u32 {
    0x0344_981f | ((qz & 7) << 7) | ((qx & 7) << 29) | ((qy & 7) << 26)
}

const fn enc_andq(qz: u32, qx: u32, qy: u32) -> u32 {
    0x0180_001f | ((qz & 7) << 7) | ((qx & 7) << 29) | ((qy & 7) << 26)
}

const fn enc_orq(qz: u32, qx: u32, qy: u32) -> u32 {
    0x0100_001f | ((qz & 7) << 7) | ((qx & 7) << 29) | ((qy & 7) << 26)
}

const fn enc_zero_q(qz: u32) -> u32 {
    0x0000_101b | ((qz & 7) << 7)
}

const fn enc_vzip_8(qx: u32, qy: u32) -> u32 {
    0x0280_201b | ((qx & 7) << 29) | ((qy & 7) << 26)
}

/// Computes `dst_u16[i] = u16::from(|a[i] - b[i]|)` for `n` pixels (multiple of 16), where `a`
/// and `dst_u16` are 16-byte aligned and `b` has ANY byte alignment (`0..15`), using 128-bit PIE!
#[inline(never)]
pub unsafe fn pie_absdiff_widen_row_u8_to_u16(
    mut a: *const u8,
    mut b: *const u8,
    mut dst_u16: *mut u16,
    n: usize,
) {
    let blocks = n >> 4;
    if blocks == 0 {
        return;
    }
    const LD_B_Q1: u32 = enc_ld_128_usar_ip_16(1, 11); // q1, (a1), 16
    const LD_B_Q2: u32 = enc_ld_128_usar_ip_16(2, 11); // q2, (a1), 16
    const LD_A_Q0: u32 = enc_vld_128_ip_16(0, 10); // q0, (a0), 16
    const SRC_Q3_Q1_Q2: u32 = enc_src_q(3, 1, 2);
    const SRC_Q3_Q2_Q1: u32 = enc_src_q(3, 2, 1);
    const VMAX_Q4_Q0_Q3: u32 = enc_vmax_u8(4, 0, 3);
    const VMIN_Q5_Q0_Q3: u32 = enc_vmin_u8(5, 0, 3);
    const VSUB_Q6_Q4_Q5: u32 = enc_vsub_u8(6, 4, 5);
    const ZERO_Q7: u32 = enc_zero_q(7);
    const VZIP_Q6_Q7: u32 = enc_vzip_8(6, 7);
    const ST_DST_Q6: u32 = enc_vst_128_ip_16(6, 12); // q6, (a2), 16
    const ST_DST_Q7: u32 = enc_vst_128_ip_16(7, 12); // q7, (a2), 16

    unsafe {
        asm!(
            ".word {ld_b_q1}",
            "1:",
            ".word {ld_a_q0}",
            ".word {ld_b_q2}",
            ".word {src_12}",
            ".word {vmax}",
            ".word {vmin}",
            ".word {vsub}",
            ".word {zero_q7}",
            ".word {vzip}",
            ".word {st_q6}",
            ".word {st_q7}",
            "addi {cnt}, {cnt}, -1",
            "beqz {cnt}, 2f",
            ".word {ld_a_q0}",
            ".word {ld_b_q1}",
            ".word {src_21}",
            ".word {vmax}",
            ".word {vmin}",
            ".word {vsub}",
            ".word {zero_q7}",
            ".word {vzip}",
            ".word {st_q6}",
            ".word {st_q7}",
            "addi {cnt}, {cnt}, -1",
            "bnez {cnt}, 1b",
            "2:",
            inlateout("a0") a,
            inlateout("a1") b,
            inlateout("a2") dst_u16,
            cnt = inlateout(reg) blocks => _,
            ld_b_q1 = const LD_B_Q1,
            ld_b_q2 = const LD_B_Q2,
            ld_a_q0 = const LD_A_Q0,
            src_12 = const SRC_Q3_Q1_Q2,
            src_21 = const SRC_Q3_Q2_Q1,
            vmax = const VMAX_Q4_Q0_Q3,
            vmin = const VMIN_Q5_Q0_Q3,
            vsub = const VSUB_Q6_Q4_Q5,
            zero_q7 = const ZERO_Q7,
            vzip = const VZIP_Q6_Q7,
            st_q6 = const ST_DST_Q6,
            st_q7 = const ST_DST_Q7,
            options(nostack)
        );
    }
    let _ = (a, b, dst_u16);
}

/// Computes `dst_hsum[x] = (ad16[x-2] + ad16[x-1] + ad16[x] + ad16[x+1] + ad16[x+2]) << 3`
/// for `valid_w` pixels (multiple of 8) in 128-bit PIE SIMD!
///
/// `ad16_padded_base` MUST be 16-byte aligned and point 8 `u16` elements BEFORE pixel `0`
/// (so pixel `0` is at `ad16_padded_base.add(8)` and `ad16_padded_base.add(8 + valid_w)` has
/// 8 `u16` of trailing padding).
#[inline(never)]
pub unsafe fn pie_hsum5_shift3_u16(
    mut ad16_padded_base: *const u16,
    mut dst_hsum: *mut u16,
    valid_w: usize,
) {
    let blocks = valid_w >> 3;
    if blocks == 0 {
        return;
    }
    const LD_Q0: u32 = enc_vld_128_ip_16(0, 10); // q0, (a0), 16
    const LD_Q1: u32 = enc_vld_128_ip_16(1, 10); // q1, (a0), 16
    const LD_Q2: u32 = enc_vld_128_ip_16(2, 10); // q2, (a0), 16
    const SAR_A2: u32 = enc_movx_w_sar_bytes(12); // 12
    const SAR_A3: u32 = enc_movx_w_sar_bytes(13); // 14
    const SAR_A4: u32 = enc_movx_w_sar_bytes(14); // 2
    const SAR_A5: u32 = enc_movx_w_sar_bytes(15); // 4
    const SRC_M2: u32 = enc_src_q(3, 0, 1); // (q1:q0) >> 12 -> x-2
    const SRC_M1: u32 = enc_src_q(4, 0, 1); // (q1:q0) >> 14 -> x-1
    const SRC_P1: u32 = enc_src_q(4, 1, 2); // (q2:q1) >> 2  -> x+1
    const SRC_P2: u32 = enc_src_q(4, 1, 2); // (q2:q1) >> 4  -> x+2
    const ADD_Q3_Q4: u32 = enc_vadd_u16(3, 3, 4);
    const ADD_Q3_Q1: u32 = enc_vadd_u16(3, 3, 1);
    const ADD_Q3_Q3: u32 = enc_vadd_u16(3, 3, 3);
    const ST_Q3: u32 = enc_vst_128_ip_16(3, 11); // q3, (a1), 16
    const MOV_Q0_Q1: u32 = enc_orq(0, 1, 1);
    const MOV_Q1_Q2: u32 = enc_orq(1, 2, 2);

    let s12: usize = 12;
    let s14: usize = 14;
    let s2: usize = 2;
    let s4: usize = 4;

    unsafe {
        asm!(
            ".word {ld_q0}",
            ".word {ld_q1}",
            "1:",
            ".word {ld_q2}",
            ".word {sar12}",
            ".word {src_m2}",
            ".word {sar14}",
            ".word {src_m1}",
            ".word {add34}",
            ".word {add31}",
            ".word {sar2}",
            ".word {src_p1}",
            ".word {add34}",
            ".word {sar4}",
            ".word {src_p2}",
            ".word {add34}",
            ".word {shl1}",
            ".word {shl1}",
            ".word {shl1}",
            ".word {st_q3}",
            ".word {mov01}",
            ".word {mov12}",
            "addi {cnt}, {cnt}, -1",
            "bnez {cnt}, 1b",
            inlateout("a0") ad16_padded_base,
            inlateout("a1") dst_hsum,
            in("a2") s12,
            in("a3") s14,
            in("a4") s2,
            in("a5") s4,
            cnt = inlateout(reg) blocks => _,
            ld_q0 = const LD_Q0,
            ld_q1 = const LD_Q1,
            ld_q2 = const LD_Q2,
            sar12 = const SAR_A2,
            sar14 = const SAR_A3,
            sar2 = const SAR_A4,
            sar4 = const SAR_A5,
            src_m2 = const SRC_M2,
            src_m1 = const SRC_M1,
            src_p1 = const SRC_P1,
            src_p2 = const SRC_P2,
            add34 = const ADD_Q3_Q4,
            add31 = const ADD_Q3_Q1,
            shl1 = const ADD_Q3_Q3,
            st_q3 = const ST_Q3,
            mov01 = const MOV_Q0_Q1,
            mov12 = const MOV_Q1_Q2,
            options(nostack)
        );
    }
    let _ = (ad16_padded_base, dst_hsum);
}

/// Fused 5-row vertical prime + packed hardware `esp.vmin.u16` disparity argmin (8 pixels/iter):
/// - `vsum[x] = r0[x] + r1[x] + r2[x] + r3[x] + r4[x]`
/// - `best[x] = min_u16(best[x], (vsum[x] & mask) | d)`
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub unsafe fn pie_vsum_prime5_and_argmin_u16(
    mut r0: *const u16,
    mut r1: *const u16,
    mut r2: *const u16,
    mut r3: *const u16,
    mut r4: *const u16,
    mut vsum: *mut u16,
    mut best: *mut u16,
    mask: u16,
    d: u16,
    valid_w: usize,
) {
    let blocks = valid_w >> 3;
    if blocks == 0 {
        return;
    }
    let mask_val = mask;
    let d_val = d;
    let mask_ptr: *const u16 = &mask_val;
    let d_ptr: *const u16 = &d_val;

    // Broadcast mask -> q6, d -> q7 first using a0/a1, then run loop with a0..a5 + t3..t4.
    const BC_MASK_Q6: u32 = enc_vldbc_16_ip_0(6, 28); // q6, (t3)
    const BC_D_Q7: u32 = enc_vldbc_16_ip_0(7, 29); // q7, (t4)
    const LD_R0: u32 = enc_vld_128_ip_16(0, 10); // q0, (a0), 16
    const LD_R1: u32 = enc_vld_128_ip_16(1, 11); // q1, (a1), 16
    const LD_R2: u32 = enc_vld_128_ip_16(2, 12); // q2, (a2), 16
    const LD_R3: u32 = enc_vld_128_ip_16(3, 13); // q3, (a3), 16
    const LD_R4: u32 = enc_vld_128_ip_16(4, 14); // q4, (a4), 16
    const ADD_01: u32 = enc_vadd_u16(0, 0, 1);
    const ADD_23: u32 = enc_vadd_u16(2, 2, 3);
    const ADD_02: u32 = enc_vadd_u16(0, 0, 2);
    const ADD_04: u32 = enc_vadd_u16(0, 0, 4);
    const ST_VSUM: u32 = enc_vst_128_ip_16(0, 15); // q0, (a5), 16
    const AND_Q3: u32 = enc_andq(3, 0, 6);
    const OR_Q3: u32 = enc_orq(3, 3, 7);
    const LD_BEST: u32 = enc_vld_128_ip_0(4, 30); // q4, (t5), 0
    const VMIN_BEST: u32 = enc_vmin_u16(4, 4, 3);
    const ST_BEST: u32 = enc_vst_128_ip_16(4, 30); // q4, (t5), 16

    unsafe {
        asm!(
            ".word {bc_mask}",
            ".word {bc_d}",
            "1:",
            ".word {ld_r0}",
            ".word {ld_r1}",
            ".word {ld_r2}",
            ".word {ld_r3}",
            ".word {ld_r4}",
            ".word {add01}",
            ".word {add23}",
            ".word {add02}",
            ".word {add04}",
            ".word {st_vsum}",
            ".word {and_q3}",
            ".word {or_q3}",
            ".word {ld_best}",
            ".word {vmin_best}",
            ".word {st_best}",
            "addi {cnt}, {cnt}, -1",
            "bnez {cnt}, 1b",
            inlateout("a0") r0,
            inlateout("a1") r1,
            inlateout("a2") r2,
            inlateout("a3") r3,
            inlateout("a4") r4,
            inlateout("a5") vsum,
            in("t3") mask_ptr,
            in("t4") d_ptr,
            inlateout("t5") best,
            cnt = inlateout(reg) blocks => _,
            bc_mask = const BC_MASK_Q6,
            bc_d = const BC_D_Q7,
            ld_r0 = const LD_R0,
            ld_r1 = const LD_R1,
            ld_r2 = const LD_R2,
            ld_r3 = const LD_R3,
            ld_r4 = const LD_R4,
            add01 = const ADD_01,
            add23 = const ADD_23,
            add02 = const ADD_02,
            add04 = const ADD_04,
            st_vsum = const ST_VSUM,
            and_q3 = const AND_Q3,
            or_q3 = const OR_Q3,
            ld_best = const LD_BEST,
            vmin_best = const VMIN_BEST,
            st_best = const ST_BEST,
            options(nostack)
        );
    }
    let _ = (r0, r1, r2, r3, r4, vsum, best);
}

/// Fused vertical rolling box update + packed hardware `esp.vmin.u16` disparity argmin (8 px/iter):
/// - `vsum[x] = vsum[x] - old_row[x] + new_row[x]`
/// - `best[x] = min_u16(best[x], (vsum[x] & mask) | d)`
#[inline(never)]
pub unsafe fn pie_vsum_step_and_argmin_u16(
    mut vsum: *mut u16,
    mut old_row: *const u16,
    mut new_row: *const u16,
    mut best: *mut u16,
    mask: u16,
    d: u16,
    valid_w: usize,
) {
    let blocks = valid_w >> 3;
    if blocks == 0 {
        return;
    }
    let mask_val = mask;
    let d_val = d;
    let mask_ptr: *const u16 = &mask_val;
    let d_ptr: *const u16 = &d_val;

    const BC_MASK_Q6: u32 = enc_vldbc_16_ip_0(6, 14); // q6, (a4)
    const BC_D_Q7: u32 = enc_vldbc_16_ip_0(7, 15); // q7, (a5)
    const LD_VSUM: u32 = enc_vld_128_ip_0(0, 10); // q0, (a0), 0
    const LD_OLD: u32 = enc_vld_128_ip_16(1, 11); // q1, (a1), 16
    const LD_NEW: u32 = enc_vld_128_ip_16(2, 12); // q2, (a2), 16
    const SUB_OLD: u32 = enc_vsub_u16(0, 0, 1);
    const ADD_NEW: u32 = enc_vadd_u16(0, 0, 2);
    const ST_VSUM: u32 = enc_vst_128_ip_16(0, 10); // q0, (a0), 16
    const AND_Q3: u32 = enc_andq(3, 0, 6);
    const OR_Q3: u32 = enc_orq(3, 3, 7);
    const LD_BEST: u32 = enc_vld_128_ip_0(4, 13); // q4, (a3), 0
    const VMIN_BEST: u32 = enc_vmin_u16(4, 4, 3);
    const ST_BEST: u32 = enc_vst_128_ip_16(4, 13); // q4, (a3), 16

    unsafe {
        asm!(
            ".word {bc_mask}",
            ".word {bc_d}",
            "1:",
            ".word {ld_vsum}",
            ".word {ld_old}",
            ".word {ld_new}",
            ".word {sub_old}",
            ".word {add_new}",
            ".word {st_vsum}",
            ".word {and_q3}",
            ".word {or_q3}",
            ".word {ld_best}",
            ".word {vmin_best}",
            ".word {st_best}",
            "addi {cnt}, {cnt}, -1",
            "bnez {cnt}, 1b",
            inlateout("a0") vsum,
            inlateout("a1") old_row,
            inlateout("a2") new_row,
            inlateout("a3") best,
            in("a4") mask_ptr,
            in("a5") d_ptr,
            cnt = inlateout(reg) blocks => _,
            bc_mask = const BC_MASK_Q6,
            bc_d = const BC_D_Q7,
            ld_vsum = const LD_VSUM,
            ld_old = const LD_OLD,
            ld_new = const LD_NEW,
            sub_old = const SUB_OLD,
            add_new = const ADD_NEW,
            st_vsum = const ST_VSUM,
            and_q3 = const AND_Q3,
            or_q3 = const OR_Q3,
            ld_best = const LD_BEST,
            vmin_best = const VMIN_BEST,
            st_best = const ST_BEST,
            options(nostack)
        );
    }
    let _ = (vsum, old_row, new_row, best);
}

/// Bit-exact runtime self-tests of ALL 4 ESP32-P4 `XEspV2.2` 128-bit PIE SIMD stereo kernels!
/// Returns `true` ONLY if every single lane matches its scalar reference bit-for-bit.
pub fn verify_pie_absdiff_self_test() -> bool {
    #[repr(C, align(16))]
    struct AlignedU8<const N: usize>([u8; N]);
    #[repr(C, align(16))]
    #[derive(Clone, Copy)]
    struct AlignedU16<const N: usize>([u16; N]);

    // Test 1: pie_absdiff_widen_row_u8_to_u16 across all 16 unaligned offsets
    let mut a = AlignedU8([0u8; 64]);
    let mut b = AlignedU8([0u8; 64]);
    let mut ad16 = AlignedU16([0u16; 64]);
    for i in 0..64 {
        a.0[i] = ((i * 37 + 13) & 0xFF) as u8;
        b.0[i] = ((i * 53 + 7) & 0xFF) as u8;
    }
    for shift in 0..16 {
        ad16.0.fill(0xAAAA);
        unsafe {
            pie_absdiff_widen_row_u8_to_u16(
                a.0.as_ptr(),
                b.0.as_ptr().add(shift),
                ad16.0.as_mut_ptr(),
                32,
            );
        }
        for i in 0..32 {
            let expected = u16::from(a.0[i].abs_diff(b.0[i + shift]));
            if ad16.0[i] != expected {
                println!(
                    "[PIE-TEST] FAIL absdiff_widen shift={} idx={} got={} expected={}",
                    shift, i, ad16.0[i], expected
                );
                return false;
            }
        }
    }

    // Test 2: pie_hsum5_shift3_u16
    let mut pad = AlignedU16([0u16; 48]); // 8 left pad + 32 data + 8 right pad
    let mut hsum = AlignedU16([0u16; 32]);
    for i in 0..32 {
        pad.0[8 + i] = ((i * 19 + 5) & 0xFF) as u16;
    }
    pad.0[6] = pad.0[8];
    pad.0[7] = pad.0[8];
    pad.0[8 + 32] = pad.0[8 + 31];
    pad.0[8 + 33] = pad.0[8 + 31];
    unsafe {
        pie_hsum5_shift3_u16(pad.0.as_ptr(), hsum.0.as_mut_ptr(), 32);
    }
    for (x, &got) in hsum.0.iter().enumerate() {
        let idx = 8 + x;
        let expected =
            (pad.0[idx - 2] + pad.0[idx - 1] + pad.0[idx] + pad.0[idx + 1] + pad.0[idx + 2]) << 3;
        if got != expected {
            println!(
                "[PIE-TEST] FAIL hsum5_shift3 x={} got={} expected={}",
                x, got, expected
            );
            return false;
        }
    }

    // Test 3: pie_vsum_prime5_and_argmin_u16 + pie_vsum_step_and_argmin_u16
    let mut r = [AlignedU16([0u16; 32]); 6];
    for (row, r_row) in r.iter_mut().enumerate() {
        for (x, slot) in r_row.0.iter_mut().enumerate() {
            *slot = ((((row * 7 + x * 13) % 200) + 10) as u16) << 3;
        }
    }
    let mut vsum = AlignedU16([0u16; 32]);
    let mut best = AlignedU16([u16::MAX; 32]);
    let mask = 0xFFE0u16;
    unsafe {
        pie_vsum_prime5_and_argmin_u16(
            r[0].0.as_ptr(),
            r[1].0.as_ptr(),
            r[2].0.as_ptr(),
            r[3].0.as_ptr(),
            r[4].0.as_ptr(),
            vsum.0.as_mut_ptr(),
            best.0.as_mut_ptr(),
            mask,
            7,
            32,
        );
    }
    for x in 0..32 {
        let exp_v = r[0].0[x] + r[1].0[x] + r[2].0[x] + r[3].0[x] + r[4].0[x];
        let exp_b = (exp_v & mask) | 7;
        if vsum.0[x] != exp_v || best.0[x] != exp_b {
            println!(
                "[PIE-TEST] FAIL prime5_argmin x={} v=({},{}) b=({:04x},{:04x})",
                x, vsum.0[x], exp_v, best.0[x], exp_b
            );
            return false;
        }
    }
    // Step row 0 out, row 5 in, with d=11
    let mut vsum_ref = vsum.0;
    let mut best_ref = best.0;
    unsafe {
        pie_vsum_step_and_argmin_u16(
            vsum.0.as_mut_ptr(),
            r[0].0.as_ptr(),
            r[5].0.as_ptr(),
            best.0.as_mut_ptr(),
            mask,
            11,
            32,
        );
    }
    for x in 0..32 {
        vsum_ref[x] = vsum_ref[x] - r[0].0[x] + r[5].0[x];
        let cand = (vsum_ref[x] & mask) | 11;
        best_ref[x] = best_ref[x].min(cand);
        if vsum.0[x] != vsum_ref[x] || best.0[x] != best_ref[x] {
            println!(
                "[PIE-TEST] FAIL step_argmin x={} v=({},{}) b=({:04x},{:04x})",
                x, vsum.0[x], vsum_ref[x], best.0[x], best_ref[x]
            );
            return false;
        }
    }

    println!(
        "[PIE-TEST] PASS! ESP32-P4 XEspV2.2 128-bit PIE SIMD full pipeline (absdiff+vzip8, hsum5<<3, prime5+vmin.u16, step+vmin.u16) bit-exact!"
    );
    true
}

const TILE_ROWS: usize = 8;
const MAX_VALID_W: usize = 576;

/// 16-byte-aligned per-core L2MEM stereo scratch (`33.0 KiB` per core, 0 heap allocs, 0 PSRAM
/// traffic inside the D-disparity loop OR the fused subpixel refinement pass!).
#[repr(C, align(16))]
struct StereoCoreScratch {
    left_tile: [[u8; 640]; TILE_ROWS + 4],
    right_tile: [[u8; 640]; TILE_ROWS + 4],
    ad16: [u16; MAX_VALID_W + 16],
    ring: [[u16; MAX_VALID_W]; 6],
    vsum: [u16; MAX_VALID_W],
    best_packed: [u16; TILE_ROWS * MAX_VALID_W],
}

impl StereoCoreScratch {
    const fn zeroed() -> Self {
        Self {
            left_tile: [[0u8; 640]; TILE_ROWS + 4],
            right_tile: [[0u8; 640]; TILE_ROWS + 4],
            ad16: [0u16; MAX_VALID_W + 16],
            ring: [[0u16; MAX_VALID_W]; 6],
            vsum: [0u16; MAX_VALID_W],
            best_packed: [0u16; TILE_ROWS * MAX_VALID_W],
        }
    }
}

struct SyncScratch(UnsafeCell<[StereoCoreScratch; 2]>);
unsafe impl Sync for SyncScratch {}

static STEREO_SCRATCH: SyncScratch = SyncScratch(UnsafeCell::new([
    StereoCoreScratch::zeroed(),
    StereoCoreScratch::zeroed(),
]));

/// Fused L2MEM-resident 5x5 SAD for `(d-1, d, d+1)` computed in ONE pass over 400 MHz L2MEM tiles!
/// Reads each `left_tile` byte once and 7 contiguous `right_tile` bytes per row (3x fewer loads,
/// 0 PSRAM traffic).
#[inline(always)]
fn sad5x5_triple_l2(
    left_tile: &[[u8; 640]; TILE_ROWS + 4],
    right_tile: &[[u8; 640]; TILE_ROWS + 4],
    by: usize,
    gx: usize,
    du: usize,
) -> (i32, i32, i32) {
    let mut cm = 0i32; // d - 1  (xr = gx - (du - 1) - 2 = xr_base + 2)
    let mut c0 = 0i32; // d      (xr = gx - du - 2       = xr_base + 1)
    let mut cp = 0i32; // d + 1  (xr = gx - (du + 1) - 2 = xr_base + 0)
    let xl0 = gx - 2;
    let xr_base = gx - du - 3;
    for dy in 0..5 {
        let l = &left_tile[by + dy][xl0..xl0 + 5];
        let r = &right_tile[by + dy][xr_base..xr_base + 7];
        let l0 = l[0];
        let l1 = l[1];
        let l2 = l[2];
        let l3 = l[3];
        let l4 = l[4];
        let r0 = r[0];
        let r1 = r[1];
        let r2 = r[2];
        let r3 = r[3];
        let r4 = r[4];
        let r5 = r[5];
        let r6 = r[6];
        cp += i32::from(l0.abs_diff(r0))
            + i32::from(l1.abs_diff(r1))
            + i32::from(l2.abs_diff(r2))
            + i32::from(l3.abs_diff(r3))
            + i32::from(l4.abs_diff(r4));
        c0 += i32::from(l0.abs_diff(r1))
            + i32::from(l1.abs_diff(r2))
            + i32::from(l2.abs_diff(r3))
            + i32::from(l3.abs_diff(r4))
            + i32::from(l4.abs_diff(r5));
        cm += i32::from(l0.abs_diff(r2))
            + i32::from(l1.abs_diff(r3))
            + i32::from(l2.abs_diff(r4))
            + i32::from(l3.abs_diff(r5))
            + i32::from(l4.abs_diff(r6));
    }
    (cm, c0, cp)
}

/// Full 128-bit PIE SIMD L2-Tiled Separable 5x5 Box Stereo Matcher (`O(W * H * D)`).
/// Copies each `TILE_ROWS + 4` input strip ONCE from PSRAM into 16B-aligned 400 MHz L2MEM tiles
/// so ALL `D` disparity passes and fused subpixel refinement run 100% in internal L2MEM!
#[allow(clippy::too_many_arguments)]
fn stereo_sad_5x5_tiled_pie(
    core_id: usize,
    left: &[u8],
    right: &[u8],
    w: usize,
    h: usize,
    y_start: usize,
    y_end: usize,
    out_y_offset: usize,
    num_disp: usize,
    disp_q4_slice: &mut [i16],
) {
    assert!(w >= num_disp + 16 && w <= 640 && (num_disp == 32 || num_disp == 64));
    let y0 = y_start.max(2);
    let y1 = y_end.min(h.saturating_sub(2));
    if y0 >= y1 {
        return;
    }

    let valid_w = (w - num_disp) & !15;
    assert!(valid_w <= MAX_VALID_W);
    let x_base = num_disp;
    let d_mask: u16 = if num_disp <= 32 { 0x001F } else { 0x003F };
    let cost_mask: u16 = !d_mask;

    // SAFETY: `core_id` is 0 on Core 0 and 1 on Core 1; exclusive per-core access.
    let sc = unsafe { &mut (&mut *STEREO_SCRATCH.0.get())[core_id & 1] };

    #[inline(always)]
    fn compute_row_hsum5_pie_l2(
        left_row: &[u8; 640],
        right_row: &[u8; 640],
        x_base: usize,
        d: usize,
        valid_w: usize,
        ad16: &mut [u16; MAX_VALID_W + 16],
        ring_dst: &mut [u16; MAX_VALID_W],
    ) {
        // `left_row` is 16B-aligned and `x_base` is 32 or 64 -> `l_ptr` is ALWAYS 16B-aligned!
        unsafe {
            pie_absdiff_widen_row_u8_to_u16(
                left_row.as_ptr().add(x_base),
                right_row.as_ptr().add(x_base - d),
                ad16.as_mut_ptr().add(8),
                valid_w,
            );
        }
        ad16[6] = ad16[8];
        ad16[7] = ad16[8];
        let last = ad16[8 + valid_w - 1];
        ad16[8 + valid_w] = last;
        ad16[8 + valid_w + 1] = last;
        unsafe {
            pie_hsum5_shift3_u16(ad16.as_ptr(), ring_dst.as_mut_ptr(), valid_w);
        }
    }

    let mut ty0 = y0;
    while ty0 < y1 {
        let ty1 = (ty0 + TILE_ROWS).min(y1);
        let tile_h = ty1 - ty0;
        let strip_h = tile_h + 4;
        let strip_y0 = ty0 - 2;

        // Copy input strip ONCE from PSRAM into 16B-aligned 400 MHz L2MEM tiles!
        for r in 0..strip_h {
            let src_off = (strip_y0 + r) * w;
            sc.left_tile[r][..w].copy_from_slice(&left[src_off..src_off + w]);
            sc.right_tile[r][..w].copy_from_slice(&right[src_off..src_off + w]);
        }

        for by in 0..tile_h {
            sc.best_packed[by * MAX_VALID_W..by * MAX_VALID_W + valid_w].fill(u16::MAX);
        }

        for d in 0..num_disp {
            for r in 0..5 {
                compute_row_hsum5_pie_l2(
                    &sc.left_tile[r],
                    &sc.right_tile[r],
                    x_base,
                    d,
                    valid_w,
                    &mut sc.ad16,
                    &mut sc.ring[r],
                );
            }
            unsafe {
                pie_vsum_prime5_and_argmin_u16(
                    sc.ring[0].as_ptr(),
                    sc.ring[1].as_ptr(),
                    sc.ring[2].as_ptr(),
                    sc.ring[3].as_ptr(),
                    sc.ring[4].as_ptr(),
                    sc.vsum.as_mut_ptr(),
                    sc.best_packed.as_mut_ptr(),
                    cost_mask,
                    d as u16,
                    valid_w,
                );
            }

            let mut ring_oldest = 0usize;
            let mut ring_write = 5usize;
            for by in 1..tile_h {
                let tile_row = by + 4;
                compute_row_hsum5_pie_l2(
                    &sc.left_tile[tile_row],
                    &sc.right_tile[tile_row],
                    x_base,
                    d,
                    valid_w,
                    &mut sc.ad16,
                    &mut sc.ring[ring_write],
                );
                unsafe {
                    pie_vsum_step_and_argmin_u16(
                        sc.vsum.as_mut_ptr(),
                        sc.ring[ring_oldest].as_ptr(),
                        sc.ring[ring_write].as_ptr(),
                        sc.best_packed.as_mut_ptr().add(by * MAX_VALID_W),
                        cost_mask,
                        d as u16,
                        valid_w,
                    );
                }
                ring_oldest = if ring_oldest == 5 { 0 } else { ring_oldest + 1 };
                ring_write = if ring_write == 5 { 0 } else { ring_write + 1 };
            }
        }

        // Fused L2MEM-resident subpixel parabola refinement (computed ONCE per winning pixel!)
        for by in 0..tile_h {
            let y = ty0 + by;
            let local_y = y - out_y_offset;
            let out_row = &mut disp_q4_slice[local_y * w..(local_y + 1) * w];
            for v in out_row.iter_mut() {
                *v = -16;
            }
            let row_base = by * MAX_VALID_W;
            for x in 2..valid_w.saturating_sub(2) {
                let d = (sc.best_packed[row_base + x] & d_mask) as i32;
                let gx = x_base + x;
                let mut sub = 0i32;
                if d > 0 && d + 1 < num_disp as i32 {
                    let (cm, c0, cp) =
                        sad5x5_triple_l2(&sc.left_tile, &sc.right_tile, by, gx, d as usize);
                    let denom = (cm + cp - 2 * c0).max(1);
                    sub = (((cm - cp) * 8) / denom).clamp(-8, 8);
                }
                out_row[gx] = ((d << 4) + sub) as i16;
            }
        }

        ty0 = ty1;
    }
}

/// Scalar reference L2-Tiled Separable 5x5 Box-Filtered Stereo SAD Disparity Matcher.
#[allow(clippy::too_many_arguments)]
fn stereo_sad_5x5_tiled_scalar(
    left: &[u8],
    right: &[u8],
    w: usize,
    h: usize,
    y_start: usize,
    y_end: usize,
    out_y_offset: usize,
    num_disp: usize,
    disp_q4_slice: &mut [i16],
) {
    assert!(w >= num_disp + 16 && w <= 640);
    let y0 = y_start.max(2);
    let y1 = y_end.min(h.saturating_sub(2));
    if y0 >= y1 {
        return;
    }

    let valid_w = (w - num_disp) & !15;
    let x_base = num_disp;
    let mut ad_buf = [0u8; 640];

    let tile_elems = TILE_ROWS * valid_w;
    let mut best_cost = vec![u16::MAX; tile_elems];
    let mut best_disp = vec![0u8; tile_elems];
    let mut prev_cost = vec![u16::MAX; tile_elems];
    let mut best_minus1 = vec![u16::MAX; tile_elems];
    let mut best_plus1 = vec![u16::MAX; tile_elems];
    let mut ring = vec![0u16; 5 * valid_w];
    let mut vsum = vec![0u16; valid_w];

    let mut ty0 = y0;
    while ty0 < y1 {
        let ty1 = (ty0 + TILE_ROWS).min(y1);
        let tile_h = ty1 - ty0;
        let used = tile_h * valid_w;

        best_cost[..used].fill(u16::MAX);
        best_disp[..used].fill(0);
        prev_cost[..used].fill(u16::MAX);
        best_minus1[..used].fill(u16::MAX);
        best_plus1[..used].fill(u16::MAX);

        for d in 0..num_disp {
            vsum.fill(0);
            let prime_start = ty0 - 2;
            for r in 0..5 {
                let y = prime_start + r;
                compute_row_hsum5_scalar(
                    left,
                    right,
                    w,
                    y,
                    x_base,
                    d,
                    valid_w,
                    &mut ad_buf,
                    &mut ring[r * valid_w..(r + 1) * valid_w],
                );
                let row_slice = &ring[r * valid_w..(r + 1) * valid_w];
                for x in 0..valid_w {
                    vsum[x] += row_slice[x];
                }
            }

            let mut ring_oldest = 0usize;
            for by in 0..tile_h {
                let row_off = by * valid_w;
                for (x, &c) in vsum.iter().enumerate().take(valid_w) {
                    let idx = row_off + x;
                    if d > 0 && best_disp[idx] as usize == d - 1 {
                        best_plus1[idx] = c;
                    }
                    if c < best_cost[idx] {
                        best_cost[idx] = c;
                        best_disp[idx] = d as u8;
                        best_minus1[idx] = prev_cost[idx];
                        best_plus1[idx] = u16::MAX;
                    }
                    prev_cost[idx] = c;
                }

                let next_y = ty0 + by + 3;
                if by + 1 < tile_h && next_y < h {
                    let old_slice = &mut ring[ring_oldest * valid_w..(ring_oldest + 1) * valid_w];
                    for x in 0..valid_w {
                        vsum[x] -= old_slice[x];
                    }
                    compute_row_hsum5_scalar(
                        left,
                        right,
                        w,
                        next_y,
                        x_base,
                        d,
                        valid_w,
                        &mut ad_buf,
                        old_slice,
                    );
                    for x in 0..valid_w {
                        vsum[x] += old_slice[x];
                    }
                    ring_oldest = if ring_oldest == 4 { 0 } else { ring_oldest + 1 };
                }
            }
        }

        for by in 0..tile_h {
            let local_y = (ty0 + by) - out_y_offset;
            let out_row = &mut disp_q4_slice[local_y * w..(local_y + 1) * w];
            for v in out_row.iter_mut() {
                *v = -16;
            }
            let row_off = by * valid_w;
            for x in 2..valid_w.saturating_sub(2) {
                let idx = row_off + x;
                let d = best_disp[idx] as i32;
                let c0 = best_cost[idx] as i32;
                let cm = best_minus1[idx] as i32;
                let cp = best_plus1[idx] as i32;
                let mut sub = 0i32;
                if d > 0 && d + 1 < num_disp as i32 && cm < 60000 && cp < 60000 {
                    let denom = (cm + cp - 2 * c0).max(1);
                    sub = (((cm - cp) * 8) / denom).clamp(-8, 8);
                }
                out_row[x_base + x] = ((d << 4) + sub) as i16;
            }
        }

        ty0 = ty1;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn compute_row_hsum5_scalar(
    left: &[u8],
    right: &[u8],
    w: usize,
    y: usize,
    x_base: usize,
    d: usize,
    valid_w: usize,
    ad_buf: &mut [u8; 640],
    hsum_out: &mut [u16],
) {
    let l_row = &left[y * w + x_base..y * w + x_base + valid_w];
    let r_row = &right[y * w + x_base - d..y * w + x_base - d + valid_w];
    for x in 0..valid_w {
        ad_buf[x] = l_row[x].abs_diff(r_row[x]);
    }
    if valid_w < 5 {
        return;
    }
    let mut acc = u16::from(ad_buf[0])
        + u16::from(ad_buf[1])
        + u16::from(ad_buf[2])
        + u16::from(ad_buf[3])
        + u16::from(ad_buf[4]);
    hsum_out[0] = acc;
    hsum_out[1] = acc;
    hsum_out[2] = acc;
    for x in 3..valid_w - 2 {
        acc = acc + u16::from(ad_buf[x + 2]) - u16::from(ad_buf[x - 3]);
        hsum_out[x] = acc;
    }
    hsum_out[valid_w - 2] = acc;
    hsum_out[valid_w - 1] = acc;
}

/// Runs L2-tiled `5x5` Stereo SAD across 1 or 2 HP cores (`use_pie`, `dual`).
#[allow(clippy::too_many_arguments)]
pub fn stereo_sad_5x5(
    left: &[u8],
    right: &[u8],
    w: usize,
    h: usize,
    num_disp: usize,
    use_pie: bool,
    dual: Option<&BenchDualCore>,
    disp_q4: &mut [i16],
) {
    if let Some(exec) = dual {
        let mid = (h / 2).clamp(2, h.saturating_sub(2));
        let split_elem = mid * w;
        let (out_top, out_bot) = disp_q4.split_at_mut(split_elem);
        if use_pie {
            exec.run_both_cores(
                || {
                    stereo_sad_5x5_tiled_pie(0, left, right, w, h, 2, mid, 0, num_disp, out_top);
                },
                || {
                    stereo_sad_5x5_tiled_pie(
                        1,
                        left,
                        right,
                        w,
                        h,
                        mid,
                        h.saturating_sub(2),
                        mid,
                        num_disp,
                        out_bot,
                    );
                },
            );
        } else {
            exec.run_both_cores(
                || {
                    stereo_sad_5x5_tiled_scalar(left, right, w, h, 2, mid, 0, num_disp, out_top);
                },
                || {
                    stereo_sad_5x5_tiled_scalar(
                        left,
                        right,
                        w,
                        h,
                        mid,
                        h.saturating_sub(2),
                        mid,
                        num_disp,
                        out_bot,
                    );
                },
            );
        }
    } else if use_pie {
        stereo_sad_5x5_tiled_pie(
            0,
            left,
            right,
            w,
            h,
            2,
            h.saturating_sub(2),
            0,
            num_disp,
            disp_q4,
        );
    } else {
        stereo_sad_5x5_tiled_scalar(
            left,
            right,
            w,
            h,
            2,
            h.saturating_sub(2),
            0,
            num_disp,
            disp_q4,
        );
    }
}
