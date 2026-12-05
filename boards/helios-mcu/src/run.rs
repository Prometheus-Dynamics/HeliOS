//! The HeliOS MCU main loop. A board brings its hardware up, hands it over as a [`Board`] with its memory
//! ([`Memory`]) and its vision setup ([`Vision`]), and calls [`run`]. The loop is the blocking poll loop the
//! firmware has always had: read the host, run the vision pipeline, draw the dashboard, answer the host, pace.

use alloc::boxed::Box;

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing, StrBuf,
};
use eidos_core::BandExecutor;
use eidos_detectors::aruco::TrackedTagOutput;

use crate::board::{Attitude, Board, HeapUse, Screen};
use crate::dashboard::{
    DashboardSnapshot, StageBar, draw_chrome, draw_compact_telemetry_slice,
    draw_r8_live_frame_parallel, draw_telemetry_slice_in_band, telemetry_band,
    telemetry_band_bytes, telemetry_slices,
};
use crate::node_proto::{
    NodeActions, NodeProto, STREAM_BYTES, STREAM_H, STREAM_W, downsample_r8_to_80x60,
    emit_frame_r8_b64, execute_graph_r8,
};
use crate::vision::{BenchRow, BenchSuiteSpec, LiveStepReport, LiveTagRunner, run_bench_suite};
use crate::{AtlasTelemetry, Clock};

/// The most startup benchmark rows a dashboard shows (a `Tablet`'s seven).
pub const MAX_BENCH_ROWS: usize = 7;
/// The IMU is read every this many frames.
const IMU_EVERY: u32 = 8;
/// The longest gap the IMU's filter is given, so a stall does not throw the heading.
const IMU_MAX_DT_US: u64 = 250_000;
/// The real-time clock is read every this many frames.
const RTC_EVERY: u32 = 30;
/// A layout with a telemetry band starts drawing it again every this many frames: each round ends in a copy
/// of the whole band into every framebuffer.
const BAND_ROUND_FRAMES: u32 = 12;

/// What the loop runs the vision on: an Eidos band executor that can also say how long its other cores worked,
/// so the dashboard shows each core's load.
pub trait Executor: BandExecutor {
    /// The microseconds the other core worked since the last call; `None` on an executor that runs on one core.
    fn take_other_core_busy_us(&self) -> Option<u32> {
        None
    }
}

impl Executor for eidos_core::InlineExecutor {}

/// The heap's use, the internal heap and the PSRAM one together.
fn all_heap<B: Board>() -> HeapUse {
    let sram = B::heap();
    let psram = B::psram_heap().unwrap_or_default();
    HeapUse {
        used: sram.used + psram.used,
        free: sram.free + psram.free,
    }
}

/// The heap bytes in use, for the bench runner.
fn all_heap_used<B: Board>() -> usize {
    all_heap::<B>().used
}

/// The board's static buffers, claimed once at boot. The framebuffers are the screen's.
pub struct Memory {
    /// The scene: the startup benchmarks' frames, then the live frame (`live_w * live_h` bytes) followed by
    /// the pipeline's three `80x60` buffers and, on a layout with one, the telemetry card's band
    /// ([`telemetry_band_bytes`]).
    pub scene: &'static mut [u8],
}

impl Memory {
    /// The scene bytes a live size needs: the live frame and the pipeline's three buffers. A layout with a
    /// telemetry band needs [`telemetry_band_bytes`] more.
    pub const fn scene_bytes(live_w: usize, live_h: usize) -> usize {
        live_w * live_h + 3 * STREAM_BYTES
    }
}

/// What the board's vision runs.
pub struct Vision {
    /// The startup benchmarks, run once before the dashboard comes up (at most [`MAX_BENCH_ROWS`]).
    pub bench: &'static [BenchSuiteSpec],
    /// Makes the live tag runner. Called after the benchmarks, so they have the whole heap.
    pub runner: fn() -> Box<LiveTagRunner>,
    /// The live frame's size.
    pub live_w: usize,
    pub live_h: usize,
    /// The camera's name in the pipeline config (`virtual` for the rendered scene).
    pub camera: &'static str,
    /// The frame stream's default and highest rate, frames a second.
    pub stream_hz: (u32, u32),
}

/// Runs the board: the startup benchmarks and the dashboard's first paint, then the main loop, forever.
pub fn run<B: Board, E: Executor>(board: B, exec: E, mem: Memory, vision: Vision) -> ! {
    let mut core = Core::start(board, exec, mem, vision);
    loop {
        core.tick();
    }
}

/// The loop's state between two frames.
pub struct Core<B: Board, E: Executor> {
    board: B,
    exec: E,
    clock: B::Clock,
    scene: &'static mut [u8],
    raw_small: &'static mut [u8; STREAM_BYTES],
    stream_buf: &'static mut [u8; STREAM_BYTES],
    graph_scratch: &'static mut [u8; STREAM_BYTES],
    /// The telemetry card's band, drawn here and copied into each framebuffer (empty for `Compact`).
    band: &'static mut [u8],
    /// Which framebuffers still need the band's last finished round, a bit each.
    band_copy_mask: u8,
    /// Frames presented, so the loop knows which buffer of a double-buffered screen it draws into.
    presents: usize,
    live_w: usize,
    live_h: usize,
    runner: Box<LiveTagRunner>,
    tag_out: Box<TrackedTagOutput>,
    proto: NodeProto,
    fps: FpsMeter,
    hist: RollingLogLinearHist<16>,
    cores: CoreLoadTracker<2>,
    spark: SampleRing<u32, 48>,
    spark_ordered: [u32; 48],
    boot_us: u64,
    last_frame_start_us: u64,
    last_log_us: u64,
    log_seq: u32,
    frame_count: u32,
    last_draw_us: u32,
    last_blit_us: u32,
    soc_temp_c_x10: i16,
    prev_button: bool,
    tel_slice: u8,
    attitude: Option<Attitude>,
    last_imu_us: u64,
    rtc_hms: Option<(u8, u8, u8)>,
}

impl<B: Board, E: Executor> Core<B, E> {
    /// Runs the startup benchmarks, paints the dashboard, lights the screen and makes the live runner.
    pub fn start(mut board: B, exec: E, mem: Memory, vision: Vision) -> Self {
        let clock = board.clock();
        let band_bytes = telemetry_band_bytes(&B::CAPS);
        let need = Memory::scene_bytes(vision.live_w, vision.live_h) + band_bytes;
        assert!(
            B::Screen::BUFFERS == 1 || telemetry_band(&B::CAPS).is_some(),
            "a double-buffered screen needs a layout with a telemetry band"
        );
        assert!(
            (1..=8).contains(&B::Screen::BUFFERS),
            "one to eight framebuffers"
        );
        assert!(
            mem.scene.len() >= need,
            "the scene buffer has {} bytes; the live size needs {need}",
            mem.scene.len()
        );
        assert!(
            vision.bench.len() <= MAX_BENCH_ROWS,
            "at most {MAX_BENCH_ROWS} startup benchmarks"
        );
        let soc_temp_c_x10 = board.soc_temp_c_x10();

        let (scene, bench_rows) =
            run_startup_benches(&mut board, &clock, &exec, vision.bench, mem.scene);
        // The benchmarks' work is not the loop's.
        let _ = exec.take_other_core_busy_us();
        let (scene, tail) = scene.split_at_mut(vision.live_w * vision.live_h);
        let (raw_small, tail) = tail.split_at_mut(STREAM_BYTES);
        let (stream_buf, tail) = tail.split_at_mut(STREAM_BYTES);
        let (graph_scratch, tail) = tail.split_at_mut(STREAM_BYTES);
        let band = &mut tail[..band_bytes];

        // The chrome in every framebuffer; the band starts as the chrome's rows.
        let stride = B::CAPS.width * 2;
        for i in 0..B::Screen::BUFFERS {
            let screen = board.screen();
            let fb = screen.back_buffer();
            draw_chrome(fb, &B::CAPS, &bench_rows[..vision.bench.len()]);
            if i == 0
                && let Some((y0, y1)) = telemetry_band(&B::CAPS)
            {
                band.copy_from_slice(&fb[y0 * stride..y1 * stride]);
            }
            screen.present(0, B::CAPS.height);
            screen.wait_pending();
        }
        board.screen().set_backlight(true);
        let heap = all_heap::<B>();
        board.log(format_args!(
            "Dashboard live (heap used={}B free={}B).",
            heap.used, heap.free
        ));

        let runner = (vision.runner)();
        let tag_out = alloc_tag_out();
        let proto = NodeProto::new(B::ID, vision.camera, vision.stream_hz.0, vision.stream_hz.1);
        let heap = all_heap::<B>();
        board.log(format_args!(
            "[MCU-BOOT] board={} chip={} fw={} res={}x{} heap_used={}KiB heap_free={}KiB",
            B::ID,
            B::CHIP,
            crate::FW_VERSION,
            vision.live_w,
            vision.live_h,
            heap.used / 1024,
            heap.free / 1024,
        ));

        let boot_us = clock.now_us();
        let prev_button = board.button_pressed();
        let attitude = board.read_attitude(0);
        let rtc_hms = board.rtc_hms();
        Self {
            board,
            exec,
            clock,
            scene,
            raw_small: raw_small.try_into().expect("STREAM_BYTES"),
            stream_buf: stream_buf.try_into().expect("STREAM_BYTES"),
            graph_scratch: graph_scratch.try_into().expect("STREAM_BYTES"),
            band,
            band_copy_mask: 0,
            presents: B::Screen::BUFFERS,
            live_w: vision.live_w,
            live_h: vision.live_h,
            runner,
            tag_out,
            proto,
            fps: FpsMeter::new(),
            hist: RollingLogLinearHist::<16>::with_base_shift(30, 4),
            cores: CoreLoadTracker::<2>::with_ema_shift(2),
            spark: SampleRing::new(),
            spark_ordered: [0; 48],
            boot_us,
            last_frame_start_us: boot_us,
            last_log_us: boot_us,
            log_seq: 0,
            frame_count: 0,
            last_draw_us: 0,
            last_blit_us: 0,
            soc_temp_c_x10,
            prev_button,
            tel_slice: 0,
            attitude,
            last_imu_us: boot_us,
            rtc_hms,
        }
    }

    /// The board, for a test to look at.
    pub fn board(&self) -> &B {
        &self.board
    }

    /// Frames run so far.
    pub fn frame_count(&self) -> u32 {
        self.frame_count
    }

    /// One frame: the host's commands, the pipeline, the LED, the dashboard, a frame to the host, pacing and
    /// the stats, and the telemetry line once a second.
    pub fn tick(&mut self) {
        let clock = self.clock;
        let frame_start_us = clock.now_us();
        let period_us = frame_start_us.saturating_sub(self.last_frame_start_us) as u32;
        self.last_frame_start_us = frame_start_us;

        let actions = self.read_host();

        let button = self.board.button_pressed();
        let mut force_redraw = false;
        if button && !self.prev_button {
            self.hist.reset();
            self.fps.reset();
            self.cores.reset();
            self.spark.clear();
            force_redraw = true;
            self.board.button_reset();
            self.board
                .log(format_args!("[MCU] board={} event=boot_btn_reset", B::ID));
        }
        self.prev_button = button;

        if self.frame_count.is_multiple_of(IMU_EVERY) {
            let dt_us = frame_start_us
                .saturating_sub(self.last_imu_us)
                .min(IMU_MAX_DT_US) as u32;
            if let Some(attitude) = self.board.read_attitude(dt_us) {
                self.attitude = Some(attitude);
                self.last_imu_us = frame_start_us;
            }
        }
        if self.frame_count.is_multiple_of(RTC_EVERY)
            && let Some(hms) = self.board.rtc_hms()
        {
            self.rtc_hms = Some(hms);
        }
        let imu_roll_pitch_x10 = self.attitude.map(|a| (a.roll_x10, a.pitch_x10));
        let sensor_temp_c_x10 = self.attitude.map_or(DeviceStats::TEMP_NA, |a| a.temp_c_x10);

        let live_n = self.live_w * self.live_h;
        let has_px = self.proto.graph.has_pixel_ops();
        let step = self.run_pipeline(has_px);

        let rgb = if self.proto.cfg.led_override {
            self.proto.cfg.led
        } else if step.detected_count >= 2 {
            [0x00, 0xFF, 0x50]
        } else if step.detected_count == 1 {
            [0x00, 0xD8, 0xFF]
        } else {
            [0x40, 0x60, 0xFF]
        };
        self.board.set_led(rgb);

        let caps = &B::CAPS;
        let band_rows = telemetry_band(caps);
        let slices = telemetry_slices(caps);
        let draw_all_tel =
            self.frame_count == 0 || force_redraw || actions.mode_changed || actions.family_changed;
        // A band's round starts only every `BAND_ROUND_FRAMES`, since it ends in a copy of the whole band.
        let round_may_start = band_rows.is_none()
            || self.tel_slice != 0
            || self.frame_count.is_multiple_of(BAND_ROUND_FRAMES);
        let slice_now = if draw_all_tel {
            Some(0xFFu8)
        } else if !step.is_full_search && round_may_start {
            let s = self.tel_slice;
            self.tel_slice = (self.tel_slice + 1) % slices;
            Some(s)
        } else {
            None
        };
        if draw_all_tel || slice_now == Some(0) {
            self.soc_temp_c_x10 = self.board.soc_temp_c_x10();
        }

        let sram_used_kb =
            (B::STATIC_SRAM_KB + (B::heap().used / 1024) as u32).min(caps.sram_total_kb);
        let psram_used_kb = (B::STATIC_PSRAM_KB
            + B::psram_heap().map_or(0, |p| (p.used / 1024) as u32))
        .min(caps.psram_total_kb);
        let spark_len = self.spark.copy_ordered_into(&mut self.spark_ordered);
        let spark_max_us = self
            .spark
            .min_max()
            .map_or(caps.target_budget_us, |(_, hi)| {
                hi.max(caps.target_budget_us)
            });
        let stages = [
            StageBar {
                label: "DET",
                us: step.detect_us,
            },
            StageBar {
                label: "RND",
                us: step.render_us.saturating_add(self.last_draw_us),
            },
            StageBar {
                label: "BLT",
                us: self.last_blit_us,
            },
        ];
        let extra = self.extra_line(has_px, sensor_temp_c_x10);
        let snap = DashboardSnapshot {
            fps_x10: self.fps.fps_x10(),
            avg_us: self.hist.avg_us(),
            p50_us: self.hist.p50_us(),
            p90_us: self.hist.p90_us(),
            p99_us: self.hist.p99_us(),
            max_us: self.hist.max_us(),
            core_permille: [
                self.cores.core_permille(0).unwrap_or(0),
                self.cores.core_permille(1).unwrap_or(0),
            ],
            soc_temp_c_x10: self.soc_temp_c_x10,
            sensor_temp_c_x10,
            sram_used_kb,
            psram_used_kb,
            stages: &stages,
            spark_samples: &self.spark_ordered[..spark_len],
            spark_max_us,
            detected_count: step.detected_count,
            detected_ids: step.detected_ids,
            is_full_search: step.is_full_search,
            uptime_s: (frame_start_us.saturating_sub(self.boot_us) / 1_000_000) as u32,
            frame_count: self.frame_count,
            drop_count: 0,
            imu_roll_pitch_x10,
            rtc_hms: self.rtc_hms,
            extra_line: Some(extra.as_str()),
            redraw_telemetry: false,
        };

        let t_draw0 = clock.now_us();
        let screen = self.board.screen();
        screen.wait_pending();
        let fb = screen.back_buffer();
        let (disp, disp_w, disp_h): (&[u8], usize, usize) = if has_px {
            (&self.stream_buf[..], STREAM_W, STREAM_H)
        } else {
            (&self.scene[..live_n], self.live_w, self.live_h)
        };
        let (dirty_y0, dirty_y1) = draw_r8_live_frame_parallel(
            &self.exec,
            fb,
            caps,
            disp,
            disp_w,
            disp_h,
            &self.tag_out,
            &snap,
        );
        let tel_dirty = match band_rows {
            None => slice_now.map(|si| draw_compact_telemetry_slice(fb, caps, &snap, si)),
            Some((y0, y1)) => {
                if let Some(si) = slice_now {
                    draw_telemetry_slice_in_band(self.band, caps, &snap, si);
                    if si == 0xFF || si + 1 == slices {
                        self.band_copy_mask = ((1u16 << B::Screen::BUFFERS) - 1) as u8;
                    }
                }
                let back_bit = 1u8 << (self.presents % B::Screen::BUFFERS);
                if self.band_copy_mask & back_bit != 0 {
                    self.band_copy_mask &= !back_bit;
                    let stride = caps.width * 2;
                    fb[y0 * stride..y1 * stride].copy_from_slice(self.band);
                    Some((y0, y1))
                } else {
                    None
                }
            }
        };
        let t_blit0 = clock.now_us();
        if let Some((sy0, sy1)) = tel_dirty
            && sy1 > sy0
        {
            screen.blit_rows_sync(sy0, sy1);
        }
        screen.present(dirty_y0, dirty_y1);
        self.presents = self.presents.wrapping_add(1);

        // A frame for the host after `SNAP`, or at the stream's rate after `STREAM ON` (nothing when idle).
        if self.proto.should_emit_frame(clock.now_us()) {
            if !has_px {
                downsample_r8_to_80x60(
                    &self.scene[..live_n],
                    self.live_w,
                    self.live_h,
                    self.stream_buf,
                );
            }
            let board = &mut self.board;
            emit_frame_r8_b64(self.stream_buf, |s| board.serial_write(s));
            board.serial_flush();
        }

        let frame_end_us = clock.now_us();
        self.last_draw_us = t_blit0.saturating_sub(t_draw0) as u32;
        self.last_blit_us = frame_end_us.saturating_sub(t_blit0) as u32;
        let active_us = frame_end_us.saturating_sub(frame_start_us) as u32;
        let pace_us = self.proto.pacing_delay_us(active_us);
        if pace_us > 0 {
            self.board.delay_us(pace_us);
        }
        let effective_period = if self.frame_count > 0 && period_us > 0 {
            period_us
        } else {
            active_us.max(1)
        };
        self.fps.tick_period(effective_period);
        self.cores.record_core(0, active_us, effective_period);
        if let Some(busy_us) = self.exec.take_other_core_busy_us() {
            self.cores.record_core(1, busy_us, effective_period);
        }
        self.hist.record(active_us);
        self.spark.push(active_us);
        self.frame_count = self.frame_count.wrapping_add(1);

        if frame_end_us.saturating_sub(self.last_log_us) >= 1_000_000 {
            self.last_log_us = frame_end_us;
            self.log_seq = self.log_seq.wrapping_add(1);
            let sram = B::heap();
            let psram = B::psram_heap();
            let heap = all_heap::<B>();
            // The chip's temperature, else the IMU's on a board whose chip does not give one.
            let temp_c_x10 = if self.soc_temp_c_x10 != DeviceStats::TEMP_NA {
                self.soc_temp_c_x10
            } else {
                sensor_temp_c_x10
            };
            let tel = AtlasTelemetry {
                board: B::ID,
                chip: B::CHIP,
                seq: self.log_seq,
                fps_x10: self.fps.fps_x10(),
                avg_us: self.hist.avg_us(),
                p50_us: self.hist.p50_us(),
                p90_us: self.hist.p90_us(),
                p99_us: self.hist.p99_us(),
                max_us: self.hist.max_us(),
                tags: step.detected_count,
                heap_used_kb: heap.used / 1024,
                heap_free_kb: heap.free / 1024,
                sram_free_kb: Some(sram.free / 1024),
                psram_free_kb: psram.map(|p| p.free / 1024),
                temp_c_x10: (temp_c_x10 != DeviceStats::TEMP_NA).then_some(temp_c_x10),
                imu_roll_pitch_x10,
                uptime_s: (frame_end_us.saturating_sub(self.boot_us) / 1_000_000) as u32,
                cam: None,
            };
            self.board.log(format_args!("{tel}"));
        }
    }

    /// The dashboard's extra line: the pixel stages and their threshold when the graph has them, else the IMU's
    /// temperature and heading on a board with one, else the graph's label.
    fn extra_line(&self, has_px: bool, sensor_temp_c_x10: i16) -> StrBuf<24> {
        let mut line = StrBuf::<24>::new();
        if has_px {
            let _ = line.push_str(self.proto.graph.hud_label());
            let _ = line.push_str(" T:");
            let _ = line.push_u32(u32::from(self.proto.cfg.threshold));
        } else if let Some(attitude) = self.attitude
            && sensor_temp_c_x10 != DeviceStats::TEMP_NA
        {
            let _ = line.push_str("IMU:");
            let _ = line.push_signed_tenths(i32::from(sensor_temp_c_x10));
            let _ = line.push_byte(b'C');
            let _ = line.push_str(" Y:");
            let _ = line.push_i32(i32::from(attitude.yaw_x10) / 10);
        } else {
            let _ = line.push_str(self.proto.graph.hud_label());
        }
        line
    }

    /// Reads the host's commands (`GET CFG`, `SET ...`, `SNAP`, `STREAM ON/OFF`) without waiting, and does
    /// what they ask of the runner and the console.
    fn read_host(&mut self) -> NodeActions {
        let mut actions = NodeActions::default();
        let mut rx = [0u8; 128];
        let n = self.board.serial_read(&mut rx);
        for &byte in &rx[..n] {
            self.proto.push_rx_byte(byte, &mut actions);
        }
        if actions.family_changed {
            self.runner
                .set_dictionary(self.proto.cfg.family.dictionary());
        }
        if actions.mode_changed {
            self.tag_out.validated.kept.items.clear();
            self.tag_out.refined.items.clear();
            self.runner.invalidate_bg();
        }
        if actions.emit_graph {
            self.board.log(format_args!("{}", self.proto.graph_json()));
        }
        if actions.emit_cfg {
            self.board.log(format_args!("{}", self.proto.cfg));
        }
        actions
    }

    /// The live scene through the pipeline: tag detection when the graph has it, its pixel stages on the
    /// `80x60` copy when it has those.
    fn run_pipeline(&mut self, has_px: bool) -> LiveStepReport {
        let clock = self.clock;
        let live_n = self.live_w * self.live_h;
        if self.proto.graph.has_apriltag() {
            let scene = core::mem::take(&mut self.scene);
            let (scene, mut step) = self
                .runner
                .step(&clock, &self.exec, scene, &mut self.tag_out);
            self.scene = scene;
            if has_px {
                let t0 = clock.now_us();
                self.run_pixel_stages(live_n);
                step.detect_us = step
                    .detect_us
                    .saturating_add(clock.now_us().saturating_sub(t0) as u32);
            }
            step
        } else {
            self.tag_out.validated.kept.items.clear();
            self.tag_out.refined.items.clear();
            let render_us = self
                .runner
                .step_scene_only(&clock, &mut self.scene[..live_n]);
            let t0 = clock.now_us();
            let features = if has_px {
                self.run_pixel_stages(live_n)
            } else {
                0
            };
            LiveStepReport {
                render_us,
                detect_us: clock.now_us().saturating_sub(t0) as u32,
                is_full_search: false,
                detected_count: features,
                detected_ids: [0; 4],
            }
        }
    }

    /// The graph's pixel stages on the `80x60` copy of the scene; gives the feature count.
    fn run_pixel_stages(&mut self, live_n: usize) -> usize {
        downsample_r8_to_80x60(
            &self.scene[..live_n],
            self.live_w,
            self.live_h,
            self.raw_small,
        );
        execute_graph_r8(
            &self.proto.graph,
            self.raw_small,
            self.stream_buf,
            self.graph_scratch,
            STREAM_W,
            STREAM_H,
        )
        .features
    }
}

#[inline(never)]
fn alloc_tag_out() -> Box<TrackedTagOutput> {
    Box::new(TrackedTagOutput::default())
}

/// The startup benchmarks, each row logged; gives the scene buffer back.
#[inline(never)]
fn run_startup_benches<B: Board, E: Executor>(
    board: &mut B,
    clock: &B::Clock,
    exec: &E,
    specs: &[BenchSuiteSpec],
    mut scene: &'static mut [u8],
) -> (&'static mut [u8], [BenchRow; MAX_BENCH_ROWS]) {
    let mut rows = [BenchRow::EMPTY; MAX_BENCH_ROWS];
    for (i, spec) in specs.iter().enumerate() {
        let (back, row) = run_bench_suite(clock, exec, *spec, scene, all_heap_used::<B>);
        scene = back;
        board.log(format_args!("{row}"));
        rows[i] = row;
    }
    (scene, rows)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::Cell;
    use core::marker::PhantomData;
    use core::ops::Range;
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::collections::VecDeque;
    use std::string::{String, ToString};
    use std::vec;
    use std::vec::Vec;

    use eidos_aruco::dictionaries::DICT_APRILTAG_16H5;
    use eidos_core::InlineExecutor;

    use super::*;
    use crate::board::HeapUse;
    use crate::dashboard::{BoardCaps, PixelOrder};

    /// The fake clock moves 50 ms on every read, so a few frames make a second.
    static NOW_US: AtomicU64 = AtomicU64::new(0);

    std::thread_local! {
        /// The fake board's PSRAM heap, per test (each test runs on its own thread).
        static PSRAM_HEAP: Cell<Option<HeapUse>> = const { Cell::new(None) };
    }

    /// An executor on two cores: the bands run inline, and the other core says it worked 10 ms each frame.
    struct TwoCores;

    impl BandExecutor for TwoCores {
        fn worker_count(&self) -> usize {
            2
        }
        fn run_bands<F>(&self, total_rows: usize, f: F)
        where
            F: Fn(usize, Range<usize>) + Sync,
        {
            InlineExecutor.run_bands(total_rows, f);
        }
        fn run_bands_mut<F>(&self, total_rows: usize, dst_stride: usize, dst: &mut [u8], f: F)
        where
            F: Fn(usize, Range<usize>, &mut [u8]) + Sync,
        {
            InlineExecutor.run_bands_mut(total_rows, dst_stride, dst, f);
        }
    }

    impl Executor for TwoCores {
        fn take_other_core_busy_us(&self) -> Option<u32> {
            Some(10_000)
        }
    }

    #[derive(Clone, Copy)]
    struct FakeClock;

    impl Clock for FakeClock {
        fn now_us(&self) -> u64 {
            NOW_US.fetch_add(50_000, Ordering::Relaxed)
        }
    }

    /// What a fake board is: its dashboard facts and how many framebuffers its screen has.
    trait Kind: Default {
        const CAPS: BoardCaps;
        const BUFFERS: usize;
    }

    /// The compact `172x320` SPI panel, one framebuffer.
    #[derive(Default)]
    struct Compact;

    impl Kind for Compact {
        const CAPS: BoardCaps = BoardCaps {
            board_name: "FAKE 1.47",
            chip_label: "TEST",
            stream_label: "DET 160X120 LIVE",
            width: 172,
            height: 320,
            order: PixelOrder::BigEndian,
            core_count: 1,
            sram_total_kb: 384,
            psram_total_kb: 0,
            target_budget_us: 33_333,
        };
        const BUFFERS: usize = 1;
    }

    /// The tall `320x820` RGB panel, two framebuffers.
    #[derive(Default)]
    struct TallDouble;

    impl Kind for TallDouble {
        const CAPS: BoardCaps = BoardCaps {
            board_name: "FAKE 3.16",
            chip_label: "TEST",
            stream_label: "DET 160X120 LIVE",
            width: 320,
            height: 820,
            order: PixelOrder::LittleEndian,
            core_count: 2,
            sram_total_kb: 248,
            psram_total_kb: 8192,
            target_budget_us: 33_333,
        };
        const BUFFERS: usize = 2;
    }

    struct FakeScreen<K: Kind> {
        buffers: Vec<Vec<u8>>,
        back: usize,
        lit: bool,
        /// `(buffer, y0, y1)` of each row send and each present.
        sync_rows: Vec<(usize, usize, usize)>,
        presented: Vec<(usize, usize, usize)>,
        kind: PhantomData<K>,
    }

    impl<K: Kind> Default for FakeScreen<K> {
        fn default() -> Self {
            Self {
                buffers: vec![vec![0u8; K::CAPS.width * K::CAPS.height * 2]; K::BUFFERS],
                back: K::BUFFERS - 1,
                lit: false,
                sync_rows: Vec::new(),
                presented: Vec::new(),
                kind: PhantomData,
            }
        }
    }

    impl<K: Kind> Screen for FakeScreen<K> {
        const BUFFERS: usize = K::BUFFERS;
        fn back_buffer(&mut self) -> &mut [u8] {
            &mut self.buffers[self.back]
        }
        fn blit_rows_sync(&mut self, y0: usize, y1: usize) {
            self.sync_rows.push((self.back, y0, y1));
        }
        fn present(&mut self, y0: usize, y1: usize) {
            self.presented.push((self.back, y0, y1));
            self.back = (self.back + 1) % K::BUFFERS;
        }
        fn wait_pending(&mut self) {}
        fn set_backlight(&mut self, on: bool) {
            self.lit = on;
        }
    }

    #[derive(Default)]
    struct FakeBoard<K: Kind> {
        screen: FakeScreen<K>,
        logs: Vec<String>,
        host_in: VecDeque<u8>,
        host_out: String,
        led: Option<[u8; 3]>,
        button: bool,
        imu: Option<Attitude>,
        imu_reads: Vec<u32>,
        heading_resets: usize,
    }

    type CompactBoard = FakeBoard<Compact>;

    impl<K: Kind> FakeBoard<K> {
        fn logged(&self, part: &str) -> bool {
            self.logs.iter().any(|l| l.contains(part))
        }
    }

    impl<K: Kind> Board for FakeBoard<K> {
        const ID: &'static str = "fake-147";
        const CHIP: &'static str = "fakechip";
        const CAPS: BoardCaps = K::CAPS;
        const STATIC_SRAM_KB: u32 = 160;
        type Clock = FakeClock;
        type Screen = FakeScreen<K>;

        fn clock(&self) -> FakeClock {
            FakeClock
        }
        fn screen(&mut self) -> &mut FakeScreen<K> {
            &mut self.screen
        }
        fn delay_us(&mut self, _us: u32) {}
        fn heap() -> HeapUse {
            HeapUse {
                used: 64 * 1024,
                free: 100 * 1024,
            }
        }
        fn psram_heap() -> Option<HeapUse> {
            PSRAM_HEAP.with(Cell::get)
        }
        fn log(&mut self, line: core::fmt::Arguments<'_>) {
            self.logs.push(line.to_string());
        }
        fn serial_read(&mut self, buf: &mut [u8]) -> usize {
            let n = buf.len().min(self.host_in.len());
            for (slot, byte) in buf.iter_mut().zip(self.host_in.drain(..n)) {
                *slot = byte;
            }
            n
        }
        fn serial_write(&mut self, text: &str) {
            self.host_out.push_str(text);
        }
        fn set_led(&mut self, rgb: [u8; 3]) {
            self.led = Some(rgb);
        }
        fn button_pressed(&mut self) -> bool {
            self.button
        }
        fn button_reset(&mut self) {
            self.heading_resets += 1;
        }
        fn read_attitude(&mut self, dt_us: u32) -> Option<Attitude> {
            self.imu_reads.push(dt_us);
            self.imu
        }
    }

    fn runner() -> Box<LiveTagRunner> {
        Box::new(LiveTagRunner::new(
            &DICT_APRILTAG_16H5,
            160,
            120,
            5,
            [0, 7],
            true,
        ))
    }

    fn leak(len: usize) -> &'static mut [u8] {
        Box::leak(vec![0u8; len].into_boxed_slice())
    }

    #[test]
    fn the_loop_paints_answers_the_host_and_reports_once_a_second() {
        let mem = Memory {
            scene: leak(40 * 1024),
        };
        let vision = Vision {
            bench: &[],
            runner,
            live_w: 160,
            live_h: 120,
            camera: "virtual",
            stream_hz: (4, 5),
        };
        let mut core = Core::start(CompactBoard::default(), InlineExecutor, mem, vision);
        let board = core.board();
        assert!(
            board.screen.lit,
            "the backlight comes on after the first paint"
        );
        assert_eq!(
            board.screen.presented,
            [(0, 0, 320)],
            "the first paint is the whole screen"
        );
        assert!(board.logged("Dashboard live"));
        assert!(board.logged("[MCU-BOOT] board=fake-147 chip=fakechip"));

        for _ in 0..3 {
            core.tick();
        }
        assert_eq!(core.frame_count(), 3);
        let board = core.board();
        assert!(
            board.screen.presented.len() > 1,
            "frames reach the screen"
        );
        assert_eq!(
            board.led,
            Some([0x00, 0xFF, 0x50]),
            "both tags of the rendered scene are found"
        );
        assert!(
            board.logged("[MCU] board=fake-147 chip=fakechip"),
            "a telemetry line once a second: {:?}",
            board.logs
        );

        core.board
            .host_in
            .extend(b"SET led=255,64,0\nGET CFG\nSNAP\n");
        core.tick();
        let board = core.board();
        assert_eq!(board.led, Some([255, 64, 0]), "the host's LED colour wins");
        assert!(board.logged("[CFG] {\"board\":\"fake-147\",\"camera\":\"virtual\""));
        assert!(
            board.host_out.starts_with("[FRAME] w=80 h=60 fmt=r8 b64="),
            "SNAP sends one frame"
        );

        core.board.button = true;
        core.tick();
        assert!(
            core.board()
                .logged("[MCU] board=fake-147 event=boot_btn_reset")
        );
        assert_eq!(
            core.board().heading_resets,
            1,
            "the button resets the heading"
        );
    }

    #[test]
    fn an_imu_is_read_every_few_frames_and_reaches_the_telemetry() {
        let mem = Memory {
            scene: leak(40 * 1024),
        };
        let vision = Vision {
            bench: &[],
            runner,
            live_w: 160,
            live_h: 120,
            camera: "virtual",
            stream_hz: (4, 5),
        };
        let board = CompactBoard {
            imu: Some(Attitude {
                roll_x10: 15,
                pitch_x10: -32,
                yaw_x10: 900,
                temp_c_x10: 312,
            }),
            ..CompactBoard::default()
        };
        let mut core = Core::start(board, InlineExecutor, mem, vision);
        assert_eq!(
            core.board().imu_reads,
            [0],
            "read once at the start, with no gap"
        );
        for _ in 0..(IMU_EVERY + 1) {
            core.tick();
        }
        let reads = &core.board().imu_reads;
        assert_eq!(
            reads.len(),
            3,
            "the start, frame 0 and frame {IMU_EVERY}: {reads:?}"
        );
        assert!(
            reads[1..]
                .iter()
                .all(|&dt| dt > 0 && u64::from(dt) <= IMU_MAX_DT_US)
        );
        assert_eq!(core.extra_line(false, 312).as_str(), "IMU:31.2C Y:90");
        assert!(
            core.board()
                .logs
                .iter()
                .any(|l| l.contains("[MCU] board=fake-147") && l.contains("1.5")),
            "the roll is in the telemetry line: {:?}",
            core.board().logs
        );
    }

    #[test]
    fn a_second_core_a_psram_heap_and_the_imu_temperature_reach_the_telemetry() {
        PSRAM_HEAP.with(|h| {
            h.set(Some(HeapUse {
                used: 1024 * 1024,
                free: 3 * 1024 * 1024,
            }))
        });
        let mem = Memory {
            scene: leak(40 * 1024),
        };
        let vision = Vision {
            bench: &[],
            runner,
            live_w: 160,
            live_h: 120,
            camera: "virtual",
            stream_hz: (4, 5),
        };
        let board = CompactBoard {
            imu: Some(Attitude {
                temp_c_x10: 287,
                ..Attitude::default()
            }),
            ..CompactBoard::default()
        };
        let mut core = Core::start(board, TwoCores, mem, vision);
        for _ in 0..4 {
            core.tick();
        }
        assert!(
            core.cores.core_permille(1).is_some_and(|p| p > 0),
            "the other core's work is its load"
        );
        let line = core
            .board()
            .logs
            .iter()
            .find(|l| l.starts_with("[MCU] board=fake-147"))
            .expect("a telemetry line");
        for part in [
            "heap_used=1088KiB",
            "heap_free=3172KiB",
            "sram_free=100KiB",
            "psram_free=3072KiB",
            "temp=28.7C",
        ] {
            assert!(line.contains(part), "{part} in {line}");
        }
    }

    #[test]
    fn a_double_buffered_screen_gets_the_chrome_and_the_telemetry_in_both_buffers() {
        let (band_y0, band_y1) = telemetry_band(&TallDouble::CAPS).expect("Tall has a band");
        let mem = Memory {
            scene: leak(Memory::scene_bytes(160, 120) + telemetry_band_bytes(&TallDouble::CAPS)),
        };
        let vision = Vision {
            bench: &[],
            runner,
            live_w: 160,
            live_h: 120,
            camera: "virtual",
            stream_hz: (4, 5),
        };
        let mut core = Core::start(FakeBoard::<TallDouble>::default(), TwoCores, mem, vision);
        let screen = &core.board().screen;
        assert_eq!(
            screen.presented,
            [(1, 0, 820), (0, 0, 820)],
            "the chrome is painted into each buffer"
        );
        assert_eq!(screen.buffers[0], screen.buffers[1]);

        core.tick();
        core.tick();
        let screen = &core.board().screen;
        assert_eq!(
            screen.sync_rows,
            [(1, band_y0, band_y1), (0, band_y0, band_y1)],
            "the first frame's card reaches each buffer once"
        );
        let stride = 320 * 2;
        let band = band_y0 * stride..band_y1 * stride;
        assert_eq!(screen.buffers[0][band.clone()], screen.buffers[1][band.clone()]);
        assert_eq!(&screen.buffers[0][band], &core.band[..]);
        assert_eq!(
            screen.presented[2..],
            [(1, 52, 232), (0, 52, 232)],
            "each frame presents the viewport, the buffers in turn"
        );
    }
}
