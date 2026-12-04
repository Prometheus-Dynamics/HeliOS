//! ESP32-P4 Intensive CV & USB-A OTG Stereo Camera Hardware Benchmark Suite.
//!
//! Phases executed on real Waveshare ESP32-P4-WIFI6-POE-ETH (`400 MHz` dual HP cores + PIE
//! 128-bit SIMD + 32 MB 250 MHz Hex PSRAM + USB 2.0 High-Speed OTG Host):
//! 1. Phase 1: Enumerate & capture from the plugged-in USB stereo camera (`1bcf:0b15`
//!    SunplusIT SPCA2650 SBS stereo) across key stereo resolutions (`YUY2` & `MJPG`).
//! 2. Phase 2A: Stereo Disparity / Depth Mapping (`eidos-depth::{StereoBm, StereoSgbm}` +
//!    L2-tiled 5x5 SAD `1C/2C x Scalar/PIE128`) directly on the live USB stereo frames.
//! 3. Phase 2B: Upload real `synth-room` video frames + `gt_poses` + `gt_depth` over UART0
//!    (`921600` baud) into PSRAM and benchmark `eidos-features::{FastDetector, GoodFeatures, Orb,
//!    BruteForceMatcher}`, `eidos-motion::SparseLucasKanade`, Sparse 3D DLT Triangulation, and
//!    `eidos-reconstruction::{TsdfVolume, TsdfIntegrator}`.
//! 4. Phase 3: Upload 4 distinct real AprilTag frames (`320x240`, `640x480`, `1280x720`) into
//!    PSRAM and benchmark `N = 1, 2, 3, 4` concurrent `TrackedTagDetector` instances across
//!    `AprilTag16h5` & `AprilTag36h11` (`1C`, `2C-BandPar`, `2C-CamPar`, Tracked & Cold).

#![no_std]
#![no_main]

extern crate alloc;

mod bench_cv;
mod dual_core;
mod pie_stereo;
mod usb_otg_hs;

use alloc::vec::Vec;

use esp32p4::UART0;
use esp_alloc::{HeapRegion, MemoryCapability};
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    psram::{Psram, PsramConfig},
};
use esp_println::println;
use lab_demo_common::{Clock, esp::EspClock};

use crate::{
    bench_cv::{
        CamPoseF32, downsample_2x2_gray, run_feature_and_3d_benchmarks,
        run_multicam_apriltag_benchmarks, run_stereo_benchmarks, split_sbs_yuy2_to_lr,
    },
    dual_core::BenchDualCore,
    pie_stereo::verify_pie_absdiff_self_test,
    usb_otg_hs::{UsbOtgHsHost, print_device_summary},
};

esp_bootloader_esp_idf::esp_app_desc!();

fn uart0_read_clkdiv() -> (u16, u8) {
    let uart = unsafe { &*UART0::ptr() };
    let r = uart.clkdiv().read();
    (r.clkdiv().bits(), r.clkdiv_frag().bits())
}

fn uart0_set_baud(boot_div: u16, boot_frag: u8, target_baud: u32) {
    let clk = EspClock;
    let uart = unsafe { &*UART0::ptr() };
    // Flush TX FIFO before switching baud
    let t0 = clk.now_us();
    while uart.status().read().txfifo_cnt().bits() > 0 && clk.now_us().wrapping_sub(t0) < 50_000 {
        core::hint::spin_loop();
    }
    let t1 = clk.now_us();
    while clk.now_us().wrapping_sub(t1) < 2_000 {
        core::hint::spin_loop();
    }
    let boot_x16 = u64::from(boot_div) * 16 + u64::from(boot_frag);
    let new_x16 = (boot_x16 * 115_200 + u64::from(target_baud / 2)) / u64::from(target_baud);
    let div = (new_x16 / 16).clamp(1, 0x0FFF) as u16;
    let frag = (new_x16 % 16) as u8;
    uart.clkdiv()
        .write(|w| unsafe { w.clkdiv().bits(div).clkdiv_frag().bits(frag) });
    uart.reg_update().write(|w| w.reg_update().set_bit());
    while uart.reg_update().read().reg_update().bit_is_set() {
        core::hint::spin_loop();
    }
}

#[inline(always)]
fn uart0_read_byte_timeout(timeout_us: u64) -> Option<u8> {
    let uart = unsafe { &*UART0::ptr() };
    let clk = EspClock;
    let t0 = clk.now_us();
    loop {
        if uart.status().read().rxfifo_cnt().bits() > 0 {
            return Some(uart.fifo().read().rxfifo_rd_byte().bits());
        }
        if clk.now_us().wrapping_sub(t0) >= timeout_us {
            return None;
        }
    }
}

#[inline(always)]
fn uart0_write_byte(b: u8) {
    let uart = unsafe { &*UART0::ptr() };
    while uart.status().read().txfifo_cnt().bits() >= 120 {
        core::hint::spin_loop();
    }
    uart.fifo().write(|w| unsafe { w.rxfifo_rd_byte().bits(b) });
}

fn uart0_read_exact(dst: &mut [u8], timeout_us: u64) -> bool {
    let uart = unsafe { &*UART0::ptr() };
    let clk = EspClock;
    let mut got = 0usize;
    let mut last_rx = clk.now_us();
    while got < dst.len() {
        let mut cnt = usize::from(uart.status().read().rxfifo_cnt().bits());
        if cnt > 0 {
            last_rx = clk.now_us();
            while cnt > 0 && got < dst.len() {
                dst[got] = uart.fifo().read().rxfifo_rd_byte().bits();
                got += 1;
                cnt -= 1;
            }
        } else if clk.now_us().wrapping_sub(last_rx) >= timeout_us {
            return false;
        }
    }
    true
}

/// Simple 16-byte-aligned bump arena in External PSRAM for cold input frames/datasets so that
/// 100% of ESP32-P4's 512 KiB internal 400 MHz L2MEM heap stays reserved for hot CV working state
/// (stereo tiles, feature pyramids, and N=1..4 concurrent `TrackedTagDetector` scratch!).
struct PsramArena {
    base: *mut u8,
    cap: usize,
    off: usize,
}

impl PsramArena {
    fn new(base: *mut u8, cap: usize) -> Self {
        Self { base, cap, off: 0 }
    }

    fn alloc_slice(&mut self, len: usize) -> &'static mut [u8] {
        let aligned = (self.off + 15) & !15;
        assert!(aligned + len <= self.cap, "PSRAM arena OOM");
        self.off = aligned + len;
        unsafe {
            let ptr = self.base.add(aligned);
            core::ptr::write_bytes(ptr, 0, len);
            core::slice::from_raw_parts_mut(ptr, len)
        }
    }
}

/// Binary slot IDs for UART0 host-to-P4 dataset upload:
/// - `1`: `synth-room` 320x240 Gray8 frames (`N * 76800 B`)
/// - `2`: `synth-room` 640x480 Gray8 frames (`N * 307200 B`)
/// - `3`: `synth-room` poses (`[fx,fy,cx,cy]` 16B + `N * 48B` CamPoseF32)
/// - `4`: `synth-room` 160x120 `f32` depth maps (`N * 76800 B`)
/// - `5`: `real-640x480` 4 AprilTag Gray8 frames (`4 * 307200 B`)
/// - `6`: `real-1280x720` 4 AprilTag Gray8 frames (`4 * 921600 B`)
/// - `0xFF`: Upload complete -> run Phase 2B & Phase 3!
struct UploadedDataset {
    synth_320: &'static [u8],
    synth_640: &'static [u8],
    poses_raw: &'static [u8],
    depths_160_raw: &'static [u8],
    tags_640: &'static [u8],
    tags_720: &'static [u8],
}

fn receive_dataset_over_uart(
    boot_div: u16,
    boot_frag: u8,
    psram_arena: &mut PsramArena,
) -> Option<UploadedDataset> {
    println!("@@READY_UPLOAD@@");
    // Wait up to 60 seconds for 6-byte handshake "UP9216"
    let mut hs = [0u8; 6];
    let mut matched = 0usize;
    let target = b"UP9216";
    let clk = EspClock;
    let t0 = clk.now_us();
    while clk.now_us().wrapping_sub(t0) < 60_000_000 {
        if let Some(b) = uart0_read_byte_timeout(50_000) {
            if b == target[matched] {
                hs[matched] = b;
                matched += 1;
                if matched == 6 {
                    break;
                }
            } else {
                matched = usize::from(b == target[0]);
            }
        }
    }
    if matched < 6 {
        println!("[UPLOAD] No host handshake received within 60s -> skipping Phase 2B/3 upload.");
        return None;
    }
    let _ = hs;
    println!("@@OK9216@@");
    uart0_set_baud(boot_div, boot_frag, 921_600);

    let mut ds = UploadedDataset {
        synth_320: &[],
        synth_640: &[],
        poses_raw: &[],
        depths_160_raw: &[],
        tags_640: &[],
        tags_720: &[],
    };

    const CHUNK: usize = 4096;
    loop {
        let mut hdr = [0u8; 5];
        if !uart0_read_exact(&mut hdr, 10_000_000) {
            println!("[UPLOAD] Header timeout!");
            return None;
        }
        let slot = hdr[0];
        let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        if slot == 0xFF {
            uart0_write_byte(b'D');
            break;
        }
        let buf = psram_arena.alloc_slice(len);
        uart0_write_byte(b'G'); // Ready for chunks
        let mut off = 0usize;
        while off < len {
            let take = (len - off).min(CHUNK);
            if !uart0_read_exact(&mut buf[off..off + take], 5_000_000) {
                uart0_write_byte(b'E');
                println!("[UPLOAD] Chunk timeout slot={} off={}/{}", slot, off, len);
                return None;
            }
            off += take;
            uart0_write_byte(b'A'); // Chunk ACK
        }
        match slot {
            1 => ds.synth_320 = buf,
            2 => ds.synth_640 = buf,
            3 => ds.poses_raw = buf,
            4 => ds.depths_160_raw = buf,
            5 => ds.tags_640 = buf,
            6 => ds.tags_720 = buf,
            _ => {}
        }
    }

    println!(
        "[UPLOAD] Complete (PSRAM arena used={} KiB, L2MEM heap free)! synth320={}B synth640={}B poses={}B depth160={}B tags640={}B tags720={}B",
        psram_arena.off / 1024,
        ds.synth_320.len(),
        ds.synth_640.len(),
        ds.poses_raw.len(),
        ds.depths_160_raw.len(),
        ds.tags_640.len(),
        ds.tags_720.len()
    );
    Some(ds)
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    let (boot_div, boot_frag) = uart0_read_clkdiv();

    // 224 KiB internal L2MEM heap + 64 KiB reclaimed dram2_seg (288 KiB fast 400 MHz SRAM heap + ~61 KiB stack!)
    // Cold camera/dataset frames live in PSRAM arena so 100% of L2MEM heap serves hot CV scratch!
    esp_alloc::heap_allocator!(size: 224 * 1024);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);

    let dual = BenchDualCore::start(peripherals.CPU_CTRL);

    println!("================================================================");
    println!("ESP32-P4 INTENSIVE CV & USB-A OTG STEREO CAMERA BENCHMARK SUITE");
    println!("================================================================");

    let pie_ok = verify_pie_absdiff_self_test();

    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    println!(
        "[MEM] Hex PSRAM mapped: {:p} ({} MB @ 250 MHz), L2MEM heap=288 KiB (+67.6 KiB PIE static L2)",
        psram_ptr,
        psram_len / (1024 * 1024)
    );

    // Reserve first 9 MB of PSRAM (8 MB raw USB capture reused for 6.3 MB uploaded datasets in
    // Phase 2B/3 + 1 MB live stereo pairs); register remaining 23 MB as External PSRAM heap so
    // 288 KiB L2MEM heap stays 100% free AND 2.5cm Standard + Compact8 TSDF + MeshExtractor fit!
    let arena_len = 9 * 1024 * 1024;
    let mut psram_arena = PsramArena::new(psram_ptr, arena_len);
    let capture_buf: &'static mut [u8] = psram_arena.alloc_slice(8 * 1024 * 1024);
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            psram_ptr.add(arena_len),
            psram_len - arena_len,
            MemoryCapability::External.into(),
        ));
    }

    // Live stereo pair buffers in PSRAM arena (16B aligned, keeping L2MEM heap 100% free!)
    let mut live_left_320 = psram_arena.alloc_slice(320 * 240);
    let mut live_right_320 = psram_arena.alloc_slice(320 * 240);
    let mut live_left_640 = psram_arena.alloc_slice(640 * 480);
    let mut live_right_640 = psram_arena.alloc_slice(640 * 480);
    let mut have_live_320 = false;
    let mut have_live_640 = false;

    println!("================================================================");
    println!("PART 1: USB-A OTG 2.0 HS STEREO CAMERA ENUMERATION & CAPTURE");
    println!("================================================================");
    match UsbOtgHsHost::init_and_connect(3000) {
        Ok(host) => match host.enumerate_device(1, host.root_speed) {
            Ok((root_dev, _cfg)) => {
                print_device_summary(&root_dev);

                // Benchmark ALL key side-by-side stereo modes (both YUY2 and MJPG!)
                let target_modes: &[(bool, u16, u16, u32)] = &[
                    (false, 640, 240, 20),   // 2x 320x240 YUY2 @ 30fps
                    (false, 1280, 480, 8),   // 2x 640x480 YUY2 @ 5fps
                    (false, 1600, 600, 12),  // 2x 800x600 YUY2 @ 10fps
                    (false, 2560, 720, 6),   // 2x 1280x720 YUY2 @ 5fps
                    (false, 3840, 1080, 5),  // 2x 1920x1080 YUY2 @ 3fps
                    (true, 640, 240, 25),    // 2x 320x240 MJPG @ 30fps
                    (true, 1280, 480, 25),   // 2x 640x480 MJPG @ 30fps
                    (true, 1600, 600, 25),   // 2x 800x600 MJPG @ 30fps
                    (true, 2560, 720, 25),   // 2x 1280x720 MJPG @ 30fps
                    (true, 3840, 1080, 20),  // 2x 1920x1080 MJPG @ 30fps
                ];

                if let Some(stream) = root_dev.uvc_streams.first() {
                    for &(want_mjpeg, w, h, n_frames) in target_modes {
                        let Some(fmt) = stream.formats.iter().find(|f| f.is_mjpeg == want_mjpeg)
                        else {
                            continue;
                        };
                        let Some(fr) = fmt.frames.iter().find(|f| f.width == w && f.height == h)
                        else {
                            continue;
                        };
                        match host.uvc_capture_frames(
                            &root_dev,
                            stream,
                            fmt,
                            fr,
                            n_frames,
                            6000,
                            capture_buf,
                        ) {
                            Ok(st) => {
                                let (fps_x100, kbps) = if st.steady_elapsed_us > 0 {
                                    (
                                        (u64::from(st.steady_frames) * 100_000_000)
                                            / st.steady_elapsed_us,
                                        (st.steady_bytes * 1_000_000)
                                            / (st.steady_elapsed_us * 1024),
                                    )
                                } else {
                                    (0, 0)
                                };
                                println!(
                                    "[UVC-MODE] {:>4}x{:<4} {:<4} | steady_fps={:>2}.{:02} ({}f/{}ms) | wire={:>5} KiB/s ({:>2}.{:02} MiB/s) | frame={}B | pkts_ok={} err={}",
                                    st.width,
                                    st.height,
                                    if st.is_mjpeg { "MJPG" } else { "YUY2" },
                                    fps_x100 / 100,
                                    fps_x100 % 100,
                                    st.steady_frames,
                                    st.steady_elapsed_us / 1000,
                                    kbps,
                                    kbps / 1024,
                                    ((kbps % 1024) * 100) / 1024,
                                    st.last_frame_bytes,
                                    st.pkts_ok,
                                    st.pkts_err
                                );
                                // Save real live side-by-side stereo YUY2 pairs for Part 2A!
                                if !want_mjpeg
                                    && w == 640
                                    && h == 240
                                    && st.last_frame_bytes == 640 * 240 * 2
                                {
                                    split_sbs_yuy2_to_lr(
                                        &capture_buf[..640 * 240 * 2],
                                        320,
                                        240,
                                        &mut live_left_320,
                                        &mut live_right_320,
                                    );
                                    have_live_320 = true;
                                }
                                if !want_mjpeg
                                    && w == 1280
                                    && h == 480
                                    && st.last_frame_bytes == 1280 * 480 * 2
                                {
                                    split_sbs_yuy2_to_lr(
                                        &capture_buf[..1280 * 480 * 2],
                                        640,
                                        480,
                                        &mut live_left_640,
                                        &mut live_right_640,
                                    );
                                    have_live_640 = true;
                                }
                            }
                            Err(e) => {
                                println!("[UVC-MODE] {}x{} failed: {}", w, h, e);
                            }
                        }
                    }
                }
            }
            Err(e) => println!("[USB-HS] Enumeration failed: {}", e),
        },
        Err(e) => println!("[USB-HS] Init/connect failed: {}", e),
    }

    if have_live_320 && have_live_640 {
        println!("[STEREO-SRC] Using REAL LIVE USB stereo camera frames (320x240 & 640x480 YUY2)!");
        run_stereo_benchmarks(
            &live_left_320,
            &live_right_320,
            &live_left_640,
            &live_right_640,
            &dual,
            pie_ok,
        );
    } else {
        println!("[STEREO-SRC] Live stereo capture unavailable -> skipping Part 2A.");
    }

    // Reuse the dead 8 MB USB capture region for uploaded Phase 2B/3 datasets (6.3 MB + 300 KiB 320p tags)!
    let mut upload_arena = PsramArena::new(psram_ptr, 8 * 1024 * 1024);
    if let Some(ds) = receive_dataset_over_uart(boot_div, boot_frag, &mut upload_arena) {
        // Parse synth-room 320x240 frames
        let n320 = ds.synth_320.len() / (320 * 240);
        let frames_320: Vec<&[u8]> = (0..n320)
            .map(|i| &ds.synth_320[i * 76800..(i + 1) * 76800])
            .collect();
        let n640 = ds.synth_640.len() / (640 * 480);
        let frames_640: Vec<&[u8]> = (0..n640)
            .map(|i| &ds.synth_640[i * 307200..(i + 1) * 307200])
            .collect();

        // Parse intrinsics + poses
        let mut fx = 280.0f32;
        let mut fy = 280.0f32;
        let mut cx = 160.0f32;
        let mut cy = 120.0f32;
        let mut poses = Vec::new();
        if ds.poses_raw.len() >= 16 {
            let rd = |o: usize| -> f32 {
                f32::from_le_bytes([
                    ds.poses_raw[o],
                    ds.poses_raw[o + 1],
                    ds.poses_raw[o + 2],
                    ds.poses_raw[o + 3],
                ])
            };
            fx = rd(0);
            fy = rd(4);
            cx = rd(8);
            cy = rd(12);
            let mut off = 16;
            while off + 48 <= ds.poses_raw.len() {
                poses.push(CamPoseF32 {
                    r: [
                        [rd(off), rd(off + 4), rd(off + 8)],
                        [rd(off + 12), rd(off + 16), rd(off + 20)],
                        [rd(off + 24), rd(off + 28), rd(off + 32)],
                    ],
                    t: [rd(off + 36), rd(off + 40), rd(off + 44)],
                });
                off += 48;
            }
        }

        // Zero-copy aligned f32 view over PSRAM-resident 160x120 depths (0 B L2MEM heap used!)
        let depth_floats: &'static [f32] = unsafe {
            core::slice::from_raw_parts(
                ds.depths_160_raw.as_ptr().cast::<f32>(),
                ds.depths_160_raw.len() / 4,
            )
        };
        let ndepth = depth_floats.len() / (160 * 120);
        let depths_160: Vec<&[f32]> = (0..ndepth)
            .map(|i| &depth_floats[i * 19200..(i + 1) * 19200])
            .collect();

        run_feature_and_3d_benchmarks(
            &frames_320,
            &frames_640,
            &poses,
            &depths_160,
            fx,
            fy,
            cx,
            cy,
            &dual,
        );

        // Prepare 4 distinct real AprilTag frames at 320x240 (in reused upload_arena, keeping L2MEM free!)
        let tags_320_storage = upload_arena.alloc_slice(4 * 320 * 240);
        let mut cams_320: Vec<&'static [u8]> = Vec::new();
        let mut cams_640: Vec<&'static [u8]> = Vec::new();
        let mut cams_720: Vec<&'static [u8]> = Vec::new();
        if ds.tags_640.len() >= 4 * 307_200 {
            for c in 0..4 {
                let s = &ds.tags_640[c * 307_200..(c + 1) * 307_200];
                cams_640.push(s);
                downsample_2x2_gray(
                    s,
                    640,
                    480,
                    &mut tags_320_storage[c * 76_800..(c + 1) * 76_800],
                );
            }
            for c in 0..4 {
                cams_320.push(&tags_320_storage[c * 76_800..(c + 1) * 76_800]);
            }
        }
        if ds.tags_720.len() >= 4 * 921_600 {
            for c in 0..4 {
                cams_720.push(&ds.tags_720[c * 921_600..(c + 1) * 921_600]);
            }
        }
        run_multicam_apriltag_benchmarks(&cams_320, &cams_640, &cams_720, &dual);
    }

    println!("@@ALL_BENCH_DONE@@");
    loop {
        core::hint::spin_loop();
    }
}
