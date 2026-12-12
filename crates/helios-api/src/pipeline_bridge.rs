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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use daedalus_client::protocol::{
    EventBody, EventKinds, InspectTarget, Inspection, RunId, RunState, Severity, StartConfig,
    StopMode, TelemetryLevel, TypedValue, WatchTarget,
};
use daedalus_client::{Client, Endpoint, Options, WatchPoll, json as djson};
use daedalus_graph::{
    EdgeDoc, EdgePolicyDoc, GraphBody, GraphDoc, Lit, LitField, NodeDoc, NodeKindDoc, PortRefDoc,
};
use serde_json::{Value, json};

use crate::multi_camera::{Port, Together};
use crate::pipeline_store::{Settings, Store};

pub(crate) const STYX_CAMERA_DIR: &str = "/run/styx/cameras";

/// Where Styx's camera sockets are: [`STYX_CAMERA_DIR`], or what `HELIOS_STYX_DIR` says instead (a PC run).
pub(crate) fn styx_camera_dir() -> std::path::PathBuf {
    std::env::var_os("HELIOS_STYX_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| STYX_CAMERA_DIR.into(), std::path::PathBuf::from)
}

pub(crate) const DEFAULT_GRAPH_NAME: &str = "apriltag-live";
const MAPPING_3D_GRAPH_NAME: &str = "mapping-3d-live";
const MONO_DEPTH_GRAPH_NAME: &str = "mono-depth-live";
/// How long a running pipeline may give no result before the journal says so.
const SILENT_AFTER: Duration = Duration::from_secs(3);
const STEREO_DEPTH_GRAPH_NAME: &str = "stereo-depth-live";
const STEREO_MAPPING_3D_GRAPH_NAME: &str = "stereo-mapping-3d-live";
const ML_DETECT_GRAPH_NAME: &str = "ml-detect-live";
const ML_CLASSIFY_GRAPH_NAME: &str = "ml-classify-live";
/// The pipelines HeliOS builds, which every board lists.
pub(crate) const PRESETS: [&str; 7] = [
    DEFAULT_GRAPH_NAME,
    MAPPING_3D_GRAPH_NAME,
    MONO_DEPTH_GRAPH_NAME,
    STEREO_DEPTH_GRAPH_NAME,
    STEREO_MAPPING_3D_GRAPH_NAME,
    ML_DETECT_GRAPH_NAME,
    ML_CLASSIFY_GRAPH_NAME,
];
/// A run that ends sooner than this after it started waits [`RESTART_AFTER`] before it is started again.
const SETTLED_AFTER: Duration = Duration::from_secs(10);
const RESTART_AFTER: Duration = Duration::from_secs(5);
/// How often a pipeline whose camera is not there yet looks again, and after how many looks the journal says so.
const CAMERA_LOOK: Duration = Duration::from_secs(1);
const CAMERA_LOOKS: u32 = 20;
/// How long the result watcher waits for the next result before it looks again at which run is
/// active (a deploy or a stop changes it).
const WATCH_WAIT: Duration = Duration::from_millis(500);

/// Where each new list of the board's pipelines goes (the bridge publishes it on `pipelines`).
pub type ListSink = Box<dyn Fn(Value) + Send + Sync>;

/// Where each new result goes (the bridge publishes it on `detections:<id>`).
pub type ResultSink = Box<dyn Fn(&Value) + Send + Sync>;

/// The rate results come at: the mean gap between them, on the source frames' own times when they carry
/// them (else on when they were taken), smoothed.
#[derive(Default)]
pub(crate) struct RateMeter {
    run: Option<RunId>,
    last_ns: Option<u64>,
    gap_ns: Option<f64>,
}

impl RateMeter {
    /// Takes the time of a result of `run`; the rate in Hz, once there are two.
    pub(crate) fn sample(&mut self, run: RunId, at_ns: u64) -> Option<f64> {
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

/// Which run's result goes out next. Each run has its own pace, so one camera's results never keep another's from
/// going out.
#[derive(Default)]
struct Turns {
    /// The runs with a result to give, and when it came, on the frames' clock.
    waiting: BTreeMap<RunId, u64>,
    given: BTreeMap<RunId, Instant>,
}

impl Turns {
    /// `run` has a newer result, which came at `ready_ns`.
    fn came(&mut self, run: RunId, ready_ns: u64) {
        self.waiting.insert(run, ready_ns);
    }

    /// The run to give a result of now, at most one in `gap` each, the one given longest ago first.
    fn next(&mut self, now: Instant, gap: Duration) -> Option<(RunId, u64)> {
        let (run, ready_ns) = self
            .waiting
            .iter()
            .map(|(run, ready)| (*run, *ready))
            .filter(|(run, _)| {
                self.given
                    .get(run)
                    .is_none_or(|at| now.duration_since(*at) >= gap)
            })
            .min_by_key(|(run, _)| self.given.get(run).copied())?;
        self.waiting.remove(&run);
        self.given.insert(run, now);
        Some((run, ready_ns))
    }

    fn keep(&mut self, alive: impl Fn(RunId) -> bool) {
        self.waiting.retain(|run, _| alive(*run));
        self.given.retain(|run, _| alive(*run));
    }
}

/// A camera a pipeline runs on.
#[derive(Clone, Debug)]
pub(crate) struct RunCamera {
    pub socket: String,
    /// Where it sits on the robot, when that is known.
    pub mount: Option<Value>,
}

#[derive(Clone, Debug)]
struct ActivePipeline {
    graph: String,
    /// The graph's name when the run started: what daedalusd calls the run's graph, whatever a rename called it
    /// since.
    made_as: String,
    run_id: RunId,
    since: Instant,
    family: String,
    tracked: bool,
    pyramid_level: u8,
    tag_size_m: f64,
    /// The first camera's socket.
    socket: String,
    cameras: Vec<RunCamera>,
    model_path: Option<String>,
    labels_path: Option<String>,
    confidence: f64,
    top_k: u32,
    accelerator: String,
    /// Where the lens its depth export reads comes from ([`depth_intrinsics`]); none: it exports no depth.
    intrinsics: Option<&'static str>,
    /// What makes its depth ([`depth_source`]); none: it exports no depth.
    depth_source: Option<&'static str>,
}

/// A pipeline that is to run and does not yet: one the board ran before a restart, one whose run daedalusd lost, or
/// one whose camera is not there.
struct Wanted {
    name: String,
    /// The run it had when the connection dropped: daedalusd may still have it.
    was: Option<ActivePipeline>,
    due: Instant,
    tries: u32,
    /// What the board ran before it restarted: it waits for the board's start ([`crate::start_gate`]).
    restored: bool,
}

impl Wanted {
    fn now(name: String) -> Self {
        Self {
            name,
            was: None,
            due: Instant::now(),
            tries: 0,
            restored: false,
        }
    }
}

/// A pipeline's graph, as it is put into daedalusd, and what it was made with.
struct Made {
    json: String,
    family: String,
    socket: String,
    cameras: Vec<RunCamera>,
    model_path: Option<String>,
    labels_path: Option<String>,
    /// [`depth_intrinsics`] of `json`.
    intrinsics: Option<&'static str>,
    /// [`depth_source`] of `json`.
    depth_source: Option<&'static str>,
}

struct Inner {
    client: Option<Client>,
    last_connect_attempt: Option<Instant>,
    /// All concurrently running pipelines managed by this bridge (newest/primary last).
    active_runs: Vec<ActivePipeline>,
    wanted: Vec<Wanted>,
    /// The connection's number, 0 before the first, and that of the connection the runs were last matched with
    /// daedalusd's on.
    connection: u64,
    matched: u64,
    store: Store,
    /// The tags each pipeline's field solve is held to, by the pipeline's name.
    tags: BTreeMap<String, Vec<u32>>,
    /// Where cameras sit for now (`camera.mount.set` with `keep` false), by stream, over where they are kept.
    mounts: BTreeMap<String, Value>,
    /// The list the `pipelines` topic last carried.
    listed: Value,
}

impl Inner {
    fn primary_active(&self) -> Option<&ActivePipeline> {
        self.active_runs.last()
    }

    /// The running pipelines' names.
    fn running(&self) -> Vec<&str> {
        self.active_runs.iter().map(|r| &*r.graph).collect()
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
    /// Each run's latest fault as daedalusd reported it (`runs[].fault`), kept until the run's next result.
    run_faults: Mutex<BTreeMap<RunId, Value>>,
    sink: Mutex<Option<ResultSink>>,
    /// Where each custom Daedalus host output port event goes (`outputs:<id>` / `<resource>.outputs`).
    output_sink: Mutex<Option<ResultSink>>,
    list_sink: Mutex<Option<ListSink>>,
    /// The live map's mesh, as its pieces came (`board.pipeline.mesh`).
    mesh: Mutex<crate::mesh::MeshStore>,
    /// Whether what the board ran before it restarted starts again, and when (the board's `system.start/1`).
    pub(crate) start: crate::start_gate::StartGate,
    /// Set when a run's outputs ended: whether daedalusd still has each run is looked at again.
    check_runs: AtomicBool,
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
        store: &Path,
        shutdown: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let bridge = Self::at(sock_path, calibrations, store);
        let poller = Arc::clone(&bridge);
        let _ = thread::Builder::new()
            .name("helios-daedalus-poller".into())
            .spawn(move || poller.run_poller(shutdown));
        bridge
    }

    /// The bridge to daedalusd at `sock_path`, without the poller; the board's pipelines are kept at `store`.
    pub fn at(sock_path: PathBuf, calibrations: PathBuf, store: &Path) -> Arc<Self> {
        let store = Store::open(store);
        let wanted = store
            .to_run()
            .into_iter()
            .map(|name| Wanted {
                restored: true,
                ..Wanted::now(name)
            })
            .collect();
        Arc::new(Self {
            sock_path,
            calibrations,
            inner: Mutex::new(Inner {
                client: None,
                last_connect_attempt: None,
                active_runs: Vec::new(),
                wanted,
                connection: 0,
                matched: 0,
                store,
                tags: BTreeMap::new(),
                mounts: BTreeMap::new(),
                listed: Value::Null,
            }),
            runs_gen: AtomicU64::new(1),
            latest: Mutex::new(None),
            latest_summary: Mutex::new(None),
            run_faults: Mutex::new(BTreeMap::new()),
            sink: Mutex::new(None),
            output_sink: Mutex::new(None),
            list_sink: Mutex::new(None),
            mesh: Mutex::new(crate::mesh::MeshStore::default()),
            start: crate::start_gate::StartGate::of_this_boot(),
            check_runs: AtomicBool::new(false),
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

    /// Sends the list of the board's pipelines to `sink`, now and whenever it changes.
    pub fn set_list_sink(&self, sink: ListSink) {
        *self.list_sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.listed = Value::Null;
        self.tell_list(&mut inner);
    }

    /// Tells the list's sink of the pipelines, if it is not what it was told last.
    fn tell_list(&self, inner: &mut Inner) {
        let list = json!({ "pipelines": inner.store.listed(&inner.running()) });
        if list == inner.listed {
            return;
        }
        if let Some(sink) = self
            .list_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            sink(list.clone());
            inner.listed = list;
        }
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
            Fault(RunId, Value),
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
        // Every run's own newest tags and ML results: a result that goes out is its run's, not another's.
        let mut apriltag_of: BTreeMap<RunId, Value> = BTreeMap::new();
        let mut ml_of: BTreeMap<RunId, Value> = BTreeMap::new();
        let mut together: BTreeMap<RunId, Together> = BTreeMap::new();
        let mut latest_custom_ports: BTreeMap<String, Value> = BTreeMap::new();
        let mut active_runs: Vec<ActivePipeline> = Vec::new();
        let mut prev_run_ids: Vec<RunId> = Vec::new();
        let mut seen_gen = 0_u64;
        let mut seen_connection = 0_u64;
        let mut last_sync = Instant::now() - Duration::from_secs(10);
        let mut force_sync = true;
        let mut last_heavy_emit = Instant::now() - Duration::from_secs(10);
        let mut turns = Turns::default();
        let mut depth_dirty = false;
        let mut map_dirty = false;
        let mut batch: Vec<WatchMsg> = Vec::with_capacity(64);

        while !shutdown.load(Ordering::Relaxed) {
            let cur_gen = self.runs_gen.load(Ordering::Acquire);
            let need_sync = force_sync
                || cur_gen != seen_gen
                || active_runs.is_empty()
                || last_sync.elapsed() >= Duration::from_millis(500);
            if need_sync {
                seen_gen = cur_gen;
                force_sync = false;
                last_sync = Instant::now();
                active_runs = {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    self.settle(&mut guard);
                    self.tell_list(&mut guard);
                    // Another connection's runs are other runs, though daedalusd numbers them from 1 again.
                    if guard.connection != seen_connection {
                        seen_connection = guard.connection;
                        for (_, stop) in std::mem::take(&mut watch_stops) {
                            stop.store(true, Ordering::Relaxed);
                        }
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
                                && let Ok(watch) = client.watch(
                                    WatchTarget::Run(run.run_id),
                                    EventKinds::OUTPUT.with(EventKinds::FAULT),
                                )
                            {
                                let stop = Arc::new(AtomicBool::new(false));
                                let stop_c = Arc::clone(&stop);
                                let shutdown_c = Arc::clone(&shutdown);
                                let tx_c = tx.clone();
                                let rid = run.run_id;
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
                                                    if let EventBody::Fault(fault) = &event.body {
                                                        let _ = tx_c.try_send(WatchMsg::Fault(
                                                            rid,
                                                            fault_json(fault),
                                                        ));
                                                    } else if let EventBody::Output(output) =
                                                        event.body
                                                        && let Ok(value) = output.value
                                                    {
                                                        let received_ns = crate::monotonic_ns();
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
                    self.mesh
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .start_over();
                    apriltag_of.clear();
                    ml_of.clear();
                    together.clear();
                    prev_run_ids.clear();
                    turns = Turns::default();
                    depth_dirty = false;
                    map_dirty = false;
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
                    {
                        let mut mesh = self.mesh.lock().unwrap_or_else(|e| e.into_inner());
                        if mesh.run().is_some_and(|id| !alive(id)) {
                            mesh.start_over();
                        }
                    }
                    if latest_depth.as_ref().is_some_and(|(id, _)| !alive(*id)) {
                        latest_depth = None;
                        pruned = true;
                    }
                    if latest_ml.as_ref().is_some_and(|(id, _)| !alive(*id)) {
                        latest_ml = None;
                        pruned = true;
                    }
                    apriltag_of.retain(|id, _| alive(*id));
                    ml_of.retain(|id, _| alive(*id));
                    together.retain(|id, _| alive(*id));
                    turns.keep(alive);
                    rates.retain(|id, _| alive(*id));
                    last_rate_hz.retain(|id, _| alive(*id));
                    if cur_ids.iter().all(|id| !prev_run_ids.contains(id)) {
                        latest_custom_ports.clear();
                    }
                    prev_run_ids = cur_ids;
                    // Immediately publish a clean merged state whenever a run stops/replaces so stale
                    // modalities (e.g. ML or Depth from a stopped pipeline) vanish right away.
                    if pruned && let Some(primary) = active_runs.last() {
                        let taken_ns = crate::monotonic_ns();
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
                        last_heavy_emit = Instant::now();
                        depth_dirty = false;
                        map_dirty = false;
                    }
                }
            }

            let wait = if turns.waiting.is_empty() {
                WATCH_WAIT
            } else {
                Duration::from_millis(15)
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
                    WatchMsg::Fault(rid, fault) => {
                        self.run_faults
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(rid, fault);
                    }
                    WatchMsg::Ended(rid) => {
                        self.run_faults
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&rid);
                        if let Some(stop) = watch_stops.remove(&rid) {
                            stop.store(true, Ordering::Relaxed);
                        }
                        self.check_runs.store(true, Ordering::Relaxed);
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
                        self.run_faults
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&run_id);
                        if let Some(name) = silent.remove(&run_id) {
                            crate::faults::clear(&name);
                        }
                        let cam_stream = crate::calibration::stream_of(&run.socket);
                        let meter = rates.entry(run_id).or_default();
                        if run.cameras.len() > 1
                            && let Some(out) = Port::named(&port)
                        {
                            let Some(payload) = apriltag_payload(value) else {
                                continue;
                            };
                            let of = together.entry(run_id).or_default();
                            if of.came(out, payload, run_id, received_ns) {
                                let result = of.result(&run.cameras, received_ns);
                                if out.camera() == 0
                                    && let Some(hz) = result["cameras"][0]["rate_hz"].as_f64()
                                {
                                    last_rate_hz.insert(run_id, hz);
                                }
                                apriltag_of.insert(run_id, result.clone());
                                latest_apriltag = Some((run_id, result));
                                turns.came(run_id, received_ns);
                            }
                            continue;
                        }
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
                                    apriltag_of.insert(run_id, payload.clone());
                                    latest_apriltag = Some((run_id, payload));
                                    turns.came(run_id, received_ns);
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
                                    turns.came(run_id, received_ns);
                                    map_dirty = true;
                                }
                            }
                            "mesh_json" => {
                                if let Some(piece) = apriltag_payload(value) {
                                    self.mesh
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .came(run_id, &piece);
                                }
                            }
                            "depth_json" => {
                                if let Some(mut payload) = apriltag_payload(value) {
                                    if let Some(obj) = payload.as_object_mut() {
                                        obj.insert("camera".to_owned(), json!(cam_stream));
                                        obj.insert("intrinsics".to_owned(), json!(run.intrinsics));
                                        obj.insert("source".to_owned(), json!(run.depth_source));
                                        obj.insert("run_id".to_owned(), json!(run_id));
                                    }
                                    if let Some(hz) = meter.sample(run_id, received_ns) {
                                        last_rate_hz.insert(run_id, hz);
                                    }
                                    latest_depth = Some((run_id, payload));
                                    turns.came(run_id, received_ns);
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
                                    ml_of.insert(run_id, payload.clone());
                                    latest_ml = Some((run_id, payload));
                                    turns.came(run_id, received_ns);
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

            // Publish each run's results at up to ~30 Hz when multiple high-rate pipelines run
            // concurrently (preventing Orion wire flooding while keeping per-run `rate_hz` exact).
            let min_gap = if active_runs.len() > 1 {
                Duration::from_millis(30)
            } else {
                Duration::ZERO
            };
            while let Some((run_id, ready_ns)) = turns.next(Instant::now(), min_gap) {
                let Some(trigger) = active_runs.iter().find(|r| r.run_id == run_id) else {
                    continue;
                };
                let apriltag = apriltag_of
                    .get(&run_id)
                    .map(|v| (run_id, v))
                    .or(latest_apriltag.as_ref().map(|(id, v)| (*id, v)));
                let ml = ml_of.get(&run_id).or(latest_ml.as_ref().map(|(_, v)| v));
                let base = apriltag
                    .map(|(_, v)| v.clone())
                    .or_else(|| {
                        ml.map(|p| {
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
                    trigger,
                    &active_runs,
                    &base,
                    apriltag.and_then(|(id, _)| active_runs.iter().find(|r| r.run_id == id)),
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
                    ml,
                    &last_rate_hz,
                    ready_ns,
                );
                self.give(res, include_depth || include_map);
                if include_depth || include_map {
                    last_heavy_emit = Instant::now();
                }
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
    fn give(&self, mut result: Value, has_heavy: bool) {
        if let Some(head) = self.mesh.lock().unwrap_or_else(|e| e.into_inner()).head()
            && let Some(obj) = result.as_object_mut()
        {
            obj.insert("mesh".to_owned(), head);
        }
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
                // A live map's delta keeps the snapshot before it: the call answers the whole map.
                let prev_map = latest
                    .as_mut()
                    .and_then(Value::as_object_mut)
                    .and_then(|o| o.remove("map"));
                let mut stored = result.clone();
                if let Some(obj) = stored.as_object_mut()
                    && let Some(map) = obj.remove("map")
                {
                    obj.insert("map".to_owned(), merge_map(prev_map, map));
                }
                *latest = Some(stored);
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
            "board.pipeline.tags" => self.cmd_tags(&mut guard, args),
            "board.pipeline.rename" => self.cmd_rename(&mut guard, args),
            "board.pipeline.delete" => self.cmd_delete(&mut guard, args),
            "board.pipeline.heatmap" => self.cmd_heatmap(&mut guard, args),
            "board.pipeline.graph" => self.cmd_graph(&mut guard, args),
            "board.pipeline.detections" => self.cmd_detections(&mut guard).and_then(|answer| {
                only_parts(
                    answer,
                    args.get("parts").and_then(Value::as_str).unwrap_or(""),
                )
            }),
            "board.pipeline.mesh" => Ok(self.cmd_mesh(args)),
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
            let running: Vec<String> = guard
                .wanted
                .iter()
                .map(|w| w.name.clone())
                .chain(guard.active_runs.iter().map(|r| r.graph.clone()))
                .collect();
            guard.store.keep_running(running);
            self.tell_list(&mut guard);
            self.runs_gen.fetch_add(1, Ordering::Release);
        }
        res
    }

    fn ensure_client<'a>(&self, inner: &'a mut Inner) -> Result<&'a Client, String> {
        if inner.client.as_ref().is_some_and(Client::is_connected) {
            return inner.client.as_ref().ok_or_else(|| "disconnected".into());
        }
        if inner.client.take().is_some() {
            crate::faults::fault("daedalusd", "the connection is lost");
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
        // Not a client that connects again by itself: its calls wait until it has, with the pipelines locked.
        let endpoint = Endpoint::Unix(self.sock_path.clone());
        let client = Client::connect(endpoint, Options::default()).map_err(|e| {
            let why = format!("cannot connect to daedalusd: {e}");
            crate::faults::fault("daedalusd", &why);
            why
        })?;
        inner.connection += 1;
        crate::faults::clear("daedalusd");
        inner.client = Some(client);
        inner.client.as_ref().ok_or_else(|| "disconnected".into())
    }

    /// Brings what runs in line with what is to run: after the connection to daedalusd dropped, or a run ended by
    /// itself, the pipelines daedalusd no longer runs are started again, and so is what the board ran before it
    /// restarted. With nothing to do it costs nothing.
    fn settle(&self, inner: &mut Inner) {
        if inner.active_runs.is_empty() && inner.wanted.is_empty() {
            return;
        }
        let client = match self.ensure_client(inner) {
            Ok(client) => client.clone(),
            Err(_) => {
                // daedalusd may have the runs still, once it is back.
                let lost = std::mem::take(&mut inner.active_runs);
                inner.wanted.extend(lost.into_iter().map(|run| Wanted {
                    was: Some(run.clone()),
                    ..Wanted::now(run.graph)
                }));
                return;
            }
        };
        let reconnected = inner.connection != inner.matched;
        if self.check_runs.swap(false, Ordering::Relaxed) || reconnected {
            let Ok(Inspection::Host(host)) = client.inspect(InspectTarget::Host) else {
                self.check_runs.store(true, Ordering::Relaxed);
                return;
            };
            if inner.matched == 0 {
                // An earlier helios-api's runs: what it ran starts anew, with this one watching it.
                let names: Vec<&str> = inner.store.names().collect();
                let own = |id: RunId| inner.active_runs.iter().any(|r| r.run_id == id);
                for run in host.runs.iter().filter(|r| !own(r.run)) {
                    if run.session == client.session() && names.contains(&&*run.graph) {
                        let _ = client.stop(run.run, StopMode::Immediate);
                    }
                }
            }
            let has = |run: &ActivePipeline| {
                host.runs.iter().any(|r| {
                    r.run == run.run_id
                        && r.state == RunState::Running
                        && (!reconnected || r.graph == run.made_as)
                })
            };
            let (kept, lost): (Vec<_>, Vec<_>) = std::mem::take(&mut inner.active_runs)
                .into_iter()
                .partition(&has);
            inner.active_runs = kept;
            for run in lost {
                crate::faults::note(&format!(
                    "pipeline {}: run {} ended; starting it again",
                    run.graph, run.run_id
                ));
                let mut again = Wanted::now(run.graph);
                if !reconnected && run.since.elapsed() < SETTLED_AFTER {
                    again.due += RESTART_AFTER;
                }
                inner.wanted.push(again);
            }
            let mut wanted = std::mem::take(&mut inner.wanted);
            wanted.retain_mut(|w| match w.was.take() {
                Some(run) if has(&run) => {
                    inner.active_runs.push(run);
                    false
                }
                _ => true,
            });
            inner.wanted = wanted;
            inner.matched = inner.connection;
        }

        let now = Instant::now();
        let restore = self.start.restore(now);
        let mut restored_one = false;
        for mut w in std::mem::take(&mut inner.wanted) {
            if w.due > now {
                inner.wanted.push(w);
                continue;
            }
            if w.restored {
                match &restore {
                    crate::start_gate::Restore::Wait => {
                        w.due = now + Duration::from_secs(1);
                        inner.wanted.push(w);
                        continue;
                    }
                    crate::start_gate::Restore::Drop(why) => {
                        crate::faults::note(&format!("pipeline {}: {why}", w.name));
                        continue;
                    }
                    // One at a time: the board's heavy starts do not all come at once.
                    crate::start_gate::Restore::Go if restored_one => {
                        w.due = now + crate::start_gate::APART;
                        inner.wanted.push(w);
                        continue;
                    }
                    crate::start_gate::Restore::Go => {
                        restored_one = true;
                        w.restored = false;
                    }
                }
            }
            w.tries = w.tries.saturating_add(1);
            let settings = inner.store.settings(&w.name, &Value::Null);
            let own = inner.store.get(&w.name).is_some_and(|p| p.graph.is_some());
            let there = match &*settings.socket {
                "" => own || discover_styx_socket().is_some(),
                // One of several is enough: the others join as they come.
                _ if settings.cameras.iter().any(|s| Path::new(s).exists()) => true,
                socket => Path::new(socket).exists(),
            };
            if !there {
                if w.tries == CAMERA_LOOKS {
                    let camera = match &*settings.socket {
                        "" => "a camera".to_owned(),
                        socket => format!("the camera {socket}"),
                    };
                    crate::faults::fault(
                        &format!("pipeline {}", w.name),
                        &format!("waiting for {camera}"),
                    );
                }
                w.due = now + CAMERA_LOOK;
                inner.wanted.push(w);
            } else if self.run(inner, &w.name, &settings, true).is_err() {
                w.due = now + Duration::from_secs(1 << w.tries.min(5));
                inner.wanted.push(w);
            }
        }
    }

    /// `name`'s graph with `settings`: the user's own as they stored it, on the settings' camera when they name one,
    /// or the preset it is built from.
    fn make(
        &self,
        client: &Client,
        inner: &Inner,
        name: &str,
        settings: &Settings,
    ) -> Result<Made, String> {
        let mut made = self.make_whole(client, inner, name, settings)?;
        if made.cameras.is_empty() {
            made.cameras.push(RunCamera {
                mount: self.mount_of(inner, &made.socket),
                socket: made.socket.clone(),
            });
        }
        if settings.layout == "none" {
            made.json = without_layout(&made.json)?;
        }
        if let Some(tags) = inner.tags.get(name) {
            made.json = with_tags(&made.json, tags)?;
        }
        made.intrinsics = depth_intrinsics(&made.json, &self.calibrations, &made.socket);
        made.depth_source = depth_source(&made.json);
        Ok(made)
    }

    /// Where the camera at `socket` sits on the robot: for now, else as it is kept.
    fn mount_of(&self, inner: &Inner, socket: &str) -> Option<Value> {
        let stream = crate::calibration::stream_of(socket);
        let kept = || crate::calibration::mount(&self.calibrations, &stream);
        inner.mounts.get(&stream).cloned().or_else(kept)
    }

    /// The tag graph that makes one pose of `settings`' cameras. Each needs its mount: a pose from a camera whose
    /// place on the robot is not known would pull the others' wrong.
    fn make_together(
        &self,
        client: &Client,
        inner: &Inner,
        settings: &Settings,
        made: &mut Made,
    ) -> Result<(), String> {
        if settings.cameras.len() > crate::multi_camera::MOST {
            return Err(format!(
                "one pose is made of {} cameras at most",
                crate::multi_camera::MOST
            ));
        }
        for socket in &settings.cameras {
            made.cameras.push(RunCamera {
                socket: socket.clone(),
                mount: self.mount_of(inner, socket),
            });
        }
        let mut cameras = Vec::new();
        for camera in &made.cameras {
            let mount = camera.mount.as_ref();
            let extrinsics = mount
                .and_then(crate::calibration::extrinsics_lit)
                .ok_or_else(|| {
                    format!(
                        "camera {} has no mount: say where it sits on the robot first (camera.mount.set)",
                        crate::calibration::stream_of(&camera.socket)
                    )
                })?;
            let calibration = camera_lit(&self.calibrations, &camera.socket);
            cameras.push((&*camera.socket, calibration, extrinsics));
        }
        made.json = crate::multi_camera::graph_json(&crate::multi_camera::Look {
            family: &made.family,
            tracked: settings.tracked,
            pyramid_level: settings.pyramid_level,
            tag_size_m: settings.tag_size_m,
            cameras,
            fuse_sensors: fuses_imu(host_has_plugin(client, LEMNOS_SOURCE_PLUGIN)),
        })?;
        Ok(())
    }

    /// [`Self::make`] with every tag the field has.
    fn make_whole(
        &self,
        client: &Client,
        inner: &Inner,
        name: &str,
        settings: &Settings,
    ) -> Result<Made, String> {
        let known = inner.store.get(name);
        let mut made = Made {
            json: String::new(),
            family: normalize_family(&settings.family),
            socket: settings.socket.clone(),
            cameras: Vec::new(),
            model_path: settings.model_path.clone(),
            labels_path: settings.labels_path.clone(),
            intrinsics: None,
            depth_source: None,
        };
        if let Some(graph) = known.and_then(|p| p.graph.as_ref()) {
            let mut graph = graph.clone();
            made.socket = put_on_camera(&mut graph, &settings.socket)
                .or_else(discover_styx_socket)
                .unwrap_or_default();
            made.json = graph.to_string();
            return Ok(made);
        }
        let preset = match known.and_then(|p| p.preset.as_deref()) {
            Some(preset) => preset,
            None if PRESETS.contains(&name) => name,
            None => DEFAULT_GRAPH_NAME,
        };
        if settings.cameras.len() > 1 {
            if preset != DEFAULT_GRAPH_NAME {
                return Err(format!("pipeline {name} runs on one camera"));
            }
            self.make_together(client, inner, settings, &mut made)?;
            return Ok(made);
        }
        if made.socket.is_empty() {
            let stereo = matches!(
                preset,
                STEREO_DEPTH_GRAPH_NAME | STEREO_MAPPING_3D_GRAPH_NAME
            );
            made.socket = stereo
                .then(discover_preferred_stereo_socket)
                .flatten()
                .or_else(discover_styx_socket)
                .ok_or("no live Styx camera socket found under /run/styx/cameras")?;
        }
        let socket = &*made.socket;
        let cam_lit = camera_lit(&self.calibrations, socket);
        let ext_lit = self
            .mount_of(inner, socket)
            .and_then(|transform| crate::calibration::extrinsics_lit(&transform));
        let fuse_sensors = || fuses_imu(host_has_plugin(client, LEMNOS_SOURCE_PLUGIN));
        let sbs_swap = settings.swap_eyes.unwrap_or(true);
        made.json = match preset {
            MAPPING_3D_GRAPH_NAME => build_mapping_3d_graph_json_with_sensors(
                socket,
                &made.family,
                settings.tracked,
                settings.pyramid_level,
                settings.tag_size_m,
                cam_lit,
                ext_lit,
                fuse_sensors(),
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
            ML_DETECT_GRAPH_NAME | ML_CLASSIFY_GRAPH_NAME => {
                let classify = preset == ML_CLASSIFY_GRAPH_NAME;
                let (model, labels) = resolve_ml_paths(
                    &crate::models::models_dir(),
                    settings.model_path.as_deref(),
                    settings.labels_path.as_deref(),
                    classify,
                    &settings.accelerator,
                );
                let json = if classify {
                    build_ml_classify_graph_json(
                        socket,
                        &model,
                        &labels,
                        settings.top_k,
                        &settings.accelerator,
                    )?
                } else {
                    build_ml_detect_graph_json(
                        socket,
                        &model,
                        &labels,
                        settings.confidence,
                        &settings.accelerator,
                    )?
                };
                made.model_path = (!model.is_empty()).then_some(model);
                made.labels_path = (!labels.is_empty()).then_some(labels);
                json
            }
            _ => build_apriltag_graph_json_with_sensors(
                socket,
                &made.family,
                settings.tracked,
                settings.pyramid_level,
                settings.tag_size_m,
                cam_lit,
                ext_lit,
                fuse_sensors(),
            )?,
        };
        Ok(made)
    }

    /// Runs pipeline `name` with `settings`, in place of its own run and, unless `additive`, of every other. What
    /// runs goes on when the graph cannot be made, and is started again when daedalusd does not start this one.
    fn run(
        &self,
        inner: &mut Inner,
        name: &str,
        settings: &Settings,
        additive: bool,
    ) -> Result<ActivePipeline, String> {
        let started = self.try_run(inner, name, settings, additive);
        let fault = format!("pipeline {name}");
        match &started {
            Ok(active) => {
                crate::faults::clear(&fault);
                crate::faults::note(&format!(
                    "pipeline {name}: run {} started on {}",
                    active.run_id, active.socket
                ));
            }
            Err(why) => crate::faults::fault(&fault, why),
        }
        started
    }

    fn try_run(
        &self,
        inner: &mut Inner,
        name: &str,
        settings: &Settings,
        additive: bool,
    ) -> Result<ActivePipeline, String> {
        let client = self.ensure_client(inner)?.clone();
        let made = self.make(&client, inner, name, settings)?;
        let stored = put_graph(&client, name, &made.json)?;
        // A graph of the user's own stored before daedalusd filled `requires` gains them.
        inner.store.fill_requires(name, &stored);
        let replaced: Vec<ActivePipeline>;
        (replaced, inner.active_runs) = std::mem::take(&mut inner.active_runs)
            .into_iter()
            .partition(|r| !additive || r.graph == name);
        for run in &replaced {
            let _ = client.stop(run.run_id, StopMode::Immediate);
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
            inner.wanted.extend(
                replaced
                    .into_iter()
                    .filter(|r| r.graph != name)
                    .map(|r| Wanted::now(r.graph)),
            );
            format!("daedalusd start failed: {e}")
        })?;
        inner.wanted.retain(|w| additive && w.name != name);
        let active = ActivePipeline {
            graph: name.to_owned(),
            made_as: name.to_owned(),
            run_id,
            since: Instant::now(),
            family: made.family,
            tracked: settings.tracked,
            pyramid_level: settings.pyramid_level,
            tag_size_m: settings.tag_size_m,
            socket: made.socket,
            cameras: made.cameras,
            model_path: made.model_path,
            labels_path: made.labels_path,
            confidence: settings.confidence,
            top_k: settings.top_k,
            accelerator: settings.accelerator.clone(),
            intrinsics: made.intrinsics,
            depth_source: made.depth_source,
        };
        inner.active_runs.push(active.clone());
        Ok(active)
    }

    /// After a calibration or the mount of `stream` is stored: the running pipelines HeliOS built that read that
    /// stream take it, with no restart. Says whether they did.
    pub fn reload_for_stream(&self, stream: &str) -> &'static str {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        if inner.active_runs.is_empty() {
            return "not running";
        }
        let matching: Vec<ActivePipeline> = inner
            .active_runs
            .iter()
            .filter(|a| {
                let mut all = a.cameras.iter();
                all.any(|c| crate::calibration::stream_of(&c.socket) == stream)
            })
            .cloned()
            .collect();
        if matching.is_empty() {
            return "running on another camera";
        }
        let mut reloaded = false;
        for run in matching {
            if inner
                .store
                .get(&run.graph)
                .is_some_and(|p| p.graph.is_some())
            {
                continue;
            }
            let settings = inner.store.settings(&run.graph, &Value::Null);
            match self.remake(inner, &run, &settings) {
                Ok(()) => reloaded = true,
                Err(why) => {
                    crate::faults::note(&format!(
                        "pipeline {}: not reloaded ({why}); started again",
                        run.graph
                    ));
                    reloaded |= self.run(inner, &run.graph, &settings, true).is_ok();
                }
            }
        }
        if reloaded {
            self.runs_gen.fetch_add(1, Ordering::Release);
            "reloaded with it"
        } else {
            "not reloaded"
        }
    }

    /// Where the camera of `stream` sits for now, over where it is kept; none: as kept. Says what the running
    /// pipelines did with it.
    pub fn set_mount(&self, stream: &str, transform: Option<Value>) -> &'static str {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let was = match transform {
                Some(transform) => {
                    let same = inner.mounts.get(stream) == Some(&transform);
                    inner.mounts.insert(stream.to_owned(), transform);
                    same
                }
                None => inner.mounts.remove(stream).is_none(),
            };
            if was {
                return "as it was";
            }
        }
        self.reload_for_stream(stream)
    }

    /// Where the camera of `stream` sits for now, if that is not where it is kept.
    pub fn mount(&self, stream: &str) -> Option<Value> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.mounts.get(stream).cloned()
    }

    /// `board.pipeline.tags`: the tags a pipeline's field solve is held to, from now until helios-api restarts.
    fn cmd_tags(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| inner.primary_active().map(|a| &*a.graph))
            .ok_or("no pipeline runs: name one")?
            .to_owned();
        let mut tags = args
            .get("tags")
            .and_then(Value::as_array)
            .ok_or("board.pipeline.tags requires `tags`")?
            .iter()
            .map(|id| id.as_u64().and_then(|id| u32::try_from(id).ok()))
            .collect::<Option<Vec<u32>>>()
            .ok_or("`tags` are tag numbers")?;
        tags.sort_unstable();
        tags.dedup();
        let before = if tags.is_empty() {
            inner.tags.remove(&name)
        } else {
            inner.tags.insert(name.clone(), tags.clone())
        };
        if before.as_deref().unwrap_or_default() != tags
            && let Some(run) = inner.active_runs.iter().find(|r| r.graph == name).cloned()
        {
            let settings = inner.store.settings(&name, &Value::Null);
            if let Err(why) = self.remake(inner, &run, &settings) {
                match before {
                    Some(before) => inner.tags.insert(name, before),
                    None => inner.tags.remove(&name),
                };
                return Err(why);
            }
        }
        Ok(json!({ "ok": true, "name": name, "tags": tags }))
    }

    /// Makes `run`'s graph again with `settings` and takes it into the run as it goes.
    fn remake(
        &self,
        inner: &mut Inner,
        run: &ActivePipeline,
        settings: &Settings,
    ) -> Result<(), String> {
        let client = self.ensure_client(inner)?.clone();
        let mut settings = settings.clone();
        // The camera it runs on stays; a graph of the user's own names its cameras itself.
        if inner
            .store
            .get(&run.graph)
            .is_none_or(|p| p.graph.is_none())
        {
            settings.socket = run.socket.clone();
            settings.cameras = match &*run.cameras {
                [] | [_] => Vec::new(),
                several => several.iter().map(|c| c.socket.clone()).collect(),
            };
        }
        let made = self.make(&client, inner, &run.graph, &settings)?;
        put_graph(&client, &run.graph, &made.json)?;
        client
            .reload(run.run_id, &run.graph)
            .map_err(|e| format!("reload failed: {e}"))?;
        for active in &mut inner.active_runs {
            if active.run_id == run.run_id {
                active.made_as = run.graph.clone();
                active.cameras = made.cameras.clone();
                active.intrinsics = made.intrinsics;
                active.depth_source = made.depth_source;
            }
        }
        Ok(())
    }

    fn cmd_list(&self, inner: &mut Inner) -> Result<Value, String> {
        self.settle(inner);
        let client = match self.ensure_client(inner) {
            Ok(c) => c,
            Err(reason) => {
                return Ok(json!({
                    "available": false,
                    "reason": reason,
                    "pipelines": inner.store.listed(&[]),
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
                "cameras": a.cameras.iter().map(|c| &*c.socket).collect::<Vec<_>>(),
                "model_path": a.model_path,
                "labels_path": a.labels_path,
                "confidence": a.confidence,
                "top_k": a.top_k,
                "accelerator": a.accelerator,
            })
        };
        let active_val = inner.primary_active().map(to_active_val);
        let active_runs_val: Vec<Value> = inner.active_runs.iter().map(to_active_val).collect();
        // The host's stored graphs and the board's other pipelines, the host's runs, and its plugins.
        let part = |key: &str| host_json.get(key).cloned().unwrap_or_else(|| json!([]));
        let mut graphs = part("graphs").as_array().cloned().unwrap_or_default();
        for name in inner.store.names() {
            if !graphs.iter().any(|g| g.as_str() == Some(name)) {
                graphs.push(Value::String(name.to_owned()));
            }
        }
        let pipelines = inner.store.listed(&inner.running());
        Ok(json!({
            "available": true,
            "pipelines": pipelines,
            "graphs": graphs,
            "runs": part("runs"),
            "plugins": part("plugins"),
            "active": active_val,
            "active_runs": active_runs_val,
            "camera_socket": discover_styx_socket(),
        }))
    }

    fn cmd_activate(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let name = ["name", "graph"]
            .iter()
            .find_map(|key| args.get(key)?.as_str().filter(|s| !s.is_empty()))
            .unwrap_or(DEFAULT_GRAPH_NAME);
        let additive = args
            .get("additive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        crate::pipeline_store::Settings::check(args)?;
        let settings = inner.store.settings(name, args);
        let active = self.run(inner, name, &settings, additive)?;
        inner.store.keep_settings(name, &settings);
        Ok(started_json(&active))
    }

    fn cmd_stop(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let name = ["name", "graph"].iter().find_map(|key| {
            args.get(key)?
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
        let stopped = self.stop(inner, name);
        Ok(match stopped.last() {
            Some(last) => json!({ "ok": true, "stopped": last.graph, "run_id": last.run_id }),
            None => json!({ "ok": true, "stopped": Value::Null }),
        })
    }

    /// Stops pipeline `name`, or every one without a name, running or to run; answers the runs stopped.
    fn stop(&self, inner: &mut Inner, name: Option<&str>) -> Vec<ActivePipeline> {
        inner.wanted.retain(|w| name.is_some_and(|n| w.name != n));
        let stopped: Vec<ActivePipeline>;
        (stopped, inner.active_runs) = std::mem::take(&mut inner.active_runs)
            .into_iter()
            .partition(|r| name.is_none_or(|n| r.graph == n));
        for run in &stopped {
            if let Some(client) = inner.client.as_ref() {
                let _ = client.stop(run.run_id, StopMode::Immediate);
            }
            crate::faults::note(&format!(
                "pipeline {}: run {} stopped",
                run.graph, run.run_id
            ));
        }
        stopped
    }

    fn cmd_deploy(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        crate::pipeline_store::Settings::check(args)?;
        let Some(text) = args
            .get("graph_json")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return self.cmd_activate(inner, args);
        };
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GRAPH_NAME);
        let flag = |key: &str, default| args.get(key).and_then(Value::as_bool).unwrap_or(default);
        let graph: Value =
            serde_json::from_str(text).map_err(|e| format!("`graph_json` is not JSON: {e}"))?;
        let client = self.ensure_client(inner)?;
        // daedalusd refuses a document whose `requires` the board cannot meet, before storing it; its reason goes
        // back whole.
        let diags = client.put_graph(name, text).map_err(|e| put_refused(&e))?;
        if diags.iter().any(|d| d.severity == Severity::Error) {
            return Ok(json!({ "ok": false, "diagnostics": djson::diagnostics(&diags) }));
        }
        // What the board keeps says what it needs, whether or not the document sent did.
        let stored = stored_document(client, name)?;
        inner.store.keep_graph(name, with_requires(graph, &stored));
        // The document names its own camera, unless this call names another.
        let mut settings = inner.store.settings(name, &Value::Null);
        settings.socket.clear();
        settings.take(args);
        inner.store.keep_settings(name, &settings);
        if !flag("activate", true) {
            return Ok(json!({ "ok": true, "graph": name }));
        }
        let active = self.run(inner, name, &settings, flag("additive", false))?;
        Ok(json!({ "ok": true, "graph": name, "run_id": active.run_id }))
    }

    fn cmd_patch(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let named = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let name = named
            .or_else(|| inner.primary_active().map(|a| &*a.graph))
            .unwrap_or(DEFAULT_GRAPH_NAME)
            .to_owned();
        if inner.store.get(&name).is_some_and(|p| p.graph.is_some()) {
            return Err(format!(
                "`{name}` is a graph of your own: its settings are in its document (board.pipeline.deploy)"
            ));
        }
        crate::pipeline_store::Settings::check(args)?;
        let mut settings = inner.store.settings(&name, args);
        let active = {
            let camera = settings.socket.clone();
            // The camera it runs on stays.
            if let Some(run) = inner.active_runs.iter().find(|r| r.graph == name) {
                settings.socket = run.socket.clone();
            }
            // Patching preserves other concurrent runs when more than one pipeline is active.
            let keep_others = inner.active_runs.len() > 1;
            let active = self.run(inner, &name, &settings, keep_others)?;
            settings.socket = camera;
            active
        };
        inner.store.keep_settings(&name, &settings);
        let mut answer = started_json(&active);
        answer.as_object_mut().expect("an object").remove("socket");
        Ok(answer)
    }

    fn cmd_rename(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let name = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("board.pipeline.rename requires `{key}`"))
        };
        let (from, to) = (name("from")?, name("to")?);
        let kept = inner.store.get(from).is_some();
        if from != to && inner.store.get(to).is_some() {
            return Err(format!("there is already a pipeline `{to}`"));
        }
        let renamed = self
            .ensure_client(inner)
            .and_then(|c| c.rename_graph(from, to).map_err(|e| e.to_string()));
        // One the board keeps is put into daedalusd when it next starts; another is daedalusd's alone.
        if let (Err(why), false) = (renamed, kept) {
            return Err(format!("rename_graph failed: {why}"));
        }
        if from != to && kept {
            inner.store.rename(from, to);
            if let Some(tags) = inner.tags.remove(from) {
                inner.tags.insert(to.to_owned(), tags);
            }
        }
        for active in &mut inner.active_runs {
            if active.graph == from {
                active.graph = to.to_owned();
            }
        }
        for wanted in &mut inner.wanted {
            if wanted.name == from {
                wanted.name = to.to_owned();
            }
        }
        Ok(json!({ "ok": true, "from": from, "to": to }))
    }

    fn cmd_delete(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "board.pipeline.delete requires `name`".to_owned())?;
        self.stop(inner, Some(name));
        let kept = inner.store.get(name).is_some();
        let deleted = self
            .ensure_client(inner)
            .and_then(|c| c.delete_graph(name).map_err(|e| e.to_string()));
        if let (Err(why), false) = (deleted, kept) {
            return Err(format!("delete_graph failed: {why}"));
        }
        if kept {
            inner.store.delete(name);
            inner.tags.remove(name);
        }
        Ok(json!({ "ok": true, "deleted": name }))
    }

    /// Pipeline `name`'s graph document as the board holds it, `requires` filled: a graph of the user's own as
    /// stored; a preset as it runs, or, when it does not, as made now from its settings and camera.
    fn cmd_graph(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        self.settle(inner);
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| inner.primary_active().map(|a| &*a.graph))
            .unwrap_or(DEFAULT_GRAPH_NAME)
            .to_owned();
        let known = inner.store.get(&name);
        if known.is_none() && !PRESETS.contains(&&*name) {
            return Err(format!("no pipeline `{name}`"));
        }
        let preset = known
            .map_or(Some(&*name), |p| p.preset.as_deref())
            .map(str::to_owned);
        let own = known.and_then(|p| p.graph.clone());
        let client = self.ensure_client(inner)?.clone();
        let document = match own {
            Some(graph) if graph.get("requires").is_some() => graph,
            Some(graph) => {
                let stored = put_graph(&client, &name, &graph.to_string())?;
                inner.store.fill_requires(&name, &stored);
                with_requires(graph, &stored)
            }
            None if inner.running().contains(&&*name) => stored_document(&client, &name)?,
            None => {
                let settings = inner.store.settings(&name, &Value::Null);
                let made = self.make(&client, inner, &name, &settings)?;
                put_graph(&client, &name, &made.json)?
            }
        };
        Ok(json!({ "name": name, "preset": preset, "document": document }))
    }

    fn cmd_heatmap(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        self.settle(inner);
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
    /// The live map's mesh pieces and submap poses that came after `since` (`board.pipeline.mesh`).
    fn cmd_mesh(&self, args: &Value) -> Value {
        let since = args["since"].as_u64().unwrap_or(0);
        let most = args["max_bytes"]
            .as_u64()
            .map_or(crate::mesh::ANSWER_BYTES, |n| n as usize)
            .clamp(4096, crate::mesh::ANSWER_BYTES);
        self.mesh
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .since(since, most)
    }

    fn cmd_detections(&self, inner: &mut Inner) -> Result<Value, String> {
        self.settle(inner);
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
        let faults = self
            .run_faults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut answer = latest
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
            });
        with_faults(&mut answer, &faults);
        Ok(answer)
    }
}

/// A daedalusd fault as `runs[].fault` gives it: the node at fault (or the nodes its step runs), its reason as the
/// node gave it, and how many steps in a row failed.
/// `node` is the name the user knows: the label of the one node the faulting step covers. A step that runs a
/// plugin's node names its host as `fault.node` ("host#0", on Raze #2 2026-12-12) and the node only in `covers`.
fn fault_json(fault: &daedalus_client::protocol::FaultEvent) -> Value {
    let node = match (fault.covers.as_slice(), &fault.node) {
        ([one], _) => one.clone(),
        (_, Some(node)) => node.clone(),
        (many, None) => many.join(", "),
    };
    json!({
        "node": node,
        "reason": fault.reason,
        "consecutive": fault.consecutive,
    })
}

/// Sets each of `result`'s `runs[]` its `fault`: the run's latest fault since its last result, or null.
fn with_faults(result: &mut Value, faults: &BTreeMap<RunId, Value>) {
    if let Some(runs) = result.get_mut("runs").and_then(Value::as_array_mut) {
        for run in runs {
            let fault = run["run_id"]
                .as_u64()
                .and_then(|id| faults.get(&id))
                .cloned()
                .unwrap_or(Value::Null);
            run["fault"] = fault;
        }
    }
}

/// What a call that started `active` answers.
fn started_json(active: &ActivePipeline) -> Value {
    json!({
        "ok": true,
        "graph": active.graph,
        "run_id": active.run_id,
        "family": active.family,
        "tracked": active.tracked,
        "pyramid_level": active.pyramid_level,
        "tag_size_m": active.tag_size_m,
        "socket": active.socket,
        "cameras": active.cameras.iter().map(|c| &*c.socket).collect::<Vec<_>>(),
        "model_path": active.model_path,
        "labels_path": active.labels_path,
        "confidence": active.confidence,
        "top_k": active.top_k,
        "accelerator": active.accelerator,
    })
}

/// Why daedalusd did not take a graph: its own words when it refused the graph ("graph `NAME` was not stored: ..."),
/// which name the node, the port and the rule; otherwise what went wrong with the call.
fn put_refused(error: &impl std::fmt::Display) -> String {
    let text = error.to_string();
    match text.find("graph `") {
        Some(at) if text.contains("was not stored") => text[at..].to_owned(),
        _ => format!("daedalusd put_graph failed: {text}"),
    }
}

/// Puts a graph into daedalusd; its first error, if daedalusd finds one. Gives the document daedalusd stored.
fn put_graph(client: &Client, name: &str, json: &str) -> Result<Value, String> {
    let diags = client.put_graph(name, json).map_err(|e| put_refused(&e))?;
    match diags.iter().find(|d| d.severity == Severity::Error) {
        Some(error) => Err(format!("graph diagnostic: {}", error.message)),
        None => stored_document(client, name),
    }
}

/// The document daedalusd holds as graph `name`: its graph, with `requires` filled from what its nodes need (the
/// provider of each, once). It keeps no `metadata`.
fn stored_document(client: &Client, name: &str) -> Result<Value, String> {
    match client
        .inspect(InspectTarget::Graph(name.to_owned()))
        .map_err(|e| format!("daedalusd inspect graph failed: {e}"))?
    {
        Inspection::Graph { json, .. } => serde_json::from_str(&json)
            .map_err(|e| format!("daedalusd's document of `{name}` is not JSON: {e}")),
        _ => Err(format!(
            "daedalusd answered inspect graph `{name}` with something else"
        )),
    }
}

/// `sent` with the `requires` daedalusd found for it in `stored`: the rest (its camera, its `metadata`) as sent.
fn with_requires(mut sent: Value, stored: &Value) -> Value {
    if let Some(requires) = stored.get("requires") {
        sent["requires"] = requires.clone();
    }
    sent
}

/// The graph document `json` with its field solves' known tags held to `tags`. A document with no field solve is
/// refused.
/// The graph with no known tags: every solver's `known_tags` and every mapper's `layout` emptied, so a map starts in
/// the frame of the first tags it sees and no pose is placed on the field (a pipeline's `layout = "none"`).
/// Where the camera a graph's depth export (`eidos:export.depth_json`) reads comes from: `"calibration"`, the
/// calibration saved for `socket`'s stream; `"default"`, the nominal lens of an uncalibrated camera (or none given);
/// `"graph"`, numbers the graph sets itself. None when the graph exports no depth.
fn depth_intrinsics(json: &str, calibrations: &Path, socket: &str) -> Option<&'static str> {
    let graph: Value = serde_json::from_str(json).ok()?;
    let export = graph
        .pointer("/graph/nodes")?
        .as_array()?
        .iter()
        .find(|node| node["id"] == "eidos:export.depth_json")?;
    let Some(camera) = export.pointer("/consts/camera") else {
        return Some("default");
    };
    let as_json = |lit: Lit| serde_json::to_value(lit).ok();
    let saved = crate::calibration::newest(calibrations, &crate::calibration::stream_of(socket))
        .and_then(|saved| crate::calibration::calibration_lit(&saved))
        .and_then(as_json);
    Some(if saved.as_ref() == Some(camera) {
        "calibration"
    } else if as_json(default_camera_lit(socket)).as_ref() == Some(camera) {
        "default"
    } else {
        "graph"
    })
}

/// What makes a graph's depth, by the node it comes from: "ml" (a model on the frame, `eidos:ml.depth`), "stereo"
/// (`eidos:depth.stereo`), "mapping" (`eidos:dense.map`, from mono keyframes). None: no depth export, or a source
/// HeliOS does not know.
fn depth_source(json: &str) -> Option<&'static str> {
    let graph: Value = serde_json::from_str(json).ok()?;
    let nodes = graph.pointer("/graph/nodes")?.as_array()?;
    let has = |id: &str| nodes.iter().any(|node| node["id"] == id);
    if !has("eidos:export.depth_json") {
        return None;
    }
    [
        ("eidos:ml.depth", "ml"),
        ("eidos:depth.stereo", "stereo"),
        ("eidos:dense.map", "mapping"),
    ]
    .into_iter()
    .find_map(|(id, source)| has(id).then_some(source))
}

fn without_layout(json: &str) -> Result<String, String> {
    let mut graph: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    for node in graph
        .pointer_mut("/graph/nodes")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        for name in ["known_tags", "layout"] {
            if let Some(list) = node
                .pointer_mut(&format!("/consts/{name}/value"))
                .and_then(Value::as_array_mut)
            {
                list.clear();
            }
        }
    }
    serde_json::to_string(&graph).map_err(|e| e.to_string())
}

fn with_tags(json: &str, tags: &[u32]) -> Result<String, String> {
    let mut graph: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let mut solves = 0;
    for node in graph
        .pointer_mut("/graph/nodes")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let Some(known) = node
            .pointer_mut("/consts/known_tags/value")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        solves += 1;
        known.retain(|tag| {
            tag["value"].as_array().is_some_and(|fields| {
                fields.iter().any(|field| {
                    field["name"] == "id"
                        && field
                            .pointer("/value/value")
                            .and_then(Value::as_u64)
                            .is_some_and(|id| tags.iter().any(|t| u64::from(*t) == id))
                })
            })
        });
    }
    if solves == 0 {
        return Err("the pipeline has no field solve to hold to some tags".to_owned());
    }
    Ok(graph.to_string())
}

/// Puts every camera source of a graph document on `socket`, unless that is empty; the socket its first source
/// reads, if it has one.
fn put_on_camera(graph: &mut Value, socket: &str) -> Option<String> {
    let mut first = None;
    for node in graph.pointer_mut("/graph/nodes")?.as_array_mut()? {
        if node["id"] != "styx.source" {
            continue;
        }
        if !socket.is_empty() {
            node["consts"]["socket"] = json!({ "type": "str", "value": socket });
        }
        if first.is_none() {
            first = node
                .pointer("/consts/socket/value")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }
    first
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

/// The tag graph's robot pose ambiguity at and above which HeliOS does not call the pose valid. Below 0.2 on drive2
/// P1 (simulated drives with truth, the front camera through the board's own graph) the pose was within 0.23 m and
/// 2.3 degrees; from 0.4 to 0.6 its median was 0.31 m and from 0.6 up 2.25 m and 26 degrees: one or two coplanar tags
/// far off, solved as their mirror. Until Eidos's pose carries its covariance and the mirrored alternative (and a
/// better P1 score shows it), a pose this ambiguous goes out with `valid` false.
pub(crate) const AMBIGUITY_REFUSED: f64 = 0.4;

/// `pose` (the tag graph's `robot_pose`), with `valid` false, `refused` "ambiguity" and `why` when its `ambiguity` is
/// [`AMBIGUITY_REFUSED`] or more. Its numbers stay, so a reader that does its own filtering (the Limelight add-on,
/// publishing as a Limelight does) still has them.
pub(crate) fn refuse_ambiguous(mut pose: Value) -> Value {
    let ambiguity = pose["ambiguity"].as_f64().unwrap_or(0.0);
    if pose["valid"] == true && ambiguity >= AMBIGUITY_REFUSED {
        pose["valid"] = json!(false);
        pose["refused"] = json!("ambiguity");
        pose["why"] = json!(format!(
            "ambiguity {ambiguity:.2} is {AMBIGUITY_REFUSED} or more: its tags may be solved as their mirror"
        ));
    }
    pose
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
    let robot_pose = field("robot_pose").map(refuse_ambiguous).or_else(|| {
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
                "cameras": r.cameras.iter().map(|c| crate::calibration::stream_of(&c.socket)).collect::<Vec<_>>(),
                "rate_hz": rates.get(&r.run_id).copied(),
                "model_path": r.model_path,
                "accelerator": r.accelerator,
            })
        })
        .collect();
    let mut result = json!({
        "active": true,
        "graph": trigger.graph,
        "run_id": trigger.run_id,
        "camera": crate::calibration::stream_of(&trigger.socket),
        "apriltag_camera": apriltag_camera,
        "family": trigger.family,
        "tracked": trigger.tracked,
        "sequence": field("sequence"),
        "timestamp_ns": timestamp_ns,
        "ready_ns": (taken_ns > 0).then_some(taken_ns),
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
    });
    // Every camera by itself, of a pipeline that makes one pose of several.
    if let Some(cameras) = field("cameras") {
        result["cameras"] = cameras;
    }
    result
}

fn discover_styx_socket() -> Option<String> {
    let entries = fs::read_dir(styx_camera_dir()).ok()?;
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

pub(crate) fn default_known_tags_lit(tag_size_m: f64) -> Lit {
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

/// The plugin that gives a graph the board's IMU (`lemnos.imu`, `lemnos.orientation`).
const LEMNOS_SOURCE_PLUGIN: &str = "lemnos-daedalus-source";

/// Whether the board's own graphs (tags, multi-camera tags, mapping) fuse the IMU. Off for now, whatever the host
/// has: `eidos:localization.imu_fuse` as pinned takes the IMU chip's own yaw and orientation with no mounting, and the
/// chip sits turned on a Raze (its x is up), so a fused pose is wrong on a turning robot and off in roll and pitch
/// standing still. It comes back on with Eidos's heading about up and the board's `board_from_imu`, in the commit
/// whose drive2 score shows the fused pose beating tags alone with the IMU mounted as on the board.
const FUSE_IMU: bool = false;

fn fuses_imu(host_has_imu_source: bool) -> bool {
    FUSE_IMU && host_has_imu_source
}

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

pub(crate) fn lemnos_sensor_nodes() -> (NodeDoc, NodeDoc, NodeDoc) {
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
    let Ok(entries) = fs::read_dir(styx_camera_dir()) else {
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

/// Resolves `(model_path, labels_path)` for `ml-detect-live` / `ml-classify-live`: accepts either
/// explicit full paths or filenames relative to `models_dir`, and auto-discovers the best matching
/// `.tflite` + labels file in `models_dir` when omitted. A model compiled for the Edge TPU (`edgetpu` in its name)
/// is the one picked for `accelerator` "npu" and never for "cpu"; "auto" takes either.
fn resolve_ml_paths(
    models_dir: &std::path::Path,
    explicit_model: Option<&str>,
    explicit_labels: Option<&str>,
    prefer_classify: bool,
    accelerator: &str,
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
            let lower_name = |p: &std::path::PathBuf| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase()
            };
            let edgetpu = |lower: &str| lower.contains("edgetpu");
            let fits_accelerator = |lower: &str| match accelerator.trim() {
                "npu" => edgetpu(lower),
                "cpu" => !edgetpu(lower),
                _ => true,
            };
            let detector = |lower: &str| {
                lower.contains("yolo") || lower.contains("det") || lower.contains("ssd")
            };
            let preferred = tflites.iter().find(|p| {
                let lower = lower_name(p);
                fits_accelerator(&lower)
                    && if prefer_classify {
                        !detector(&lower)
                            && (lower.contains("mobilenet")
                                || lower.contains("classif")
                                || lower.contains("efficientnet")
                                || lower.contains("resnet"))
                    } else {
                        detector(&lower)
                    }
            });
            preferred
                .or_else(|| tflites.iter().find(|p| fits_accelerator(&lower_name(p))))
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

/// The fields of a detections answer a caller can ask for by name (`parts`); the others always come.
const DETECTION_PARTS: &[&str] = &[
    "detections",
    "poses",
    "robot_pose",
    "map",
    "depth",
    "ml",
    "mesh",
    "cameras",
    "runs",
];

/// A detections answer with only the `parts` named (comma-separated; empty: all of it). A part not named comes
/// empty: `[]` for `detections` and `poses`, null for the rest, so the answer keeps its shape.
fn only_parts(mut answer: Value, parts: &str) -> Result<Value, String> {
    let wanted: Vec<&str> = parts
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if wanted.is_empty() {
        return Ok(answer);
    }
    if let Some(bad) = wanted.iter().find(|p| !DETECTION_PARTS.contains(p)) {
        return Err(format!(
            "`parts`: `{bad}` is not a part of the answer (the parts are {})",
            DETECTION_PARTS.join(", ")
        ));
    }
    if let Some(obj) = answer.as_object_mut() {
        for part in DETECTION_PARTS {
            if !wanted.contains(part)
                && let Some(value) = obj.get_mut(*part)
            {
                *value = if matches!(*part, "detections" | "poses") {
                    json!([])
                } else {
                    Value::Null
                };
            }
        }
    }
    Ok(answer)
}

/// Whether a live map's sample is a delta: its `keyframes` and `tags` both there and empty, and `points` only that
/// tick's new ones. Anything else is a snapshot, the whole map.
fn is_map_delta(map: &Value) -> bool {
    let empty = |key: &str| {
        map.get(key)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    };
    empty("keyframes") && empty("tags")
}

/// The map the detections call answers: the last snapshot of the same camera's map with the points of every delta
/// since, and the newest delta's state, pose and frame. A snapshot replaces it.
fn merge_map(prev: Option<Value>, new: Value) -> Value {
    if !is_map_delta(&new) {
        return new;
    }
    let Some(mut base) = prev.filter(|p| p.is_object() && p.get("camera") == new.get("camera"))
    else {
        return new;
    };
    if let (Some(base_obj), Value::Object(new_obj)) = (base.as_object_mut(), new) {
        for (key, value) in new_obj {
            match key.as_str() {
                "keyframes" | "tags" => {}
                "points" => {
                    let Value::Array(points) = value else {
                        continue;
                    };
                    match base_obj.get_mut("points") {
                        Some(Value::Array(have)) => have.extend(points),
                        _ => {
                            base_obj.insert(key, Value::Array(points));
                        }
                    }
                }
                _ => {
                    base_obj.insert(key, value);
                }
            }
        }
    }
    base
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_call_keeps_the_whole_map_across_deltas() {
        let snapshot = json!({"camera": "c", "state": "tracking", "frame": 1,
            "points": [[0, 0, 0], [1, 0, 0]], "keyframes": [{"id": 0}], "tags": [{"id": 3}]});
        let delta = json!({"camera": "c", "state": "lost", "frame": 2,
            "points": [[2, 0, 0]], "keyframes": [], "tags": []});
        let merged = merge_map(Some(snapshot.clone()), delta.clone());
        assert_eq!(merged["points"].as_array().unwrap().len(), 3);
        assert_eq!(merged["keyframes"], json!([{"id": 0}]));
        assert_eq!(merged["tags"], json!([{"id": 3}]));
        assert_eq!(
            (merged["state"].clone(), merged["frame"].clone()),
            (json!("lost"), json!(2))
        );
        // The next delta adds to the merged map; a snapshot replaces it.
        let again = merge_map(Some(merged), delta.clone());
        assert_eq!(again["points"].as_array().unwrap().len(), 4);
        let fresh =
            json!({"camera": "c", "points": [[9, 9, 9]], "keyframes": [{"id": 1}], "tags": []});
        assert_eq!(merge_map(Some(again), fresh.clone()), fresh);
        // Nothing to add to (another camera's map, or none): the delta stands as it is.
        let other = json!({"camera": "d", "points": [], "keyframes": [{"id": 0}], "tags": []});
        assert_eq!(merge_map(Some(other), delta.clone()), delta);
        assert_eq!(merge_map(None, delta.clone()), delta);
    }

    /// A depth export names its maker by the node: ml.depth, depth.stereo, dense.map; no export, no source.
    #[test]
    fn depth_source_names_the_node_the_depth_comes_from() {
        let socket = "/run/styx/cameras/cam0.isp1.sock";
        let camera = default_camera_lit(socket);
        let mono = build_mono_depth_graph_json(socket, camera.clone(), None).unwrap();
        assert_eq!(depth_source(&mono), Some("mapping"));
        let stereo = build_stereo_depth_graph_json(socket, socket, camera).unwrap();
        assert_eq!(depth_source(&stereo), Some("stereo"));
        let ml =
            r#"{"graph":{"nodes":[{"id":"eidos:ml.depth"},{"id":"eidos:export.depth_json"}]}}"#;
        assert_eq!(depth_source(ml), Some("ml"));
        assert_eq!(
            depth_source(r#"{"graph":{"nodes":[{"id":"eidos:depth.stereo"}]}}"#),
            None
        );
    }

    /// A depth sample says where its lens came from: the nominal one until a calibration is saved for the
    /// stream, then that calibration; a graph's own numbers are its own; a graph with no depth export says nothing.
    #[test]
    fn depth_intrinsics_name_where_the_lens_came_from() {
        let socket = "/run/styx/cameras/cam0.isp1.sock";
        let root =
            std::env::temp_dir().join(format!("helios-depth-intrinsics-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mono = |camera: Lit| build_mono_depth_graph_json(socket, camera, None).unwrap();
        let nominal = mono(default_camera_lit(socket));
        assert_eq!(depth_intrinsics(&nominal, &root, socket), Some("default"));

        let saved = json!({ "fx": 512.5, "fy": 511.0, "cx": 318.0, "cy": 202.5, "width": 640, "height": 400 });
        let dir = root.join(crate::calibration::stream_of(socket));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("640x400.json"), saved.to_string()).unwrap();
        let calibrated = mono(crate::calibration::calibration_lit(&saved).unwrap());
        assert_eq!(
            depth_intrinsics(&calibrated, &root, socket),
            Some("calibration")
        );
        // Saved, but the running graph still reads the nominal lens until it is made again.
        assert_eq!(depth_intrinsics(&nominal, &root, socket), Some("default"));

        let own =
            mono(crate::calibration::calibration_lit(&json!({ "fx": 1.0, "fy": 1.0 })).unwrap());
        assert_eq!(depth_intrinsics(&own, &root, socket), Some("graph"));

        let tags = build_apriltag_graph_json(
            socket,
            "apriltag_36h11",
            true,
            1,
            0.1651,
            default_camera_lit(socket),
            None,
        )
        .unwrap();
        assert_eq!(depth_intrinsics(&tags, &root, socket), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_detections_answer_carries_only_the_parts_asked_for() {
        let answer = json!({"active": true, "sequence": 7, "detections": [{"id": 1}], "poses": [{"id": 1}],
            "robot_pose": {"x": 1}, "map": {"points": [[0, 0, 0]]}, "depth": {"w": 1}, "ml": null,
            "mesh": null, "cameras": null, "runs": [{"run_id": 1}]});
        assert_eq!(only_parts(answer.clone(), "").unwrap(), answer);
        let small = only_parts(answer.clone(), "robot_pose, poses").unwrap();
        assert_eq!(small["robot_pose"], json!({"x": 1}));
        assert_eq!(small["poses"], json!([{"id": 1}]));
        assert_eq!(
            (small["detections"].clone(), small["map"].clone()),
            (json!([]), Value::Null)
        );
        assert_eq!(
            (small["runs"].clone(), small["sequence"].clone()),
            (Value::Null, json!(7))
        );
        let err = only_parts(answer, "map,pointcloud").unwrap_err();
        assert!(
            err.contains("`pointcloud`") && err.contains("robot_pose"),
            "{err}"
        );
    }

    use super::*;

    /// A run's fault goes out on its `runs[]` entry (node, reason, failures in a row); a run without one says null.
    #[test]
    fn a_runs_fault_is_on_its_runs_entry() {
        let mut result = json!({"runs": [{"run_id": 4}, {"run_id": 5}]});
        let fault = daedalus_client::protocol::FaultEvent {
            run: 4,
            tick: 9769,
            step: 1,
            node: Some("host#0".to_owned()),
            covers: vec!["AI Image Classifier".to_owned()],
            consecutive: 25,
            reason: "the NPU link to lemnosd failed; retrying after a backoff".to_owned(),
            reason_cut: false,
            detail: String::new(),
            detail_cut: false,
            code: 1,
            own_code: false,
        };
        with_faults(&mut result, &BTreeMap::from([(4, fault_json(&fault))]));
        assert_eq!(
            result["runs"][0]["fault"],
            json!({"node": "AI Image Classifier", "reason": "the NPU link to lemnosd failed; retrying after a backoff", "consecutive": 25})
        );
        assert_eq!(result["runs"][1]["fault"], Value::Null);
    }

    /// A pose at or past the ambiguity floor is not valid and says why, with its numbers kept; one below it, or one
    /// already not valid, is as it came.
    #[test]
    fn an_ambiguous_pose_is_not_valid() {
        let pose = |a: f64| json!({ "valid": true, "ambiguity": a, "translation": [1.0, 2.0, 0.0], "inlier_tags": 1 });
        let refused = refuse_ambiguous(pose(0.94));
        assert_eq!(refused["valid"], false);
        assert_eq!(refused["refused"], "ambiguity");
        assert!(
            refused["why"].as_str().unwrap().contains("0.94"),
            "{refused}"
        );
        assert_eq!(refused["translation"], json!([1.0, 2.0, 0.0]));
        assert_eq!(refuse_ambiguous(pose(AMBIGUITY_REFUSED))["valid"], false);
        assert_eq!(refuse_ambiguous(pose(0.39)), pose(0.39));
        let invalid = json!({ "valid": false, "ambiguity": 0.9 });
        assert_eq!(refuse_ambiguous(invalid.clone()), invalid);
    }

    /// The board's own graphs leave the IMU out even on a host that has it, until imu_fuse takes the IMU's mounting
    /// (see [`FUSE_IMU`]): a fused pose from the chip's own yaw is wrong on a Raze.
    #[test]
    fn the_board_graphs_leave_the_imu_out_until_its_mounting_is_used() {
        assert!(!fuses_imu(true) && !fuses_imu(false));
    }

    /// Two cameras at one rate, the second's result always in hand last: both go out, each at its own pace.
    #[test]
    fn every_run_gives_its_results() {
        let (mut turns, start, gap) = (Turns::default(), Instant::now(), Duration::from_millis(30));
        let mut gave = BTreeMap::new();
        for tick in 0..120_u64 {
            turns.came(1, tick);
            turns.came(2, tick);
            let now = start + Duration::from_micros(tick * 8333);
            while let Some((run, ready)) = turns.next(now, gap) {
                assert_eq!(ready, tick, "the newest");
                *gave.entry(run).or_insert(0) += 1;
            }
        }
        assert_eq!(gave, BTreeMap::from([(1, 30), (2, 30)]));
        turns.came(1, 0);
        turns.keep(|run| run == 2);
        let later = start + Duration::from_secs(9);
        assert_eq!(turns.next(later, gap).map(|(run, _)| run), Some(2));
        assert!(turns.next(later, gap).is_none(), "run 1 ended");
    }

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
    fn layout_none_empties_every_known_tag_list() {
        let camera = default_camera_lit("cam0.isp1");
        let whole =
            build_mapping_3d_graph_json("cam0", "apriltag_36h11", true, 1, 0.1651, camera, None)
                .unwrap();
        let lists = |json: &str| -> Vec<usize> {
            let doc: Value = serde_json::from_str(json).unwrap();
            doc["graph"]["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|n| ["known_tags", "layout"].map(|k| n["consts"][k]["value"].clone()))
                .filter_map(|v| v.as_array().map(Vec::len))
                .collect()
        };
        let before = lists(&whole);
        assert!(before.len() >= 2 && before.iter().all(|n| *n > 0));
        let none = without_layout(&whole).unwrap();
        let after = lists(&none);
        assert_eq!(after.len(), before.len());
        assert!(after.iter().all(|n| *n == 0));
    }

    #[test]
    fn a_field_solve_is_held_to_the_tags_it_is_given() {
        let camera = default_camera_lit("cam0.isp1");
        let whole =
            build_apriltag_graph_json("cam0", "apriltag_36h11", true, 1, 0.1651, camera, None)
                .unwrap();
        let ids = |json: &str| -> Vec<u64> {
            let doc: Value = serde_json::from_str(json).unwrap();
            doc["graph"]["nodes"][3]["consts"]["known_tags"]["value"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tag| tag["value"][0]["value"]["value"].as_u64().unwrap())
                .collect()
        };
        assert!(ids(&whole).len() > 10);
        let some = with_tags(&whole, &[3, 7, 999]).unwrap();
        assert_eq!(ids(&some), [3, 7]);
        GraphDoc::parse(&some).expect("a graph document still");
        let none = GraphDoc::new(GraphBody {
            nodes: Vec::new(),
            edges: Vec::new(),
            groups: Vec::new(),
        });
        assert!(with_tags(&none.to_json().unwrap(), &[3]).is_err());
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
            made_as: "algae-tracker".into(),
            run_id: 7,
            since: Instant::now(),
            family: "apriltag_36h11".into(),
            tracked: true,
            pyramid_level: 1,
            tag_size_m: 0.1651,
            socket: "/run/styx/cameras/cam0.isp1.sock".into(),
            cameras: Vec::new(),
            model_path: None,
            labels_path: None,
            confidence: 0.25,
            top_k: 5,
            accelerator: "auto".into(),
            intrinsics: None,
            depth_source: None,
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
    fn ml_model_pick_follows_the_accelerator_and_keeps_detectors_out_of_classify() {
        let dir = std::env::temp_dir().join(format!("helios-ml-accel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in [
            "mobilenet_v1_1.0_224_quant.tflite",
            "mobilenet_v1_1.0_224_quant_edgetpu.tflite",
            "ssd_mobilenet_v2_coco_quant_postprocess.tflite",
            "ssd_mobilenet_v2_coco_quant_postprocess_edgetpu.tflite",
        ] {
            fs::write(dir.join(name), b"TFL3").unwrap();
        }
        fs::write(dir.join("coco_labels.txt"), b"0  person\n").unwrap();
        fs::write(dir.join("imagenet_labels.txt"), b"background\n").unwrap();
        let pick = |classify, accelerator| {
            let (model, labels) = resolve_ml_paths(&dir, None, None, classify, accelerator);
            let name = |p: String| p.rsplit('/').next().unwrap().to_owned();
            (name(model), name(labels))
        };

        let detect_npu = pick(false, "npu");
        assert_eq!(
            detect_npu.0,
            "ssd_mobilenet_v2_coco_quant_postprocess_edgetpu.tflite"
        );
        assert_eq!(detect_npu.1, "coco_labels.txt");
        assert_eq!(
            pick(false, "cpu").0,
            "ssd_mobilenet_v2_coco_quant_postprocess.tflite"
        );
        let classify_npu = pick(true, "npu");
        assert_eq!(classify_npu.0, "mobilenet_v1_1.0_224_quant_edgetpu.tflite");
        assert_eq!(classify_npu.1, "imagenet_labels.txt");
        assert_eq!(pick(true, "cpu").0, "mobilenet_v1_1.0_224_quant.tflite");
        assert_eq!(pick(true, " cpu ").0, "mobilenet_v1_1.0_224_quant.tflite");
        let _ = fs::remove_dir_all(&dir);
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

        let (det_m, det_l) = resolve_ml_paths(&dir, None, None, false, "auto");
        assert!(det_m.ends_with("yolov8n_int8.tflite"));
        assert!(det_l.ends_with("yolov8n_int8.txt"));

        let (cls_m, cls_l) = resolve_ml_paths(&dir, None, None, true, "auto");
        assert!(cls_m.ends_with("mobilenet_v1_quant.tflite"));
        assert!(cls_l.ends_with("imagenet_labels.txt"));

        let (exp_m, _) =
            resolve_ml_paths(&dir, Some("mobilenet_v1_quant.tflite"), None, false, "auto");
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
