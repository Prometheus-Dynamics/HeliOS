//! Live `daedalusd` pipeline runtime bridge for `helios-api`.
//!
//! Connects lazily to `/run/daedalusd/daedalusd.sock` (when present, e.g. on `helios-raze`),
//! deploys & manages real `styx.source -> eidos:detectors.apriltag_pose` vision graphs with
//! continuous zero-pacing `auto_step = true`, exposes live per-node timing heatmaps + edge
//! transfer/conversion metadata (`plan_explain`), and gives each AprilTag result (detections and
//! 6-DOF poses) of the running tag graph once, as it comes: every new result goes out at once on the
//! `detections:<id>` topic (`Orion` `<resource>.detections`), with the source frame's Styx
//! `timestamp_ns` (the pairing key: the capture time the frame's SPV1 preview carries) and the camera's
//! frame `sequence`, so a viewer draws it on the frame it was found in. `board.pipeline.detections`
//! answers the newest one.
//!
//! The results come on a daedalusd watch of the running tag graph's outputs (`EventKinds::OUTPUT`):
//! every value its `apriltag_json` port produces, in order, woken as it comes, with no polling.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use daedalus_client::protocol::{
    EventBody, EventKinds, InspectTarget, Inspection, RunId, Severity, StartConfig, StopMode,
    TelemetryLevel, TypedValue, WatchTarget,
};
use daedalus_client::{Client, Endpoint, Options, WatchPoll, json as djson};
use daedalus_graph::{
    EdgeDoc, EdgePolicyDoc, GraphBody, GraphDoc, Lit, LitField, NodeDoc, NodeKindDoc, PortRefDoc,
};
use serde_json::{Value, json};

pub(crate) const STYX_CAMERA_DIR: &str = "/run/styx/cameras";
const DEFAULT_GRAPH_NAME: &str = "apriltag-live";
const MAPPING_3D_GRAPH_NAME: &str = "mapping-3d-live";
const MONO_DEPTH_GRAPH_NAME: &str = "mono-depth-live";
/// How long a running pipeline may give no result before the journal says so.
const SILENT_AFTER: Duration = Duration::from_secs(3);
const STEREO_DEPTH_GRAPH_NAME: &str = "stereo-depth-live";
const STEREO_MAPPING_3D_GRAPH_NAME: &str = "stereo-mapping-3d-live";
const ML_DETECT_GRAPH_NAME: &str = "ml-detect-live";
const ML_CLASSIFY_GRAPH_NAME: &str = "ml-classify-live";
/// How long the result watcher waits for the next result before it looks again at which run is
/// active (a deploy or a stop changes it).
const WATCH_WAIT: Duration = Duration::from_millis(500);

/// Where each new result goes (the bridge publishes it on `detections:<id>`).
pub type ResultSink = Box<dyn Fn(&Value) + Send + Sync>;

/// The rate results come at: the mean gap between them, on the source frames' own times when they carry
/// them (else on when they were taken), smoothed.
#[derive(Default)]
struct RateMeter {
    run: Option<RunId>,
    last_ns: Option<u64>,
    gap_ns: Option<f64>,
}

impl RateMeter {
    /// Takes the time of a result of `run`; the rate in Hz, once there are two.
    fn sample(&mut self, run: RunId, at_ns: u64) -> Option<f64> {
        if self.run != Some(run) {
            *self = RateMeter {
                run: Some(run),
                ..RateMeter::default()
            };
        }
        if let Some(last) = self.last_ns.filter(|last| at_ns > *last) {
            let gap = (at_ns - last) as f64;
            self.gap_ns = Some(self.gap_ns.map_or(gap, |g| g + (gap - g) / 8.0));
        }
        self.last_ns = Some(at_ns);
        self.gap_ns.map(|g| (1e10 / g).round() / 10.0)
    }
}

#[derive(Clone, Debug)]
struct ActivePipeline {
    graph: String,
    run_id: RunId,
    family: String,
    tracked: bool,
    pyramid_level: u8,
    tag_size_m: f64,
    socket: String,
    model_path: Option<String>,
    labels_path: Option<String>,
    confidence: f64,
    top_k: u32,
    accelerator: String,
}

#[derive(Clone, Debug)]
struct MlParams {
    model_path: Option<String>,
    labels_path: Option<String>,
    confidence: f64,
    top_k: u32,
    accelerator: String,
}

impl Default for MlParams {
    fn default() -> Self {
        Self {
            model_path: None,
            labels_path: None,
            confidence: 0.25,
            top_k: 5,
            accelerator: "auto".to_owned(),
        }
    }
}

#[derive(Default)]
struct Inner {
    client: Option<Client>,
    last_connect_attempt: Option<Instant>,
    /// All concurrently running pipelines managed by this bridge (newest/primary last).
    active_runs: Vec<ActivePipeline>,
    auto_booted: bool,
}

impl Inner {
    fn primary_active(&self) -> Option<&ActivePipeline> {
        self.active_runs.last()
    }
}

pub struct PipelineBridge {
    sock_path: PathBuf,
    /// The saved calibrations' root: the tag graph takes its camera's newest.
    calibrations: PathBuf,
    inner: Mutex<Inner>,
    /// Bumped whenever `active_runs` or `client` mutates so `run_poller` avoids locking `inner`
    /// and calling `stat()` on every 120 Hz output batch.
    runs_gen: AtomicU64,
    /// The newest full result (`board.pipeline.detections`).
    latest: Mutex<Option<Value>>,
    /// Compact ~400 B pipeline summary (without 30k-pt `depth`/`map` blobs) for 60 Hz `board_fast`.
    latest_summary: Mutex<Option<Value>>,
    sink: Mutex<Option<ResultSink>>,
    /// Where each custom Daedalus host output port event goes (`outputs:<id>` / `<resource>.outputs`).
    output_sink: Mutex<Option<ResultSink>>,
    /// When the poller started, for results' times when their frames carry none.
    started: Instant,
    /// Whether a pipeline runs, and when a result last held a target (ms since `started`, 0 for never): what the
    /// LED manager shows.
    running: AtomicBool,
    seen_ms: AtomicU64,
}

impl PipelineBridge {
    /// The bridge to daedalusd at `sock_path`, with its poller of the live tags.
    pub fn start(
        sock_path: PathBuf,
        calibrations: PathBuf,
        shutdown: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let bridge = Self::at(sock_path, calibrations);
        let poller = Arc::clone(&bridge);
        let _ = thread::Builder::new()
            .name("helios-daedalus-poller".into())
            .spawn(move || poller.run_poller(shutdown));
        bridge
    }

    /// The bridge to daedalusd at `sock_path`, without the poller.
    pub fn at(sock_path: PathBuf, calibrations: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            sock_path,
            calibrations,
            inner: Mutex::new(Inner::default()),
            runs_gen: AtomicU64::new(1),
            latest: Mutex::new(None),
            latest_summary: Mutex::new(None),
            sink: Mutex::new(None),
            output_sink: Mutex::new(None),
            started: Instant::now(),
            running: AtomicBool::new(false),
            seen_ms: AtomicU64::new(0),
        })
    }

    /// Sends each result, as it is taken, to `sink`.
    pub fn set_result_sink(&self, sink: ResultSink) {
        *self.sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    /// Sends each custom host output port event, as it arrives, to `sink`.
    pub fn set_output_sink(&self, sink: ResultSink) {
        *self.output_sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    fn run_poller(&self, shutdown: Arc<AtomicBool>) {
        enum WatchMsg {
            Output {
                run_id: RunId,
                port: String,
                value: TypedValue,
                received_ns: u64,
            },
            Ended(RunId),
        }

        let (tx, rx) = mpsc::sync_channel::<WatchMsg>(256);
        let mut rates: BTreeMap<RunId, RateMeter> = BTreeMap::new();
        let mut last_rate_hz: BTreeMap<RunId, f64> = BTreeMap::new();
        // When each run last gave a result, and the runs said to give none: a run silent past SILENT_AFTER is a
        // fault for the journal (once), and its next result ends it.
        let mut last_output: BTreeMap<RunId, Instant> = BTreeMap::new();
        let mut silent: BTreeMap<RunId, String> = BTreeMap::new();
        let mut watch_stops: BTreeMap<RunId, Arc<AtomicBool>> = BTreeMap::new();
        let mut latest_apriltag: Option<(RunId, Value)> = None;
        let mut latest_map: Option<(RunId, Value)> = None;
        let mut latest_depth: Option<(RunId, Value)> = None;
        let mut latest_ml: Option<(RunId, Value)> = None;
        let mut latest_custom_ports: BTreeMap<String, Value> = BTreeMap::new();
        let mut active_runs: Vec<ActivePipeline> = Vec::new();
        let mut prev_run_ids: Vec<RunId> = Vec::new();
        let mut seen_gen = 0_u64;
        let mut last_sync = Instant::now() - Duration::from_secs(10);
        let mut force_sync = true;
        let mut last_give_at = Instant::now() - Duration::from_secs(1);
        let mut last_heavy_emit = Instant::now() - Duration::from_secs(10);
        let mut dirty_modal = false;
        let mut depth_dirty = false;
        let mut map_dirty = false;
        let mut last_trigger: Option<ActivePipeline> = None;
        let mut batch: Vec<WatchMsg> = Vec::with_capacity(64);

        while !shutdown.load(Ordering::Relaxed) {
            let cur_gen = self.runs_gen.load(Ordering::Acquire);
            let need_sync = force_sync
                || cur_gen != seen_gen
                || active_runs.is_empty()
                || last_sync.elapsed() >= Duration::from_millis(500);
            if need_sync {
                if !self.sock_path.exists() {
                    for (_, stop) in std::mem::take(&mut watch_stops) {
                        stop.store(true, Ordering::Relaxed);
                    }
                    active_runs.clear();
                    self.running.store(false, Ordering::Relaxed);
                    force_sync = true;
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
                seen_gen = cur_gen;
                force_sync = false;
                last_sync = Instant::now();
                active_runs = {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if !guard.auto_booted && self.ensure_default_running(&mut guard).is_ok() {
                        guard.auto_booted = true;
                    }
                    let runs = guard.active_runs.clone();
                    if let Some(client) = guard.client.as_ref() {
                        let keep_ids: Vec<RunId> = runs.iter().map(|r| r.run_id).collect();
                        watch_stops.retain(|rid, stop| {
                            if !keep_ids.contains(rid) {
                                stop.store(true, Ordering::Relaxed);
                                false
                            } else {
                                true
                            }
                        });
                        for run in &runs {
                            if !watch_stops.contains_key(&run.run_id)
                                && let Ok(watch) =
                                    client.watch(WatchTarget::Run(run.run_id), EventKinds::OUTPUT)
                            {
                                let stop = Arc::new(AtomicBool::new(false));
                                let stop_c = Arc::clone(&stop);
                                let shutdown_c = Arc::clone(&shutdown);
                                let tx_c = tx.clone();
                                let rid = run.run_id;
                                let started_c = self.started;
                                let _ = thread::Builder::new()
                                    .name(format!("helios-watch-{rid}"))
                                    .spawn(move || {
                                        while !stop_c.load(Ordering::Relaxed)
                                            && !shutdown_c.load(Ordering::Relaxed)
                                        {
                                            match watch
                                                .next_event_timeout(Duration::from_millis(200))
                                            {
                                                WatchPoll::Event(event) => {
                                                    if let EventBody::Output(output) = event.body
                                                        && let Ok(value) = output.value
                                                    {
                                                        let received_ns =
                                                            started_c.elapsed().as_nanos() as u64;
                                                        let _ = tx_c.try_send(WatchMsg::Output {
                                                            run_id: rid,
                                                            port: output.port,
                                                            value,
                                                            received_ns,
                                                        });
                                                    }
                                                }
                                                WatchPoll::Timeout => {}
                                                WatchPoll::Ended => {
                                                    let _ = tx_c.try_send(WatchMsg::Ended(rid));
                                                    break;
                                                }
                                            }
                                        }
                                        watch.close();
                                    });
                                watch_stops.insert(rid, stop);
                            }
                        }
                    } else {
                        for (_, stop) in std::mem::take(&mut watch_stops) {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                    runs
                };

                let now = Instant::now();
                last_output.retain(|id, _| active_runs.iter().any(|r| r.run_id == *id));
                for (id, name) in std::mem::take(&mut silent) {
                    if active_runs.iter().any(|r| r.run_id == id) {
                        silent.insert(id, name);
                    } else {
                        crate::faults::clear(&name);
                    }
                }
                for run in &active_runs {
                    let last = *last_output.entry(run.run_id).or_insert(now);
                    if now.duration_since(last) >= SILENT_AFTER && !silent.contains_key(&run.run_id)
                    {
                        let name = format!("pipeline {} run {}", run.graph, run.run_id);
                        crate::faults::fault(
                            &name,
                            &format!(
                                "no result for over {} s from {}",
                                SILENT_AFTER.as_secs(),
                                run.socket
                            ),
                        );
                        silent.insert(run.run_id, name);
                    }
                }

                self.running
                    .store(!active_runs.is_empty(), Ordering::Relaxed);
                if active_runs.is_empty() {
                    *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    *self
                        .latest_summary
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                    rates.clear();
                    last_rate_hz.clear();
                    latest_apriltag = None;
                    latest_map = None;
                    latest_depth = None;
                    latest_ml = None;
                    latest_custom_ports.clear();
                    prev_run_ids.clear();
                    dirty_modal = false;
                    depth_dirty = false;
                    map_dirty = false;
                    last_trigger = None;
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }

                let cur_ids: Vec<RunId> = active_runs.iter().map(|r| r.run_id).collect();
                if cur_ids != prev_run_ids {
                    let alive = |rid: RunId| cur_ids.contains(&rid);
                    let mut pruned = false;
                    if latest_apriltag.as_ref().is_some_and(|(id, _)| !alive(*id)) {
                        latest_apriltag = None;
                        pruned = true;
                    }
                    if latest_map.as_ref().is_some_and(|(id, _)| !alive(*id)) {
                        latest_map = None;
                        pruned = true;
                    }
                    if latest_depth.as_ref().is_some_and(|(id, _)| !alive(*id)) {
                        latest_depth = None;
                        pruned = true;
                    }
                    if latest_ml.as_ref().is_some_and(|(id, _)| !alive(*id)) {
                        latest_ml = None;
                        pruned = true;
                    }
                    rates.retain(|id, _| alive(*id));
                    last_rate_hz.retain(|id, _| alive(*id));
                    if cur_ids.iter().all(|id| !prev_run_ids.contains(id)) {
                        latest_custom_ports.clear();
                    }
                    prev_run_ids = cur_ids;
                    // Immediately publish a clean merged state whenever a run stops/replaces so stale
                    // modalities (e.g. ML or Depth from a stopped pipeline) vanish right away.
                    if pruned && let Some(primary) = active_runs.last() {
                        let taken_ns = self.started.elapsed().as_nanos() as u64;
                        let base = latest_apriltag
                            .as_ref()
                            .map(|(_, v)| v.clone())
                            .unwrap_or_else(|| json!({}));
                        let res = merged_result_json(
                            primary,
                            &active_runs,
                            &base,
                            latest_apriltag
                                .as_ref()
                                .and_then(|(id, _)| active_runs.iter().find(|r| r.run_id == *id)),
                            latest_map.as_ref().map(|(_, v)| v),
                            latest_depth.as_ref().map(|(_, v)| v),
                            latest_ml.as_ref().map(|(_, v)| v),
                            &last_rate_hz,
                            taken_ns,
                        );
                        self.give(res, true);
                        last_give_at = Instant::now();
                        last_heavy_emit = Instant::now();
                        depth_dirty = false;
                        map_dirty = false;
                    }
                }
            }

            let wait = if dirty_modal {
                Duration::from_millis(15)
            } else {
                WATCH_WAIT
            };
            batch.clear();
            if let Ok(first) = rx.recv_timeout(wait) {
                batch.push(first);
                while let Ok(msg) = rx.try_recv() {
                    batch.push(msg);
                    if batch.len() >= 64 {
                        break;
                    }
                }
            }

            for msg in batch.drain(..) {
                match msg {
                    WatchMsg::Ended(rid) => {
                        if let Some(stop) = watch_stops.remove(&rid) {
                            stop.store(true, Ordering::Relaxed);
                        }
                        force_sync = true;
                    }
                    WatchMsg::Output {
                        run_id,
                        port,
                        value,
                        received_ns,
                    } => {
                        let Some(run) = active_runs.iter().find(|r| r.run_id == run_id) else {
                            continue;
                        };
                        last_output.insert(run_id, Instant::now());
                        if let Some(name) = silent.remove(&run_id) {
                            crate::faults::clear(&name);
                        }
                        let cam_stream = crate::calibration::stream_of(&run.socket);
                        let meter = rates.entry(run_id).or_default();
                        match port.as_str() {
                            "apriltag_json" => {
                                if let Some(payload) = apriltag_payload(value) {
                                    let ts = payload
                                        .get("timestamp_ns")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(received_ns);
                                    if let Some(hz) = meter.sample(run_id, ts) {
                                        last_rate_hz.insert(run_id, hz);
                                    }
                                    latest_apriltag = Some((run_id, payload));
                                    last_trigger = Some(run.clone());
                                    dirty_modal = true;
                                }
                            }
                            "map_json" => {
                                if let Some(mut payload) = apriltag_payload(value) {
                                    if let Some(obj) = payload.as_object_mut() {
                                        obj.insert("camera".to_owned(), json!(cam_stream));
                                    }
                                    if let Some(hz) = meter.sample(run_id, received_ns) {
                                        last_rate_hz.insert(run_id, hz);
                                    }
                                    latest_map = Some((run_id, payload));
                                    last_trigger = Some(run.clone());
                                    dirty_modal = true;
                                    map_dirty = true;
                                }
                            }
                            "depth_json" => {
                                if let Some(mut payload) = apriltag_payload(value) {
                                    if let Some(obj) = payload.as_object_mut() {
                                        obj.insert("camera".to_owned(), json!(cam_stream));
                                    }
                                    if let Some(hz) = meter.sample(run_id, received_ns) {
                                        last_rate_hz.insert(run_id, hz);
                                    }
                                    latest_depth = Some((run_id, payload));
                                    last_trigger = Some(run.clone());
                                    dirty_modal = true;
                                    depth_dirty = true;
                                }
                            }
                            "ml_json" | "detections_2d_json" => {
                                if let Some(mut payload) = apriltag_payload(value) {
                                    if let Some(obj) = payload.as_object_mut() {
                                        obj.insert("camera".to_owned(), json!(cam_stream));
                                    }
                                    let ts = payload
                                        .get("timestamp_ns")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(received_ns);
                                    if let Some(hz) = meter.sample(run_id, ts) {
                                        last_rate_hz.insert(run_id, hz);
                                    }
                                    latest_ml = Some((run_id, payload));
                                    last_trigger = Some(run.clone());
                                    dirty_modal = true;
                                }
                            }
                            port => {
                                if let Some((ty, decoded)) = custom_output_parts(value) {
                                    let msg = custom_output_json(
                                        run,
                                        port,
                                        &ty,
                                        decoded,
                                        received_ns,
                                        &mut latest_custom_ports,
                                    );
                                    self.give_output(msg);
                                }
                            }
                        }
                    }
                }
            }

            // Publish merged results at up to ~30 Hz when multiple high-rate pipelines run
            // concurrently (preventing Orion wire flooding while keeping per-run `rate_hz` exact).
            let min_gap = if active_runs.len() > 1 {
                Duration::from_millis(30)
            } else {
                Duration::ZERO
            };
            if dirty_modal
                && last_give_at.elapsed() >= min_gap
                && let Some(trigger) = last_trigger.take()
            {
                let taken_ns = self.started.elapsed().as_nanos() as u64;
                let base = latest_apriltag
                    .as_ref()
                    .map(|(_, v)| v.clone())
                    .or_else(|| {
                        latest_ml.as_ref().map(|(_, p)| {
                            json!({
                                "sequence": p.get("sequence").cloned().unwrap_or(Value::Null),
                                "timestamp_ns": p.get("timestamp_ns").cloned().unwrap_or(Value::Null),
                                "frame_width": p.get("width").cloned().unwrap_or(Value::Null),
                                "frame_height": p.get("height").cloned().unwrap_or(Value::Null),
                            })
                        })
                    })
                    .unwrap_or_else(|| json!({}));
                let refresh_heavy = last_heavy_emit.elapsed() >= Duration::from_secs(2);
                let include_depth = depth_dirty || refresh_heavy;
                let include_map = map_dirty || refresh_heavy;
                let res = merged_result_json(
                    &trigger,
                    &active_runs,
                    &base,
                    latest_apriltag
                        .as_ref()
                        .and_then(|(id, _)| active_runs.iter().find(|r| r.run_id == *id)),
                    if include_map {
                        latest_map.as_ref().map(|(_, v)| v)
                    } else {
                        None
                    },
                    if include_depth {
                        latest_depth.as_ref().map(|(_, v)| v)
                    } else {
                        None
                    },
                    latest_ml.as_ref().map(|(_, v)| v),
                    &last_rate_hz,
                    taken_ns,
                );
                self.give(res, include_depth || include_map);
                last_give_at = Instant::now();
                if include_depth || include_map {
                    last_heavy_emit = Instant::now();
                }
                dirty_modal = false;
                depth_dirty = false;
                map_dirty = false;
            }
        }

        for (_, stop) in std::mem::take(&mut watch_stops) {
            stop.store(true, Ordering::Relaxed);
        }
    }

    /// Updates cached snapshots (`latest` for `board.pipeline.detections`, `latest_summary` for
    /// 60 Hz `board_fast`) and pushes `result` to the live `detections:<id>` sink.
    ///
    /// When `has_heavy` is false, any previously cached `depth` / `map` blobs in `self.latest` are
    /// preserved for `board.pipeline.detections` without cloning/re-sending them on pure
    /// AprilTag/ML ticks.
    fn give(&self, result: Value, has_heavy: bool) {
        if sees_target(&result) {
            let now = self.started.elapsed().as_millis() as u64;
            self.seen_ms.store(now.max(1), Ordering::Relaxed);
        }
        let summary = pipeline_summary_from(&result);
        *self
            .latest_summary
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(summary);
        {
            let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            if has_heavy {
                *latest = Some(result.clone());
            } else {
                let prev_depth = latest
                    .as_mut()
                    .and_then(Value::as_object_mut)
                    .and_then(|o| o.remove("depth"));
                let prev_map = latest
                    .as_mut()
                    .and_then(Value::as_object_mut)
                    .and_then(|o| o.remove("map"));
                let mut stored = result.clone();
                if let Some(obj) = stored.as_object_mut() {
                    if let Some(d) = prev_depth {
                        obj.insert("depth".to_owned(), d);
                    }
                    if let Some(m) = prev_map {
                        obj.insert("map".to_owned(), m);
                    }
                }
                *latest = Some(stored);
            }
        }
        if let Some(sink) = self.sink.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            sink(&result);
        }
    }

    /// Whether a pipeline runs, and how many milliseconds ago a result last held a target.
    pub(crate) fn sight(&self) -> (bool, Option<u64>) {
        let seen = match self.seen_ms.load(Ordering::Relaxed) {
            0 => None,
            at => Some((self.started.elapsed().as_millis() as u64).saturating_sub(at)),
        };
        (self.running.load(Ordering::Relaxed), seen)
    }

    /// Forwards a custom host output port sample to `output_sink` (`outputs:<id>` / `<resource>.outputs`).
    fn give_output(&self, output: Value) {
        if let Some(sink) = self
            .output_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            sink(&output);
        }
    }

    /// Compact live pipeline summary for 60 Hz `board_fast:<id>` (omits heavy 30k-pt `depth`/`map`
    /// blobs already streamed on `detections:<id>` and `board.pipeline.detections`); never waits.
    pub fn cached_live(&self) -> Option<Value> {
        self.latest_summary.try_lock().ok().and_then(|g| g.clone())
    }

    pub fn handle_call(&self, name: &str, args: &Value) -> Result<Value, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let res = match name {
            "board.pipeline.list" => self.cmd_list(&mut guard),
            "board.pipeline.catalog" => self.cmd_catalog(&mut guard, args),
            "board.pipeline.activate" => self.cmd_activate(&mut guard, args),
            "board.pipeline.stop" => self.cmd_stop(&mut guard, args),
            "board.pipeline.deploy" => self.cmd_deploy(&mut guard, args),
            "board.pipeline.patch" => self.cmd_patch(&mut guard, args),
            "board.pipeline.rename" => self.cmd_rename(&mut guard, args),
            "board.pipeline.delete" => self.cmd_delete(&mut guard, args),
            "board.pipeline.heatmap" => self.cmd_heatmap(&mut guard, args),
            "board.pipeline.detections" => self.cmd_detections(&mut guard),
            _ => Err(format!("unknown pipeline call `{name}`")),
        };
        if matches!(
            name,
            "board.pipeline.activate"
                | "board.pipeline.stop"
                | "board.pipeline.deploy"
                | "board.pipeline.patch"
                | "board.pipeline.rename"
                | "board.pipeline.delete"
        ) {
            self.runs_gen.fetch_add(1, Ordering::Release);
        }
        res
    }

    fn ensure_client<'a>(&self, inner: &'a mut Inner) -> Result<&'a Client, String> {
        if inner.client.is_some() {
            return inner.client.as_ref().ok_or_else(|| "disconnected".into());
        }
        if !self.sock_path.exists() {
            let why = format!(
                "daedalusd socket {} is not present on this device",
                self.sock_path.display()
            );
            crate::faults::fault("daedalusd", &why);
            return Err(why);
        }
        if let Some(prev) = inner.last_connect_attempt
            && prev.elapsed() < Duration::from_secs(2)
        {
            return Err("daedalusd reconnect backoff".into());
        }
        inner.last_connect_attempt = Some(Instant::now());
        let opts = Options {
            reconnect: true,
            ..Options::default()
        };
        let client =
            Client::connect(Endpoint::Unix(self.sock_path.clone()), opts).map_err(|e| {
                let why = format!("cannot connect to daedalusd: {e}");
                crate::faults::fault("daedalusd", &why);
                why
            })?;
        crate::faults::clear("daedalusd");
        inner.client = Some(client);
        inner.client.as_ref().ok_or_else(|| "disconnected".into())
    }

    fn ensure_default_running(&self, inner: &mut Inner) -> Result<(), String> {
        if !inner.active_runs.is_empty() {
            return Ok(());
        }
        let Some(socket) = discover_styx_socket() else {
            return Err("no Styx camera socket found".into());
        };
        self.deploy_and_start_apriltag(
            inner,
            DEFAULT_GRAPH_NAME,
            "apriltag_36h11",
            true,
            1,
            0.1651,
            &socket,
            &MlParams::default(),
            false,
            None,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn deploy_and_start_apriltag(
        &self,
        inner: &mut Inner,
        graph_name: &str,
        family: &str,
        tracked: bool,
        pyramid_level: u8,
        tag_size_m: f64,
        socket: &str,
        ml: &MlParams,
        additive: bool,
        swap_eyes: Option<bool>,
    ) -> Result<ActivePipeline, String> {
        // When `additive` is true, keep other concurrent pipelines running and only replace any
        // existing run of the same graph name. Otherwise stop all previous runs (exclusive mode).
        if additive {
            let mut to_stop = Vec::new();
            inner.active_runs.retain(|r| {
                if r.graph == graph_name {
                    to_stop.push(r.run_id);
                    false
                } else {
                    true
                }
            });
            if let Some(c) = inner.client.as_ref() {
                for rid in to_stop {
                    let _ = c.stop(rid, StopMode::Immediate);
                }
            }
        } else {
            let prev_runs = std::mem::take(&mut inner.active_runs);
            if let Some(c) = inner.client.as_ref() {
                for prev in prev_runs {
                    let _ = c.stop(prev.run_id, StopMode::Immediate);
                }
            }
        }

        let client = self.ensure_client(inner)?;
        let fuse_sensors = host_has_plugin(client, "lemnos-daedalus-source");

        let canonical_family = normalize_family(family);
        let cam_lit = camera_lit(&self.calibrations, socket);
        let ext_lit =
            crate::calibration::mount(&self.calibrations, &crate::calibration::stream_of(socket))
                .and_then(|transform| crate::calibration::extrinsics_lit(&transform));
        let mut resolved_model = ml.model_path.clone();
        let mut resolved_labels = ml.labels_path.clone();
        let sbs_swap = swap_eyes.unwrap_or(true);
        let graph_json = match graph_name {
            MAPPING_3D_GRAPH_NAME => build_mapping_3d_graph_json_with_sensors(
                socket,
                &canonical_family,
                tracked,
                pyramid_level,
                tag_size_m,
                cam_lit,
                ext_lit,
                fuse_sensors,
            )?,
            MONO_DEPTH_GRAPH_NAME => build_mono_depth_graph_json(socket, cam_lit, ext_lit)?,
            STEREO_DEPTH_GRAPH_NAME => match discover_stereo_source(socket) {
                StereoSourceMode::Dual { left, right } => {
                    build_stereo_depth_graph_json(&left, &right, cam_lit)?
                }
                StereoSourceMode::SideBySide { socket: sbs } => {
                    // Use downscale=1 so 640x240 SBS cameras keep full 320x240 per-eye detail,
                    // and default swap_eyes=true for reversed UVC stereo modules (auto-verified).
                    build_stereo_depth_sbs_graph_json(&sbs, cam_lit, 1, sbs_swap)?
                }
            },
            STEREO_MAPPING_3D_GRAPH_NAME => match discover_stereo_source(socket) {
                StereoSourceMode::Dual { left, right } => {
                    build_stereo_mapping_3d_dual_graph_json(&left, &right, cam_lit, ext_lit)?
                }
                StereoSourceMode::SideBySide { socket: sbs } => {
                    build_stereo_mapping_3d_sbs_graph_json(&sbs, cam_lit, ext_lit, 1, sbs_swap)?
                }
            },
            ML_DETECT_GRAPH_NAME => {
                let (model_path, labels_path) = resolve_ml_paths(
                    &crate::models::models_dir(),
                    ml.model_path.as_deref(),
                    ml.labels_path.as_deref(),
                    false,
                );
                resolved_model = (!model_path.is_empty()).then_some(model_path.clone());
                resolved_labels = (!labels_path.is_empty()).then_some(labels_path.clone());
                build_ml_detect_graph_json(
                    socket,
                    &model_path,
                    &labels_path,
                    ml.confidence,
                    &ml.accelerator,
                )?
            }
            ML_CLASSIFY_GRAPH_NAME => {
                let (model_path, labels_path) = resolve_ml_paths(
                    &crate::models::models_dir(),
                    ml.model_path.as_deref(),
                    ml.labels_path.as_deref(),
                    true,
                );
                resolved_model = (!model_path.is_empty()).then_some(model_path.clone());
                resolved_labels = (!labels_path.is_empty()).then_some(labels_path.clone());
                build_ml_classify_graph_json(
                    socket,
                    &model_path,
                    &labels_path,
                    ml.top_k,
                    &ml.accelerator,
                )?
            }
            _ => build_apriltag_graph_json_with_sensors(
                socket,
                &canonical_family,
                tracked,
                pyramid_level,
                tag_size_m,
                cam_lit,
                ext_lit,
                fuse_sensors,
            )?,
        };

        let diags = client
            .put_graph(graph_name, &graph_json)
            .map_err(|e| format!("daedalusd put_graph failed: {e}"))?;
        if let Some(first_err) = diags.iter().find(|d| d.severity == Severity::Error) {
            return Err(format!("graph diagnostic: {}", first_err.message));
        }

        let cfg = StartConfig {
            telemetry: TelemetryLevel::Detailed,
            unmerged: true,
            node_metrics: true,
            overhead_window: 256,
            auto_step: true,
            ..StartConfig::default()
        };
        let run_id = client.start(graph_name, cfg).map_err(|e| {
            let why = format!("daedalusd start failed: {e}");
            crate::faults::fault(&format!("pipeline {graph_name}"), &why);
            why
        })?;
        crate::faults::clear(&format!("pipeline {graph_name}"));
        crate::faults::note(&format!(
            "pipeline {graph_name}: run {run_id} started on {socket}"
        ));

        let active = ActivePipeline {
            graph: graph_name.to_owned(),
            run_id,
            family: canonical_family,
            tracked,
            pyramid_level,
            tag_size_m,
            socket: socket.to_owned(),
            model_path: resolved_model,
            labels_path: resolved_labels,
            confidence: ml.confidence,
            top_k: ml.top_k,
            accelerator: ml.accelerator.clone(),
        };
        inner.active_runs.push(active.clone());
        Ok(active)
    }

    /// After a calibration or the mount of `stream` is stored: runs the matching graph(s) again
    /// when they read that stream, so they pick up the new camera/extrinsics. Says which it did.
    pub fn reload_for_stream(&self, stream: &str) -> &'static str {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_runs.is_empty() {
            return "not running";
        }
        let matching: Vec<ActivePipeline> = guard
            .active_runs
            .iter()
            .filter(|a| crate::calibration::stream_of(&a.socket) == stream)
            .cloned()
            .collect();
        if matching.is_empty() {
            return "running on another camera";
        }
        let mut ok_any = false;
        for active in matching {
            let ml = MlParams {
                model_path: active.model_path.clone(),
                labels_path: active.labels_path.clone(),
                confidence: active.confidence,
                top_k: active.top_k,
                accelerator: active.accelerator.clone(),
            };
            if self
                .deploy_and_start_apriltag(
                    &mut guard,
                    &active.graph,
                    &active.family,
                    active.tracked,
                    active.pyramid_level,
                    active.tag_size_m,
                    &active.socket,
                    &ml,
                    true,
                    None,
                )
                .is_ok()
            {
                ok_any = true;
            }
        }
        if ok_any {
            self.runs_gen.fetch_add(1, Ordering::Release);
            "reloaded with it"
        } else {
            "not reloaded"
        }
    }

    fn cmd_list(&self, inner: &mut Inner) -> Result<Value, String> {
        if !inner.auto_booted && self.ensure_default_running(inner).is_ok() {
            inner.auto_booted = true;
        }
        let client = match self.ensure_client(inner) {
            Ok(c) => c,
            Err(reason) => {
                return Ok(json!({
                    "available": false,
                    "reason": reason,
                    "plugins": [],
                    "graphs": [],
                    "runs": [],
                    "active": Value::Null,
                    "active_runs": [],
                    "camera_socket": discover_styx_socket(),
                }));
            }
        };
        let host_json = match client.inspect(InspectTarget::Host) {
            Ok(insp) => djson::inspection(&insp),
            Err(e) => return Err(format!("daedalusd inspect host failed: {e}")),
        };
        let to_active_val = |a: &ActivePipeline| {
            json!({
                "graph": a.graph,
                "run_id": a.run_id,
                "family": a.family,
                "tracked": a.tracked,
                "pyramid_level": a.pyramid_level,
                "tag_size_m": a.tag_size_m,
                "socket": a.socket,
                "model_path": a.model_path,
                "labels_path": a.labels_path,
                "confidence": a.confidence,
                "top_k": a.top_k,
                "accelerator": a.accelerator,
            })
        };
        let active_val = inner.primary_active().map(to_active_val);
        let active_runs_val: Vec<Value> = inner.active_runs.iter().map(to_active_val).collect();
        // The host's stored graphs (plus built-in live 3D mapping, stereo depth, and AI/ML presets), runs, and plugins.
        let part = |key: &str| host_json.get(key).cloned().unwrap_or_else(|| json!([]));
        let mut graphs = part("graphs").as_array().cloned().unwrap_or_default();
        for preset in [
            DEFAULT_GRAPH_NAME,
            MAPPING_3D_GRAPH_NAME,
            MONO_DEPTH_GRAPH_NAME,
            STEREO_DEPTH_GRAPH_NAME,
            STEREO_MAPPING_3D_GRAPH_NAME,
            ML_DETECT_GRAPH_NAME,
            ML_CLASSIFY_GRAPH_NAME,
        ] {
            if !graphs.iter().any(|g| g.as_str() == Some(preset)) {
                graphs.push(Value::String(preset.to_owned()));
            }
        }
        Ok(json!({
            "available": true,
            "graphs": graphs,
            "runs": part("runs"),
            "plugins": part("plugins"),
            "active": active_val,
            "active_runs": active_runs_val,
            "camera_socket": discover_styx_socket(),
        }))
    }

    fn cmd_activate(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let name = args
            .get("name")
            .or_else(|| args.get("graph"))
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_GRAPH_NAME);
        let family = args
            .get("family")
            .and_then(Value::as_str)
            .unwrap_or("apriltag_36h11");
        let tracked = args.get("tracked").and_then(Value::as_bool).unwrap_or(true);
        let pyramid_level = args
            .get("pyramid_level")
            .and_then(Value::as_u64)
            .map_or(1, |n| n.min(3) as u8);
        let tag_size_m = args
            .get("tag_size_m")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.1651);
        let additive = args
            .get("additive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let swap_eyes = args.get("swap_eyes").and_then(Value::as_bool);
        let ml = ml_params_from_args(args, None);
        let is_stereo_preset =
            matches!(name, STEREO_DEPTH_GRAPH_NAME | STEREO_MAPPING_3D_GRAPH_NAME);
        let socket = args
            .get("socket")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                if is_stereo_preset {
                    discover_preferred_stereo_socket().or_else(discover_styx_socket)
                } else {
                    discover_styx_socket()
                }
            })
            .ok_or_else(|| "no live Styx camera socket found under /run/styx/cameras".to_owned())?;

        let active = self.deploy_and_start_apriltag(
            inner,
            name,
            family,
            tracked,
            pyramid_level,
            tag_size_m,
            &socket,
            &ml,
            additive,
            swap_eyes,
        )?;
        Ok(json!({
            "ok": true,
            "graph": active.graph,
            "run_id": active.run_id,
            "family": active.family,
            "tracked": active.tracked,
            "pyramid_level": active.pyramid_level,
            "tag_size_m": active.tag_size_m,
            "socket": active.socket,
            "model_path": active.model_path,
            "labels_path": active.labels_path,
            "confidence": active.confidence,
            "top_k": active.top_k,
            "accelerator": active.accelerator,
        }))
    }

    fn cmd_stop(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let target_name = args
            .get("name")
            .or_else(|| args.get("graph"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(name) = target_name {
            if let Some(idx) = inner.active_runs.iter().position(|r| r.graph == name) {
                let prev = inner.active_runs.remove(idx);
                if let Some(client) = inner.client.as_ref() {
                    let _ = client.stop(prev.run_id, StopMode::Immediate);
                }
                crate::faults::note(&format!(
                    "pipeline {}: run {} stopped",
                    prev.graph, prev.run_id
                ));
                return Ok(json!({ "ok": true, "stopped": prev.graph, "run_id": prev.run_id }));
            }
            return Ok(json!({ "ok": true, "stopped": Value::Null }));
        }

        let prev_runs = std::mem::take(&mut inner.active_runs);
        if let Some(client) = inner.client.as_ref() {
            for prev in &prev_runs {
                let _ = client.stop(prev.run_id, StopMode::Immediate);
            }
        }
        for prev in &prev_runs {
            crate::faults::note(&format!(
                "pipeline {}: run {} stopped",
                prev.graph, prev.run_id
            ));
        }
        if let Some(last) = prev_runs.last() {
            return Ok(json!({ "ok": true, "stopped": last.graph, "run_id": last.run_id }));
        }
        Ok(json!({ "ok": true, "stopped": Value::Null }))
    }

    fn cmd_deploy(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        if let Some(raw_json) = args.get("graph_json").and_then(Value::as_str) {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_GRAPH_NAME);
            let activate = args
                .get("activate")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let additive = args
                .get("additive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let prev_runs = if activate {
                if additive {
                    let mut removed = Vec::new();
                    inner.active_runs.retain(|r| {
                        if r.graph == name {
                            removed.push(r.clone());
                            false
                        } else {
                            true
                        }
                    });
                    removed
                } else {
                    std::mem::take(&mut inner.active_runs)
                }
            } else {
                Vec::new()
            };
            let client = self.ensure_client(inner)?;
            let diags = client
                .put_graph(name, raw_json)
                .map_err(|e| format!("put_graph failed: {e}"))?;
            let diag_json = djson::diagnostics(&diags);
            if diags.iter().any(|d| d.severity == Severity::Error) {
                inner.active_runs.extend(prev_runs);
                return Ok(json!({ "ok": false, "diagnostics": diag_json }));
            }
            if activate {
                for prev in prev_runs {
                    let _ = client.stop(prev.run_id, StopMode::Immediate);
                }
                let cfg = StartConfig {
                    telemetry: TelemetryLevel::Detailed,
                    unmerged: true,
                    node_metrics: true,
                    overhead_window: 256,
                    auto_step: true,
                    ..StartConfig::default()
                };
                let run_id = client.start(name, cfg).map_err(|e| {
                    let why = format!("start failed: {e}");
                    crate::faults::fault(&format!("pipeline {name}"), &why);
                    why
                })?;
                crate::faults::clear(&format!("pipeline {name}"));
                crate::faults::note(&format!("pipeline {name}: run {run_id} started"));
                inner.active_runs.push(ActivePipeline {
                    graph: name.to_owned(),
                    run_id,
                    family: "apriltag_36h11".to_owned(),
                    tracked: true,
                    pyramid_level: 1,
                    tag_size_m: 0.1651,
                    socket: discover_styx_socket().unwrap_or_default(),
                    model_path: None,
                    labels_path: None,
                    confidence: 0.25,
                    top_k: 5,
                    accelerator: "auto".to_owned(),
                });
                return Ok(json!({ "ok": true, "graph": name, "run_id": run_id }));
            }
            return Ok(json!({ "ok": true, "graph": name }));
        }
        self.cmd_activate(inner, args)
    }

    fn cmd_patch(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let req_name = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let cur = req_name
            .and_then(|n| inner.active_runs.iter().find(|r| r.graph == n).cloned())
            .or_else(|| inner.primary_active().cloned());
        let name = req_name
            .or_else(|| cur.as_ref().map(|a| a.graph.as_str()))
            .unwrap_or(DEFAULT_GRAPH_NAME)
            .to_owned();
        let family = args
            .get("family")
            .and_then(Value::as_str)
            .or_else(|| cur.as_ref().map(|a| a.family.as_str()))
            .unwrap_or("apriltag_36h11")
            .to_owned();
        let tracked = args
            .get("tracked")
            .and_then(Value::as_bool)
            .or_else(|| cur.as_ref().map(|a| a.tracked))
            .unwrap_or(true);
        let pyramid_level = args
            .get("pyramid_level")
            .and_then(Value::as_u64)
            .map(|n| n.min(3) as u8)
            .or_else(|| cur.as_ref().map(|a| a.pyramid_level))
            .unwrap_or(1);
        let tag_size_m = args
            .get("tag_size_m")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .or_else(|| cur.as_ref().map(|a| a.tag_size_m))
            .unwrap_or(0.1651);
        let swap_eyes = args.get("swap_eyes").and_then(Value::as_bool);
        let ml = ml_params_from_args(args, cur.as_ref());
        let socket = cur
            .as_ref()
            .map(|a| a.socket.clone())
            .filter(|s| !s.is_empty())
            .or_else(discover_styx_socket)
            .ok_or_else(|| "no Styx camera socket found".to_owned())?;

        // Patching preserves other concurrent runs when more than one pipeline is active.
        let keep_others = inner.active_runs.len() > 1;
        let active = self.deploy_and_start_apriltag(
            inner,
            &name,
            &family,
            tracked,
            pyramid_level,
            tag_size_m,
            &socket,
            &ml,
            keep_others,
            swap_eyes,
        )?;
        Ok(json!({
            "ok": true,
            "graph": active.graph,
            "run_id": active.run_id,
            "family": active.family,
            "tracked": active.tracked,
            "pyramid_level": active.pyramid_level,
            "tag_size_m": active.tag_size_m,
            "model_path": active.model_path,
            "labels_path": active.labels_path,
            "confidence": active.confidence,
            "top_k": active.top_k,
            "accelerator": active.accelerator,
        }))
    }

    fn cmd_rename(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let from = args
            .get("from")
            .and_then(Value::as_str)
            .ok_or_else(|| "board.pipeline.rename requires `from`".to_owned())?;
        let to = args
            .get("to")
            .and_then(Value::as_str)
            .ok_or_else(|| "board.pipeline.rename requires `to`".to_owned())?;
        let client = self.ensure_client(inner)?;
        client
            .rename_graph(from, to)
            .map_err(|e| format!("rename_graph failed: {e}"))?;
        for active in &mut inner.active_runs {
            if active.graph == from {
                active.graph = to.to_owned();
            }
        }
        Ok(json!({ "ok": true, "from": from, "to": to }))
    }

    fn cmd_delete(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "board.pipeline.delete requires `name`".to_owned())?;
        let client = self.ensure_client(inner)?;
        client
            .delete_graph(name)
            .map_err(|e| format!("delete_graph failed: {e}"))?;
        Ok(json!({ "ok": true, "deleted": name }))
    }

    fn cmd_heatmap(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        if !inner.auto_booted && self.ensure_default_running(inner).is_ok() {
            inner.auto_booted = true;
        }
        let target_name = args
            .get("name")
            .or_else(|| args.get("graph"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let active = target_name
            .and_then(|n| inner.active_runs.iter().find(|r| r.graph == n).cloned())
            .or_else(|| inner.primary_active().cloned());
        let Some(active) = active else {
            return Ok(json!({ "active": false, "heatmap": [], "plan_explain": Value::Null }));
        };
        let client = self.ensure_client(inner)?;
        let run_info = client
            .inspect(InspectTarget::Run(active.run_id))
            .map_err(|e| format!("inspect run failed: {e}"))?;
        let telem = client
            .inspect(InspectTarget::Telemetry(active.run_id))
            .map_err(|e| format!("inspect telemetry failed: {e}"))?;

        let heatmap = match &telem {
            Inspection::Telemetry(info) => djson::heatmap(info),
            _ => Value::Array(Vec::new()),
        };
        let run_json = djson::inspection(&run_info);
        let telem_json = djson::inspection(&telem);
        Ok(json!({
            "active": true,
            "graph": active.graph,
            "run_id": active.run_id,
            "family": active.family,
            "heatmap": heatmap,
            "run": run_json,
            "telemetry": telem_json,
        }))
    }

    /// One page of the nodes a pipeline can use, after node id `after` (none: from the first). A page
    /// holds whole nodes up to [`CATALOG_PAGE_BYTES`] of JSON; `next` is the id to ask after for the
    /// next page, null on the last.
    fn cmd_catalog(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let client = match self.ensure_client(inner) {
            Ok(c) => c,
            Err(reason) => return Ok(json!({ "available": false, "reason": reason, "nodes": [] })),
        };
        let mut page = CatalogPage::default();
        let mut after = args
            .get("after")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        loop {
            let insp = client
                .inspect(InspectTarget::Nodes {
                    plugin: None,
                    prefix: None,
                    after: after.clone(),
                    limit: 64,
                })
                .map_err(|e| format!("inspect nodes failed: {e}"))?;
            let listed = djson::inspection(&insp);
            let nodes = listed.get("nodes").and_then(Value::as_array);
            let more = listed
                .get("next")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            if page.fill(nodes.map_or(&[][..], Vec::as_slice)) {
                break;
            }
            match more {
                Some(id) => after = Some(id.to_owned()),
                None => break,
            }
        }
        Ok(json!({
            "available": true,
            "count": page.nodes.len(),
            "nodes": page.nodes,
            "next": page.next,
        }))
    }

    /// The newest merged result across all running pipelines, as the `detections` topic carried it;
    /// before its first, the primary graph with no detections.
    fn cmd_detections(&self, inner: &mut Inner) -> Result<Value, String> {
        if !inner.auto_booted && self.ensure_default_running(inner).is_ok() {
            inner.auto_booted = true;
        }
        let Some(active) = inner.primary_active().cloned() else {
            return Ok(json!({
                "active": false,
                "detections": [],
                "poses": [],
                "robot_pose": Value::Null,
                "map": Value::Null,
                "depth": Value::Null,
                "ml": Value::Null,
                "runs": [],
            }));
        };
        let active_ids: Vec<RunId> = inner.active_runs.iter().map(|r| r.run_id).collect();
        let latest = self
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(latest
            .filter(|r| {
                r.get("run_id")
                    .and_then(Value::as_u64)
                    .is_some_and(|id| active_ids.contains(&id))
            })
            .unwrap_or_else(|| {
                let mut none = merged_result_json(
                    &active,
                    &inner.active_runs,
                    &json!({}),
                    None,
                    None,
                    None,
                    None,
                    &BTreeMap::new(),
                    0,
                );
                none["at_ms"] = Value::Null;
                none
            }))
    }
}

/// The most node JSON one catalog page holds: well inside a frame of an Orion session (64 KiB), which
/// a run's whole output must fit.
const CATALOG_PAGE_BYTES: usize = 32 * 1024;

/// A catalog page being filled.
#[derive(Default)]
struct CatalogPage {
    nodes: Vec<Value>,
    bytes: usize,
    /// The id of the last node taken, once the page is full and more nodes follow.
    next: Option<String>,
}

impl CatalogPage {
    /// Takes nodes in order while they fit; true once the page is full (`next` set). A page always takes
    /// its first node, however large, so paging goes on.
    fn fill(&mut self, nodes: &[Value]) -> bool {
        for node in nodes {
            let len = serde_json::to_vec(node).map_or(0, |b| b.len()) + 1;
            if !self.nodes.is_empty() && self.bytes + len > CATALOG_PAGE_BYTES {
                self.next = self
                    .nodes
                    .last()
                    .and_then(|n| n.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                return true;
            }
            self.bytes += len;
            self.nodes.push(node.clone());
        }
        false
    }
}

/// A tag result as `eidos:export.apriltag_json` writes it (its JSON text), `None` when it is not one.
fn apriltag_payload(value: TypedValue) -> Option<Value> {
    let wrapped = djson::typed(&Some(value));
    let text = wrapped.get("value")?.get("value")?.as_str()?;
    serde_json::from_str::<Value>(text).ok()
}

/// Extracts `(daedalus_type, json_value)` from any `TypedValue` produced on a custom Daedalus host
/// output port. JSON objects/arrays encoded inside a string output are parsed into structured JSON
/// so downstream Orion/PDLib consumers can read fields directly; plain strings stay strings.
fn custom_output_parts(value: TypedValue) -> Option<(String, Value)> {
    let wrapped = djson::typed(&Some(value));
    custom_output_from_typed_json(&wrapped)
}

fn custom_output_from_typed_json(wrapped: &Value) -> Option<(String, Value)> {
    let inner = wrapped.get("value")?;
    let ty = inner.get("type")?.as_str()?.to_owned();
    let val = inner.get("value")?.clone();
    let decoded = match &val {
        Value::String(s) if s.starts_with('{') || s.starts_with('[') => {
            serde_json::from_str::<Value>(s).unwrap_or(val)
        }
        _ => val,
    };
    Some((ty, decoded))
}

/// Maximum serialized byte size of a single custom port value cached in the `ports` summary map.
const MAX_CACHED_CUSTOM_PORT_BYTES: usize = 8 * 1024;
/// Maximum number of cached custom ports kept in the `ports` summary map per run.
const MAX_CACHED_CUSTOM_PORTS: usize = 32;

/// Formats a custom Daedalus host output port event for `<resource>.outputs`, updating the
/// per-run `latest_ports` snapshot so late Orion subscribers can immediately inspect all active
/// custom ports (`pipeline.ports()`) and their latest values.
fn custom_output_json(
    active: &ActivePipeline,
    port: &str,
    ty: &str,
    value: Value,
    taken_ns: u64,
    latest_ports: &mut BTreeMap<String, Value>,
) -> Value {
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let timestamp_ns = value
        .get("timestamp_ns")
        .and_then(Value::as_u64)
        .unwrap_or(taken_ns);
    let entry_size = serde_json::to_vec(&value).map_or(usize::MAX, |b| b.len());
    if entry_size <= MAX_CACHED_CUSTOM_PORT_BYTES
        && (latest_ports.contains_key(port) || latest_ports.len() < MAX_CACHED_CUSTOM_PORTS)
    {
        latest_ports.insert(
            port.to_owned(),
            json!({
                "type": ty,
                "value": value,
                "timestamp_ns": timestamp_ns,
                "at_ms": at_ms,
            }),
        );
    }
    let ports: serde_json::Map<String, Value> = latest_ports
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    json!({
        "graph": active.graph,
        "run_id": active.run_id,
        "port": port,
        "type": ty,
        "value": value,
        "timestamp_ns": timestamp_ns,
        "at_ms": at_ms,
        "ports": Value::Object(ports),
    })
}

/// Builds a compact ~400 B pipeline summary from a merged pipeline result for 60 Hz `board_fast`,
/// omitting heavy `depth` (30k-pt grid) and `map` (3D cloud) payloads that stream on `detections:`.
/// Whether a result holds a target: a tag, or what a model found.
fn sees_target(result: &Value) -> bool {
    let any = |v: &Value| v.as_array().is_some_and(|all| !all.is_empty());
    any(&result["detections"]) || any(&result["ml"]["detections"])
}

fn pipeline_summary_from(full: &Value) -> Value {
    let Some(obj) = full.as_object() else {
        return Value::Null;
    };
    let mut out = serde_json::Map::with_capacity(14);
    for key in [
        "active",
        "graph",
        "run_id",
        "camera",
        "apriltag_camera",
        "family",
        "tracked",
        "sequence",
        "timestamp_ns",
        "frame_width",
        "frame_height",
        "rate_hz",
        "at_ms",
        "robot_pose",
        "runs",
    ] {
        if let Some(v) = obj.get(key) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    if let Some(dets) = obj.get("detections").and_then(Value::as_array) {
        out.insert("detection_count".to_owned(), json!(dets.len()));
    }
    Value::Object(out)
}

/// Unified merged result across all concurrently active pipelines, carrying `apriltag`/`poses`/
/// `robot_pose`, `map`, `depth`, `ml`, and per-run `runs[]` status + FPS.
#[allow(clippy::too_many_arguments)]
fn merged_result_json(
    trigger: &ActivePipeline,
    active_runs: &[ActivePipeline],
    base_payload: &Value,
    apriltag_run: Option<&ActivePipeline>,
    map: Option<&Value>,
    depth: Option<&Value>,
    ml: Option<&Value>,
    rates: &BTreeMap<RunId, f64>,
    taken_ns: u64,
) -> Value {
    let field = |name: &str| base_payload.get(name).filter(|v| !v.is_null()).cloned();
    let timestamp_ns = field("timestamp_ns")
        .and_then(|v| v.as_u64())
        .or_else(|| (taken_ns > 0).then_some(taken_ns));
    let rate_hz = rates.get(&trigger.run_id).copied();
    let robot_pose = field("robot_pose").or_else(|| {
        map.and_then(|m| m.get("pose"))
            .filter(|v| !v.is_null())
            .cloned()
    });
    let apriltag_camera = apriltag_run.map(|r| crate::calibration::stream_of(&r.socket));
    let runs_json: Vec<Value> = active_runs
        .iter()
        .map(|r| {
            json!({
                "graph": r.graph,
                "run_id": r.run_id,
                "camera": crate::calibration::stream_of(&r.socket),
                "rate_hz": rates.get(&r.run_id).copied(),
                "model_path": r.model_path,
                "accelerator": r.accelerator,
            })
        })
        .collect();
    json!({
        "active": true,
        "graph": trigger.graph,
        "run_id": trigger.run_id,
        "camera": crate::calibration::stream_of(&trigger.socket),
        "apriltag_camera": apriltag_camera,
        "family": trigger.family,
        "tracked": trigger.tracked,
        "sequence": field("sequence"),
        "timestamp_ns": timestamp_ns,
        "frame_width": field("frame_width"),
        "frame_height": field("frame_height"),
        "rate_hz": rate_hz,
        "at_ms": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
        "detections": field("detections").unwrap_or_else(|| json!([])),
        "poses": field("poses").unwrap_or_else(|| json!([])),
        "robot_pose": robot_pose,
        "map": map.cloned(),
        "depth": depth.cloned(),
        "ml": ml.cloned(),
        "runs": runs_json,
    })
}

fn discover_styx_socket() -> Option<String> {
    let entries = fs::read_dir(STYX_CAMERA_DIR).ok()?;
    let mut isp1 = Vec::new();
    let mut isp0 = Vec::new();
    let mut other = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".sock") {
            continue;
        }
        let full = path.to_string_lossy().into_owned();
        if name.ends_with(".isp1.sock") {
            isp1.push(full);
        } else if name.ends_with(".isp0.sock") {
            isp0.push(full);
        } else {
            other.push(full);
        }
    }
    isp1.sort();
    isp0.sort();
    other.sort();
    // Prefer isp1 (640x400 fast preview/tracking stream) or isp0 (full native) over raw.
    isp1.into_iter()
        .next()
        .or_else(|| isp0.into_iter().next())
        .or_else(|| other.into_iter().next())
}

fn normalize_family(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "36h11" | "tag36h11" | "apriltag36h11" | "apriltag_36h11" => "apriltag_36h11".to_owned(),
        "16h5" | "tag16h5" | "apriltag16h5" | "apriltag_16h5" => "apriltag_16h5".to_owned(),
        "25h9" | "tag25h9" | "apriltag25h9" | "apriltag_25h9" => "apriltag_25h9".to_owned(),
        "36h10" | "tag36h10" | "apriltag36h10" | "apriltag_36h10" => "apriltag_36h10".to_owned(),
        "4x4_50" | "aruco4x4" | "aruco_4x4_50" => "aruco_4x4_50".to_owned(),
        "5x5_50" | "aruco5x5" | "aruco_5x5_50" => "aruco_5x5_50".to_owned(),
        "6x6_50" | "aruco6x6" | "aruco_6x6_50" => "aruco_6x6_50".to_owned(),
        other => other.to_owned(),
    }
}

/// The tag detector's camera for `socket`: the newest calibration saved for its stream
/// (calibration.rs), else the nominal one.
fn camera_lit(calibrations: &std::path::Path, socket: &str) -> Lit {
    crate::calibration::newest(calibrations, &crate::calibration::stream_of(socket))
        .and_then(|saved| crate::calibration::calibration_lit(&saved))
        .unwrap_or_else(|| default_camera_lit(socket))
}

fn is_usb_or_v4l2_socket(socket: &str) -> bool {
    let base = socket.rsplit('/').next().unwrap_or(socket);
    base.starts_with("usb") || base.starts_with("v4l2")
}

pub(crate) fn default_camera_lit(socket: &str) -> Lit {
    // Nominal intrinsics (width=0, height=0 accepts any resolution).
    // For USB/V4L2 stereo cameras (e.g. side-by-side UVC stereo after split_sbs), set cx=cy=0.0
    // so eidos:export.depth_json centers the optical axis dynamically on the per-eye resolution.
    // For Raze CSI OV9782 streams, scale for 640x400 (isp1) vs 1280x800 (isp0).
    let (fx, fy, cx, cy) = if is_usb_or_v4l2_socket(socket) {
        (300.0, 300.0, 0.0, 0.0)
    } else if socket.ends_with(".isp1.sock") {
        (580.0, 580.0, 320.0, 200.0)
    } else {
        (1160.0, 1160.0, 640.0, 400.0)
    };
    Lit::Struct(vec![
        LitField {
            name: "fx".to_owned(),
            value: Lit::Float(fx),
        },
        LitField {
            name: "fy".to_owned(),
            value: Lit::Float(fy),
        },
        LitField {
            name: "cx".to_owned(),
            value: Lit::Float(cx),
        },
        LitField {
            name: "cy".to_owned(),
            value: Lit::Float(cy),
        },
        LitField {
            name: "width".to_owned(),
            value: Lit::Int(0),
        },
        LitField {
            name: "height".to_owned(),
            value: Lit::Int(0),
        },
    ])
}

/// Default 2026 FRC REBUILT (Welded) AprilTag `tag36h11` (6.5 in / `0.1651 m`) field layout
/// `(id, x, y, z, roll_deg, pitch_deg, yaw_deg)` in WPILib Blue-origin field coordinates
/// (`+X` field length `16.541 m`, `+Y` field width `8.069 m`, `+Z` up, metres).
///
/// Source: official `wpilibsuite/allwpilib` `v2026.2.1`
/// `apriltag/src/main/native/resources/edu/wpi/first/apriltag/2026-rebuilt-welded.json` (32 tags).
const DEFAULT_FIELD_TAGS: &[(u32, f64, f64, f64, f64, f64, f64)] = &[
    (1, 11.877980, 7.424776, 0.889000, 0.0, 0.0, 180.0),
    (2, 11.915419, 4.638040, 1.123950, 0.0, 0.0, 90.0),
    (3, 11.311865, 4.390238, 1.123950, 0.0, 0.0, 180.0),
    (4, 11.311865, 4.034638, 1.123950, 0.0, 0.0, 180.0),
    (5, 11.915419, 3.431235, 1.123950, 0.0, 0.0, -90.0),
    (6, 11.877980, 0.644500, 0.889000, 0.0, 0.0, 180.0),
    (7, 11.952884, 0.644500, 0.889000, 0.0, 0.0, 0.0),
    (8, 12.271019, 3.431235, 1.123950, 0.0, 0.0, -90.0),
    (9, 12.519177, 3.679038, 1.123950, 0.0, 0.0, 0.0),
    (10, 12.519177, 4.034638, 1.123950, 0.0, 0.0, 0.0),
    (11, 12.271019, 4.638040, 1.123950, 0.0, 0.0, 90.0),
    (12, 11.952884, 7.424776, 0.889000, 0.0, 0.0, 0.0),
    (13, 16.533317, 7.403313, 0.552450, 0.0, 0.0, 180.0),
    (14, 16.533317, 6.971513, 0.552450, 0.0, 0.0, 180.0),
    (15, 16.532962, 4.323563, 0.552450, 0.0, 0.0, 180.0),
    (16, 16.532962, 3.891763, 0.552450, 0.0, 0.0, 180.0),
    (17, 4.663084, 0.644500, 0.889000, 0.0, 0.0, 0.0),
    (18, 4.625619, 3.431235, 1.123950, 0.0, 0.0, -90.0),
    (19, 5.229174, 3.679038, 1.123950, 0.0, 0.0, 0.0),
    (20, 5.229174, 4.034638, 1.123950, 0.0, 0.0, 0.0),
    (21, 4.625619, 4.638040, 1.123950, 0.0, 0.0, 90.0),
    (22, 4.663084, 7.424776, 0.889000, 0.0, 0.0, 0.0),
    (23, 4.588180, 7.424776, 0.889000, 0.0, 0.0, 180.0),
    (24, 4.270019, 4.638040, 1.123950, 0.0, 0.0, 90.0),
    (25, 4.021861, 4.390238, 1.123950, 0.0, 0.0, 180.0),
    (26, 4.021861, 4.034638, 1.123950, 0.0, 0.0, 180.0),
    (27, 4.270019, 3.431235, 1.123950, 0.0, 0.0, -90.0),
    (28, 4.588180, 0.644500, 0.889000, 0.0, 0.0, 180.0),
    (29, 0.007747, 0.665963, 0.552450, 0.0, 0.0, 0.0),
    (30, 0.007747, 1.097763, 0.552450, 0.0, 0.0, 0.0),
    (31, 0.008077, 3.745713, 0.552450, 0.0, 0.0, 0.0),
    (32, 0.008077, 4.177513, 0.552450, 0.0, 0.0, 0.0),
];

/// Converts a WPILib tag pose `(roll, pitch, yaw)` in degrees (`+X` out of marker face, `+Y` left
/// from behind marker = right facing marker, `+Z` up) into the unit quaternion `[w, x, y, z]` of
/// `reference_from_tag` in Eidos's marker frame (`+x` right on face, `+y` down on face, `+z` into
/// marker).
pub(crate) fn wpilib_tag_to_eidos_quat(roll_deg: f64, pitch_deg: f64, yaw_deg: f64) -> [f64; 4] {
    let (sr, cr) = roll_deg.to_radians().sin_cos();
    let (sp, cp) = pitch_deg.to_radians().sin_cos();
    let (sy, cy) = yaw_deg.to_radians().sin_cos();
    // R_field_wpilib = Rz(yaw) * Ry(pitch) * Rx(roll)
    let r = [
        [cy * cp, cy * sp * sr - sy * cr, cy * sp * cr + sy * sr],
        [sy * cp, sy * sp * sr + cy * cr, sy * sp * cr - cy * sr],
        [-sp, cp * sr, cp * cr],
    ];
    // R_wpilib_from_eidos_tag: col0 = +Y_w, col1 = -Z_w, col2 = -X_w
    let m = [
        [r[0][1], -r[0][2], -r[0][0]],
        [r[1][1], -r[1][2], -r[1][0]],
        [r[2][1], -r[2][2], -r[2][0]],
    ];
    rot3_to_quat_wxyz(m)
}

fn rot3_to_quat_wxyz(m: [[f64; 3]; 3]) -> [f64; 4] {
    let tr = m[0][0] + m[1][1] + m[2][2];
    let (w, x, y, z) = if tr > 0.0 {
        let s = (tr + 1.0).sqrt() * 2.0;
        (
            0.25 * s,
            (m[2][1] - m[1][2]) / s,
            (m[0][2] - m[2][0]) / s,
            (m[1][0] - m[0][1]) / s,
        )
    } else if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
        let s = (1.0 + m[0][0] - m[1][1] - m[2][2]).sqrt() * 2.0;
        (
            (m[2][1] - m[1][2]) / s,
            0.25 * s,
            (m[0][1] + m[1][0]) / s,
            (m[0][2] + m[2][0]) / s,
        )
    } else if m[1][1] > m[2][2] {
        let s = (1.0 + m[1][1] - m[0][0] - m[2][2]).sqrt() * 2.0;
        (
            (m[0][2] - m[2][0]) / s,
            (m[0][1] + m[1][0]) / s,
            0.25 * s,
            (m[1][2] + m[2][1]) / s,
        )
    } else {
        let s = (1.0 + m[2][2] - m[0][0] - m[1][1]).sqrt() * 2.0;
        (
            (m[1][0] - m[0][1]) / s,
            (m[0][2] + m[2][0]) / s,
            (m[1][2] + m[2][1]) / s,
            0.25 * s,
        )
    };
    let n = (w * w + x * x + y * y + z * z).sqrt().max(1e-12);
    [w / n, x / n, y / n, z / n]
}

/// Default `CameraExtrinsics` placing the camera at the robot origin facing `+X` (FLU): maps
/// camera optical (`x` right, `y` down, `z` forward) into robot FLU (`x` forward, `y` left, `z` up)
/// so `eidos:aruco.multi_tag_pose` outputs `reference_from_rig` in WPILib FLU coordinates even
/// before a custom `camera.mount.set` transform is configured.
fn default_flu_extrinsics_lit() -> Lit {
    Lit::Struct(vec![LitField {
        name: "rig_from_camera".to_owned(),
        value: Lit::Struct(vec![
            LitField {
                name: "translation".to_owned(),
                value: Lit::Struct(vec![
                    LitField {
                        name: "x".to_owned(),
                        value: Lit::Float(0.0),
                    },
                    LitField {
                        name: "y".to_owned(),
                        value: Lit::Float(0.0),
                    },
                    LitField {
                        name: "z".to_owned(),
                        value: Lit::Float(0.0),
                    },
                ]),
            },
            LitField {
                name: "rotation".to_owned(),
                value: Lit::Struct(vec![
                    LitField {
                        name: "w".to_owned(),
                        value: Lit::Float(0.5),
                    },
                    LitField {
                        name: "x".to_owned(),
                        value: Lit::Float(-0.5),
                    },
                    LitField {
                        name: "y".to_owned(),
                        value: Lit::Float(0.5),
                    },
                    LitField {
                        name: "z".to_owned(),
                        value: Lit::Float(-0.5),
                    },
                ]),
            },
        ]),
    }])
}

fn default_known_tags_lit(tag_size_m: f64) -> Lit {
    Lit::List(
        DEFAULT_FIELD_TAGS
            .iter()
            .map(|&(id, x, y, z, roll, pitch, yaw)| {
                let [qw, qx, qy, qz] = wpilib_tag_to_eidos_quat(roll, pitch, yaw);
                Lit::Struct(vec![
                    LitField {
                        name: "id".to_owned(),
                        value: Lit::Int(i64::from(id)),
                    },
                    LitField {
                        name: "side".to_owned(),
                        value: Lit::Float(tag_size_m),
                    },
                    LitField {
                        name: "reference_from_tag".to_owned(),
                        value: Lit::Struct(vec![
                            LitField {
                                name: "translation".to_owned(),
                                value: Lit::Struct(vec![
                                    LitField {
                                        name: "x".to_owned(),
                                        value: Lit::Float(x),
                                    },
                                    LitField {
                                        name: "y".to_owned(),
                                        value: Lit::Float(y),
                                    },
                                    LitField {
                                        name: "z".to_owned(),
                                        value: Lit::Float(z),
                                    },
                                ]),
                            },
                            LitField {
                                name: "rotation".to_owned(),
                                value: Lit::Struct(vec![
                                    LitField {
                                        name: "w".to_owned(),
                                        value: Lit::Float(qw),
                                    },
                                    LitField {
                                        name: "x".to_owned(),
                                        value: Lit::Float(qx),
                                    },
                                    LitField {
                                        name: "y".to_owned(),
                                        value: Lit::Float(qy),
                                    },
                                    LitField {
                                        name: "z".to_owned(),
                                        value: Lit::Float(qz),
                                    },
                                ]),
                            },
                        ]),
                    },
                    LitField {
                        name: "placement_covariance".to_owned(),
                        value: Lit::Unit,
                    },
                    LitField {
                        name: "placement_sigma_m".to_owned(),
                        value: Lit::Unit,
                    },
                    LitField {
                        name: "placement_sigma_rad".to_owned(),
                        value: Lit::Unit,
                    },
                ])
            })
            .collect(),
    )
}

const LEMNOS_DAEMON_SOCKET: &str = "/run/lemnos/lemnosd.sock";

fn host_has_plugin(client: &Client, plugin_name: &str) -> bool {
    let Ok(insp) = client.inspect(InspectTarget::Host) else {
        return false;
    };
    let host_json = djson::inspection(&insp);
    host_json
        .get("plugins")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|p| p.as_str() == Some(plugin_name)))
}

fn lemnos_sensor_nodes() -> (NodeDoc, NodeDoc, NodeDoc) {
    let mut imu = NodeDoc::new("lemnos.imu");
    imu.label = Some("IMU Sensor".to_owned());
    imu.consts.insert(
        "socket".to_owned(),
        Lit::Str(LEMNOS_DAEMON_SOCKET.to_owned()),
    );
    imu.consts
        .insert("device".to_owned(), Lit::Str("imu".to_owned()));

    let mut orientation = NodeDoc::new("lemnos.orientation");
    orientation.label = Some("IMU Orientation".to_owned());
    orientation.consts.insert(
        "socket".to_owned(),
        Lit::Str(LEMNOS_DAEMON_SOCKET.to_owned()),
    );
    orientation
        .consts
        .insert("device".to_owned(), Lit::Str("orientation".to_owned()));

    let mut fuse = NodeDoc::new("eidos:localization.imu_fuse");
    fuse.label = Some("IMU Pose Fusion".to_owned());
    (imu, orientation, fuse)
}

#[allow(dead_code)]
pub fn build_apriltag_graph_json(
    socket: &str,
    family: &str,
    tracked: bool,
    pyramid_level: u8,
    tag_size_m: f64,
    camera: Lit,
    extrinsics: Option<Lit>,
) -> Result<String, String> {
    build_apriltag_graph_json_with_sensors(
        socket,
        family,
        tracked,
        pyramid_level,
        tag_size_m,
        camera,
        extrinsics,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_apriltag_graph_json_with_sensors(
    socket: &str,
    family: &str,
    tracked: bool,
    pyramid_level: u8,
    tag_size_m: f64,
    camera: Lit,
    extrinsics: Option<Lit>,
    fuse_sensors: bool,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("apriltag_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

    let mut detector = NodeDoc::new("eidos:detectors.apriltag_pose");
    detector.label = Some("AprilTag Pose".to_owned());
    detector
        .consts
        .insert("family".to_owned(), Lit::Str(family.to_owned()));
    detector
        .consts
        .insert("tracked".to_owned(), Lit::Bool(tracked));
    detector.consts.insert(
        "pyramid_level".to_owned(),
        Lit::Int(i64::from(pyramid_level)),
    );
    detector.consts.insert("threads".to_owned(), Lit::Int(2));
    detector
        .consts
        .insert("tag_size_m".to_owned(), Lit::Float(tag_size_m));
    detector
        .consts
        .insert("draw_overlay".to_owned(), Lit::Bool(false));
    detector.consts.insert("camera".to_owned(), camera.clone());
    // Where the camera sits on the robot (camera.mount.set): the pose gains the robot's frame.
    if let Some(ref ext) = extrinsics {
        detector.consts.insert("extrinsics".to_owned(), ext.clone());
    }

    // Real on-board multi-tag field localization solver (eidos:aruco.multi_tag_pose):
    // consumes subpixel detections directly from AprilTag Pose + known field tag map + camera
    // calibration + rig extrinsics, emitting the solved 6-DOF robot pose in WPILib field frame.
    let mut localizer = NodeDoc::new("eidos:aruco.multi_tag_pose");
    localizer.label = Some("Multi-Tag Localization".to_owned());
    localizer
        .consts
        .insert("known_tags".to_owned(), default_known_tags_lit(tag_size_m));
    localizer.consts.insert("camera".to_owned(), camera);
    localizer.consts.insert(
        "extrinsics".to_owned(),
        extrinsics.unwrap_or_else(default_flu_extrinsics_lit),
    );

    let mut exporter = NodeDoc::new("eidos:export.apriltag_json");
    exporter.label = Some("AprilTag JSON".to_owned());

    let edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
        from: PortRefDoc {
            node: from_node,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to_node,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    };

    let (nodes, edges) = if fuse_sensors {
        let (imu, orientation, fuse) = lemnos_sensor_nodes();
        // 0: host, 1: source, 2: detector, 3: localizer, 4: imu, 5: orientation, 6: fuse, 7: exporter
        let nodes = vec![
            host,
            source,
            detector,
            localizer,
            imu,
            orientation,
            fuse,
            exporter,
        ];
        let edges = vec![
            edge(1, "frame", 2, "frame"),
            edge(2, "detections", 3, "detections"),
            // The field solve takes the detector's refined corners, as its per-tag poses do; `detections` alone holds
            // them at the detector's pyramid level (up to a pixel off at level 1).
            edge(2, "refined_corners", 3, "refined_corners"),
            edge(3, "camera_pose", 6, "camera_pose"),
            edge(4, "sample", 6, "imu"),
            edge(5, "sample", 6, "orientation"),
            edge(2, "detections", 7, "detections"),
            edge(2, "poses", 7, "poses"),
            edge(6, "fused_pose", 7, "camera_pose"),
            edge(6, "status", 7, "fusion_status"),
            edge(7, "json", 0, "apriltag_json"),
        ];
        (nodes, edges)
    } else {
        let nodes = vec![host, source, detector, localizer, exporter];
        let edges = vec![
            edge(1, "frame", 2, "frame"),
            edge(2, "detections", 3, "detections"),
            edge(2, "refined_corners", 3, "refined_corners"),
            edge(2, "detections", 4, "detections"),
            edge(2, "poses", 4, "poses"),
            edge(3, "camera_pose", 4, "camera_pose"),
            edge(4, "json", 0, "apriltag_json"),
        ];
        (nodes, edges)
    };

    let body = GraphBody {
        nodes,
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize apriltag graph: {e}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StereoSourceMode {
    Dual { left: String, right: String },
    SideBySide { socket: String },
}

fn list_styx_camera_sockets() -> Vec<String> {
    let Ok(entries) = fs::read_dir(STYX_CAMERA_DIR) else {
        return Vec::new();
    };
    let mut paths: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?;
            if name.ends_with(".sock") {
                Some(path.to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect();
    paths.sort();
    paths
}

/// Prefers a hot-plugged USB/V4L2 stereo camera socket when activating stereo presets without an
/// explicit `socket` argument, unless two native CSI `.isp1.sock` / `.isp0.sock` cameras are paired.
fn discover_preferred_stereo_socket() -> Option<String> {
    let sockets = list_styx_camera_sockets();
    preferred_stereo_socket_from_paths(&sockets)
}

fn preferred_stereo_socket_from_paths(sockets: &[String]) -> Option<String> {
    let mut isp1: Vec<&String> = sockets
        .iter()
        .filter(|s| s.ends_with(".isp1.sock"))
        .collect();
    isp1.sort();
    if isp1.len() >= 2 {
        return Some(isp1[0].clone());
    }
    let mut isp0: Vec<&String> = sockets
        .iter()
        .filter(|s| s.ends_with(".isp0.sock"))
        .collect();
    isp0.sort();
    if isp0.len() >= 2 {
        return Some(isp0[0].clone());
    }
    let mut usb: Vec<&String> = sockets
        .iter()
        .filter(|s| is_usb_or_v4l2_socket(s))
        .collect();
    usb.sort();
    usb.into_iter().next().cloned()
}

/// Resolves whether a stereo preset should run dual-camera (`styx.stereo_source`) or single-camera
/// side-by-side stereo (`styx.source -> eidos:stereo.split_sbs`).
fn discover_stereo_source(primary: &str) -> StereoSourceMode {
    let sockets = list_styx_camera_sockets();
    select_stereo_source_from_paths(primary, &sockets)
}

fn select_stereo_source_from_paths(primary: &str, sockets: &[String]) -> StereoSourceMode {
    // Explicit USB/V4L2 cameras are treated as single-socket side-by-side stereo (e.g. UVC stereo).
    if is_usb_or_v4l2_socket(primary) {
        return StereoSourceMode::SideBySide {
            socket: primary.to_owned(),
        };
    }
    let mut isp1: Vec<&String> = sockets
        .iter()
        .filter(|s| s.ends_with(".isp1.sock"))
        .collect();
    isp1.sort();
    if isp1.len() >= 2 {
        return StereoSourceMode::Dual {
            left: isp1[0].clone(),
            right: isp1[1].clone(),
        };
    }
    let mut isp0: Vec<&String> = sockets
        .iter()
        .filter(|s| s.ends_with(".isp0.sock"))
        .collect();
    isp0.sort();
    if isp0.len() >= 2 {
        return StereoSourceMode::Dual {
            left: isp0[0].clone(),
            right: isp0[1].clone(),
        };
    }
    // Single CSI + USB stereo camera: never pair raw CSI Bayer with a USB camera; use SBS on the
    // requested socket (or USB stereo camera).
    StereoSourceMode::SideBySide {
        socket: primary.to_owned(),
    }
}

/// Live 3D SLAM + dense depth + multi-tag localization graph (`mapping-3d-live`):
/// `styx.source -> eidos:detectors.apriltag_pose -> eidos:aruco.multi_tag_pose -> apriltag_json`
/// plus `eidos:mapping.live_map -> eidos:export.map_json -> map_json`
/// and `eidos:dense.map -> eidos:export.depth_json -> depth_json`.
#[allow(dead_code)]
pub fn build_mapping_3d_graph_json(
    socket: &str,
    family: &str,
    tracked: bool,
    pyramid_level: u8,
    tag_size_m: f64,
    camera: Lit,
    extrinsics: Option<Lit>,
) -> Result<String, String> {
    build_mapping_3d_graph_json_with_sensors(
        socket,
        family,
        tracked,
        pyramid_level,
        tag_size_m,
        camera,
        extrinsics,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_mapping_3d_graph_json_with_sensors(
    socket: &str,
    family: &str,
    tracked: bool,
    pyramid_level: u8,
    tag_size_m: f64,
    camera: Lit,
    extrinsics: Option<Lit>,
    fuse_sensors: bool,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("apriltag_json".to_owned(), "string".to_owned());
    host.port_types
        .insert("map_json".to_owned(), "string".to_owned());
    host.port_types
        .insert("depth_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

    let mut detector = NodeDoc::new("eidos:detectors.apriltag_pose");
    detector.label = Some("AprilTag Pose".to_owned());
    detector
        .consts
        .insert("family".to_owned(), Lit::Str(family.to_owned()));
    detector
        .consts
        .insert("tracked".to_owned(), Lit::Bool(tracked));
    detector.consts.insert(
        "pyramid_level".to_owned(),
        Lit::Int(i64::from(pyramid_level)),
    );
    detector.consts.insert("threads".to_owned(), Lit::Int(2));
    detector
        .consts
        .insert("tag_size_m".to_owned(), Lit::Float(tag_size_m));
    detector
        .consts
        .insert("draw_overlay".to_owned(), Lit::Bool(false));
    detector.consts.insert("camera".to_owned(), camera.clone());
    if let Some(ref ext) = extrinsics {
        detector.consts.insert("extrinsics".to_owned(), ext.clone());
    }

    let known_tags = default_known_tags_lit(tag_size_m);
    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut localizer = NodeDoc::new("eidos:aruco.multi_tag_pose");
    localizer.label = Some("Multi-Tag Localization".to_owned());
    localizer
        .consts
        .insert("known_tags".to_owned(), known_tags.clone());
    localizer.consts.insert("camera".to_owned(), camera.clone());
    localizer
        .consts
        .insert("extrinsics".to_owned(), rig_ext.clone());

    let mut mapper = NodeDoc::new("eidos:mapping.live_map");
    mapper.label = Some("Live 3D Mapper".to_owned());
    mapper
        .consts
        .insert("calibration".to_owned(), camera.clone());
    mapper.consts.insert("extrinsics".to_owned(), rig_ext);
    mapper.consts.insert("layout".to_owned(), known_tags);

    let mut dense = NodeDoc::new("eidos:dense.map");
    dense.label = Some("Dense Depth Map".to_owned());
    dense
        .consts
        .insert("calibration".to_owned(), camera.clone());

    let mut tag_export = NodeDoc::new("eidos:export.apriltag_json");
    tag_export.label = Some("AprilTag JSON".to_owned());

    let mut map_export = NodeDoc::new("eidos:export.map_json");
    map_export.label = Some("3D Map JSON".to_owned());

    let mut depth_export = NodeDoc::new("eidos:export.depth_json");
    depth_export.label = Some("Depth Cloud JSON".to_owned());
    depth_export.consts.insert("camera".to_owned(), camera);

    // Base node indices:
    // 0: host, 1: source, 2: detector, 3: localizer, 4: mapper, 5: dense,
    // 6: tag_export, 7: map_export, 8: depth_export
    // With fuse_sensors: 9: imu, 10: orientation, 11: fuse
    let edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
        from: PortRefDoc {
            node: from_node,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to_node,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    };

    let mut nodes = vec![
        host,
        source,
        detector,
        localizer,
        mapper,
        dense,
        tag_export,
        map_export,
        depth_export,
    ];
    let mut edges = vec![
        edge(1, "frame", 2, "frame"),
        edge(1, "frame", 4, "frame"),
        edge(1, "frame", 5, "frame"),
        edge(2, "detections", 3, "detections"),
        edge(2, "refined_corners", 3, "refined_corners"),
        edge(2, "detections", 4, "detections"),
        edge(2, "refined_corners", 4, "refined_corners"),
        edge(2, "detections", 6, "detections"),
        edge(2, "poses", 6, "poses"),
        edge(4, "pose", 5, "pose"),
        edge(4, "pose", 7, "pose"),
        edge(4, "snapshot", 7, "snapshot"),
        edge(4, "delta", 7, "delta"),
        edge(4, "pose", 8, "pose"),
        edge(5, "depth", 8, "depth"),
        edge(6, "json", 0, "apriltag_json"),
        edge(7, "json", 0, "map_json"),
        edge(8, "json", 0, "depth_json"),
    ];
    if fuse_sensors {
        let (imu, orientation, fuse) = lemnos_sensor_nodes();
        nodes.push(imu);
        nodes.push(orientation);
        nodes.push(fuse);
        edges.push(edge(3, "camera_pose", 11, "camera_pose"));
        edges.push(edge(9, "sample", 11, "imu"));
        edges.push(edge(10, "sample", 11, "orientation"));
        edges.push(edge(11, "fused_pose", 6, "camera_pose"));
        edges.push(edge(11, "status", 6, "fusion_status"));
    } else {
        edges.push(edge(3, "camera_pose", 6, "camera_pose"));
    }

    let body = GraphBody {
        nodes,
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize mapping-3d graph: {e}"))
}

/// Single-camera monocular keyframe depth & 3D SLAM graph (`mono-depth-live`):
/// `styx.source -> eidos:mapping.live_map -> eidos:dense.map -> eidos:export.depth_json`
/// plus `eidos:export.map_json -> host:map_json` (no stereo pair required; sweeps depth over keyframes).
/// Feature-only: no tag detector and no field layout, so the map is in the camera's starting frame.
pub fn build_mono_depth_graph_json(
    socket: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("map_json".to_owned(), "string".to_owned());
    host.port_types
        .insert("depth_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut mapper = NodeDoc::new("eidos:mapping.live_map");
    mapper.label = Some("Live 3D Mapper".to_owned());
    mapper
        .consts
        .insert("calibration".to_owned(), camera.clone());
    mapper.consts.insert("extrinsics".to_owned(), rig_ext);

    let mut dense = NodeDoc::new("eidos:dense.map");
    dense.label = Some("Monocular Keyframe Depth".to_owned());
    dense
        .consts
        .insert("calibration".to_owned(), camera.clone());

    let mut map_export = NodeDoc::new("eidos:export.map_json");
    map_export.label = Some("3D Map JSON".to_owned());

    let mut depth_export = NodeDoc::new("eidos:export.depth_json");
    depth_export.label = Some("Depth Cloud JSON".to_owned());
    depth_export.consts.insert("camera".to_owned(), camera);

    let edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
        from: PortRefDoc {
            node: from_node,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to_node,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    };

    // 0: host, 1: source, 2: mapper, 3: dense, 4: map_export, 5: depth_export
    let edges = vec![
        edge(1, "frame", 2, "frame"),
        edge(1, "frame", 3, "frame"),
        edge(2, "pose", 3, "pose"),
        edge(2, "pose", 4, "pose"),
        edge(2, "snapshot", 4, "snapshot"),
        edge(2, "delta", 4, "delta"),
        edge(2, "pose", 5, "pose"),
        edge(3, "depth", 5, "depth"),
        edge(4, "json", 0, "map_json"),
        edge(5, "json", 0, "depth_json"),
    ];

    let body = GraphBody {
        nodes: vec![host, source, mapper, dense, map_export, depth_export],
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize mono-depth graph: {e}"))
}

/// Dual-camera timestamp-paired stereo vision & depth graph (`stereo-depth-live`):
/// `styx.stereo_source -> eidos:depth.stereo -> eidos:export.depth_json -> host:depth_json`.
pub fn build_stereo_depth_graph_json(
    left_socket: &str,
    right_socket: &str,
    camera: Lit,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("depth_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.stereo_source");
    source.label = Some("Stereo Camera Input".to_owned());
    source
        .consts
        .insert("left_socket".to_owned(), Lit::Str(left_socket.to_owned()));
    source
        .consts
        .insert("right_socket".to_owned(), Lit::Str(right_socket.to_owned()));
    source
        .consts
        .insert("max_skew_ns".to_owned(), Lit::Int(4_000_000));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

    let mut stereo = NodeDoc::new("eidos:depth.stereo");
    stereo.label = Some("Stereo Depth (SGBM)".to_owned());
    stereo.consts.insert("camera".to_owned(), camera.clone());
    stereo
        .consts
        .insert("algorithm".to_owned(), Lit::Str("sgbm".to_owned()));
    stereo
        .consts
        .insert("num_disparities".to_owned(), Lit::Int(64));
    stereo
        .consts
        .insert("baseline_m".to_owned(), Lit::Float(0.06));

    let mut depth_export = NodeDoc::new("eidos:export.depth_json");
    depth_export.label = Some("Depth Cloud JSON".to_owned());
    depth_export.consts.insert("camera".to_owned(), camera);
    depth_export
        .consts
        .insert("world_frame".to_owned(), Lit::Bool(false));

    let edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
        from: PortRefDoc {
            node: from_node,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to_node,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    };

    let edges = vec![
        edge(1, "left", 2, "left"),
        edge(1, "right", 2, "right"),
        edge(2, "depth", 3, "depth"),
        edge(3, "json", 0, "depth_json"),
    ];

    let body = GraphBody {
        nodes: vec![host, source, stereo, depth_export],
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize stereo-depth graph: {e}"))
}

/// Single-camera side-by-side stereo depth graph (`stereo-depth-live` on USB UVC SBS cameras):
/// `styx.source -> eidos:stereo.split_sbs -> eidos:depth.stereo -> eidos:export.depth_json -> host:depth_json`.
pub fn build_stereo_depth_sbs_graph_json(
    socket: &str,
    camera: Lit,
    downscale: i64,
    swap_eyes: bool,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("depth_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Stereo SBS Camera".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

    let mut split = NodeDoc::new("eidos:stereo.split_sbs");
    split.label = Some("Split Side-by-Side".to_owned());
    split
        .consts
        .insert("swap_eyes".to_owned(), Lit::Bool(swap_eyes));
    split
        .consts
        .insert("downscale".to_owned(), Lit::Int(downscale.clamp(1, 4)));

    let mut stereo = NodeDoc::new("eidos:depth.stereo");
    stereo.label = Some("Stereo Depth (SGBM)".to_owned());
    stereo.consts.insert("camera".to_owned(), camera.clone());
    stereo
        .consts
        .insert("algorithm".to_owned(), Lit::Str("sgbm".to_owned()));
    stereo
        .consts
        .insert("num_disparities".to_owned(), Lit::Int(64));
    stereo
        .consts
        .insert("baseline_m".to_owned(), Lit::Float(0.06));

    let mut depth_export = NodeDoc::new("eidos:export.depth_json");
    depth_export.label = Some("Depth Cloud JSON".to_owned());
    depth_export.consts.insert("camera".to_owned(), camera);
    depth_export
        .consts
        .insert("world_frame".to_owned(), Lit::Bool(false));
    depth_export.consts.insert("stride".to_owned(), Lit::Int(4));
    depth_export
        .consts
        .insert("max_points".to_owned(), Lit::Int(1536));

    let edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
        from: PortRefDoc {
            node: from_node,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to_node,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    };

    // 0: host, 1: source, 2: split, 3: stereo, 4: depth_export
    let edges = vec![
        edge(1, "frame", 2, "frame"),
        edge(2, "left", 3, "left"),
        edge(2, "right", 3, "right"),
        edge(3, "depth", 4, "depth"),
        edge(4, "json", 0, "depth_json"),
    ];

    let body = GraphBody {
        nodes: vec![host, source, split, stereo, depth_export],
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize stereo-depth-sbs graph: {e}"))
}

/// Live Stereo 3D Reconstruction graph for single-camera side-by-side USB stereo cameras
/// (`stereo-mapping-3d-live`):
/// `styx.source -> eidos:stereo.split_sbs -> {left -> eidos:mapping.live_map, (left, right) -> eidos:depth.stereo}`
/// emitting both `map_json` and pose-fused `depth_json`.
/// Feature-only: no tag detector and no field layout, so the map is in the camera's starting frame.
pub fn build_stereo_mapping_3d_sbs_graph_json(
    socket: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
    downscale: i64,
    swap_eyes: bool,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("map_json".to_owned(), "string".to_owned());
    host.port_types
        .insert("depth_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Stereo SBS Camera".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

    let mut split = NodeDoc::new("eidos:stereo.split_sbs");
    split.label = Some("Split Side-by-Side".to_owned());
    split
        .consts
        .insert("swap_eyes".to_owned(), Lit::Bool(swap_eyes));
    split
        .consts
        .insert("downscale".to_owned(), Lit::Int(downscale.clamp(1, 4)));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut mapper = NodeDoc::new("eidos:mapping.live_map");
    mapper.label = Some("Live 3D Mapper".to_owned());
    mapper
        .consts
        .insert("calibration".to_owned(), camera.clone());
    mapper.consts.insert("extrinsics".to_owned(), rig_ext);

    let mut stereo = NodeDoc::new("eidos:depth.stereo");
    stereo.label = Some("Stereo Depth (SGBM)".to_owned());
    stereo.consts.insert("camera".to_owned(), camera.clone());
    stereo
        .consts
        .insert("algorithm".to_owned(), Lit::Str("sgbm".to_owned()));
    stereo
        .consts
        .insert("num_disparities".to_owned(), Lit::Int(64));
    stereo
        .consts
        .insert("baseline_m".to_owned(), Lit::Float(0.06));

    let mut map_export = NodeDoc::new("eidos:export.map_json");
    map_export.label = Some("3D Map JSON".to_owned());

    let mut depth_export = NodeDoc::new("eidos:export.depth_json");
    depth_export.label = Some("Depth Cloud JSON".to_owned());
    depth_export.consts.insert("camera".to_owned(), camera);
    depth_export
        .consts
        .insert("world_frame".to_owned(), Lit::Bool(true));
    depth_export.consts.insert("stride".to_owned(), Lit::Int(4));
    depth_export
        .consts
        .insert("max_points".to_owned(), Lit::Int(1536));

    let edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
        from: PortRefDoc {
            node: from_node,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to_node,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    };

    // 0: host, 1: source, 2: split, 3: mapper, 4: stereo, 5: map_export, 6: depth_export
    let edges = vec![
        edge(1, "frame", 2, "frame"),
        edge(2, "left", 3, "frame"),
        edge(2, "left", 4, "left"),
        edge(2, "right", 4, "right"),
        edge(3, "pose", 5, "pose"),
        edge(3, "snapshot", 5, "snapshot"),
        edge(3, "delta", 5, "delta"),
        edge(3, "pose", 6, "pose"),
        edge(4, "depth", 6, "depth"),
        edge(5, "json", 0, "map_json"),
        edge(6, "json", 0, "depth_json"),
    ];

    let body = GraphBody {
        nodes: vec![
            host,
            source,
            split,
            mapper,
            stereo,
            map_export,
            depth_export,
        ],
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize stereo-mapping-3d-sbs graph: {e}"))
}

/// Live Stereo 3D Reconstruction graph for dual-camera stereo pairs (`stereo-mapping-3d-live`).
/// Feature-only: no tag detector and no field layout, so the map is in the camera's starting frame.
pub fn build_stereo_mapping_3d_dual_graph_json(
    left_socket: &str,
    right_socket: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("map_json".to_owned(), "string".to_owned());
    host.port_types
        .insert("depth_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.stereo_source");
    source.label = Some("Stereo Camera Input".to_owned());
    source
        .consts
        .insert("left_socket".to_owned(), Lit::Str(left_socket.to_owned()));
    source
        .consts
        .insert("right_socket".to_owned(), Lit::Str(right_socket.to_owned()));
    source
        .consts
        .insert("max_skew_ns".to_owned(), Lit::Int(4_000_000));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut mapper = NodeDoc::new("eidos:mapping.live_map");
    mapper.label = Some("Live 3D Mapper".to_owned());
    mapper
        .consts
        .insert("calibration".to_owned(), camera.clone());
    mapper.consts.insert("extrinsics".to_owned(), rig_ext);

    let mut stereo = NodeDoc::new("eidos:depth.stereo");
    stereo.label = Some("Stereo Depth (SGBM)".to_owned());
    stereo.consts.insert("camera".to_owned(), camera.clone());
    stereo
        .consts
        .insert("algorithm".to_owned(), Lit::Str("sgbm".to_owned()));
    stereo
        .consts
        .insert("num_disparities".to_owned(), Lit::Int(64));
    stereo
        .consts
        .insert("baseline_m".to_owned(), Lit::Float(0.06));

    let mut map_export = NodeDoc::new("eidos:export.map_json");
    map_export.label = Some("3D Map JSON".to_owned());

    let mut depth_export = NodeDoc::new("eidos:export.depth_json");
    depth_export.label = Some("Depth Cloud JSON".to_owned());
    depth_export.consts.insert("camera".to_owned(), camera);
    depth_export
        .consts
        .insert("world_frame".to_owned(), Lit::Bool(true));

    let edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
        from: PortRefDoc {
            node: from_node,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to_node,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    };

    // 0: host, 1: source, 2: mapper, 3: stereo, 4: map_export, 5: depth_export
    let edges = vec![
        edge(1, "left", 2, "frame"),
        edge(1, "left", 3, "left"),
        edge(1, "right", 3, "right"),
        edge(2, "pose", 4, "pose"),
        edge(2, "snapshot", 4, "snapshot"),
        edge(2, "delta", 4, "delta"),
        edge(2, "pose", 5, "pose"),
        edge(3, "depth", 5, "depth"),
        edge(4, "json", 0, "map_json"),
        edge(5, "json", 0, "depth_json"),
    ];

    let body = GraphBody {
        nodes: vec![host, source, mapper, stereo, map_export, depth_export],
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize stereo-mapping-3d-dual graph: {e}"))
}

fn ml_params_from_args(args: &Value, cur: Option<&ActivePipeline>) -> MlParams {
    let model_path = args
        .get("model_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| cur.and_then(|a| a.model_path.clone()));
    let labels_path = args
        .get("labels_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| cur.and_then(|a| a.labels_path.clone()));
    let confidence = args
        .get("confidence")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0 && *v < 1.0)
        .or_else(|| cur.map(|a| a.confidence))
        .unwrap_or(0.25);
    let top_k = args
        .get("top_k")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(1, 50) as u32)
        .or_else(|| cur.map(|a| a.top_k))
        .unwrap_or(5);
    let accelerator = args
        .get("accelerator")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| matches!(*s, "auto" | "cpu" | "npu"))
        .map(str::to_owned)
        .or_else(|| cur.map(|a| a.accelerator.clone()))
        .unwrap_or_else(|| "auto".to_owned());
    MlParams {
        model_path,
        labels_path,
        confidence,
        top_k,
        accelerator,
    }
}

/// Resolves `(model_path, labels_path)` for `ml-detect-live` / `ml-classify-live`: accepts either
/// explicit full paths or filenames relative to `models_dir`, and auto-discovers the best matching
/// `.tflite` + labels file in `models_dir` when omitted.
fn resolve_ml_paths(
    models_dir: &std::path::Path,
    explicit_model: Option<&str>,
    explicit_labels: Option<&str>,
    prefer_classify: bool,
) -> (String, String) {
    let normalize = |raw: &str| -> String {
        if raw.starts_with('/') {
            raw.to_owned()
        } else {
            models_dir.join(raw).to_string_lossy().into_owned()
        }
    };

    let mut tflites = Vec::new();
    let mut label_files = Vec::new();
    if let Ok(rd) = fs::read_dir(models_dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".tflite") {
                tflites.push(path);
            } else if lower.ends_with(".txt") || lower.ends_with(".labels") {
                label_files.push(path);
            }
        }
    }
    tflites.sort();
    label_files.sort();

    let model_path = match explicit_model.filter(|s| !s.is_empty()) {
        Some(m) => normalize(m),
        None => {
            let preferred = tflites.iter().find(|p| {
                let lower = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if prefer_classify {
                    lower.contains("mobilenet")
                        || lower.contains("classif")
                        || lower.contains("efficientnet")
                        || lower.contains("resnet")
                } else {
                    lower.contains("yolo") || lower.contains("det") || lower.contains("ssd")
                }
            });
            preferred
                .or_else(|| tflites.first())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        }
    };

    let labels_path = match explicit_labels.filter(|s| !s.is_empty()) {
        Some(l) => normalize(l),
        None => {
            let model_stem = std::path::Path::new(&model_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let exact_stem = (!model_stem.is_empty()).then(|| {
                label_files.iter().find(|p| {
                    p.file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case(&model_stem))
                })
            });
            let by_hint = label_files.iter().find(|p| {
                let lower = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if prefer_classify {
                    lower.contains("imagenet") || lower == "labels.txt"
                } else {
                    lower.contains("coco") || lower.contains("yolo") || lower == "labels.txt"
                }
            });
            exact_stem
                .flatten()
                .or(by_hint)
                .or_else(|| label_files.first())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        }
    };

    (model_path, labels_path)
}

/// Live 2D AI Object Detection graph (`ml-detect-live`): `styx.source -> eidos:ml.yolo_detect ->
/// eidos:export.detections_2d_json -> host:ml_json`.
pub fn build_ml_detect_graph_json(
    socket: &str,
    model_path: &str,
    labels_path: &str,
    confidence: f64,
    accelerator: &str,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("ml_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

    let mut detect = NodeDoc::new("eidos:ml.yolo_detect");
    detect.label = Some("YOLO Object Detector".to_owned());
    detect
        .consts
        .insert("model_path".to_owned(), Lit::Str(model_path.to_owned()));
    detect
        .consts
        .insert("labels_path".to_owned(), Lit::Str(labels_path.to_owned()));
    detect
        .consts
        .insert("confidence".to_owned(), Lit::Float(confidence));
    detect
        .consts
        .insert("iou_threshold".to_owned(), Lit::Float(0.45));
    detect
        .consts
        .insert("accelerator".to_owned(), Lit::Str(accelerator.to_owned()));
    detect
        .consts
        .insert("draw_overlay".to_owned(), Lit::Bool(false));

    let mut export = NodeDoc::new("eidos:export.detections_2d_json");
    export.label = Some("ML Detections JSON".to_owned());

    let edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
        from: PortRefDoc {
            node: from_node,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to_node,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    };

    // 0: host, 1: source, 2: detect, 3: export
    let edges = vec![
        edge(1, "frame", 2, "frame"),
        edge(2, "detections", 3, "detections"),
        edge(3, "json", 0, "ml_json"),
    ];

    let body = GraphBody {
        nodes: vec![host, source, detect, export],
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize ml-detect graph: {e}"))
}

/// Live AI Image Classification graph (`ml-classify-live`): `styx.source -> eidos:ml.classify ->
/// eidos:export.detections_2d_json -> host:ml_json`.
pub fn build_ml_classify_graph_json(
    socket: &str,
    model_path: &str,
    labels_path: &str,
    top_k: u32,
    accelerator: &str,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("ml_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

    let mut classify = NodeDoc::new("eidos:ml.classify");
    classify.label = Some("AI Image Classifier".to_owned());
    classify
        .consts
        .insert("model_path".to_owned(), Lit::Str(model_path.to_owned()));
    classify
        .consts
        .insert("labels_path".to_owned(), Lit::Str(labels_path.to_owned()));
    classify
        .consts
        .insert("top_k".to_owned(), Lit::Int(i64::from(top_k.max(1))));
    classify
        .consts
        .insert("accelerator".to_owned(), Lit::Str(accelerator.to_owned()));

    let mut export = NodeDoc::new("eidos:export.detections_2d_json");
    export.label = Some("ML Classifications JSON".to_owned());

    let edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
        from: PortRefDoc {
            node: from_node,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to_node,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    };

    // 0: host, 1: source, 2: classify, 3: export
    let edges = vec![
        edge(1, "frame", 2, "frame"),
        edge(2, "classes", 3, "classes"),
        edge(3, "json", 0, "ml_json"),
    ];

    let body = GraphBody {
        nodes: vec![host, source, classify, export],
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize ml-classify graph: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pages hold whole nodes up to the byte budget, and `next` is the last node's id, the cursor the
    /// next page starts after; together the pages are every node once.
    #[test]
    fn catalog_pages_fit_and_cover_every_node() {
        let nodes: Vec<Value> = (0..300)
            .map(|i| json!({ "id": format!("n{i:03}"), "description": "d".repeat(400) }))
            .collect();
        let mut seen = Vec::new();
        let mut start = 0;
        loop {
            let mut page = CatalogPage::default();
            let full = page.fill(&nodes[start..]);
            let text =
                serde_json::to_vec(&json!({ "nodes": page.nodes, "next": page.next })).unwrap();
            assert!(
                text.len() <= CATALOG_PAGE_BYTES + 128,
                "{} bytes",
                text.len()
            );
            seen.extend(page.nodes.iter().cloned());
            if !full {
                assert_eq!(page.next, None);
                break;
            }
            let next = page.next.unwrap();
            start = nodes.iter().position(|n| n["id"] == next.as_str()).unwrap() + 1;
        }
        assert_eq!(seen, nodes);

        let mut huge = CatalogPage::default();
        assert!(!huge.fill(&[json!({ "id": "big", "description": "x".repeat(40_000) })]));
        assert_eq!(huge.nodes.len(), 1);
    }

    #[test]
    fn builds_valid_apriltag_graph_doc_json() {
        let json_str = build_apriltag_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            "apriltag_36h11",
            true,
            1,
            0.1651,
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
        )
        .expect("graph json");
        let parsed = GraphDoc::parse(&json_str).expect("valid GraphDoc");
        assert!(!parsed.graph.nodes[2].consts.contains_key("extrinsics"));
        let mounted = build_apriltag_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            "apriltag_36h11",
            true,
            1,
            0.1651,
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            crate::calibration::extrinsics_lit(&json!({
                "translation": { "x": 0.3, "y": 0.0, "z": 0.5 },
                "rotation": { "w": 1.0, "x": 0.0, "y": 0.0, "z": 0.0 },
            })),
        )
        .expect("graph json");
        let mounted = GraphDoc::parse(&mounted).expect("valid GraphDoc");
        assert!(mounted.graph.nodes[2].consts.contains_key("extrinsics"));
        assert_eq!(parsed.graph.nodes.len(), 5);
        assert_eq!(parsed.graph.edges.len(), 7);
        assert!(
            parsed.graph.edges.iter().any(|e| e.from.node == 2
                && e.from.port == "refined_corners"
                && e.to.node == 3
                && e.to.port == "refined_corners"),
            "the field solve takes the detector's refined corners"
        );
        assert_eq!(parsed.graph.nodes[1].id, "styx.source");
        assert_eq!(parsed.graph.nodes[2].id, "eidos:detectors.apriltag_pose");
        assert_eq!(parsed.graph.nodes[3].id, "eidos:aruco.multi_tag_pose");
        assert!(parsed.graph.nodes[3].consts.contains_key("known_tags"));
        assert!(parsed.graph.nodes[3].consts.contains_key("extrinsics"));
        assert_eq!(parsed.graph.nodes[4].id, "eidos:export.apriltag_json");

        let map_json = build_mapping_3d_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            "apriltag_36h11",
            true,
            1,
            0.1651,
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
        )
        .expect("mapping-3d graph json");
        let map_doc = GraphDoc::parse(&map_json).expect("valid mapping-3d GraphDoc");
        assert_eq!(map_doc.graph.nodes.len(), 9);
        assert_eq!(map_doc.graph.nodes[4].id, "eidos:mapping.live_map");
        assert_eq!(map_doc.graph.nodes[5].id, "eidos:dense.map");
        assert_eq!(map_doc.graph.nodes[7].id, "eidos:export.map_json");
        assert_eq!(map_doc.graph.nodes[8].id, "eidos:export.depth_json");

        let stereo_json = build_stereo_depth_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            "/run/styx/cameras/cam1.isp1.sock",
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
        )
        .expect("stereo-depth graph json");
        let stereo_doc = GraphDoc::parse(&stereo_json).expect("valid stereo-depth GraphDoc");
        assert_eq!(stereo_doc.graph.nodes.len(), 4);
        assert_eq!(stereo_doc.graph.nodes[1].id, "styx.stereo_source");
        assert_eq!(stereo_doc.graph.nodes[2].id, "eidos:depth.stereo");
        assert_eq!(stereo_doc.graph.nodes[3].id, "eidos:export.depth_json");

        let fused_json = build_apriltag_graph_json_with_sensors(
            "/run/styx/cameras/cam0.isp1.sock",
            "apriltag_36h11",
            true,
            1,
            0.1651,
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
            true,
        )
        .expect("sensor-fused apriltag graph json");
        let fused_doc = GraphDoc::parse(&fused_json).expect("valid fused apriltag GraphDoc");
        assert_eq!(fused_doc.graph.nodes.len(), 8);
        assert_eq!(fused_doc.graph.nodes[4].id, "lemnos.imu");
        assert_eq!(fused_doc.graph.nodes[5].id, "lemnos.orientation");
        assert_eq!(fused_doc.graph.nodes[6].id, "eidos:localization.imu_fuse");
        assert_eq!(fused_doc.graph.nodes[7].id, "eidos:export.apriltag_json");

        let fused_map_json = build_mapping_3d_graph_json_with_sensors(
            "/run/styx/cameras/cam0.isp1.sock",
            "apriltag_36h11",
            true,
            1,
            0.1651,
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
            true,
        )
        .expect("sensor-fused mapping-3d graph json");
        let fused_map_doc =
            GraphDoc::parse(&fused_map_json).expect("valid fused mapping-3d GraphDoc");
        assert_eq!(fused_map_doc.graph.nodes.len(), 12);
        assert_eq!(fused_map_doc.graph.nodes[9].id, "lemnos.imu");
        assert_eq!(fused_map_doc.graph.nodes[10].id, "lemnos.orientation");
        assert_eq!(
            fused_map_doc.graph.nodes[11].id,
            "eidos:localization.imu_fuse"
        );

        let mono_json = build_mono_depth_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
        )
        .expect("mono-depth graph json");
        let mono_doc = GraphDoc::parse(&mono_json).expect("valid mono-depth GraphDoc");
        assert_eq!(mono_doc.graph.nodes.len(), 6);
        assert_eq!(mono_doc.graph.nodes[2].id, "eidos:mapping.live_map");
        assert_eq!(mono_doc.graph.nodes[3].id, "eidos:dense.map");
        assert_eq!(mono_doc.graph.nodes[5].id, "eidos:export.depth_json");

        let sbs_depth_json = build_stereo_depth_sbs_graph_json(
            "/run/styx/cameras/usb_3-1-deadbeef.sock",
            default_camera_lit("/run/styx/cameras/usb_3-1-deadbeef.sock"),
            2,
            false,
        )
        .expect("sbs stereo-depth graph json");
        let sbs_depth_doc =
            GraphDoc::parse(&sbs_depth_json).expect("valid sbs stereo-depth GraphDoc");
        assert_eq!(sbs_depth_doc.graph.nodes.len(), 5);
        assert_eq!(sbs_depth_doc.graph.nodes[1].id, "styx.source");
        assert_eq!(sbs_depth_doc.graph.nodes[2].id, "eidos:stereo.split_sbs");
        assert_eq!(sbs_depth_doc.graph.nodes[3].id, "eidos:depth.stereo");
        assert_eq!(sbs_depth_doc.graph.nodes[4].id, "eidos:export.depth_json");

        let sbs_map_json = build_stereo_mapping_3d_sbs_graph_json(
            "/run/styx/cameras/usb_3-1-deadbeef.sock",
            default_camera_lit("/run/styx/cameras/usb_3-1-deadbeef.sock"),
            None,
            2,
            false,
        )
        .expect("sbs stereo-mapping-3d graph json");
        let sbs_map_doc =
            GraphDoc::parse(&sbs_map_json).expect("valid sbs stereo-mapping-3d GraphDoc");
        assert_eq!(sbs_map_doc.graph.nodes.len(), 7);
        assert_eq!(sbs_map_doc.graph.nodes[1].id, "styx.source");
        assert_eq!(sbs_map_doc.graph.nodes[2].id, "eidos:stereo.split_sbs");
        assert_eq!(sbs_map_doc.graph.nodes[3].id, "eidos:mapping.live_map");
        assert_eq!(sbs_map_doc.graph.nodes[4].id, "eidos:depth.stereo");
        assert_eq!(sbs_map_doc.graph.nodes[5].id, "eidos:export.map_json");
        assert_eq!(sbs_map_doc.graph.nodes[6].id, "eidos:export.depth_json");

        let dual_map_json = build_stereo_mapping_3d_dual_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            "/run/styx/cameras/cam1.isp1.sock",
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
        )
        .expect("dual stereo-mapping-3d graph json");
        let dual_map_doc =
            GraphDoc::parse(&dual_map_json).expect("valid dual stereo-mapping-3d GraphDoc");
        assert_eq!(dual_map_doc.graph.nodes.len(), 6);
        assert_eq!(dual_map_doc.graph.nodes[1].id, "styx.stereo_source");
        assert_eq!(dual_map_doc.graph.nodes[2].id, "eidos:mapping.live_map");
        assert_eq!(dual_map_doc.graph.nodes[3].id, "eidos:depth.stereo");
    }

    #[test]
    fn stereo_source_selection_prefers_usb_sbs_over_raw_csi_and_pairs_dual_csi() {
        let single_csi_plus_usb = vec![
            "/run/styx/cameras/lemnos_cam0-1111.sock".to_owned(),
            "/run/styx/cameras/lemnos_cam0-1111.isp0.sock".to_owned(),
            "/run/styx/cameras/lemnos_cam0-1111.isp1.sock".to_owned(),
            "/run/styx/cameras/usb_3-1-2222.sock".to_owned(),
        ];
        assert_eq!(
            preferred_stereo_socket_from_paths(&single_csi_plus_usb).as_deref(),
            Some("/run/styx/cameras/usb_3-1-2222.sock")
        );
        assert_eq!(
            select_stereo_source_from_paths(
                "/run/styx/cameras/usb_3-1-2222.sock",
                &single_csi_plus_usb
            ),
            StereoSourceMode::SideBySide {
                socket: "/run/styx/cameras/usb_3-1-2222.sock".to_owned(),
            }
        );

        let dual_csi = vec![
            "/run/styx/cameras/lemnos_cam0-1111.isp1.sock".to_owned(),
            "/run/styx/cameras/lemnos_cam1-2222.isp1.sock".to_owned(),
        ];
        assert_eq!(
            preferred_stereo_socket_from_paths(&dual_csi).as_deref(),
            Some("/run/styx/cameras/lemnos_cam0-1111.isp1.sock")
        );
        assert_eq!(
            select_stereo_source_from_paths(
                "/run/styx/cameras/lemnos_cam0-1111.isp1.sock",
                &dual_csi
            ),
            StereoSourceMode::Dual {
                left: "/run/styx/cameras/lemnos_cam0-1111.isp1.sock".to_owned(),
                right: "/run/styx/cameras/lemnos_cam1-2222.isp1.sock".to_owned(),
            }
        );
    }

    #[test]
    fn normalizes_short_tag_family_names() {
        assert_eq!(normalize_family("tag36h11"), "apriltag_36h11");
        assert_eq!(normalize_family("16h5"), "apriltag_16h5");
        assert_eq!(normalize_family("aruco4x4"), "aruco_4x4_50");
    }

    #[test]
    fn custom_output_decodes_primitives_json_and_tracks_ports_snapshot() {
        let (ty_num, val_num) = custom_output_from_typed_json(&json!({
            "value": { "type": "f64", "value": 0.42 }
        }))
        .expect("f64");
        assert_eq!(ty_num, "f64");
        assert_eq!(val_num, json!(0.42));

        let (ty_json, val_json) = custom_output_from_typed_json(&json!({
            "value": { "type": "string", "value": r#"{"x":1.5,"timestamp_ns":999}"# }
        }))
        .expect("json string");
        assert_eq!(ty_json, "string");
        assert_eq!(val_json, json!({ "x": 1.5, "timestamp_ns": 999 }));

        let (ty_plain, val_plain) = custom_output_from_typed_json(&json!({
            "value": { "type": "string", "value": "algae" }
        }))
        .expect("plain string");
        assert_eq!(ty_plain, "string");
        assert_eq!(val_plain, json!("algae"));

        let active = ActivePipeline {
            graph: "algae-tracker".into(),
            run_id: 7,
            family: "apriltag_36h11".into(),
            tracked: true,
            pyramid_level: 1,
            tag_size_m: 0.1651,
            socket: "/run/styx/cameras/cam0.isp1.sock".into(),
            model_path: None,
            labels_path: None,
            confidence: 0.25,
            top_k: 5,
            accelerator: "auto".into(),
        };
        let mut latest = BTreeMap::new();
        let first = custom_output_json(&active, "algae_x", &ty_num, val_num, 123, &mut latest);
        assert_eq!(first["graph"], "algae-tracker");
        assert_eq!(first["port"], "algae_x");
        assert_eq!(first["value"], 0.42);
        assert_eq!(first["timestamp_ns"], 123);
        assert_eq!(first["ports"]["algae_x"]["value"], 0.42);

        let second = custom_output_json(&active, "target", &ty_json, val_json, 456, &mut latest);
        assert_eq!(second["port"], "target");
        assert_eq!(second["timestamp_ns"], 999);
        assert_eq!(second["ports"]["algae_x"]["value"], 0.42);
        assert_eq!(second["ports"]["target"]["value"]["x"], 1.5);
    }

    #[test]
    fn builds_ml_detect_and_classify_graphs_and_resolves_models_dir() {
        let dir = std::env::temp_dir().join(format!("helios-ml-resolve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("yolov8n_int8.tflite"), b"TFL3").unwrap();
        fs::write(dir.join("yolov8n_int8.txt"), b"person\nball\n").unwrap();
        fs::write(dir.join("mobilenet_v1_quant.tflite"), b"TFL3").unwrap();
        fs::write(dir.join("imagenet_labels.txt"), b"background\nkeyboard\n").unwrap();

        let (det_m, det_l) = resolve_ml_paths(&dir, None, None, false);
        assert!(det_m.ends_with("yolov8n_int8.tflite"));
        assert!(det_l.ends_with("yolov8n_int8.txt"));

        let (cls_m, cls_l) = resolve_ml_paths(&dir, None, None, true);
        assert!(cls_m.ends_with("mobilenet_v1_quant.tflite"));
        assert!(cls_l.ends_with("imagenet_labels.txt"));

        let (exp_m, _) = resolve_ml_paths(&dir, Some("mobilenet_v1_quant.tflite"), None, false);
        assert_eq!(
            exp_m,
            dir.join("mobilenet_v1_quant.tflite").to_string_lossy()
        );

        let det_json = build_ml_detect_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            &det_m,
            &det_l,
            0.35,
            "auto",
        )
        .expect("ml-detect graph");
        let det_doc = GraphDoc::parse(&det_json).expect("valid ml-detect GraphDoc");
        assert_eq!(det_doc.graph.nodes.len(), 4);
        assert_eq!(det_doc.graph.nodes[2].id, "eidos:ml.yolo_detect");
        assert_eq!(det_doc.graph.nodes[3].id, "eidos:export.detections_2d_json");
        assert_eq!(det_doc.graph.edges.len(), 3);

        let cls_json = build_ml_classify_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            &cls_m,
            &cls_l,
            5,
            "cpu",
        )
        .expect("ml-classify graph");
        let cls_doc = GraphDoc::parse(&cls_json).expect("valid ml-classify GraphDoc");
        assert_eq!(cls_doc.graph.nodes.len(), 4);
        assert_eq!(cls_doc.graph.nodes[2].id, "eidos:ml.classify");
        assert_eq!(cls_doc.graph.nodes[3].id, "eidos:export.detections_2d_json");
        assert_eq!(cls_doc.graph.edges.len(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pipeline_summary_strips_heavy_blobs_and_preserves_metadata() {
        let full = json!({
            "active": true,
            "graph": "stereo-depth-live",
            "run_id": 7,
            "camera": "cam0.isp1",
            "rate_hz": 25.0,
            "detections": [{"id": 1}, {"id": 2}],
            "depth": {"width": 200, "height": 150, "values_mm": vec![1500_u16; 30_000]},
            "map": {"points": vec![[1.0_f32, 2.0, 3.0]; 4_000]},
            "runs": [{"graph": "apriltag-live", "rate_hz": 120.0}],
        });
        let summary = pipeline_summary_from(&full);
        assert!(summary.get("depth").is_none());
        assert!(summary.get("map").is_none());
        assert_eq!(summary["graph"], json!("stereo-depth-live"));
        assert_eq!(summary["rate_hz"], json!(25.0));
        assert_eq!(summary["detection_count"], json!(2));
        assert_eq!(summary["runs"][0]["rate_hz"], json!(120.0));
        let full_len = serde_json::to_string(&full).expect("full").len();
        let sum_len = serde_json::to_string(&summary).expect("summary").len();
        assert!(
            sum_len * 100 < full_len,
            "summary ({sum_len} B) should be >100x smaller than full ({full_len} B)"
        );
    }
}
