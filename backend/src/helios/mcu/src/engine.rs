//! `#![no_std]` HeliOS MCU vision engine state: camera controls, pinhole calibration,
//! active fiducial pipeline metrics (`AVG / P50 / P90 / P99 / MAX`, omitting `min`),
//! and live AprilTag detections + optional 6-DOF pose observations.

use crate::graph::{ActiveGraphPlan, CompactStr, McuGraph, McuPipelineStore, ParsedPipelineSpec, StoredPipeline};
use crate::json::FixedStr;

/// Maximum simultaneous tag detections published per frame in `/v1/outputs` & `/v1/live/ws`.
pub const MAX_DETECTIONS: usize = 64;

/// One decoded fiducial tag observation with subpixel corners (scaled by 10 -> tenths of px)
/// and optional camera-frame 6-DOF pose (translation in mm, quaternion in 1/10000 units).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TagObservation {
    pub id: u32,
    pub hamming: u8,
    pub rotation: u8,
    /// Four corners `(x_x10, y_x10)` in tenths of a pixel (e.g. `1234` = `123.4 px`).
    pub corners_x10: [(i32, i32); 4],
    /// Optional 3D translation in millimeters `(tx_mm, ty_mm, tz_mm)` in camera frame.
    pub translation_mm: Option<(i32, i32, i32)>,
    /// Optional unit quaternion `(qw, qx, qy, qz)` scaled by 1000.
    pub quat_x1000: Option<(i16, i16, i16, i16)>,
}

/// Pinhole camera calibration parameters (tenths of pixels to stay integer-only in `#![no_std]`).
#[derive(Clone, Copy, Debug)]
pub struct CameraCalibration {
    pub width: u16,
    pub height: u16,
    pub fx_x10: u32,
    pub fy_x10: u32,
    pub cx_x10: u32,
    pub cy_x10: u32,
}

impl Default for CameraCalibration {
    fn default() -> Self {
        Self { width: 1280, height: 720, fx_x10: 6150, fy_x10: 6150, cx_x10: 6400, cy_x10: 3600 }
    }
}

/// Writable MCU camera controls exposed through `/v1/cameras/{id}/settings`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraControlsState {
    pub ae_enable: bool,
    pub exposure_us: u32,
    pub exposure_min_us: u32,
    pub exposure_max_us: u32,
    /// Analogue gain in Q8 (`256 = 1.0x`, `8192 = 32.0x`).
    pub gain_q8: u16,
    pub gain_min_q8: u16,
    pub gain_max_q8: u16,
    pub target_fps: u16,
}

impl Default for CameraControlsState {
    fn default() -> Self {
        Self { ae_enable: true, exposure_us: 15_500, exposure_min_us: 100, exposure_max_us: 33_000, gain_q8: 1024, gain_min_q8: 256, gain_max_q8: 8192, target_fps: 60 }
    }
}

/// Requested camera control patch parsed from `PATCH /v1/cameras/{id}/settings`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CameraControlPatch {
    pub ae_enable: Option<bool>,
    pub exposure_us: Option<u32>,
    pub gain_q8: Option<u16>,
    pub target_fps: Option<u16>,
}

/// Requested pipeline reconfiguration parsed from `PATCH`/`PUT /v1/pipelines/{id}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineConfigPatch {
    pub enabled: Option<bool>,
    pub tag_size_mm: Option<u16>,
    pub dictionary: Option<FixedStr<24>>,
}

/// Pipeline latency summary strictly reporting `AVG / P50 / P90 / P99 / MAX` (omitting `min`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineLatency {
    pub fps_x10: u32,
    pub det_avg_us: u32,
    pub det_p50_us: u32,
    pub det_p90_us: u32,
    pub det_p99_us: u32,
    pub det_max_us: u32,
    pub loop_avg_us: u32,
    pub isp_us: u32,
    pub ticks_processed: u32,
    pub ticks_failed: u32,
}

/// Full frame-loop period latency summary (`AVG / P50 / P90 / P99 / MAX`, omitting `min`)
/// published alongside detector-only latency so `/v1/metrics` and `/v1/pipelines/{id}` never
/// obscure full-loop spikes (CSI wait, PPA, overlay, JPEG, network, or display VSYNC).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopLatency {
    pub avg_us: u32,
    pub p50_us: u32,
    pub p90_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
}

/// On-chip camera/ISP capture health reported in `/v1/health`, `/v1/cameras`, and `/v1/live/ws`.
///
/// Prevents silent capture stalls (e.g. CSI frame timeout, ISP FIFO overflow, or blank/constant
/// DMA buffers) from ever appearing `"healthy"` to the Web UI or Atlas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CameraFault {
    #[default]
    None,
    CsiTimeout,
    IspError,
    BlankFrame,
    DmaUnderrun,
    SensorError,
}

impl CameraFault {
    #[inline]
    pub const fn is_fault(self) -> bool {
        !matches!(self, Self::None)
    }

    #[inline]
    pub const fn code(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::CsiTimeout => Some("csi_timeout"),
            Self::IspError => Some("isp_error"),
            Self::BlankFrame => Some("blank_frame"),
            Self::DmaUnderrun => Some("dma_underrun"),
            Self::SensorError => Some("sensor_error"),
        }
    }

    #[inline]
    pub const fn default_reason(self) -> &'static str {
        match self {
            Self::None => "Streaming",
            Self::CsiTimeout => "CSI capture timed out (no frame from sensor/ISP)",
            Self::IspError => "Hardware ISP error / FIFO overflow",
            Self::BlankFrame => "Blank or constant-color capture buffer",
            Self::DmaUnderrun => "Camera/display DMA underrun",
            Self::SensorError => "Camera sensor I2C / link error",
        }
    }
}

/// Active MCU camera + vision pipeline state (`helios-engine` `#![no_std]` counterpart).
pub struct McuEngine {
    pub camera_id: FixedStr<48>,
    pub camera_name: FixedStr<40>,
    pub camera_backend: FixedStr<16>,
    pub mode_label: FixedStr<24>,
    pub width: u16,
    pub height: u16,
    pub controls: CameraControlsState,
    pub calibration: CameraCalibration,
    pub pipeline_id: FixedStr<40>,
    pub pipeline_name: FixedStr<40>,
    pub dictionary: FixedStr<24>,
    pub tag_size_mm: u16,
    pub pipeline_enabled: bool,
    pub latency: PipelineLatency,
    pub loop_latency: LoopLatency,
    pub last_frame_ts_ns: u64,
    pub frames_sent: u32,
    pub frames_dropped: u32,
    pub fault: CameraFault,
    pub fault_detail: FixedStr<96>,
    pub fault_count: u32,
    detections: [TagObservation; MAX_DETECTIONS],
    detection_count: usize,
    pending_patch: Option<CameraControlPatch>,
    pending_pipeline_patch: Option<PipelineConfigPatch>,
    calibration_dirty: bool,
    pub pipelines: McuPipelineStore,
    active_plan: ActiveGraphPlan,
    graph_dirty: bool,
}

// Guard against accidental stack/SRAM bloat on bare-metal MCUs (ESP32-C3/C5/S3/P4).
const _: () = assert!(core::mem::size_of::<McuEngine>() <= 8192);

impl McuEngine {
    #[inline(never)]
    pub fn new(camera_id: &str, camera_name: &str, width: u16, height: u16, pipeline_id: &str, pipeline_name: &str, dictionary: &str) -> Self {
        let pipelines = McuPipelineStore::new_default(pipeline_id, pipeline_name, camera_id, dictionary, 100, true);
        let active_plan = pipelines.active().graph.compile(1, true).unwrap_or_default();
        Self {
            camera_id: FixedStr::from_str_trunc(camera_id),
            camera_name: FixedStr::from_str_trunc(camera_name),
            camera_backend: FixedStr::from_str_trunc("mipi-csi"),
            mode_label: FixedStr::from_str_trunc("BGGR8"),
            width,
            height,
            controls: CameraControlsState::default(),
            calibration: CameraCalibration { width, height, fx_x10: u32::from(width) * 10, fy_x10: u32::from(width) * 10, cx_x10: u32::from(width) * 5, cy_x10: u32::from(height) * 5 },
            pipeline_id: FixedStr::from_str_trunc(pipeline_id),
            pipeline_name: FixedStr::from_str_trunc(pipeline_name),
            dictionary: FixedStr::from_str_trunc(dictionary),
            tag_size_mm: 100,
            pipeline_enabled: true,
            latency: PipelineLatency::default(),
            loop_latency: LoopLatency::default(),
            last_frame_ts_ns: 0,
            frames_sent: 0,
            frames_dropped: 0,
            fault: CameraFault::None,
            fault_detail: FixedStr::new(),
            fault_count: 0,
            detections: [TagObservation::default(); MAX_DETECTIONS],
            detection_count: 0,
            pending_patch: None,
            pending_pipeline_patch: None,
            calibration_dirty: false,
            pipelines,
            active_plan,
            graph_dirty: false,
        }
    }

    /// Publishes a freshly completed vision tick from the MCU camera loop and clears any active
    /// transient capture fault.
    pub fn publish_tick(&mut self, frame_ts_ns: u64, latency: PipelineLatency, dets: &[TagObservation]) {
        self.last_frame_ts_ns = frame_ts_ns;
        self.latency = latency;
        self.frames_sent = self.frames_sent.wrapping_add(1);
        self.fault = CameraFault::None;
        self.fault_detail = FixedStr::new();
        let n = dets.len().min(MAX_DETECTIONS);
        self.detections[..n].copy_from_slice(&dets[..n]);
        self.detection_count = n;
    }

    /// Updates full frame-loop period latency (`AVG / P50 / P90 / P99 / MAX`, omitting `min`)
    /// surfaced in `/v1/metrics` and `/v1/pipelines/{id}` alongside detector-only latency.
    #[inline]
    pub fn set_loop_latency(&mut self, loop_latency: LoopLatency) {
        self.loop_latency = loop_latency;
    }

    /// Reports a live capture/ISP hardware fault (e.g. CSI timeout, ISP overflow, blank frame)
    /// so `/v1/health`, `/v1/cameras`, `/v1/pipelines`, and `/v1/live/ws` fail loud immediately.
    pub fn report_fault(&mut self, fault: CameraFault, detail: &str) {
        self.fault = fault;
        if fault.is_fault() {
            self.frames_dropped = self.frames_dropped.wrapping_add(1);
            self.fault_count = self.fault_count.wrapping_add(1);
            self.latency.ticks_failed = self.latency.ticks_failed.wrapping_add(1);
            self.detection_count = 0;
            self.fault_detail = FixedStr::from_str_trunc(if detail.is_empty() { fault.default_reason() } else { detail });
        } else {
            self.fault_detail = FixedStr::new();
        }
    }

    /// Returns the human-readable active fault detail, if any.
    #[inline]
    pub fn active_fault_message(&self) -> Option<&str> {
        if !self.fault.is_fault() {
            return None;
        }
        let s = self.fault_detail.as_str();
        if s.is_empty() { Some(self.fault.default_reason()) } else { Some(s) }
    }

    #[inline]
    pub fn detections(&self) -> &[TagObservation] {
        &self.detections[..self.detection_count]
    }

    /// Applies a control patch from `PATCH /v1/cameras/{id}/settings`, clamping to legal hardware
    /// bounds and queuing the change so the firmware camera loop applies it on the next frame.
    pub fn apply_control_patch(&mut self, patch: CameraControlPatch) {
        if let Some(ae) = patch.ae_enable {
            self.controls.ae_enable = ae;
        }
        if let Some(exp) = patch.exposure_us {
            self.controls.exposure_us = exp.clamp(self.controls.exposure_min_us, self.controls.exposure_max_us);
        }
        if let Some(gain) = patch.gain_q8 {
            self.controls.gain_q8 = gain.clamp(self.controls.gain_min_q8, self.controls.gain_max_q8);
        }
        if let Some(fps) = patch.target_fps {
            self.controls.target_fps = fps.clamp(1, 240);
        }
        self.pending_patch = Some(patch);
    }

    /// Consumes the pending camera control patch inside the firmware capture loop.
    #[inline]
    pub fn take_pending_control_patch(&mut self) -> Option<CameraControlPatch> {
        self.pending_patch.take()
    }

    /// Updates pinhole calibration from `PUT /v1/cameras/{id}/calibration` and flags the capture
    /// loop so on-chip pose estimation reloads intrinsics on the next frame.
    pub fn apply_calibration(&mut self, cal: CameraCalibration) {
        if cal.width >= 16 && cal.height >= 16 && cal.fx_x10 > 0 && cal.fy_x10 > 0 {
            self.calibration = cal;
            self.calibration_dirty = true;
        }
    }

    /// Returns true once after a calibration update so firmware reloads `CameraIntrinsicsF32`.
    #[inline]
    pub fn take_calibration_dirty(&mut self) -> bool {
        let dirty = self.calibration_dirty;
        self.calibration_dirty = false;
        dirty
    }

    /// Applies a pipeline configuration update (`enabled`, `tag_size_mm`, `dictionary`) and queues
    /// it for the firmware vision loop.
    pub fn apply_pipeline_patch(&mut self, patch: PipelineConfigPatch) {
        if let Some(en) = patch.enabled {
            self.pipeline_enabled = en;
            self.pipelines.active_mut().enabled = en;
        }
        if let Some(mm) = patch.tag_size_mm {
            let clamped = mm.clamp(10, 5000);
            self.tag_size_mm = clamped;
            self.pipelines.active_mut().graph.set_tag_size_mm(clamped);
        }
        if let Some(dict) = patch.dictionary {
            self.dictionary = dict;
            self.pipelines.active_mut().graph.set_dictionary(dict);
        }
        self.sync_active_plan_from_store();
        self.pending_pipeline_patch = Some(patch);
    }

    /// Consumes the pending pipeline configuration patch inside the firmware vision loop.
    #[inline]
    pub fn take_pending_pipeline_patch(&mut self) -> Option<PipelineConfigPatch> {
        self.pending_pipeline_patch.take()
    }

    /// Returns the currently compiled zero-alloc execution plan for the bare-metal vision loop.
    #[inline]
    pub fn active_graph_plan(&self) -> ActiveGraphPlan {
        self.active_plan
    }

    /// Returns `true` once after any graph create/edit/switch/rollback/start/stop so firmware
    /// hot-swaps its detector/pose/overlay stages on the very next frame without rebooting.
    #[inline]
    pub fn take_graph_dirty(&mut self) -> bool {
        let dirty = self.graph_dirty;
        self.graph_dirty = false;
        dirty
    }

    fn sync_active_plan_from_store(&mut self) {
        let active = *self.pipelines.active();
        self.pipeline_id = FixedStr::from_str_trunc(active.id.as_str());
        self.pipeline_name = FixedStr::from_str_trunc(active.name.as_str());
        self.pipeline_enabled = active.enabled;
        if let Ok(plan) = active.graph.compile(active.revision, active.enabled) {
            self.active_plan = plan;
            self.dictionary = plan.dictionary;
            self.tag_size_mm = plan.tag_size_mm;
            self.graph_dirty = true;
        }
    }

    /// Creates a new dynamic pipeline from `POST /v1/pipelines` and hot-swaps it if enabled.
    pub fn create_pipeline(&mut self, spec: ParsedPipelineSpec) -> Result<StoredPipeline, &'static str> {
        if let Some(err) = spec.graph_parse_error {
            return Err(err.as_str());
        }
        let id = spec.id.unwrap_or_else(|| FixedStr::from_str_trunc("mcu-custom"));
        let name = spec.name.unwrap_or(id);
        let enabled = spec.enabled.unwrap_or(true);
        let mut graph = spec.graph.unwrap_or_else(|| McuGraph::template_apriltag_ar_3d(self.dictionary.as_str(), self.tag_size_mm));
        if let Some(sm) = spec.search_mode {
            graph.search_mode = sm;
        }
        if let Some(fse) = spec.full_search_every {
            graph.full_search_every = fse;
        }
        if let Some(d) = spec.dictionary {
            graph.set_dictionary(d);
        }
        if let Some(mm) = spec.tag_size_mm {
            graph.set_tag_size_mm(mm);
        }
        let cam = self.camera_id;
        let idx = self.pipelines.create(id.as_str(), name.as_str(), cam.as_str(), graph, enabled)?;
        if enabled {
            self.pipelines.set_active(idx);
        }
        self.sync_active_plan_from_store();
        Ok(*self.pipelines.get(id.as_str()).expect("just created"))
    }

    /// Updates an existing pipeline from `PUT`/`PATCH /v1/pipelines/{id}` (full DAG or partial patch).
    pub fn update_pipeline(&mut self, id: &str, spec: ParsedPipelineSpec) -> Result<StoredPipeline, &'static str> {
        if let Some(err) = spec.graph_parse_error {
            return Err(err.as_str());
        }
        let Some(idx) = self.pipelines.find_index(id) else {
            return Err("pipeline not found");
        };
        let p = self.pipelines.get_mut(id).expect("indexed");
        if let Some(name) = spec.name {
            p.name = CompactStr::from_str_trunc(name.as_str());
        }
        if let Some(en) = spec.enabled {
            p.enabled = en;
        }
        let mut next_graph = spec.graph.unwrap_or(p.graph);
        if let Some(sm) = spec.search_mode {
            next_graph.search_mode = sm;
        }
        if let Some(fse) = spec.full_search_every {
            next_graph.full_search_every = fse;
        }
        if let Some(d) = spec.dictionary {
            next_graph.set_dictionary(d);
        }
        if let Some(mm) = spec.tag_size_mm {
            next_graph.set_tag_size_mm(mm);
        }
        if let Err(e) = p.update_graph(next_graph) {
            return Err(e.as_str());
        }
        if spec.enabled == Some(true) {
            self.pipelines.set_active(idx);
        }
        self.sync_active_plan_from_store();
        if spec.enabled.is_some() || spec.tag_size_mm.is_some() || spec.dictionary.is_some() {
            self.pending_pipeline_patch = Some(PipelineConfigPatch { enabled: spec.enabled, tag_size_mm: spec.tag_size_mm, dictionary: spec.dictionary });
        }
        Ok(*self.pipelines.get(id).expect("updated"))
    }

    /// Starts, stops, or restarts a pipeline by ID.
    pub fn set_pipeline_running(&mut self, id: &str, running: bool) -> Result<StoredPipeline, &'static str> {
        let Some(idx) = self.pipelines.find_index(id) else {
            return Err("pipeline not found");
        };
        if running {
            self.pipelines.set_active(idx);
        } else if let Some(p) = self.pipelines.get_mut(id) {
            p.enabled = false;
        }
        self.sync_active_plan_from_store();
        Ok(*self.pipelines.get(id).expect("updated"))
    }

    /// Rolls back a pipeline to its previous revision.
    pub fn rollback_pipeline(&mut self, id: &str) -> Result<StoredPipeline, &'static str> {
        let Some(p) = self.pipelines.get_mut(id) else {
            return Err("pipeline not found");
        };
        if p.rollback().is_none() {
            return Err("no previous revision to roll back to");
        }
        self.sync_active_plan_from_store();
        Ok(*self.pipelines.get(id).expect("rolled back"))
    }

    /// Updates a pipeline's camera binding resource ID.
    pub fn bind_pipeline_camera(&mut self, id: &str, resource_id: FixedStr<32>) -> Result<StoredPipeline, &'static str> {
        let Some(p) = self.pipelines.get_mut(id) else {
            return Err("pipeline not found");
        };
        p.camera_resource_id = CompactStr::from_str_trunc(resource_id.as_str());
        self.sync_active_plan_from_store();
        Ok(*self.pipelines.get(id).expect("bound"))
    }

    /// Deletes a pipeline by ID.
    pub fn delete_pipeline(&mut self, id: &str) -> Result<(), &'static str> {
        self.pipelines.delete(id)?;
        self.sync_active_plan_from_store();
        Ok(())
    }
}
