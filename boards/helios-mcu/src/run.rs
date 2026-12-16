//! The HeliOS MCU main loop. A board brings its hardware up, hands it over as a [`Board`] with its memory
//! ([`Memory`]) and the setup of the optional modules it has on ([`Modules`]), and calls [`run`]. The loop is a
//! blocking poll loop: serve the board's Orion link, run the vision pipeline, draw the dashboard, pace; once a
//! second it publishes the telemetry on the link.
//!
//! The screen, the vision and the camera are modules a board turns on in its crate (the `screen`, `vision` and
//! `camera` features of `helios-mcu`). Without `screen` the loop draws nothing and a board gives no
//! [`crate::Screen`]; without `vision` it runs no pipeline, takes no scene memory and paces itself to the board's
//! frame budget. With `camera` and a camera that came up ([`Vision::camera`]), the pipeline runs on the camera's
//! frames instead of the rendered scene, the loop's frame is the camera's (a pass with no new frame only serves
//! the link), the viewport shows them, and `board.camera.frame` answers a preview of the newest. The link, the
//! stats, the IMU, the LED and the telemetry are always on.

#[cfg(feature = "vision")]
use alloc::boxed::Box;
use alloc::string::String;
#[cfg(feature = "vision")]
use alloc::vec::Vec;
use core::fmt::Write;

use daedalus_cpu::chip::{CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist};
use eidos_core::BandExecutor;
#[cfg(feature = "vision")]
use eidos_detectors::aruco::TrackedTagOutput;

#[cfg(feature = "screen")]
use crate::board::Screen;
use crate::board::{Attitude, Board, HeapUse};
use crate::imu::ImuCal;
#[cfg(feature = "camera")]
use crate::camera::Camera;
#[cfg(feature = "vision")]
use crate::camera::{FrameShape, Pixels, frame_json, preview_bmp};
#[cfg(feature = "screen")]
use crate::dashboard::draw_chrome;
#[cfg(all(feature = "screen", feature = "vision"))]
use crate::dashboard::draw_luma_preview_only_parallel;
#[cfg(all(feature = "screen", feature = "vision", feature = "camera"))]
use crate::dashboard::{BoardCaps, draw_viewport_overlays_in_rect, viewport_rect};
#[cfg(feature = "vision")]
use crate::node_proto::{
    NodeActions, NodeProto, STREAM_BYTES, STREAM_H, STREAM_W, downsample_r8_to_80x60,
    execute_graph_r8,
};
use crate::orion::{Identity, OrionLink, SerialPort};
#[cfg(feature = "vision")]
use crate::orion::{McuPipelineCmd, McuPipelineState};
use crate::stored::SettingsStore;
#[cfg(any(feature = "vision", feature = "screen"))]
use crate::vision::BenchRow;
use crate::vision::LiveStepReport;
#[cfg(feature = "vision")]
use crate::vision::{BenchSuiteSpec, LiveTagRunner, run_bench_suite_with};
use crate::{Clock, Telemetry, json};

/// The most startup benchmark rows a dashboard shows (a `Tablet`'s seven).
pub const MAX_BENCH_ROWS: usize = 7;
/// Steady wall-time IMU cadence (100 Hz): decoupled from vision FPS so fast vision loops never
/// over-poll I2C while Lemnos's fast table-settle orientation filter gets a uniform 10 ms dt.
const IMU_PERIOD_US: u64 = 10_000;
/// The longest gap the IMU's filter is given, so a stall does not throw the heading.
const IMU_MAX_DT_US: u64 = 250_000;
/// Real-time clock cadence (1 Hz, matching PCF85063 1-second resolution).
const RTC_PERIOD_US: u64 = 1_000_000;
/// Software preview LCD redraw cadence (60 Hz = 16.67 ms): matches physical ST7789T panel refresh
/// so SPI DMA never throttles high-FPS vision loops (P4's async hardware PPA `hw_blit` still
/// presents every live camera frame).
#[cfg(feature = "screen")]
const PREVIEW_DRAW_US: u64 = 16_667;
/// Software preview LCD redraw cadence for large high-res (`>= 640px` wide) RGB panels (30 Hz)
/// to preserve external PSRAM bandwidth for 720p AprilTag tracking.
#[cfg(all(feature = "screen", feature = "vision"))]
const PREVIEW_DRAW_HIRES_US: u64 = 33_333;
/// How long `board.locate` flashes the lights, and how fast.
const LOCATE_US: u64 = 5_000_000;
const LOCATE_BLINK_US: u64 = 250_000;
/// The LED with nothing found (or no vision).
const LED_IDLE: [u8; 3] = [0x40, 0x60, 0xFF];
/// The camera the telemetry names on a board without vision.
#[cfg(not(feature = "vision"))]
const NO_CAMERA: &str = "none";
/// How long a pass that found no new camera frame waits before the next, serving only the link.
/// Kept far below OV5647's 828 us 720p@63.6 Hz vertical blanking so capture re-arm never misses VBLANK.
#[cfg(feature = "camera")]
const CAMERA_IDLE_US: u32 = 20;
/// Fast telemetry + live IMU + detection snapshot cadence (20 Hz = 50 ms) over Orion.
const FAST_TELEMETRY_US: u64 = 50_000;
/// The shortest time between two previews (`board.camera.frame`), whatever the asking rate (up to 20 FPS).
#[cfg(feature = "vision")]
const PREVIEW_MIN_US: u64 = 50_000;

/// A board's USB serial port, as the Orion link uses it.
struct BoardPort<'a, B: Board>(&'a mut B);

impl<B: Board> SerialPort for BoardPort<'_, B> {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        self.0.serial_read(buf)
    }

    fn write(&mut self, bytes: &[u8]) -> usize {
        self.0.serial_write(bytes)
    }

    fn sent(&self) -> bool {
        self.0.serial_sent()
    }

    fn stats(&self) -> Option<crate::serial::UartStats> {
        self.0.serial_stats()
    }
}

/// The board's identity on its Orion link.
fn identity<B: Board>(board: &mut B) -> Identity {
    Identity {
        board: B::ID,
        shown: B::CAPS.board_name,
        chip: B::CHIP,
        chip_id: board.chip_id(),
        modules: crate::MODULES,
        can_restart: B::CAN_RESTART,
    }
}

/// The clock in the link's milliseconds (a `u32` that may wrap).
fn link_ms(us: u64) -> u32 {
    (us / 1000) as u32
}

/// What the loop runs the vision and the dashboard's drawing on: an Eidos band executor that can also say how
/// long its other cores worked, so the dashboard shows each core's load.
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
#[cfg(feature = "vision")]
fn all_heap_used<B: Board>() -> usize {
    all_heap::<B>().used
}

/// The board's static buffers, claimed once at boot. The framebuffers are the screen's.
pub struct Memory {
    /// The vision's scene (with `vision`): the startup benchmarks' frames, then the live frame
    /// (`live_w * live_h` bytes) followed by the pipeline's three `80x60` buffers ([`Memory::scene_bytes`]).
    /// After it, on a screen whose layout has one, the telemetry card's band (`dashboard::telemetry_band_bytes`).
    /// A board with neither may give an empty slice.
    pub scene: &'static mut [u8],
}

#[cfg(feature = "vision")]
impl Memory {
    /// The scene bytes a live size needs: the live frame and the pipeline's three buffers. A layout with a
    /// telemetry band needs `dashboard::telemetry_band_bytes` more.
    pub const fn scene_bytes(live_w: usize, live_h: usize) -> usize {
        live_w * live_h + 3 * STREAM_BYTES
    }
}

/// What the board's vision runs.
#[cfg(feature = "vision")]
pub struct Vision {
    /// The startup benchmarks, run once before the dashboard comes up (at most [`MAX_BENCH_ROWS`]).
    pub bench: &'static [BenchSuiteSpec],
    /// Makes the live tag runner. Called after the benchmarks, so they have the whole heap.
    pub runner: fn() -> Box<LiveTagRunner>,
    /// The live frame's size.
    pub live_w: usize,
    pub live_h: usize,
    /// The camera's name in the pipeline config (`virtual` for the rendered scene). A camera that came up names
    /// itself instead.
    pub camera: &'static str,
    /// The frame stream's default and highest rate, frames a second.
    pub stream_hz: (u32, u32),
    /// The board's camera, when it came up at boot (with `camera`): the pipeline runs on its frames. None: on
    /// the rendered scene, as a board without a camera.
    #[cfg(feature = "camera")]
    pub source: Option<alloc::boxed::Box<dyn Camera>>,
}

/// The setup of each optional module a board has on, one field per module that needs one. The screen needs
/// none: it is the board's [`crate::Screen`].
pub struct Modules {
    #[cfg(feature = "vision")]
    pub vision: Vision,
}

/// Runs the board on the Orion link it started at boot ([`OrionLink::for_board`], or [`OrionLink::new`] for a
/// board whose boot serves the link before its [`Board`] is whole): the startup benchmarks and the dashboard's
/// first paint, then the main loop, forever.
pub fn run<B: Board, E: Executor>(
    board: B,
    exec: E,
    mem: Memory,
    modules: Modules,
    link: OrionLink,
) -> ! {
    let mut core = Core::start(board, exec, mem, modules, link);
    loop {
        core.tick();
    }
}

impl OrionLink {
    /// The link of `board`, keeping the user's settings in `settings` ([`OrionLink::new`]).
    pub fn for_board<B: Board>(
        board: &mut B,
        settings: Option<alloc::boxed::Box<dyn SettingsStore>>,
    ) -> Self {
        Self::new(identity(board), settings)
    }
}

/// `rgb` at `percent` of its brightness.
fn dimmed(rgb: [u8; 3], percent: u8) -> [u8; 3] {
    rgb.map(|c| (u16::from(c) * u16::from(percent.min(100)) / 100) as u8)
}

/// The vision module's state: the scene, the pipeline's buffers, the live runner and the pipeline's settings.
#[cfg(feature = "vision")]
struct Pipeline {
    scene: &'static mut [u8],
    raw_small: &'static mut [u8; STREAM_BYTES],
    stream_buf: &'static mut [u8; STREAM_BYTES],
    graph_scratch: &'static mut [u8; STREAM_BYTES],
    live_w: usize,
    live_h: usize,
    runner: Box<LiveTagRunner>,
    tag_out: Box<TrackedTagOutput>,
    /// The pipeline's graph and settings, as the board starts them.
    proto: NodeProto,
    camera: &'static str,
    /// The camera the pipeline runs on, when the board has one that came up.
    #[cfg(feature = "camera")]
    feed: Option<CameraFeed>,
    /// When the last `board.camera.frame` preview was made (hardware or virtual camera).
    preview_us: Option<u64>,
}

/// The camera module's state: the camera, the frame the loop holds, and what was done with it.
#[cfg(feature = "camera")]
struct CameraFeed {
    camera: Box<dyn Camera>,
    shape: FrameShape,
    /// The newest frame, the loop's until the camera's next.
    frame: Option<&'static mut [u8]>,
    /// The pipeline's report on it, given again by a pass that found no new frame.
    last: LiveStepReport,
}

/// The loop's state between two frames.
pub struct Core<B: Board, E: Executor> {
    board: B,
    exec: E,
    clock: B::Clock,
    #[cfg(feature = "vision")]
    pipeline: Pipeline,
    #[cfg(feature = "vision")]
    pipeline_active: bool,
    #[cfg(feature = "vision")]
    pipeline_name: String,
    link: OrionLink,
    /// While `board.locate` flashes the lights: until when.
    locate_until_us: Option<u64>,
    /// User-requested RGB override from `board.action` (`led.set`).
    led_override: Option<[u8; 3]>,
    /// Last RGB color driven to the status LED.
    last_led: [u8; 3],
    /// Whether `board.set_led` has been driven at least once (avoids redundant WS2812B resets).
    led_initialized: bool,
    /// The level the screen's backlight is at, in percent.
    #[cfg(feature = "screen")]
    backlight: u8,
    /// Timestamp of the last software LCD preview present (for 60 Hz panel decoupling).
    #[cfg(feature = "screen")]
    last_draw_us: u64,
    fps: FpsMeter,
    hist: RollingLogLinearHist<16>,
    cores: CoreLoadTracker<2>,
    boot_us: u64,
    last_frame_start_us: u64,
    /// A redraw a button asked for on a pass with no new camera frame.
    redraw_pending: bool,
    last_fast_us: u64,
    last_log_us: u64,
    log_seq: u32,
    frame_count: u32,
    soc_temp_c_x10: i16,
    prev_button: bool,
    attitude: Option<Attitude>,
    /// The calibration the IMU's readings go through ([`crate::imu`]), as the link last gave it.
    imu_cal: ImuCal,
    last_imu_us: u64,
    last_rtc_us: u64,
    rtc_hms: Option<(u8, u8, u8)>,
}

impl<B: Board, E: Executor> Core<B, E> {
    /// Runs the startup benchmarks (the board's Orion link served between their frames), paints the dashboard,
    /// lights the screen and makes the live runner.
    pub fn start(
        mut board: B,
        exec: E,
        mem: Memory,
        modules: Modules,
        mut link: OrionLink,
    ) -> Self {
        let clock = board.clock();
        crate::log::set_now_ms(clock.now_us() / 1000);
        let _ = link.service(&mut BoardPort(&mut board), link_ms(clock.now_us()));
        #[cfg(feature = "vision")]
        let vision = modules.vision;
        #[cfg(not(feature = "vision"))]
        let Modules {} = modules;
        #[cfg(feature = "vision")]
        let vision_bytes = Memory::scene_bytes(vision.live_w, vision.live_h);
        #[cfg(not(feature = "vision"))]
        let vision_bytes = 0;
        let need = vision_bytes;
        #[cfg(feature = "screen")]
        {
            assert!(
                (1..=8).contains(&B::Screen::BUFFERS),
                "one to eight framebuffers"
            );
        }
        assert!(
            mem.scene.len() >= need,
            "the scene buffer has {} bytes; the board's modules need {need}",
            mem.scene.len()
        );
        let soc_temp_c_x10 = board.soc_temp_c_x10();

        #[cfg(feature = "vision")]
        let (arena, bench_rows) = {
            assert!(
                vision.bench.len() <= MAX_BENCH_ROWS,
                "at most {MAX_BENCH_ROWS} startup benchmarks"
            );
            let (arena, rows) = run_startup_benches(
                &mut board,
                &mut link,
                &clock,
                &exec,
                vision.bench,
                mem.scene,
            );
            // The benchmarks' work is not the loop's.
            let _ = exec.take_other_core_busy_us();
            (arena, (rows, vision.bench.len()))
        };
        #[cfg(all(feature = "screen", not(feature = "vision")))]
        let (_arena, bench_rows) = (mem.scene, ([BenchRow::EMPTY; MAX_BENCH_ROWS], 0));
        #[cfg(not(any(feature = "screen", feature = "vision")))]
        let _ = mem;
        #[cfg(feature = "vision")]
        let (scene, raw_small, stream_buf, graph_scratch, _arena) = {
            let (scene, tail) = arena.split_at_mut(vision.live_w * vision.live_h);
            let (raw_small, tail) = tail.split_at_mut(STREAM_BYTES);
            let (stream_buf, tail) = tail.split_at_mut(STREAM_BYTES);
            let (graph_scratch, tail) = tail.split_at_mut(STREAM_BYTES);
            (scene, raw_small, stream_buf, graph_scratch, tail)
        };
        #[cfg(all(feature = "vision", not(feature = "screen")))]
        let _ = bench_rows;

        // The chrome's caps: the viewport is labelled by the camera it shows, with one. Only the chrome draws the
        // label; every frame after draws with the board's own `B::CAPS`, a constant the build folds into each
        // drawing (a copy held at run time would keep every layout's code in every board).
        #[cfg(all(feature = "screen", feature = "camera"))]
        let caps = crate::dashboard::BoardCaps {
            stream_label: vision
                .source
                .as_ref()
                .map_or(B::CAPS.stream_label, |c| c.label()),
            ..B::CAPS
        };
        #[cfg(all(feature = "screen", not(feature = "camera")))]
        let caps = B::CAPS;
        #[cfg(feature = "screen")]
        {
            let (rows, bench_len) = bench_rows;
            // Paint the minimal preview chrome once into every framebuffer at boot.
            for _ in 0..B::Screen::BUFFERS {
                let screen = board.screen();
                let fb = screen.back_buffer();
                draw_chrome(fb, &caps, &rows[..bench_len]);
                screen.present(0, B::CAPS.height);
                screen.wait_pending();
                // A framebuffer is a whole screen's write (two on the 3.16's tall panel): the link between them.
                serve_link_at_boot(&mut link, &mut board, &clock);
            }
            board.screen().set_backlight(link.calls.brightness());
            let heap = all_heap::<B>();
            crate::log!(
                "Dashboard live (heap used={}B free={}B).",
                heap.used,
                heap.free
            );
        }

        #[cfg(feature = "camera")]
        let feed = vision.source.map(|camera| CameraFeed {
            shape: camera.shape(),
            camera,
            frame: None,
            last: LiveStepReport::default(),
        });
        #[cfg(feature = "camera")]
        let camera = feed.as_ref().map_or(vision.camera, |f| f.camera.name());
        #[cfg(all(feature = "vision", not(feature = "camera")))]
        let camera = vision.camera;
        #[cfg(feature = "vision")]
        let pipeline = Pipeline {
            scene,
            raw_small: raw_small.try_into().expect("STREAM_BYTES"),
            stream_buf: stream_buf.try_into().expect("STREAM_BYTES"),
            graph_scratch: graph_scratch.try_into().expect("STREAM_BYTES"),
            live_w: vision.live_w,
            live_h: vision.live_h,
            runner: (vision.runner)(),
            tag_out: alloc_tag_out(),
            proto: NodeProto::new(B::ID, camera, vision.stream_hz.0, vision.stream_hz.1),
            camera,
            #[cfg(feature = "camera")]
            feed,
            preview_us: None,
        };
        #[cfg(feature = "vision")]
        serve_link_at_boot(&mut link, &mut board, &clock);
        let heap = all_heap::<B>();
        crate::log!(
            "[MCU-BOOT] board={} chip={} fw={} name={} modules={} heap_used={}KiB heap_free={}KiB",
            B::ID,
            B::CHIP,
            crate::FW_VERSION,
            link.name(),
            crate::module_names(),
            heap.used / 1024,
            heap.free / 1024,
        );
        #[cfg(feature = "vision")]
        crate::log!(
            "[MCU-BOOT] vision camera={} res={}x{}",
            pipeline.camera,
            pipeline.live_w,
            pipeline.live_h
        );
        #[cfg(feature = "camera")]
        if let Some(feed) = &pipeline.feed {
            crate::log!(
                "[MCU-BOOT] camera {} {}x{} {:?}: the pipeline runs on its frames",
                feed.camera.name(),
                feed.shape.width,
                feed.shape.height,
                feed.shape.pixels
            );
        }

        let boot_us = clock.now_us();
        let prev_button = board.button_pressed();
        link.calls
            .set_imu(B::IMU, 1_000_000.0 / IMU_PERIOD_US as f32);
        let imu_cal = link.calls.take_imu_cal().unwrap_or_default();
        let attitude = board.read_attitude(0, &imu_cal);
        let rtc_hms = board.rtc_hms();
        let mut core = Self {
            board,
            exec,
            clock,
            #[cfg(feature = "vision")]
            pipeline,
            #[cfg(feature = "vision")]
            pipeline_active: true,
            #[cfg(feature = "vision")]
            pipeline_name: String::from("apriltag-live"),
            #[cfg(feature = "screen")]
            backlight: link.calls.brightness(),
            #[cfg(feature = "screen")]
            last_draw_us: 0,
            link,
            locate_until_us: None,
            led_override: None,
            last_led: LED_IDLE,
            led_initialized: false,
            fps: FpsMeter::new(),
            hist: RollingLogLinearHist::<16>::with_base_shift(30, 4),
            cores: CoreLoadTracker::<2>::with_ema_shift(2),
            boot_us,
            last_frame_start_us: boot_us,
            redraw_pending: false,
            last_fast_us: boot_us,
            last_log_us: boot_us,
            log_seq: 0,
            frame_count: 0,
            soc_temp_c_x10,
            prev_button,
            attitude,
            imu_cal,
            last_imu_us: boot_us,
            last_rtc_us: boot_us,
            rtc_hms,
        };
        core.publish_hardware_and_pipeline(boot_us);
        core
    }

    /// The board, for a test to look at.
    pub fn board(&self) -> &B {
        &self.board
    }

    /// The board's Orion link, for a test to look at.
    pub fn link(&self) -> &OrionLink {
        &self.link
    }

    /// Frames run so far.
    pub fn frame_count(&self) -> u32 {
        self.frame_count
    }

    /// One frame: the Orion link, the pipeline, the LED, the dashboard, pacing and the stats, and the telemetry
    /// once a second. On a camera, a pass that finds no new frame serves the link, the lights and the telemetry,
    /// and waits a little: the loop's frames are the camera's.
    pub fn tick(&mut self) {
        let clock = self.clock;
        let frame_start_us = clock.now_us();

        crate::log::set_now_ms(frame_start_us / 1000);
        let requests = self
            .link
            .service(&mut BoardPort(&mut self.board), link_ms(frame_start_us));
        if requests.restart {
            crate::log!("[MCU] board={} event=software_restart", B::ID);
            self.board.restart();
        }
        if requests.locate {
            crate::log!("[MCU] board={} event=locate", B::ID);
            self.locate_until_us = Some(frame_start_us + LOCATE_US);
        }
        if let Some(ov) = requests.led_override {
            self.led_override = ov;
        }
        #[cfg(feature = "vision")]
        if let Some(cmd) = requests.pipeline_cmd {
            match cmd {
                McuPipelineCmd::Stop => {
                    self.pipeline_active = false;
                }
                McuPipelineCmd::Activate {
                    name,
                    family,
                    decimate,
                    graph_spec,
                } => {
                    self.pipeline_active = true;
                    if let Some(n) = name {
                        self.pipeline_name = n;
                    }
                    if let Some(fam) = family {
                        self.pipeline.proto.cfg.family = fam;
                        self.pipeline.runner.set_dictionary(fam.dictionary());
                    }
                    if let Some(d) = decimate {
                        self.pipeline.proto.cfg.decimate = d;
                    }
                    if let Some(spec) = graph_spec {
                        let mut acts = NodeActions::default();
                        let line = alloc::format!("SET GRAPH {spec}");
                        self.pipeline.proto.handle_line(&line, &mut acts);
                        if acts.family_changed {
                            self.pipeline
                                .runner
                                .set_dictionary(self.pipeline.proto.cfg.family.dictionary());
                        }
                    }
                }
            }
            self.publish_hardware_and_pipeline(frame_start_us);
        }

        let button = self.board.button_pressed();
        let mut force_redraw = false;
        if button && !self.prev_button {
            self.hist.reset();
            self.fps.reset();
            self.cores.reset();
            force_redraw = true;
            self.board.button_reset();
            crate::log!("[MCU] board={} event=boot_btn_reset", B::ID);
        }
        self.prev_button = button;
        force_redraw |= core::mem::take(&mut self.redraw_pending);

        #[cfg(all(feature = "vision", feature = "screen", feature = "camera"))]
        let (step, fresh, hw_blit) = if self.pipeline_active {
            self.pipeline
                .run_with_hw_blit(&clock, &self.exec, self.board.screen(), &B::CAPS)
        } else {
            (LiveStepReport::default(), true, false)
        };
        #[cfg(all(feature = "vision", not(all(feature = "screen", feature = "camera"))))]
        let (step, fresh, hw_blit) = if self.pipeline_active {
            let (step, fresh) = self.pipeline.run(&clock, &self.exec);
            (step, fresh, false)
        } else {
            (LiveStepReport::default(), true, false)
        };
        #[cfg(not(feature = "vision"))]
        let (step, fresh, hw_blit) = (LiveStepReport::default(), true, false);

        self.link.flush_port(&mut BoardPort(&mut self.board));

        if fresh
            && (self.frame_count == 0
                || frame_start_us.saturating_sub(self.last_imu_us) >= IMU_PERIOD_US)
        {
            let dt_us = frame_start_us
                .saturating_sub(self.last_imu_us)
                .min(IMU_MAX_DT_US) as u32;
            if let Some(cal) = self.link.calls.take_imu_cal() {
                self.imu_cal = cal;
            }
            if let Some(attitude) = self.board.read_attitude(dt_us, &self.imu_cal) {
                self.attitude = Some(attitude);
                self.last_imu_us = frame_start_us;
                if self.link.calls.imu_streaming() {
                    self.link.calls.imu_push(
                        frame_start_us * 1000,
                        attitude.accel_mg,
                        attitude.gyro_mdps,
                        &self.imu_cal,
                    );
                }
            }
        }
        if fresh
            && (self.frame_count == 0
                || frame_start_us.saturating_sub(self.last_rtc_us) >= RTC_PERIOD_US)
        {
            self.last_rtc_us = frame_start_us;
            if let Some(hms) = self.board.rtc_hms() {
                self.rtc_hms = Some(hms);
            }
        }
        let sensor_temp_c_x10 = self.attitude.map_or(DeviceStats::TEMP_NA, |a| a.temp_c_x10);

        // The lights at the brightness setting; a locate flashes them at full, whatever it is.
        let brightness = self.link.calls.brightness();
        let locating = self.locate_until_us.filter(|&until| frame_start_us < until);
        let blink_on = (frame_start_us / LOCATE_BLINK_US).is_multiple_of(2);
        #[cfg(feature = "screen")]
        {
            let level = match locating {
                Some(_) if blink_on => 100,
                Some(_) => 0,
                None => brightness,
            };
            if level != self.backlight {
                self.board.screen().set_backlight(level);
                self.backlight = level;
            }
        }
        if self.locate_until_us.is_some() && locating.is_none() {
            self.locate_until_us = None;
        }
        let rgb = if locating.is_some() {
            if blink_on {
                [0xFF, 0xFF, 0xFF]
            } else {
                [0, 0, 0]
            }
        } else {
            dimmed(self.led_rgb(&step), brightness)
        };
        if !self.led_initialized || rgb != self.last_led {
            self.last_led = rgb;
            self.led_initialized = true;
            self.board.set_led(rgb);
        }

        let frame_end_us = if fresh {
            let period_us = frame_start_us.saturating_sub(self.last_frame_start_us) as u32;
            self.last_frame_start_us = frame_start_us;
            #[cfg(feature = "screen")]
            {
                #[cfg(feature = "vision")]
                let draw_interval_us = if self.pipeline.live_size().0 >= 640 {
                    PREVIEW_DRAW_HIRES_US
                } else {
                    PREVIEW_DRAW_US
                };
                #[cfg(not(feature = "vision"))]
                let draw_interval_us = PREVIEW_DRAW_US;
                let due = hw_blit
                    || force_redraw
                    || self.last_draw_us == 0
                    || frame_start_us.saturating_sub(self.last_draw_us) >= draw_interval_us;
                if due {
                    self.draw(
                        &step,
                        frame_start_us,
                        force_redraw,
                        sensor_temp_c_x10,
                        hw_blit,
                    );
                    self.last_draw_us = frame_start_us;
                }
            }
            #[cfg(not(feature = "screen"))]
            let _ = (force_redraw, hw_blit);

            self.link.flush_port(&mut BoardPort(&mut self.board));

            let frame_end_us = clock.now_us();
            let active_us = frame_end_us.saturating_sub(frame_start_us) as u32;
            let pace_us = self.pacing_delay_us(active_us);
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
            self.frame_count = self.frame_count.wrapping_add(1);
            frame_end_us
        } else {
            // No new camera frame: the redraw a button asked for waits for the next one.
            self.redraw_pending = force_redraw;
            #[cfg(feature = "camera")]
            self.board.delay_us(CAMERA_IDLE_US);
            clock.now_us()
        };
        #[cfg(feature = "vision")]
        self.pipeline.refresh_preview(&mut self.link, frame_end_us);

        let slow_due = frame_end_us.saturating_sub(self.last_log_us) >= 1_000_000;
        let fast_due =
            slow_due || frame_end_us.saturating_sub(self.last_fast_us) >= FAST_TELEMETRY_US;
        if slow_due {
            self.last_log_us = frame_end_us;
            self.soc_temp_c_x10 = self.board.soc_temp_c_x10();
        }
        if fast_due {
            self.last_fast_us = frame_end_us;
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
            #[cfg(feature = "vision")]
            let (camera, pipeline_info) = {
                let (fw, fh) = self.pipeline.live_size();
                let fam = match self.pipeline.proto.cfg.family {
                    crate::node_proto::TagFamily::April16h5 => "apriltag_16h5",
                    crate::node_proto::TagFamily::April25h9 => "apriltag_25h9",
                    crate::node_proto::TagFamily::April36h11 => "apriltag_36h11",
                    crate::node_proto::TagFamily::Aruco4x4 => "aruco_4x4_50",
                };
                (
                    self.pipeline.camera,
                    Some((
                        self.pipeline_active,
                        self.pipeline_name.as_str(),
                        fam,
                        fw as u16,
                        fh as u16,
                    )),
                )
            };
            #[cfg(not(feature = "vision"))]
            let (camera, pipeline_info) = (NO_CAMERA, None);
            let tel = Telemetry {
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
                imu_euler_x10: self.attitude.map(|a| (a.roll_x10, a.pitch_x10, a.yaw_x10)),
                uptime_s: (frame_end_us.saturating_sub(self.boot_us) / 1_000_000) as u32,
                camera,
                pipeline_info,
            };
            self.link
                .set_telemetry(tel.board_fast_json(frame_end_us / 1000), tel.readings());
            self.publish_pipeline_snapshot(frame_end_us);
            if slow_due {
                self.publish_hardware_snapshot(frame_end_us);
            }
        }
    }

    /// Refreshes both `board.hardware` and `board.pipeline.*` snapshots (at boot and on pipeline cmds).
    fn publish_hardware_and_pipeline(&mut self, now_us: u64) {
        self.publish_hardware_snapshot(now_us);
        self.publish_pipeline_snapshot(now_us);
    }

    /// Refreshes the cached `board.hardware` array (at boot and 1 Hz).
    fn publish_hardware_snapshot(&mut self, now_us: u64) {
        if !B::HARDWARE.is_empty() {
            let sram = B::heap();
            let psram = B::psram_heap();
            let uptime_s = (now_us.saturating_sub(self.boot_us) / 1_000_000) as u32;
            let fps_x10 = self.fps.fps_x10();
            let brightness = self.link.calls.brightness();
            let mut out = String::with_capacity(512);
            out.push('[');
            for (idx, hw) in B::HARDWARE.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str("{\"name\":");
                json::push_str(&mut out, hw.name);
                out.push_str(",\"shown\":");
                json::push_str(&mut out, hw.shown);
                out.push_str(",\"kind\":");
                json::push_str(&mut out, hw.kind);
                out.push_str(",\"health\":\"ok\",\"readings\":[");
                let mut first = true;
                let mut push_r = |k: &str, v: &str| {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    out.push_str("{\"name\":");
                    json::push_str(&mut out, k);
                    out.push_str(",\"value\":");
                    json::push_str(&mut out, v);
                    out.push('}');
                };
                match hw.kind {
                    "indicator" => {
                        let [r, g, b] = self.last_led;
                        let rgb = alloc::format!("#{r:02x}{g:02x}{b:02x}");
                        push_r("rgb", &rgb);
                        let br = alloc::format!("{brightness}%");
                        push_r("brightness", &br);
                        push_r(
                            "mode",
                            if self.led_override.is_some() {
                                "manual"
                            } else {
                                "status"
                            },
                        );
                    }
                    "imu" => {
                        if let Some(a) = self.attitude {
                            let mut s = String::new();
                            crate::push_tenths(&mut s, i32::from(a.roll_x10));
                            s.push_str(" deg");
                            push_r("roll", &s);
                            s.clear();
                            crate::push_tenths(&mut s, i32::from(a.pitch_x10));
                            s.push_str(" deg");
                            push_r("pitch", &s);
                            s.clear();
                            crate::push_tenths(&mut s, i32::from(a.yaw_x10));
                            s.push_str(" deg");
                            push_r("yaw", &s);
                            if a.temp_c_x10 != DeviceStats::TEMP_NA {
                                s.clear();
                                crate::push_tenths(&mut s, i32::from(a.temp_c_x10));
                                s.push_str(" C");
                                push_r("temperature", &s);
                            }
                        } else {
                            push_r("state", "no data");
                        }
                    }
                    "rtc" => {
                        if let Some((h, m, s)) = self.rtc_hms {
                            let t = alloc::format!("{h:02}:{m:02}:{s:02}");
                            push_r("time", &t);
                        } else {
                            push_r("state", "no data");
                        }
                    }
                    "camera" => {
                        #[cfg(feature = "vision")]
                        {
                            let (fw, fh) = self.pipeline.live_size();
                            push_r("sensor", self.pipeline.camera);
                            let res = alloc::format!("{fw}x{fh}");
                            push_r("resolution", &res);
                        }
                        let mut f = String::new();
                        crate::push_tenths(&mut f, fps_x10 as i32);
                        f.push_str(" fps");
                        push_r("fps", &f);
                    }
                    "display" => {
                        let res = alloc::format!("{}x{}", B::CAPS.width, B::CAPS.height);
                        push_r("resolution", &res);
                        let bl = alloc::format!("{brightness}%");
                        push_r("backlight", &bl);
                    }
                    "thermal" => {
                        if self.soc_temp_c_x10 != DeviceStats::TEMP_NA {
                            let mut s = String::new();
                            crate::push_tenths(&mut s, i32::from(self.soc_temp_c_x10));
                            s.push_str(" C");
                            push_r("temperature", &s);
                        }
                    }
                    "gpio" => {
                        push_r(
                            "state",
                            if self.prev_button {
                                "pressed"
                            } else {
                                "released"
                            },
                        );
                    }
                    _ => {
                        push_r("chip", B::CHIP);
                        let mut f = String::new();
                        crate::push_tenths(&mut f, fps_x10 as i32);
                        f.push_str(" fps");
                        push_r("fps", &f);
                        let sf = alloc::format!("{} KiB", sram.free / 1024);
                        push_r("sram_free", &sf);
                        if let Some(p) = psram {
                            let pf = alloc::format!("{} KiB", p.free / 1024);
                            push_r("psram_free", &pf);
                        }
                        let up = alloc::format!("{uptime_s} s");
                        push_r("uptime", &up);
                    }
                }
                let _ = write!(out, "]}}");
            }
            out.push(']');
            self.link.set_hardware_array_json(out);
        }
    }

    /// Refreshes the cached `board.pipeline.*` snapshot (at 20 Hz so live detections + 3D poses stay fresh).
    fn publish_pipeline_snapshot(&mut self, _now_us: u64) {
        #[cfg(feature = "vision")]
        {
            let now_us = _now_us;
            let (fw, fh) = self.pipeline.live_size();
            let fam = match self.pipeline.proto.cfg.family {
                crate::node_proto::TagFamily::April16h5 => "apriltag_16h5",
                crate::node_proto::TagFamily::April25h9 => "apriltag_25h9",
                crate::node_proto::TagFamily::April36h11 => "apriltag_36h11",
                crate::node_proto::TagFamily::Aruco4x4 => "aruco_4x4_50",
            };
            let mut dets = Vec::new();
            for item in self.pipeline.tag_out.validated.kept.items.iter().take(8) {
                let c = item.quad.corners;
                dets.push((
                    item.id as u16,
                    [
                        [c[0].x as i16, c[0].y as i16],
                        [c[1].x as i16, c[1].y as i16],
                        [c[2].x as i16, c[2].y as i16],
                        [c[3].x as i16, c[3].y as i16],
                    ],
                ));
            }
            self.link.set_pipeline_state(McuPipelineState {
                active: self.pipeline_active,
                graph: self.pipeline_name.clone(),
                camera: self.pipeline.camera,
                family: fam,
                decimate: self.pipeline.proto.cfg.decimate,
                width: fw as u16,
                height: fh as u16,
                fps_x10: self.fps.fps_x10(),
                avg_us: self.hist.avg_us(),
                p50_us: self.hist.p50_us(),
                p90_us: self.hist.p90_us(),
                p99_us: self.hist.p99_us(),
                max_us: self.hist.max_us(),
                calls: u64::from(self.frame_count),
                seq: self.log_seq,
                ts_ms: now_us / 1000,
                detections: dets,
            });
        }
    }

    /// The LED's colour when not locating: manual override, else pipeline override, else by the tags found.
    fn led_rgb(&self, step: &LiveStepReport) -> [u8; 3] {
        if let Some(rgb) = self.led_override {
            return rgb;
        }
        #[cfg(feature = "vision")]
        if self.pipeline.proto.cfg.led_override {
            return self.pipeline.proto.cfg.led;
        }
        match step.detected_count {
            0 => LED_IDLE,
            1 => [0x00, 0xD8, 0xFF],
            _ => [0x00, 0xFF, 0x50],
        }
    }

    /// How long to wait at the end of a frame that took `active_us`: the pipeline's frame cap with vision, the
    /// board's frame budget without it (the loop then only serves the link and the screen).
    fn pacing_delay_us(&self, active_us: u32) -> u32 {
        #[cfg(feature = "vision")]
        let delay_us = self.pipeline.proto.pacing_delay_us(active_us);
        #[cfg(not(feature = "vision"))]
        let delay_us = B::CAPS.target_budget_us.saturating_sub(active_us);
        delay_us
    }

    /// Draws only the live preview viewport and detection overlays and presents them asynchronously.
    /// No telemetry cards, bands, or synchronous SPI blits run on the hot frame path.
    #[cfg(feature = "screen")]
    fn draw(
        &mut self,
        step: &LiveStepReport,
        _frame_start_us: u64,
        _force_redraw: bool,
        _sensor_temp_c_x10: i16,
        hw_blit: bool,
    ) {
        #[cfg(not(feature = "vision"))]
        {
            let _ = (step, hw_blit);
        }
        #[cfg(feature = "vision")]
        {
            let caps = &B::CAPS;
            #[cfg(feature = "camera")]
            if hw_blit && self.board.screen().finish_hw_blit_viewport() {
                let (vx, vy, vw, vh) = viewport_rect(caps);
                let p = &self.pipeline;
                let screen = self.board.screen();
                if !p.tag_out.validated.kept.items.is_empty() {
                    let (_, disp_w, disp_h, _, _) = p.viewport();
                    let fb = screen.back_buffer();
                    draw_viewport_overlays_in_rect(
                        fb, caps, vx, vy, vw, vh, disp_w, disp_h, &p.tag_out,
                    );
                }
                screen.present(vy, vy + vh);
                return;
            }
            #[cfg(not(feature = "camera"))]
            let _ = hw_blit;
            let _ = step;

            let screen = self.board.screen();
            screen.wait_pending();
            let fb = screen.back_buffer();
            let p = &self.pipeline;
            let (disp, disp_w, disp_h, px_bytes, luma_at) = p.viewport();
            let (dirty_y0, dirty_y1) = draw_luma_preview_only_parallel(
                &self.exec, fb, caps, disp, disp_w, disp_h, px_bytes, luma_at, &p.tag_out,
            );
            screen.present(dirty_y0, dirty_y1);
        }
    }
}

#[cfg(feature = "vision")]
impl Pipeline {
    /// Active frame dimensions (camera's shape when live, else rendered scene size).
    fn live_size(&self) -> (usize, usize) {
        #[cfg(feature = "camera")]
        if let Some(feed) = &self.feed {
            return (feed.shape.width, feed.shape.height);
        }
        (self.live_w, self.live_h)
    }

    /// The live frame through the pipeline: tag detection when the graph has it, its pixel stages on the `80x60`
    /// copy when it has those. The frame is the camera's newest with one, else the next rendered scene. Gives
    /// the report and whether there was a new frame (always, on the scene).
    #[cfg(not(all(feature = "screen", feature = "camera")))]
    fn run<C: Clock, E: Executor>(&mut self, clock: &C, exec: &E) -> (LiveStepReport, bool) {
        #[cfg(feature = "camera")]
        if self.feed.is_some() {
            return self.run_camera(clock, exec);
        }
        (self.run_scene(clock, exec), true)
    }

    /// Runs the live frame through the pipeline, kicking an optional asynchronous hardware viewport
    /// blit right when a camera frame arrives so hardware 2D scaling overlaps with CPU tag detection.
    #[cfg(all(feature = "screen", feature = "camera"))]
    fn run_with_hw_blit<C: Clock, E: Executor, S: Screen>(
        &mut self,
        clock: &C,
        exec: &E,
        screen: &mut S,
        caps: &BoardCaps,
    ) -> (LiveStepReport, bool, bool) {
        let Some(feed) = self.feed.as_mut() else {
            return (self.run_scene(clock, exec), true, false);
        };
        if !feed.camera.poll(&mut feed.frame) {
            let last = LiveStepReport {
                render_us: 0,
                detect_us: 0,
                is_full_search: false,
                ..feed.last
            };
            return (last, false, false);
        }
        let shape = feed.shape;
        let frame: &mut [u8] = feed
            .frame
            .as_deref_mut()
            .expect("the frame the camera gave");
        let has_px = self.proto.graph.has_pixel_ops();
        let hw_blit = if !has_px {
            let (vx, vy, vw, vh) = viewport_rect(caps);
            screen.wait_pending();
            screen.start_hw_blit_viewport(
                frame,
                shape.width,
                shape.height,
                shape.pixels.bytes(),
                vx,
                vy,
                vw,
                vh,
            )
        } else {
            false
        };
        // Overlap CPU-side PSRAM cache invalidation + metering with the in-flight hardware blit.
        feed.camera.prepare_cpu(frame);
        let step = self.run_camera_loaded(clock, exec, shape, has_px);
        (step, true, hw_blit)
    }

    /// The camera's newest frame through the pipeline, read where the camera wrote it.
    #[cfg(all(feature = "camera", not(feature = "screen")))]
    fn run_camera<C: Clock, E: Executor>(&mut self, clock: &C, exec: &E) -> (LiveStepReport, bool) {
        let feed = self.feed.as_mut().expect("a camera");
        if !feed.camera.poll(&mut feed.frame) {
            let last = LiveStepReport {
                render_us: 0,
                detect_us: 0,
                is_full_search: false,
                ..feed.last
            };
            return (last, false);
        }
        let shape = feed.shape;
        let frame: &[u8] = feed.frame.as_deref().expect("the frame the camera gave");
        feed.camera.prepare_cpu(frame);
        let has_px = self.proto.graph.has_pixel_ops();
        let step = self.run_camera_loaded(clock, exec, shape, has_px);
        (step, true)
    }

    /// Runs detection and optional pixel stages on the frame currently held in `self.feed`.
    #[cfg(feature = "camera")]
    fn run_camera_loaded<C: Clock, E: Executor>(
        &mut self,
        clock: &C,
        exec: &E,
        shape: FrameShape,
        has_px: bool,
    ) -> LiveStepReport {
        let feed = self.feed.as_mut().expect("a camera");
        let frame: &mut [u8] = feed
            .frame
            .as_deref_mut()
            .expect("the frame the camera gave");
        let mut step = if self.proto.graph.has_apriltag() {
            self.runner.detect(
                clock,
                exec,
                shape.pixels.fourcc(),
                shape.width as u32,
                shape.height as u32,
                frame,
                &mut self.tag_out,
            )
        } else {
            self.tag_out.validated.kept.items.clear();
            self.tag_out.refined.items.clear();
            LiveStepReport::default()
        };
        if has_px {
            let t0 = clock.now_us();
            shape.luma_80x60(frame, self.raw_small);
            let features = execute_graph_r8(
                &self.proto.graph,
                self.raw_small,
                self.stream_buf,
                self.graph_scratch,
                STREAM_W,
                STREAM_H,
            )
            .features;
            step.detect_us = step
                .detect_us
                .saturating_add(clock.now_us().saturating_sub(t0) as u32);
            if !self.proto.graph.has_apriltag() {
                step.detected_count = features;
            }
        }
        feed.last = step;
        step
    }

    /// A new preview for `board.camera.frame` when it was asked since the last one, at most every
    /// [`PREVIEW_MIN_US`]: the newest frame's luma at `80x60`, as a 4-bit grey BMP. Serves the live
    /// hardware camera when attached, else the live virtual camera scene so every vision MCU streams.
    fn refresh_preview(&mut self, link: &mut OrionLink, now_us: u64) {
        if self
            .preview_us
            .is_some_and(|at| now_us.saturating_sub(at) < PREVIEW_MIN_US)
        {
            return;
        }
        #[cfg(feature = "camera")]
        if let Some(feed) = self.feed.as_ref() {
            let Some(frame) = feed.frame.as_deref() else {
                return;
            };
            if !link.calls.take_camera_frame_ask() {
                return;
            }
            self.preview_us = Some(now_us);
            // The graph's scratch is free between two frames.
            feed.shape.luma_80x60(frame, self.graph_scratch);
            let bmp = preview_bmp(self.graph_scratch);
            link.calls.set_camera_frame(frame_json(&bmp, now_us / 1000));
            return;
        }
        let scene_bytes = self.live_w.saturating_mul(self.live_h);
        if scene_bytes == 0 || self.scene.len() < scene_bytes || !link.calls.take_camera_frame_ask()
        {
            return;
        }
        self.preview_us = Some(now_us);
        let shape = FrameShape {
            pixels: Pixels::R8,
            width: self.live_w,
            height: self.live_h,
        };
        shape.luma_80x60(&self.scene[..scene_bytes], self.graph_scratch);
        let bmp = preview_bmp(self.graph_scratch);
        link.calls.set_camera_frame(frame_json(&bmp, now_us / 1000));
    }

    /// What the viewport shows: the pixel stages' `80x60` output when the graph has them, else the live frame
    /// (the camera's, or the rendered scene). Gives the bytes, their size, the bytes of a pixel and where its
    /// luma is.
    #[cfg(feature = "screen")]
    fn viewport(&self) -> (&[u8], usize, usize, usize, usize) {
        if self.proto.graph.has_pixel_ops() {
            return (&self.stream_buf[..], STREAM_W, STREAM_H, 1, 0);
        }
        #[cfg(feature = "camera")]
        if let Some(feed) = &self.feed
            && let Some(frame) = feed.frame.as_deref()
        {
            let shape = feed.shape;
            return (
                frame,
                shape.width,
                shape.height,
                shape.pixels.bytes(),
                shape.pixels.luma_offset(),
            );
        }
        (
            &self.scene[..self.live_w * self.live_h],
            self.live_w,
            self.live_h,
            1,
            0,
        )
    }

    /// The next rendered scene through the pipeline.
    fn run_scene<C: Clock, E: Executor>(&mut self, clock: &C, exec: &E) -> LiveStepReport {
        let live_n = self.live_w * self.live_h;
        let has_px = self.proto.graph.has_pixel_ops();
        if self.proto.graph.has_apriltag() {
            let scene = core::mem::take(&mut self.scene);
            let (scene, mut step) = self.runner.step(clock, exec, scene, &mut self.tag_out);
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
                .step_scene_only(clock, &mut self.scene[..live_n]);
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

#[cfg(feature = "vision")]
#[inline(never)]
fn alloc_tag_out() -> Box<TrackedTagOutput> {
    Box::new(TrackedTagOutput::default())
}

/// One pass of the link while the board starts, between two pieces of its work: no piece may hold the link longer
/// than a frame. Calls are answered now; a restart asked meanwhile is done by the loop's first pass, a locate
/// dropped.
#[cfg(any(feature = "screen", feature = "vision"))]
fn serve_link_at_boot<B: Board>(link: &mut OrionLink, board: &mut B, clock: &B::Clock) {
    let now_us = clock.now_us();
    crate::log::set_now_ms(now_us / 1000);
    let _ = link.service(&mut BoardPort(board), link_ms(now_us));
}

/// The startup benchmarks, each row logged, the Orion link served between their frames; gives the scene buffer
/// back.
#[cfg(feature = "vision")]
#[inline(never)]
fn run_startup_benches<B: Board, E: Executor>(
    board: &mut B,
    link: &mut OrionLink,
    clock: &B::Clock,
    exec: &E,
    specs: &[BenchSuiteSpec],
    mut scene: &'static mut [u8],
) -> (&'static mut [u8], [BenchRow; MAX_BENCH_ROWS]) {
    let mut rows = [BenchRow::EMPTY; MAX_BENCH_ROWS];
    let mut between = || serve_link_at_boot(link, board, clock);
    for (i, spec) in specs.iter().enumerate() {
        let (back, row) =
            run_bench_suite_with(clock, exec, *spec, scene, all_heap_used::<B>, &mut between);
        scene = back;
        crate::log!("{row}");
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
    use std::boxed::Box;
    use std::collections::VecDeque;
    use std::string::String;
    use std::vec;
    use std::vec::Vec;

    #[cfg(feature = "vision")]
    use eidos_aruco::dictionaries::DICT_APRILTAG_16H5;
    use eidos_core::InlineExecutor;

    use super::*;
    use crate::board::HeapUse;
    #[cfg(feature = "screen")]
    use crate::board::Screen;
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
        #[cfg_attr(not(feature = "screen"), allow(dead_code))]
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
    #[cfg(all(feature = "screen", feature = "vision"))]
    #[derive(Default)]
    struct TallDouble;

    #[cfg(all(feature = "screen", feature = "vision"))]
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

    #[cfg(feature = "screen")]
    struct FakeScreen<K: Kind> {
        buffers: Vec<Vec<u8>>,
        back: usize,
        /// The backlight's level, in percent.
        level: u8,
        /// `(buffer, y0, y1)` of each row send and each present.
        sync_rows: Vec<(usize, usize, usize)>,
        presented: Vec<(usize, usize, usize)>,
        kind: PhantomData<K>,
    }

    #[cfg(feature = "screen")]
    impl<K: Kind> Default for FakeScreen<K> {
        fn default() -> Self {
            Self {
                buffers: vec![vec![0u8; K::CAPS.width * K::CAPS.height * 2]; K::BUFFERS],
                back: K::BUFFERS - 1,
                level: 0,
                sync_rows: Vec::new(),
                presented: Vec::new(),
                kind: PhantomData,
            }
        }
    }

    #[cfg(feature = "screen")]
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
        fn set_backlight(&mut self, level: u8) {
            self.level = level;
        }
    }

    #[derive(Default)]
    struct FakeBoard<K: Kind> {
        #[cfg(feature = "screen")]
        screen: FakeScreen<K>,
        kind: PhantomData<K>,
        host_in: VecDeque<u8>,
        host_out: Vec<u8>,
        led: Option<[u8; 3]>,
        button: bool,
        imu: Option<Attitude>,
        imu_reads: Vec<u32>,
        heading_resets: usize,
    }

    type CompactBoard = FakeBoard<Compact>;

    /// The log's lines after line `first`.
    #[cfg(all(feature = "screen", feature = "vision"))]
    fn lines_after(first: u64) -> Vec<String> {
        let mut lines = Vec::new();
        crate::log::for_each_after(first, usize::MAX, |line| lines.push(line.text.clone()));
        lines
    }

    #[cfg(all(feature = "screen", feature = "vision"))]
    fn logged_after(first: u64, part: &str) -> bool {
        lines_after(first).iter().any(|line| line.contains(part))
    }

    /// Ticks until the loop has published its telemetry (a second on the fake clock).
    fn tick_until_telemetry<B: Board, E: Executor>(core: &mut Core<B, E>) {
        for _ in 0..100 {
            core.tick();
            if core.link().calls.board_fast_json().is_some() {
                return;
            }
        }
        panic!("no telemetry after 100 frames");
    }

    /// The newest telemetry the loop gave its link.
    fn board_fast<B: Board, E: Executor>(core: &Core<B, E>) -> String {
        core.link()
            .calls
            .board_fast_json()
            .expect("telemetry once a second")
            .into()
    }

    impl<K: Kind> Board for FakeBoard<K> {
        const ID: &'static str = "fake-147";
        const CHIP: &'static str = "fakechip";
        const CAPS: BoardCaps = K::CAPS;
        const STATIC_SRAM_KB: u32 = 160;
        type Clock = FakeClock;
        #[cfg(feature = "screen")]
        type Screen = FakeScreen<K>;

        fn clock(&self) -> FakeClock {
            FakeClock
        }
        #[cfg(feature = "screen")]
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
        fn chip_id(&mut self) -> u64 {
            0xA1B2_C3D4_E5F6
        }
        fn serial_read(&mut self, buf: &mut [u8]) -> usize {
            let n = buf.len().min(self.host_in.len());
            for (slot, byte) in buf.iter_mut().zip(self.host_in.drain(..n)) {
                *slot = byte;
            }
            n
        }
        fn serial_write(&mut self, bytes: &[u8]) -> usize {
            self.host_out.extend_from_slice(bytes);
            bytes.len()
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
        fn read_attitude(&mut self, dt_us: u32, _cal: &crate::imu::ImuCal) -> Option<Attitude> {
            self.imu_reads.push(dt_us);
            self.imu
        }
    }

    #[cfg(feature = "vision")]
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

    /// The core on `board`, on a link that keeps no settings.
    fn start<B: Board, E: Executor>(
        board: B,
        exec: E,
        mem: Memory,
        modules: Modules,
    ) -> Core<B, E> {
        start_keeping(board, exec, mem, modules, None)
    }

    /// The core on `board`, on a link that keeps the settings in `store`.
    fn start_keeping<B: Board, E: Executor>(
        mut board: B,
        exec: E,
        mem: Memory,
        modules: Modules,
        store: Option<Box<dyn SettingsStore>>,
    ) -> Core<B, E> {
        let link = OrionLink::for_board(&mut board, store);
        Core::start(board, exec, mem, modules, link)
    }

    /// The modules the build has on: the vision on the rendered `160x120` scene.
    fn modules() -> Modules {
        Modules {
            #[cfg(feature = "vision")]
            vision: Vision {
                bench: &[],
                runner,
                live_w: 160,
                live_h: 120,
                camera: "virtual",
                stream_hz: (4, 5),
                #[cfg(feature = "camera")]
                source: None,
            },
        }
    }

    /// A camera whose frames are the rendered `160x120` scene as UYVY, a new one every `every` polls.
    #[cfg(feature = "camera")]
    struct FakeCamera {
        spare: Vec<&'static mut [u8]>,
        scene: Box<LiveTagRunner>,
        r8: Vec<u8>,
        every: u32,
        polls: u32,
    }

    #[cfg(feature = "camera")]
    impl FakeCamera {
        fn new(every: u32) -> Self {
            let shape = Self::SHAPE;
            Self {
                spare: vec![leak(shape.bytes()), leak(shape.bytes())],
                scene: runner(),
                r8: vec![0; shape.width * shape.height],
                every,
                polls: 0,
            }
        }

        const SHAPE: FrameShape = FrameShape {
            pixels: crate::camera::Pixels::Uyvy,
            width: 160,
            height: 120,
        };
    }

    #[cfg(feature = "camera")]
    impl Camera for FakeCamera {
        fn name(&self) -> &'static str {
            "fakecam"
        }
        fn label(&self) -> &'static str {
            "CAM 160X120 UYVY"
        }
        fn shape(&self) -> FrameShape {
            Self::SHAPE
        }
        fn poll(&mut self, held: &mut Option<&'static mut [u8]>) -> bool {
            self.polls += 1;
            if !self.polls.is_multiple_of(self.every) {
                return false;
            }
            let buf = self
                .spare
                .pop()
                .expect("the camera keeps a buffer to capture into");
            self.scene.step_scene_only(&FakeClock, &mut self.r8);
            for (px, &luma) in buf.chunks_exact_mut(2).zip(&self.r8) {
                px[0] = 0x80;
                px[1] = luma;
            }
            if let Some(old) = held.take() {
                self.spare.push(old);
            }
            *held = Some(buf);
            true
        }
    }

    /// The modules with the camera on: the vision on the fake camera's frames.
    #[cfg(feature = "camera")]
    fn camera_modules(every: u32) -> Modules {
        let mut modules = modules();
        modules.vision.source = Some(Box::new(FakeCamera::new(every)));
        modules
    }

    #[cfg(all(feature = "screen", feature = "vision"))]
    #[test]
    fn the_loop_paints_says_hello_on_its_link_and_publishes_telemetry_once_a_second() {
        let _log = crate::log::test_guard();
        let first = crate::log::last_seq();
        let mem = Memory {
            scene: leak(40 * 1024),
        };
        let mut core = start(CompactBoard::default(), InlineExecutor, mem, modules());
        let board = core.board();
        assert!(
            board.screen.level == 100,
            "the backlight comes on after the first paint"
        );
        assert_eq!(
            board.screen.presented,
            [(0, 0, 320)],
            "the first paint is the whole screen"
        );
        assert_eq!(core.link().name(), "helios-fake-147-a1b2c3d4e5f6");
        assert!(logged_after(first, "Dashboard live"));
        assert!(logged_after(
            first,
            "[MCU-BOOT] board=fake-147 chip=fakechip"
        ));
        let mut host = orion_device_host::Host::default();
        let sent = host.read(&board.host_out);
        assert!(
            sent.iter()
                .any(|frame| frame.kind() == orion_wire::kind::HELLO),
            "the port carries the device's hello and nothing else"
        );

        for _ in 0..3 {
            core.tick();
        }
        assert_eq!(core.frame_count(), 3);
        let board = core.board();
        assert!(board.screen.presented.len() > 1, "frames reach the screen");
        assert_eq!(
            board.led,
            Some([0x00, 0xFF, 0x50]),
            "both tags of the rendered scene are found"
        );
        // The fake clock is every test's: the telemetry's second comes after however many ticks it takes.
        tick_until_telemetry(&mut core);
        let fast = board_fast(&core);
        assert!(fast.contains(r#""tags":2"#), "{fast}");
        assert!(
            fast.contains(
                r#""pipeline":{"camera":"virtual","active":true,"graph":"apriltag-live""#
            ),
            "{fast}"
        );

        core.board.button = true;
        core.tick();
        assert!(logged_after(
            first,
            "[MCU] board=fake-147 event=boot_btn_reset"
        ));
        assert_eq!(
            core.board().heading_resets,
            1,
            "the button resets the heading"
        );
    }

    #[cfg(all(feature = "screen", feature = "vision"))]
    #[test]
    fn locate_flashes_the_lights_for_a_while_then_gives_them_back() {
        let mem = Memory {
            scene: leak(40 * 1024),
        };
        let mut core = start(CompactBoard::default(), InlineExecutor, mem, modules());
        core.tick();
        assert_eq!(core.board().led, Some([0x00, 0xFF, 0x50]));
        assert!(core.link.calls.answer("board.locate", "").is_ok());
        core.tick();
        let board = core.board();
        let white = board.led == Some([0xFF, 0xFF, 0xFF]);
        assert!(
            white || board.led == Some([0, 0, 0]),
            "the LED blinks white: {:?}",
            board.led
        );
        assert_eq!(
            board.screen.level == 100,
            white,
            "the backlight blinks with it"
        );
        let until = core.locate_until_us.expect("locating");
        while core.clock.now_us() < until {
            core.tick();
        }
        core.tick();
        assert!(core.locate_until_us.is_none());
        assert_eq!(core.board().led, Some([0x00, 0xFF, 0x50]));
        assert_eq!(core.board().screen.level, 100, "the backlight is back on");
    }

    /// The brightness setting dims the LED and the backlight, is kept, and is what the board starts with again,
    /// whatever modules the build has on (the check runs these tests with each set).
    #[test]
    fn brightness_dims_the_lights_and_is_kept_across_a_restart() {
        let mem = || Memory {
            scene: leak(40 * 1024),
        };
        let kept = crate::stored::MemoryStore::default();
        let mut core = start_keeping(
            CompactBoard::default(),
            InlineExecutor,
            mem(),
            modules(),
            Some(Box::new(kept.clone())),
        );
        core.tick();
        let full = core.board().led.expect("the LED is set");
        #[cfg(feature = "screen")]
        assert_eq!(core.board().screen.level, 100);
        assert!(
            core.link
                .calls
                .answer("settings.set", r#"{"brightness":40}"#)
                .is_ok()
        );
        core.tick();
        assert_eq!(core.board().led, Some(dimmed(full, 40)));
        #[cfg(feature = "screen")]
        assert_eq!(core.board().screen.level, 40);
        assert_eq!(kept.bytes(), br#"{"brightness":40}"#);

        // A restart: the board starts with what it kept.
        let mut core = start_keeping(
            CompactBoard::default(),
            InlineExecutor,
            mem(),
            modules(),
            Some(Box::new(kept.clone())),
        );
        assert_eq!(core.link.calls.brightness(), 40);
        #[cfg(feature = "screen")]
        assert_eq!(
            core.board().screen.level,
            40,
            "lit at the kept level from the first paint"
        );
        core.tick();
        assert_eq!(core.board().led, Some(dimmed(full, 40)));
        assert_eq!(dimmed([200, 100, 0], 0), [0, 0, 0]);
        assert_eq!(dimmed([200, 100, 1], 100), [200, 100, 1]);
    }

    #[cfg(feature = "screen")]
    #[test]
    fn an_imu_is_read_every_few_frames_and_reaches_the_telemetry() {
        let mem = Memory {
            scene: leak(40 * 1024),
        };
        let board = CompactBoard {
            imu: Some(Attitude {
                roll_x10: 15,
                pitch_x10: -32,
                yaw_x10: 900,
                temp_c_x10: 312,
                ..Attitude::default()
            }),
            ..CompactBoard::default()
        };
        let mut core = start(board, InlineExecutor, mem, modules());
        assert_eq!(
            core.board().imu_reads,
            [0],
            "read once at the start, with no gap"
        );
        for _ in 0..2 {
            core.tick();
        }
        let reads = &core.board().imu_reads;
        assert_eq!(
            reads.len(),
            3,
            "the start, frame 0 and after IMU_PERIOD_US ({IMU_PERIOD_US} us): {reads:?}"
        );
        assert!(
            reads[1..]
                .iter()
                .all(|&dt| dt > 0 && u64::from(dt) <= IMU_MAX_DT_US)
        );
        tick_until_telemetry(&mut core);
        let fast = board_fast(&core);
        assert!(
            fast.contains(r#""euler":[1.5,-3.2,90.0],"euler_fused":true"#),
            "the attitude is in the telemetry: {fast}"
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
        let board = CompactBoard {
            imu: Some(Attitude {
                temp_c_x10: 287,
                ..Attitude::default()
            }),
            ..CompactBoard::default()
        };
        let mut core = start(board, TwoCores, mem, modules());
        tick_until_telemetry(&mut core);
        assert!(
            core.cores.core_permille(1).is_some_and(|p| p > 0),
            "the other core's work is its load"
        );
        let fast = board_fast(&core);
        for part in [
            r#""heap_used_kb":1088"#,
            r#""heap_free_kb":3172"#,
            r#""sram_free_kb":100"#,
            r#""psram_free_kb":3072"#,
            r#""temp_c":28.7"#,
        ] {
            assert!(fast.contains(part), "{part} in {fast}");
        }
    }

    #[cfg(all(feature = "screen", feature = "vision"))]
    #[test]
    fn a_double_buffered_screen_gets_the_chrome_and_presents_only_the_preview_viewport() {
        let (_, vy, _, vh) = crate::dashboard::viewport_rect(&TallDouble::CAPS);
        let mem = Memory {
            scene: leak(Memory::scene_bytes(160, 120)),
        };
        let mut core = start(FakeBoard::<TallDouble>::default(), TwoCores, mem, modules());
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
        assert!(
            screen.sync_rows.is_empty(),
            "no blocking telemetry band sync blits run on the hot frame path"
        );
        assert_eq!(
            screen.presented[2..],
            [(1, vy, vy + vh), (0, vy, vy + vh)],
            "each frame presents only the preview viewport, alternating buffers"
        );
    }

    /// The hello and the board's resource name went out on the port.
    #[cfg(any(feature = "camera", not(all(feature = "screen", feature = "vision"))))]
    fn said_hello<K: Kind>(board: &FakeBoard<K>) -> bool {
        let mut host = orion_device_host::Host::default();
        host.read(&board.host_out)
            .iter()
            .any(|frame| frame.kind() == orion_wire::kind::HELLO)
    }

    #[cfg(all(feature = "screen", not(feature = "vision")))]
    #[test]
    fn a_screen_without_vision_shows_the_chrome_and_serves_telemetry_over_orion() {
        let mem = Memory { scene: leak(0) };
        let mut core = start(CompactBoard::default(), InlineExecutor, mem, modules());
        assert!(said_hello(core.board()));
        assert_eq!(core.board().screen.level, 100);
        assert_eq!(core.board().screen.presented, [(0, 0, 320)]);
        for _ in 0..4 {
            core.tick();
        }
        let board = core.board();
        assert!(
            board.screen.sync_rows.is_empty(),
            "no telemetry cards are drawn on screen"
        );
        assert_eq!(
            board.screen.presented,
            [(0, 0, 320)],
            "no live viewport is presented without vision"
        );
        assert_eq!(board.led, Some(LED_IDLE));
        assert_eq!(
            core.pacing_delay_us(1_000),
            32_333,
            "paced to the frame budget"
        );
        tick_until_telemetry(&mut core);
        let fast = board_fast(&core);
        assert!(fast.contains(r#""tags":0"#), "{fast}");
        assert!(fast.ends_with(r#""pipeline":{"camera":"none"}}"#), "{fast}");
    }

    #[cfg(all(feature = "vision", not(feature = "screen")))]
    #[test]
    fn vision_without_a_screen_finds_the_tags() {
        let mem = Memory {
            scene: leak(Memory::scene_bytes(160, 120)),
        };
        let mut core = start(CompactBoard::default(), InlineExecutor, mem, modules());
        assert!(said_hello(core.board()));
        for _ in 0..3 {
            core.tick();
        }
        assert_eq!(
            core.board().led,
            Some([0x00, 0xFF, 0x50]),
            "both tags of the rendered scene are found"
        );
        // The fake clock is every test's: the telemetry's second comes after however many ticks it takes.
        tick_until_telemetry(&mut core);
        let fast = board_fast(&core);
        assert!(fast.contains(r#""tags":2"#), "{fast}");
        assert!(
            fast.contains(
                r#""pipeline":{"camera":"virtual","active":true,"graph":"apriltag-live""#
            ),
            "{fast}"
        );
    }

    #[cfg(feature = "camera")]
    #[test]
    fn the_pipeline_runs_on_the_camera_frames_and_its_preview_answers_board_camera_frame() {
        let mem = Memory {
            scene: leak(Memory::scene_bytes(160, 120) + 64 * 1024),
        };
        let mut core = start(
            CompactBoard::default(),
            InlineExecutor,
            mem,
            camera_modules(2),
        );
        assert!(said_hello(core.board()));
        assert!(crate::MODULES.contains(&crate::api::Module::Camera));
        assert!(
            core.link().calls.board_json().contains(r#""camera""#),
            "{}",
            core.link().calls.board_json()
        );
        // Before a preview was made the call answers null, and asks for one.
        assert_eq!(
            core.link.calls.answer("board.camera.frame", "").as_deref(),
            Ok("null")
        );
        // A frame every other pass: the loop's frames are the camera's.
        for _ in 0..6 {
            core.tick();
        }
        assert_eq!(core.frame_count(), 3, "three new frames in six passes");
        assert_eq!(
            core.board().led,
            Some([0x00, 0xFF, 0x50]),
            "both tags found in the camera's frames"
        );
        let frame = core
            .link
            .calls
            .answer("board.camera.frame", "")
            .expect("a preview");
        assert!(
            frame.starts_with(r#"{"mime":"image/bmp","data_base64":"Qk"#),
            "{frame}"
        );
        assert!(
            frame.contains(&std::format!(r#""bytes":{}"#, crate::camera::PREVIEW_BYTES)),
            "{frame}"
        );
        tick_until_telemetry(&mut core);
        let fast = board_fast(&core);
        assert!(fast.contains(r#""tags":2"#), "{fast}");
        assert!(
            fast.contains(
                r#""pipeline":{"camera":"fakecam","active":true,"graph":"apriltag-live""#
            ),
            "{fast}"
        );
    }

    #[cfg(all(feature = "camera", feature = "screen"))]
    #[test]
    fn the_viewport_shows_the_camera_and_is_labelled_by_it() {
        let mem = Memory {
            scene: leak(Memory::scene_bytes(160, 120) + 64 * 1024),
        };
        let mut core = start(
            CompactBoard::default(),
            InlineExecutor,
            mem,
            camera_modules(1),
        );
        let before = core.board().screen.presented.len();
        for _ in 0..3 {
            core.tick();
        }
        assert_eq!(
            core.board().screen.presented.len(),
            before + 3,
            "a frame drawn for each camera frame"
        );
        // The viewport holds the camera's luma, not the chrome: some of it is not the background.
        let caps = <CompactBoard as Board>::CAPS;
        let (vx, vy, vw, vh) = crate::dashboard::viewport_rect(&caps);
        let screen = &core.board().screen;
        let fb = &screen.buffers[screen.presented.last().expect("a frame presented").0];
        let w = caps.width;
        let mut shades = std::collections::BTreeSet::new();
        for y in vy..vy + vh {
            for x in vx..vx + vw {
                shades.insert([fb[(y * w + x) * 2], fb[(y * w + x) * 2 + 1]]);
            }
        }
        assert!(shades.len() > 2, "the viewport shows the frame: {shades:?}");
        // The header carries the camera's label: it is the chrome drawn with it, not the board's own.
        let header = |label: &'static str| {
            let mut chrome = std::vec![0u8; fb.len()];
            draw_chrome(
                &mut chrome,
                &crate::dashboard::BoardCaps {
                    stream_label: label,
                    ..caps
                },
                &[],
            );
            chrome[..22 * w * 2].to_vec()
        };
        assert_eq!(
            &fb[..22 * w * 2],
            &header("CAM 160X120 UYVY")[..],
            "the header names the camera"
        );
        assert_ne!(header("CAM 160X120 UYVY"), header(caps.stream_label));
    }

    #[cfg(not(any(feature = "screen", feature = "vision")))]
    #[test]
    fn with_neither_module_the_board_serves_its_link_and_its_telemetry() {
        let mem = Memory { scene: leak(0) };
        let mut core = start(CompactBoard::default(), InlineExecutor, mem, modules());
        assert!(said_hello(core.board()));
        tick_until_telemetry(&mut core);
        assert!(core.link.calls.answer("board.locate", "").is_ok());
        core.tick();
        let led = core.board().led;
        assert!(
            led == Some([0xFF, 0xFF, 0xFF]) || led == Some([0, 0, 0]),
            "locate blinks the LED: {led:?}"
        );
        assert_eq!(
            core.pacing_delay_us(1_000),
            32_333,
            "paced to the frame budget"
        );
        let fast = board_fast(&core);
        assert!(fast.contains(r#""tags":0"#), "{fast}");
        assert!(fast.ends_with(r#""pipeline":{"camera":"none"}}"#), "{fast}");
    }
}
