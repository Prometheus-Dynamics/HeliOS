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
    Diagnostic, ErrorCode, EventBody, EventKinds, InspectTarget, Inspection, RunId, RunState,
    Severity, StartConfig, StopMode, TelemetryLevel, TypedValue, WatchTarget,
};
use daedalus_client::{Client, ClientError, Endpoint, Options, WatchPoll, json as djson};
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
pub(crate) const LOCALIZATION_GRAPH_NAME: &str = "localization-live";
const MAPPING_3D_GRAPH_NAME: &str = "mapping-3d-live";
const MONO_DEPTH_GRAPH_NAME: &str = "mono-depth-live";
/// How long a running pipeline may give no result before the journal says so.
const SILENT_AFTER: Duration = Duration::from_secs(3);
const FEATURES_GRAPH_NAME: &str = "features-live";
const DEPTH_GRAPH_NAME: &str = "depth-live";
const STEREO_DEPTH_GRAPH_NAME: &str = "stereo-depth-live";
const STEREO_MAPPING_3D_GRAPH_NAME: &str = "stereo-mapping-3d-live";
const ML_GRAPH_NAME: &str = "ml-live";
const ML_DETECT_GRAPH_NAME: &str = "ml-detect-live";
const ML_CLASSIFY_GRAPH_NAME: &str = "ml-classify-live";
/// The pipelines HeliOS builds, which every board lists.
/// Every preset is pure Orion-in / Orion-out (no `To JSON` or hidden host bridge outputs):
/// simple sensor pipelines (`apriltag-live`, `features-live`, `depth-live`, `ml-live`) publish
/// raw detections/tracks/depth/ML onto Orion, and fusion pipelines (`localization-live`,
/// `mapping-3d-live`) subscribe to any combination of them over Orion.
pub(crate) const PRESETS: [&str; 6] = [
    DEFAULT_GRAPH_NAME,
    LOCALIZATION_GRAPH_NAME,
    FEATURES_GRAPH_NAME,
    MAPPING_3D_GRAPH_NAME,
    DEPTH_GRAPH_NAME,
    ML_GRAPH_NAME,
];
/// The default decoupled vision + localization stack started on a fresh board:
/// AprilTag detection, feature tracking, 3D mapping, adaptive depth, and multi-source localization
/// all run concurrently and communicate over Orion.
pub(crate) const DEFAULT_RUN_GRAPHS: [&str; 5] = [
    DEFAULT_GRAPH_NAME,
    FEATURES_GRAPH_NAME,
    MAPPING_3D_GRAPH_NAME,
    DEPTH_GRAPH_NAME,
    LOCALIZATION_GRAPH_NAME,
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
/// them (else on when they were taken), smoothed. Deduplicates identical frame sequences/timestamps so
/// multi-port pipelines or repeated ticks never inflate the reported Hz.
#[derive(Default)]
pub(crate) struct RateMeter {
    run: Option<RunId>,
    last_ns: Option<u64>,
    last_seq: Option<u64>,
    gap_ns: Option<f64>,
}

impl RateMeter {
    /// Takes the time of a result of `run`; the rate in Hz, once there are two.
    pub(crate) fn sample(&mut self, run: RunId, at_ns: u64) -> Option<f64> {
        self.sample_frame(run, at_ns, None)
    }

    /// Takes the time and optional source frame sequence of a result of `run`; ignores duplicate
    /// sequences or non-advancing timestamps so a 60 FPS camera never reports 120 FPS.
    pub(crate) fn sample_frame(&mut self, run: RunId, at_ns: u64, seq: Option<u64>) -> Option<f64> {
        if self.run != Some(run) {
            *self = RateMeter {
                run: Some(run),
                ..RateMeter::default()
            };
        }
        if let (Some(s), Some(prev_s)) = (seq, self.last_seq)
            && s <= prev_s
        {
            return self.gap_ns.map(|g| (1e10 / g).round() / 10.0);
        }
        if let Some(last) = self.last_ns {
            if at_ns <= last {
                return self.gap_ns.map(|g| (1e10 / g).round() / 10.0);
            }
            let gap = (at_ns - last) as f64;
            self.gap_ns = Some(self.gap_ns.map_or(gap, |g| g + (gap - g) / 8.0));
        }
        self.last_ns = Some(at_ns);
        if seq.is_some() {
            self.last_seq = seq;
        }
        self.gap_ns.map(|g| (1e10 / g).round() / 10.0)
    }
}

/// Primary pipeline rate for a run from its per-port meters (preferring the main frame-rate port
/// rather than summing/mixing multiple output ports of the same run).
fn primary_run_rate_hz(
    port_hz: &BTreeMap<(RunId, &'static str), f64>,
    run_id: RunId,
) -> Option<f64> {
    for port in [
        "apriltag_json",
        "localization_pose",
        "ml_json",
        "features_json",
        "map_json",
        "depth_json",
    ] {
        if let Some(&hz) = port_hz.get(&(run_id, port)) {
            return Some(hz);
        }
    }
    None
}

fn compute_latency_ms(capture_ns: Option<u64>, received_ns: u64) -> Option<f64> {
    let cap = capture_ns.filter(|&ns| ns > 0)?;
    if received_ns < cap {
        return None;
    }
    let delta_ns = received_ns - cap;
    // Ignore clock-domain mismatches (> 10 s).
    if delta_ns > 10_000_000_000 {
        return None;
    }
    Some(((delta_ns as f64 / 1_000_000.0) * 10.0).round() / 10.0)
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
    /// Optional human-readable guidance for depth/mapping pipelines (e.g. waiting for motion or dual camera).
    depth_status: Option<String>,
    /// Optional linked upstream pipeline name (e.g. `apriltag-live`).
    upstream_pipeline: Option<String>,
    /// Index -> (topic, peer) map of `orion.subscribe` / `orion.publish` nodes in this run,
    /// used by `cmd_tap` / `cmd_tap_read` so tapping a retained Orion topic returns its live value.
    orion_node_topics: BTreeMap<u32, (String, String)>,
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
    /// Optional guidance string surfaced in depth/results UI until dense points arrive.
    depth_status: Option<String>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct TagMapEntry {
    id: u32,
    x: f64,
    y: f64,
    z: f64,
    #[serde(default)]
    roll_deg: f64,
    #[serde(default)]
    pitch_deg: f64,
    #[serde(default)]
    yaw_deg: f64,
    #[serde(default = "default_tag_side_m")]
    side_m: f64,
}

fn default_tag_side_m() -> f64 {
    0.1651
}

fn default_field_length_m() -> f64 {
    16.541
}

fn default_field_width_m() -> f64 {
    8.069
}

fn sanitize_map_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if (c == '-' || c == '_' || c == ' ') && !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "custom-map".to_owned()
    } else {
        out.chars().take(64).collect()
    }
}

fn default_tag_size_for_preset(preset: &str) -> Option<f64> {
    match preset {
        "2025-2026-ftc-decode" | "ftc2026" | "2026-2027-ftc-biobuzz" | "ftc2027" => Some(0.1016),
        ""
        | "field"
        | "frc2026"
        | "2026-rebuilt-welded"
        | "2026-rebuilt-andymark"
        | "none"
        | "empty"
        | "open-world" => Some(0.1651),
        _ => None,
    }
}

fn is_builtin_tag_map_preset(id: &str) -> bool {
    matches!(
        id,
        "" | "field"
            | "frc2026"
            | "2026-rebuilt-welded"
            | "2026-rebuilt-andymark"
            | "2025-2026-ftc-decode"
            | "ftc2026"
            | "2026-2027-ftc-biobuzz"
            | "ftc2027"
            | "none"
            | "empty"
            | "open-world"
    )
}

fn saved_maps_dir(tag_map_path: &Path) -> PathBuf {
    tag_map_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("tag-maps")
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct TagMapState {
    id: String,
    name: String,
    #[serde(default = "default_tag_side_m")]
    tag_size_m: f64,
    #[serde(default = "default_field_length_m")]
    field_length_m: f64,
    #[serde(default = "default_field_width_m")]
    field_width_m: f64,
    tags: Vec<TagMapEntry>,
}

impl TagMapState {
    fn from_preset(preset: &str, tag_size_m: f64) -> Option<Self> {
        let side = if tag_size_m.is_finite() && tag_size_m > 0.0 {
            tag_size_m
        } else {
            0.1651
        };
        let to_entries =
            |rows: &[(u32, f64, f64, f64, f64, f64, f64)], s: f64| -> Vec<TagMapEntry> {
                rows.iter()
                    .map(|&(id, x, y, z, roll_deg, pitch_deg, yaw_deg)| TagMapEntry {
                        id,
                        x,
                        y,
                        z,
                        roll_deg,
                        pitch_deg,
                        yaw_deg,
                        side_m: s,
                    })
                    .collect()
            };
        match preset {
            "" | "field" | "frc2026" | "2026-rebuilt-welded" => Some(Self {
                id: "2026-rebuilt-welded".to_owned(),
                name: "FRC 2026 REBUILT (Welded)".to_owned(),
                tag_size_m: side,
                field_length_m: 16.541,
                field_width_m: 8.069,
                tags: to_entries(DEFAULT_FIELD_TAGS, side),
            }),
            "2026-rebuilt-andymark" => Some(Self {
                id: "2026-rebuilt-andymark".to_owned(),
                name: "FRC 2026 REBUILT (AndyMark)".to_owned(),
                tag_size_m: side,
                field_length_m: 16.541,
                field_width_m: 8.069,
                tags: to_entries(ANDYMARK_2026_FIELD_TAGS, side),
            }),
            "2025-2026-ftc-decode" | "ftc2026" => Some(Self {
                id: "2025-2026-ftc-decode".to_owned(),
                name: "FTC 2025-2026 DECODE".to_owned(),
                tag_size_m: 0.1016,
                field_length_m: 3.637,
                field_width_m: 3.637,
                tags: to_entries(FTC_2025_2026_DECODE_FIELD_TAGS, 0.1016),
            }),
            "2026-2027-ftc-biobuzz" | "ftc2027" => Some(Self {
                id: "2026-2027-ftc-biobuzz".to_owned(),
                name: "FTC 2026-2027 BIOBUZZ".to_owned(),
                tag_size_m: 0.1016,
                field_length_m: 3.637,
                field_width_m: 3.637,
                tags: Vec::new(),
            }),
            "none" | "empty" | "open-world" => Some(Self {
                id: "none".to_owned(),
                name: "None (Open World)".to_owned(),
                tag_size_m: side,
                field_length_m: 0.0,
                field_width_m: 0.0,
                tags: Vec::new(),
            }),
            _ => None,
        }
    }

    fn load_saved(tag_map_path: &Path, id: &str) -> Option<Self> {
        let slug = sanitize_map_slug(id);
        let path = saved_maps_dir(tag_map_path).join(format!("{slug}.json"));
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice::<Self>(&bytes).ok()
    }

    fn save_named(&self, tag_map_path: &Path) {
        let slug = sanitize_map_slug(&self.id);
        let path = saved_maps_dir(tag_map_path).join(format!("{slug}.json"));
        self.save(&path);
    }

    fn delete_named(tag_map_path: &Path, id: &str) -> bool {
        let slug = sanitize_map_slug(id);
        let path = saved_maps_dir(tag_map_path).join(format!("{slug}.json"));
        std::fs::remove_file(path).is_ok()
    }

    fn list_saved(tag_map_path: &Path) -> Vec<Value> {
        let dir = saved_maps_dir(tag_map_path);
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut out: Vec<(String, Value)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path)
                && let Ok(map) = serde_json::from_slice::<Self>(&bytes)
            {
                out.push((
                    map.name.to_ascii_lowercase(),
                    json!({
                        "id": map.id,
                        "name": map.name,
                        "tag_count": map.tags.len() as u64,
                        "tag_size_m": map.tag_size_m,
                        "field_length_m": map.field_length_m,
                        "field_width_m": map.field_width_m,
                    }),
                ));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.into_iter().map(|(_, v)| v).collect()
    }

    fn load(path: &Path) -> Self {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(parsed) = serde_json::from_slice::<Self>(&bytes)
        {
            return parsed;
        }
        Self::from_preset("2026-rebuilt-welded", 0.1651).expect("default tag map preset")
    }

    fn save(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(self) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &bytes).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    fn to_orion_json(&self, filter_ids: Option<&[u32]>) -> Value {
        let tags: Vec<Value> = self
            .tags
            .iter()
            .filter(|t| filter_ids.is_none_or(|ids| ids.is_empty() || ids.contains(&t.id)))
            .map(|t| {
                let quat = wpilib_tag_to_eidos_quat(t.roll_deg, t.pitch_deg, t.yaw_deg);
                json!({
                    "id": t.id,
                    "side_m": t.side_m,
                    "translation": [t.x, t.y, t.z],
                    "quat": quat,
                    "rpy_deg": [t.roll_deg, t.pitch_deg, t.yaw_deg],
                })
            })
            .collect();
        json!({
            "id": self.id,
            "name": self.name,
            "tag_size_m": self.tag_size_m,
            "field_length_m": self.field_length_m,
            "field_width_m": self.field_width_m,
            "tags": tags,
        })
    }

    fn to_api_json(&self, tag_map_path: &Path) -> Value {
        json!({
            "ok": true,
            "id": self.id,
            "name": self.name,
            "tag_size_m": self.tag_size_m,
            "field_length_m": self.field_length_m,
            "field_width_m": self.field_width_m,
            "tag_count": self.tags.len() as u64,
            "tags": self.tags,
            "presets": [
                { "id": "2026-rebuilt-welded", "name": "FRC 2026 REBUILT (Welded)", "tag_count": DEFAULT_FIELD_TAGS.len(), "field_length_m": 16.541, "field_width_m": 8.069, "tag_size_m": 0.1651 },
                { "id": "2026-rebuilt-andymark", "name": "FRC 2026 REBUILT (AndyMark)", "tag_count": ANDYMARK_2026_FIELD_TAGS.len(), "field_length_m": 16.541, "field_width_m": 8.069, "tag_size_m": 0.1651 },
                { "id": "2025-2026-ftc-decode", "name": "FTC 2025-2026 DECODE", "tag_count": FTC_2025_2026_DECODE_FIELD_TAGS.len(), "field_length_m": 3.637, "field_width_m": 3.637, "tag_size_m": 0.1016 },
                { "id": "2026-2027-ftc-biobuzz", "name": "FTC 2026-2027 BIOBUZZ", "tag_count": 0, "field_length_m": 3.637, "field_width_m": 3.637, "tag_size_m": 0.1016 },
                { "id": "none", "name": "None (Open World)", "tag_count": 0, "field_length_m": 0.0, "field_width_m": 0.0, "tag_size_m": 0.1651 },
            ],
            "saved_maps": Self::list_saved(tag_map_path),
        })
    }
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
    /// Active AprilTag field/world map persisted to `tag_map.json` and published on Orion `field.tag_map`.
    tag_map: TagMapState,
    tag_map_path: PathBuf,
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
    /// Optional LED state & animation queue manager fed directly by graph-published `led.*` Orion channels.
    leds: Mutex<Option<Arc<crate::led::Leds>>>,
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
        let tag_map_path = store
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("tag_map.json");
        let tag_map = TagMapState::load(&tag_map_path);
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
                tag_map,
                tag_map_path,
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
            leds: Mutex::new(None),
        })
    }

    /// Connects the LED manager so graph-published `led.*` Orion channels drive the physical light ring.
    pub(crate) fn set_leds(&self, leds: Arc<crate::led::Leds>) {
        *self.leds.lock().unwrap_or_else(|e| e.into_inner()) = Some(leds);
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
        let mut port_rates: BTreeMap<(RunId, &'static str), RateMeter> = BTreeMap::new();
        let mut port_hz: BTreeMap<(RunId, &'static str), f64> = BTreeMap::new();
        let mut camera_rates: BTreeMap<RunId, RateMeter> = BTreeMap::new();
        let mut last_rate_hz: BTreeMap<RunId, f64> = BTreeMap::new();
        let mut last_camera_hz: BTreeMap<RunId, f64> = BTreeMap::new();
        let mut last_latency_ms: BTreeMap<RunId, f64> = BTreeMap::new();
        // When each run last gave a result, and the runs said to give none: a run silent past SILENT_AFTER is a
        // fault for the journal (once), and its next result ends it.
        let mut last_output: BTreeMap<RunId, Instant> = BTreeMap::new();
        let mut silent: BTreeMap<RunId, String> = BTreeMap::new();
        let mut watch_stops: BTreeMap<RunId, Arc<AtomicBool>> = BTreeMap::new();
        let mut latest_apriltag: Option<(RunId, Value)> = None;
        let mut latest_localization: Option<(RunId, Value)> = None;
        let mut latest_fusion_status: BTreeMap<RunId, String> = BTreeMap::new();
        let mut latest_map: Option<(RunId, Value)> = None;
        let mut latest_depth: Option<(RunId, Value)> = None;
        let mut latest_ml: Option<(RunId, Value)> = None;
        let mut latest_features: Option<(RunId, Value)> = None;
        // Every run's own newest tags and ML results: a result that goes out is its run's, not another's.
        let mut apriltag_of: BTreeMap<RunId, Value> = BTreeMap::new();
        let mut apriltag_parts: BTreeMap<RunId, AprilTagParts> = BTreeMap::new();
        let mut ml_of: BTreeMap<RunId, Value> = BTreeMap::new();
        let mut together: BTreeMap<RunId, Together> = BTreeMap::new();
        let mut latest_custom_ports: BTreeMap<String, Value> = BTreeMap::new();
        let mut seen_channel_seqs: BTreeMap<String, u64> = BTreeMap::new();
        let mut last_channel_read: BTreeMap<String, Instant> = BTreeMap::new();
        let mut led_graph_sources: BTreeMap<String, String> = BTreeMap::new();
        let mut last_led_payload: BTreeMap<String, (String, Instant)> = BTreeMap::new();
        let mut channel_client: Option<Client> = None;
        let mut active_runs: Vec<ActivePipeline> = Vec::new();
        let mut prev_run_ids: Vec<RunId> = Vec::new();
        let mut seen_gen = 0_u64;
        let mut seen_connection = 0_u64;
        let mut last_sync = Instant::now() - Duration::from_secs(10);
        let mut force_sync = true;
        let mut turns = Turns::default();
        let mut depth_dirty = false;
        let mut map_dirty = false;
        let mut last_map_sig: Option<(u64, u64, u64)> = None;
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
                        seen_channel_seqs.clear();
                        last_channel_read.clear();
                        for (_, stop) in std::mem::take(&mut watch_stops) {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                    let runs = guard.active_runs.clone();
                    channel_client = guard.client.clone();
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
                // Release LED queue slots belonging to any graph that stopped running.
                if !led_graph_sources.is_empty() {
                    let leds_opt = self.leds.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    led_graph_sources.retain(|graph_name, led_src| {
                        let still_running = active_runs
                            .iter()
                            .any(|r| r.graph == *graph_name || r.made_as == *graph_name);
                        if !still_running && let Some(leds) = leds_opt.as_ref() {
                            leds.release_graph_source(led_src);
                            last_led_payload.remove(&format!("led.{graph_name}"));
                        }
                        still_running
                    });
                }
                if active_runs.is_empty() {
                    *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    *self
                        .latest_summary
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                    port_rates.clear();
                    port_hz.clear();
                    camera_rates.clear();
                    last_rate_hz.clear();
                    last_camera_hz.clear();
                    last_latency_ms.clear();
                    latest_apriltag = None;
                    latest_localization = None;
                    latest_fusion_status.clear();
                    latest_map = None;
                    latest_depth = None;
                    latest_ml = None;
                    latest_features = None;
                    latest_custom_ports.clear();
                    seen_channel_seqs.clear();
                    last_channel_read.clear();
                    last_map_sig = None;
                    self.mesh
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .start_over();
                    apriltag_of.clear();
                    apriltag_parts.clear();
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
                    if latest_localization
                        .as_ref()
                        .is_some_and(|(id, _)| !alive(*id))
                    {
                        latest_localization = None;
                        pruned = true;
                    }
                    latest_fusion_status.retain(|id, _| alive(*id));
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
                    if latest_features.as_ref().is_some_and(|(id, _)| !alive(*id)) {
                        latest_features = None;
                        pruned = true;
                    }
                    apriltag_of.retain(|id, _| alive(*id));
                    apriltag_parts.retain(|id, _| alive(*id));
                    ml_of.retain(|id, _| alive(*id));
                    together.retain(|id, _| alive(*id));
                    turns.keep(alive);
                    port_rates.retain(|(id, _), _| alive(*id));
                    port_hz.retain(|(id, _), _| alive(*id));
                    camera_rates.retain(|id, _| alive(*id));
                    last_rate_hz.retain(|id, _| alive(*id));
                    last_camera_hz.retain(|id, _| alive(*id));
                    last_latency_ms.retain(|id, _| alive(*id));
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
                        let latest_map_pose = latest_map
                            .as_ref()
                            .and_then(|(_, m)| m.get("pose"))
                            .filter(|v| !v.is_null());
                        let res = merged_result_json(
                            primary,
                            &active_runs,
                            &base,
                            latest_apriltag
                                .as_ref()
                                .and_then(|(id, _)| active_runs.iter().find(|r| r.run_id == *id)),
                            latest_localization.as_ref().map(|(_, v)| v),
                            latest_map_pose,
                            latest_map.as_ref().map(|(_, v)| v),
                            latest_depth.as_ref().map(|(_, v)| v),
                            latest_ml.as_ref().map(|(_, v)| v),
                            latest_features.as_ref().map(|(_, v)| v),
                            &last_rate_hz,
                            &last_camera_hz,
                            &last_latency_ms,
                            taken_ns,
                        );
                        self.give(res, true);
                        depth_dirty = false;
                        map_dirty = false;
                    }
                }
            }

            let wait = if !turns.waiting.is_empty()
                || (channel_client.is_some() && !active_runs.is_empty())
            {
                Duration::from_millis(8)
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
                                    last_camera_hz.insert(run_id, hz);
                                }
                                apriltag_of.insert(run_id, result.clone());
                                latest_apriltag = Some((run_id, result));
                                turns.came(run_id, received_ns);
                            }
                            continue;
                        }
                        let mut record_port_rate = |port_key: &'static str, payload: &Value| {
                            let cap_ns = payload
                                .get("timestamp_ns")
                                .and_then(Value::as_u64)
                                .filter(|&ns| ns > 0);
                            let seq = payload.get("sequence").and_then(Value::as_u64);
                            let sample_ns = cap_ns.unwrap_or(received_ns);
                            if let Some(hz) = port_rates
                                .entry((run_id, port_key))
                                .or_default()
                                .sample_frame(run_id, sample_ns, seq)
                            {
                                port_hz.insert((run_id, port_key), hz);
                                if let Some(primary) = primary_run_rate_hz(&port_hz, run_id) {
                                    last_rate_hz.insert(run_id, primary);
                                }
                            }
                            if let Some(cap) = cap_ns {
                                if let Some(cam_hz) = camera_rates
                                    .entry(run_id)
                                    .or_default()
                                    .sample_frame(run_id, cap, seq)
                                {
                                    last_camera_hz.insert(run_id, cam_hz);
                                }
                                if let Some(lat_ms) = compute_latency_ms(Some(cap), received_ns) {
                                    last_latency_ms.insert(run_id, lat_ms);
                                }
                            }
                        };
                        match port.as_str() {
                            "apriltag_json" => {
                                if let Some(payload) = apriltag_payload(value) {
                                    record_port_rate("apriltag_json", &payload);
                                    apriltag_of.insert(run_id, payload.clone());
                                    latest_apriltag = Some((run_id, payload));
                                    turns.came(run_id, received_ns);
                                }
                            }
                            "detections_json" => {
                                if let Some(payload) = apriltag_payload(value) {
                                    let parts = apriltag_parts.entry(run_id).or_default();
                                    if let Some(assembled) =
                                        parts.on_detections(payload, &run.family)
                                    {
                                        record_port_rate("apriltag_json", &assembled);
                                        apriltag_of.insert(run_id, assembled.clone());
                                        latest_apriltag = Some((run_id, assembled));
                                        turns.came(run_id, received_ns);
                                    }
                                }
                            }
                            "poses_json" => {
                                if let Some(payload) = apriltag_payload(value) {
                                    let parts = apriltag_parts.entry(run_id).or_default();
                                    if let Some(assembled) = parts.on_poses(payload, &run.family) {
                                        record_port_rate("apriltag_json", &assembled);
                                        apriltag_of.insert(run_id, assembled.clone());
                                        latest_apriltag = Some((run_id, assembled));
                                        turns.came(run_id, received_ns);
                                    }
                                }
                            }
                            "camera_pose_json" => {
                                if let Some(payload) = apriltag_payload(value) {
                                    let parts = apriltag_parts.entry(run_id).or_default();
                                    if let Some(assembled) =
                                        parts.on_camera_pose(payload, &run.family)
                                    {
                                        record_port_rate("apriltag_json", &assembled);
                                        apriltag_of.insert(run_id, assembled.clone());
                                        latest_apriltag = Some((run_id, assembled));
                                        turns.came(run_id, received_ns);
                                    }
                                }
                            }
                            "fusion_status" => {
                                let wrapped = djson::typed(&Some(value));
                                if let Some(text) = wrapped
                                    .get("value")
                                    .and_then(|v| v.get("value"))
                                    .and_then(Value::as_str)
                                {
                                    let parts = apriltag_parts.entry(run_id).or_default();
                                    parts.fusion_status = Some(text.to_owned());
                                }
                            }
                            "features_json" => {
                                if let Some(mut payload) = apriltag_payload(value) {
                                    if let Some(obj) = payload.as_object_mut() {
                                        obj.insert("camera".to_owned(), json!(cam_stream));
                                    }
                                    record_port_rate("features_json", &payload);
                                    latest_features = Some((run_id, payload));
                                    turns.came(run_id, received_ns);
                                }
                            }
                            "map_json" => {
                                if let Some(payload) = apriltag_payload(value) {
                                    let payload = normalize_map_payload(payload, &cam_stream);
                                    record_port_rate("map_json", &payload);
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
                                if let Some(payload) = apriltag_payload(value) {
                                    let payload =
                                        normalize_depth_payload(payload, &cam_stream, run);
                                    record_port_rate("depth_json", &payload);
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
                                    record_port_rate("ml_json", &payload);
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

            // Consume live `orion.publish` topics directly from daedalusd's ChannelBus (no `To JSON`
            // or hidden `host` bridge ports needed on any default pipeline).
            if let Some(client) = channel_client.as_ref()
                && !active_runs.is_empty()
                && let Ok(channels) = client.list_channels()
            {
                let mut record_channel_rate =
                    |run_id: RunId,
                     port_key: &'static str,
                     payload: &Value,
                     received_ns: u64,
                     ch_rate_hz: f32| {
                        let cap_ns = payload
                            .get("timestamp_ns")
                            .or_else(|| payload.pointer("/stamp/timestamp_ns"))
                            .and_then(Value::as_u64)
                            .filter(|&ns| ns > 0);
                        let seq = payload
                            .get("sequence")
                            .or_else(|| payload.pointer("/stamp/sequence"))
                            .and_then(Value::as_u64)
                            .filter(|&s| s > 0);
                        let sample_ns = cap_ns.unwrap_or(received_ns);
                        // Prefer daedalusd's true per-channel publish Hz directly (unaffected by
                        // poller throttling on heavy clouds/tracks); fall back to local RateMeter.
                        let bus_hz = (ch_rate_hz.is_finite() && ch_rate_hz > 0.0)
                            .then_some(((f64::from(ch_rate_hz)) * 10.0).round() / 10.0);
                        let measured = bus_hz.or_else(|| {
                            port_rates
                                .entry((run_id, port_key))
                                .or_default()
                                .sample_frame(run_id, sample_ns, seq)
                        });
                        if let Some(hz) = measured {
                            port_hz.insert((run_id, port_key), hz);
                            if let Some(primary) = primary_run_rate_hz(&port_hz, run_id) {
                                last_rate_hz.insert(run_id, primary);
                            }
                        }
                        if let Some(cap) = cap_ns {
                            if let Some(cam_hz) = bus_hz.or_else(|| {
                                camera_rates
                                    .entry(run_id)
                                    .or_default()
                                    .sample_frame(run_id, cap, seq)
                            }) {
                                last_camera_hz.insert(run_id, cam_hz);
                            }
                            if let Some(lat_ms) = compute_latency_ms(Some(cap), received_ns) {
                                last_latency_ms.insert(run_id, lat_ms);
                            }
                        }
                    };
                for ch in channels {
                    if !ch.peer.is_empty() {
                        continue;
                    }
                    // Route graph-driven LED commands (`led.queue` or `led.<graph>`) straight into the LED queue manager.
                    if ch.topic == "led.queue" || ch.topic.starts_with("led.") {
                        if seen_channel_seqs.get(&ch.topic).copied() == Some(ch.seq) {
                            continue;
                        }
                        seen_channel_seqs.insert(ch.topic.clone(), ch.seq);
                        if ch.age_ms > 2000.0 {
                            continue;
                        }
                        if let Ok(Some(sample)) = client.read_channel(&ch.topic, "")
                            && let Some(json_text) = sample.json.as_deref()
                        {
                            // Steady-state fast path: skip redundant JSON parsing and LED mutex
                            // traffic when a 100+ Hz graph emits the exact same LED command, while
                            // still refreshing TTL leases every 500 ms (4x margin on 2000 ms TTL).
                            let now_led = Instant::now();
                            let unchanged_fresh = last_led_payload.get(&ch.topic).is_some_and(
                                |(prev_text, prev_at)| {
                                    prev_text == json_text
                                        && now_led.duration_since(*prev_at)
                                            < Duration::from_millis(500)
                                },
                            );
                            if unchanged_fresh {
                                continue;
                            }
                            if let Ok(val) = serde_json::from_str::<Value>(json_text)
                                && let Some(leds) =
                                    self.leds.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            {
                                last_led_payload
                                    .insert(ch.topic.clone(), (json_text.to_owned(), now_led));
                                let default_src = if !ch.graph.is_empty() {
                                    ch.graph.clone()
                                } else {
                                    ch.topic.strip_prefix("led.").unwrap_or("graph").to_owned()
                                };
                                let resolved_src = val
                                    .as_str()
                                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                    .or_else(|| Some(val.clone()))
                                    .and_then(|v| {
                                        v.get("source")
                                            .and_then(Value::as_str)
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .map(str::to_owned)
                                    })
                                    .unwrap_or_else(|| default_src.clone());
                                if !ch.graph.is_empty() {
                                    led_graph_sources.insert(ch.graph.clone(), resolved_src);
                                }
                                leds.enqueue_graph_command(&default_src, &val);
                            }
                        }
                        continue;
                    }
                    if !ch.topic.starts_with("vision.") {
                        continue;
                    }
                    if seen_channel_seqs.get(&ch.topic).copied() == Some(ch.seq) {
                        continue;
                    }
                    let suffix = ch.topic.rsplit('.').next().unwrap_or("");
                    // Skip graph-to-graph internal topics that helios-api never renders directly
                    // (e.g. `refined_corners` and `pose` stay zero-copy inside daedalusd).
                    if !matches!(
                        suffix,
                        "detections"
                            | "poses"
                            | "status"
                            | "robot_pose"
                            | "camera_pose"
                            | "tracks"
                            | "map"
                            | "depth"
                            | "depth_map"
                            | "output"
                    ) {
                        seen_channel_seqs.insert(ch.topic.clone(), ch.seq);
                        continue;
                    }
                    // Ignore stale samples left on the bus by previously stopped runs.
                    if ch.age_ms > 2000.0 {
                        seen_channel_seqs.insert(ch.topic.clone(), ch.seq);
                        continue;
                    }
                    let Some(run) = active_runs
                        .iter()
                        .find(|r| r.made_as == ch.graph || r.graph == ch.graph)
                        .or_else(|| {
                            let rest = ch.topic.strip_prefix("vision.")?;
                            let graph_part = rest.split('.').next()?;
                            active_runs.iter().find(|r| {
                                r.cameras.len() <= 1
                                    && (r.graph == graph_part
                                        || r.made_as == graph_part
                                        || r.graph.starts_with(graph_part))
                            })
                        })
                    else {
                        continue;
                    };
                    let run_id = run.run_id;
                    let now_inst = Instant::now();
                    // Rate-limit heavy 3D clouds & feature track JSON reads so daedalusd never
                    // burns CPU JSON-serializing large clouds at 120 Hz, while keeping liveness
                    // and live channel Hz exact on every tick and never dropping/capping points.
                    let depth_has_points = latest_depth
                        .as_ref()
                        .and_then(|(_, v)| v.get("point_count").and_then(Value::as_u64))
                        .unwrap_or(0)
                        > 0;
                    let min_read_gap = match suffix {
                        "map" => Duration::from_millis(250),
                        "depth" => Duration::from_millis(120),
                        "depth_map" => {
                            Duration::from_millis(if depth_has_points { 120 } else { 500 })
                        }
                        "tracks" => Duration::from_millis(100),
                        _ => Duration::ZERO,
                    };
                    if !min_read_gap.is_zero()
                        && last_channel_read
                            .get(&ch.topic)
                            .is_some_and(|prev| now_inst.duration_since(*prev) < min_read_gap)
                    {
                        last_output.insert(run_id, now_inst);
                        if ch.rate_hz.is_finite() && ch.rate_hz > 0.0 {
                            let port_key = match suffix {
                                "map" => "map_json",
                                "depth" | "depth_map" => "depth_json",
                                _ => "features_json",
                            };
                            record_channel_rate(
                                run_id,
                                port_key,
                                &Value::Null,
                                crate::monotonic_ns(),
                                ch.rate_hz,
                            );
                        }
                        continue;
                    }
                    let Ok(Some(sample)) = client.read_channel(&ch.topic, "") else {
                        continue;
                    };
                    last_channel_read.insert(ch.topic.clone(), now_inst);
                    seen_channel_seqs.insert(ch.topic.clone(), sample.seq);
                    let Some(json_text) = sample.json.as_deref() else {
                        continue;
                    };
                    let Ok(payload) = serde_json::from_str::<Value>(json_text) else {
                        continue;
                    };
                    let received_ns = crate::monotonic_ns();
                    last_output.insert(run_id, now_inst);
                    self.run_faults
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&run_id);
                    if let Some(name) = silent.remove(&run_id) {
                        crate::faults::clear(&name);
                    }
                    let cam_stream = crate::calibration::stream_of(&run.socket);
                    match suffix {
                        "detections" => {
                            let parts = apriltag_parts.entry(run_id).or_default();
                            if let Some(assembled) = parts.on_detections(payload, &run.family) {
                                record_channel_rate(
                                    run_id,
                                    "apriltag_json",
                                    &assembled,
                                    received_ns,
                                    ch.rate_hz,
                                );
                                apriltag_of.insert(run_id, assembled.clone());
                                latest_apriltag = Some((run_id, assembled));
                                turns.came(run_id, received_ns);
                            }
                        }
                        "poses" => {
                            let parts = apriltag_parts.entry(run_id).or_default();
                            if let Some(assembled) = parts.on_poses(payload, &run.family) {
                                record_channel_rate(
                                    run_id,
                                    "apriltag_json",
                                    &assembled,
                                    received_ns,
                                    ch.rate_hz,
                                );
                                apriltag_of.insert(run_id, assembled.clone());
                                latest_apriltag = Some((run_id, assembled));
                                turns.came(run_id, received_ns);
                            }
                        }
                        "status" => {
                            if let Some(text) = payload.as_str() {
                                latest_fusion_status.insert(run_id, text.to_owned());
                            }
                        }
                        "robot_pose" | "camera_pose" => {
                            // Prefer fused `robot_pose` over raw `camera_pose` from the same localization run.
                            let skip_raw = suffix == "camera_pose"
                                && latest_localization.as_ref().is_some_and(|(id, v)| {
                                    *id == run_id && v.get("_fused") == Some(&json!(true))
                                });
                            if !skip_raw {
                                let status = latest_fusion_status.get(&run_id).map(String::as_str);
                                let mut rp =
                                    format_robot_pose_from_multi_tag_pose(&payload, status);
                                if suffix == "robot_pose"
                                    && let Some(obj) = rp.as_object_mut()
                                {
                                    obj.insert("_fused".to_owned(), json!(true));
                                }
                                record_channel_rate(
                                    run_id,
                                    "localization_pose",
                                    &payload,
                                    received_ns,
                                    ch.rate_hz,
                                );
                                latest_localization = Some((run_id, rp));
                                turns.came(run_id, received_ns);
                            }
                        }
                        "tracks" => {
                            let mut payload = payload;
                            if let Some(obj) = payload.as_object_mut() {
                                obj.insert("camera".to_owned(), json!(cam_stream));
                            }
                            record_channel_rate(
                                run_id,
                                "features_json",
                                &payload,
                                received_ns,
                                ch.rate_hz,
                            );
                            latest_features = Some((run_id, payload));
                            turns.came(run_id, received_ns);
                        }
                        "map" => {
                            let payload = normalize_map_payload(payload, &cam_stream);
                            record_channel_rate(
                                run_id,
                                "map_json",
                                &payload,
                                received_ns,
                                ch.rate_hz,
                            );
                            let sig = (
                                payload.get("revision").and_then(Value::as_u64).unwrap_or(0),
                                payload
                                    .get("point_count")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                                payload
                                    .get("keyframe_count")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0),
                            );
                            let changed = last_map_sig != Some(sig);
                            last_map_sig = Some(sig);
                            latest_map = Some((run_id, payload));
                            if changed {
                                map_dirty = true;
                                turns.came(run_id, received_ns);
                            }
                        }
                        "depth" => {
                            let mut payload = normalize_depth_payload(payload, &cam_stream, run);
                            // Preserve compact lossless `grid_b64` from `vision.depth-live.depth_map`
                            // if this `depth` sample only carries sparse points.
                            if let Some((prev_id, prev_depth)) = latest_depth.as_ref()
                                && *prev_id == run_id
                                && payload.get("grid_b64").is_none()
                                && let Some(prev_obj) = prev_depth.as_object()
                                && prev_obj.contains_key("grid_b64")
                                && let Some(obj) = payload.as_object_mut()
                            {
                                for k in [
                                    "grid_b64", "grid_w", "grid_h", "fx", "fy", "cx", "cy",
                                    "min_m", "max_m", "width", "height",
                                ] {
                                    if !obj.contains_key(k)
                                        && let Some(v) = prev_obj.get(k)
                                    {
                                        obj.insert(k.to_owned(), v.clone());
                                    }
                                }
                            }
                            record_channel_rate(
                                run_id,
                                "depth_json",
                                &payload,
                                received_ns,
                                ch.rate_hz,
                            );
                            latest_depth = Some((run_id, payload));
                            turns.came(run_id, received_ns);
                            depth_dirty = true;
                        }
                        "depth_map" => {
                            let grid_payload =
                                normalize_dense_depth_grid(payload, &cam_stream, run);
                            record_channel_rate(
                                run_id,
                                "depth_json",
                                &grid_payload,
                                received_ns,
                                ch.rate_hz,
                            );
                            if let Some((prev_id, prev_depth)) = latest_depth.as_mut()
                                && *prev_id == run_id
                                && let Some(dst) = prev_depth.as_object_mut()
                                && let Value::Object(src) = grid_payload
                            {
                                for (k, v) in src {
                                    dst.insert(k, v);
                                }
                            } else {
                                latest_depth = Some((run_id, grid_payload));
                            }
                            turns.came(run_id, received_ns);
                            depth_dirty = true;
                        }
                        "output" => {
                            let mut payload = payload;
                            if let Some(obj) = payload.as_object_mut() {
                                obj.insert("camera".to_owned(), json!(cam_stream));
                            }
                            record_channel_rate(
                                run_id,
                                "ml_json",
                                &payload,
                                received_ns,
                                ch.rate_hz,
                            );
                            ml_of.insert(run_id, payload.clone());
                            latest_ml = Some((run_id, payload));
                            turns.came(run_id, received_ns);
                        }
                        _ => {}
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
                let features = latest_features.as_ref().map(|(_, v)| v);
                let base = apriltag
                    .map(|(_, v)| v.clone())
                    .or_else(|| {
                        ml.map(|p| {
                            json!({
                                "sequence": p.get("sequence").cloned().unwrap_or(Value::Null),
                                "timestamp_ns": p.get("timestamp_ns").cloned().unwrap_or(Value::Null),
                                "frame_width": p
                                    .get("frame_width")
                                    .or_else(|| p.get("width"))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                                "frame_height": p
                                    .get("frame_height")
                                    .or_else(|| p.get("height"))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                            })
                        })
                    })
                    .or_else(|| {
                        features.map(|f| {
                            let img = f.get("image");
                            json!({
                                "sequence": f.get("sequence").cloned().unwrap_or(Value::Null),
                                "timestamp_ns": f.get("timestamp_ns").cloned().unwrap_or(Value::Null),
                                "frame_width": img
                                    .and_then(|i| i.get("width"))
                                    .or_else(|| f.get("frame_width"))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                                "frame_height": img
                                    .and_then(|i| i.get("height"))
                                    .or_else(|| f.get("frame_height"))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                            })
                        })
                    })
                    .unwrap_or_else(|| json!({}));
                // Only include full lossless `map` / `depth` blobs when they actually changed
                // (never re-broadcast an unchanged 3D map over SSE on every pose tick; initial
                // snapshot callers still get the cached `latest` map & depth immediately).
                let include_depth = depth_dirty;
                let include_map = map_dirty;
                let latest_map_pose = latest_map
                    .as_ref()
                    .and_then(|(_, m)| m.get("pose"))
                    .filter(|v| !v.is_null());
                let res = merged_result_json(
                    trigger,
                    &active_runs,
                    &base,
                    apriltag.and_then(|(id, _)| active_runs.iter().find(|r| r.run_id == id)),
                    latest_localization.as_ref().map(|(_, v)| v),
                    latest_map_pose,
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
                    features,
                    &last_rate_hz,
                    &last_camera_hz,
                    &last_latency_ms,
                    ready_ns,
                );
                self.give(res, include_depth || include_map);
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
            let prev_depth = latest
                .as_mut()
                .and_then(Value::as_object_mut)
                .and_then(|o| o.remove("depth"))
                .filter(|v| !v.is_null());
            let prev_map = latest
                .as_mut()
                .and_then(Value::as_object_mut)
                .and_then(|o| o.remove("map"))
                .filter(|v| !v.is_null());
            let mut stored = result.clone();
            if let Some(obj) = stored.as_object_mut() {
                // Preserve cached `depth` whenever this tick carries no new depth blob.
                let new_depth = obj.remove("depth").filter(|v| !v.is_null());
                if let Some(d) = new_depth.or(prev_depth) {
                    obj.insert("depth".to_owned(), d);
                }
                // Preserve cached `map` whenever this tick carries no new map blob, and merge
                // incremental deltas cleanly onto the cached snapshot when a new map arrives.
                let new_map = obj.remove("map").filter(|v| !v.is_null());
                let merged_map = match (prev_map, new_map) {
                    (prev, Some(m)) => Some(merge_map(prev, m)),
                    (Some(prev), None) => Some(prev),
                    (None, None) => None,
                };
                if let Some(m) = merged_map {
                    obj.insert("map".to_owned(), m);
                }
            }
            let _ = has_heavy;
            *latest = Some(stored);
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
            "board.pipeline.tag_map" => self.cmd_tag_map(&mut guard, args),
            "board.pipeline.trigger" => self.cmd_trigger(&mut guard, args),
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
            "board.pipeline.channels" => self.cmd_channels(&mut guard),
            "board.pipeline.tap" => self.cmd_tap(&mut guard, args),
            "board.pipeline.untap" => self.cmd_untap(&mut guard, args),
            "board.pipeline.tap_read" => self.cmd_tap_read(&mut guard, args),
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
        self.make_opt(Some(client), inner, name, settings, false)
    }

    fn make_opt(
        &self,
        client: Option<&Client>,
        inner: &Inner,
        name: &str,
        settings: &Settings,
        allow_placeholder_socket: bool,
    ) -> Result<Made, String> {
        let mut made = self.make_whole(client, inner, name, settings, allow_placeholder_socket)?;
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
        if let Some(client) = client {
            if !made.socket.is_empty() {
                self.publish_camera_metadata(client, inner, &made.socket);
            }
            self.publish_tag_map(client, inner, name);
        }
        Ok(made)
    }

    /// Publishes the board's active AprilTag field/world map onto daedalusd's Orion ChannelBus
    /// (`field.tag_map`) so `localization-live` and `mapping-3d-live` subscribe to it explicitly
    /// with zero hidden hardcoded layouts under the hood.
    fn publish_tag_map(&self, client: &Client, inner: &Inner, for_graph: &str) {
        let filter = inner
            .tags
            .get(for_graph)
            .or_else(|| inner.tags.get(LOCALIZATION_GRAPH_NAME))
            .map(Vec::as_slice);
        let payload = inner.tag_map.to_orion_json(filter);
        let tv = TypedValue::new(
            daedalus_client::WireType::Scalar(daedalus_types::Scalar::String),
            daedalus_client::WireValue::String(payload.to_string()),
        );
        let _ = client.push_channel("field.tag_map", "", "json", tv);
    }

    /// Publishes the active camera's calibration intrinsics and robot-to-camera mount extrinsics
    /// onto daedalusd's Orion ChannelBus (`camera.<stream>.calibration`, `camera.<stream>.extrinsics`)
    /// so external Orion consumers and composable graphs can inspect them directly.
    fn publish_camera_metadata(&self, client: &Client, inner: &Inner, socket: &str) {
        let stream = crate::calibration::stream_of(socket);
        if stream.is_empty() {
            return;
        }
        let cal_json = lit_to_json(&camera_lit(&self.calibrations, socket));
        let cal_tv = TypedValue::new(
            daedalus_client::WireType::Scalar(daedalus_types::Scalar::String),
            daedalus_client::WireValue::String(cal_json.to_string()),
        );
        let _ = client.push_channel(&format!("camera.{stream}.calibration"), "", "json", cal_tv);
        if let Some(mount) = self.mount_of(inner, socket) {
            let ext_tv = TypedValue::new(
                daedalus_client::WireType::Scalar(daedalus_types::Scalar::String),
                daedalus_client::WireValue::String(mount.to_string()),
            );
            let _ = client.push_channel(&format!("camera.{stream}.extrinsics"), "", "json", ext_tv);
        }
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

    /// [`Self::make`] with every tag the field has. When `allow_placeholder_socket` is true (graph
    /// inspection on a stopped pipeline), a placeholder camera socket is used if no live Styx socket
    /// is available yet so `board.pipeline.graph` always returns the complete editable graph.
    fn make_whole(
        &self,
        client: Option<&Client>,
        inner: &Inner,
        name: &str,
        settings: &Settings,
        allow_placeholder_socket: bool,
    ) -> Result<Made, String> {
        let known = inner.store.get(name);
        // Composable upstream inheritance: when `upstream_pipeline` names another pipeline (e.g.
        // `apriltag-live`), inherit its AprilTag detection settings so users configure tags once.
        let mut effective = settings.clone();
        if let Some(upstream_name) = settings.upstream_pipeline.as_deref()
            && upstream_name != name
            && let Some(upstream) = inner.store.get(upstream_name)
        {
            effective.family = upstream.settings.family.clone();
            effective.tracked = upstream.settings.tracked;
            effective.pyramid_level = upstream.settings.pyramid_level;
            effective.tag_size_m = upstream.settings.tag_size_m;
            effective.layout = upstream.settings.layout.clone();
        }
        let mut made = Made {
            json: String::new(),
            family: normalize_family(&effective.family),
            socket: effective.socket.clone(),
            cameras: Vec::new(),
            model_path: effective.model_path.clone(),
            labels_path: effective.labels_path.clone(),
            intrinsics: None,
            depth_source: None,
            depth_status: None,
        };
        if let Some(graph) = known.and_then(|p| p.graph.as_ref()) {
            let mut graph = graph.clone();
            made.socket = put_on_camera(&mut graph, &effective.socket)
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
        let is_stereo = matches!(
            preset,
            STEREO_DEPTH_GRAPH_NAME | STEREO_MAPPING_3D_GRAPH_NAME
        ) || (preset == DEPTH_GRAPH_NAME
            && matches!(
                effective.depth_mode.as_deref(),
                Some("stereo_sbs" | "stereo_dual")
            ));
        if effective.cameras.len() > 1 && !is_stereo {
            if preset != DEFAULT_GRAPH_NAME {
                return Err(format!("pipeline {name} runs on one camera"));
            }
            if let Some(c) = client {
                self.make_together(c, inner, &effective, &mut made)?;
                return Ok(made);
            }
        }
        if made.socket.is_empty() {
            made.socket = effective
                .left_socket
                .clone()
                .or_else(|| effective.cameras.first().cloned())
                .or_else(|| is_stereo.then(discover_preferred_stereo_socket).flatten())
                .or_else(discover_styx_socket)
                .or_else(|| {
                    (allow_placeholder_socket || preset == LOCALIZATION_GRAPH_NAME)
                        .then(|| "/run/styx/cameras/cam0.isp1.sock".to_owned())
                })
                .ok_or("no live Styx camera socket found under /run/styx/cameras")?;
        }
        let socket = &*made.socket;
        let cam_lit = camera_lit(&self.calibrations, socket);
        let ext_lit = self
            .mount_of(inner, socket)
            .and_then(|transform| crate::calibration::extrinsics_lit(&transform));
        let has_lemnos_sensors =
            || client.is_some_and(|c| host_has_plugin(c, LEMNOS_SOURCE_PLUGIN));
        let fuse_sensors = || fuses_imu(has_lemnos_sensors());
        let sbs_swap = effective.swap_eyes.unwrap_or(true);
        let stereo_algo = effective.stereo_algorithm.as_deref().unwrap_or("sgbm");
        let explicit_stereo_pair = || -> Option<(String, String)> {
            if let (Some(l), Some(r)) = (
                effective.left_socket.as_deref().filter(|s| !s.is_empty()),
                effective.right_socket.as_deref().filter(|s| !s.is_empty()),
            ) {
                return Some((l.to_owned(), r.to_owned()));
            }
            if effective.cameras.len() >= 2 {
                return Some((effective.cameras[0].clone(), effective.cameras[1].clone()));
            }
            None
        };
        made.json = match preset {
            LOCALIZATION_GRAPH_NAME => {
                let upstream = effective
                    .upstream_pipeline
                    .as_deref()
                    .filter(|s| !s.is_empty() && *s != name)
                    .unwrap_or(DEFAULT_GRAPH_NAME);
                build_localization_graph_json_with_orientation(
                    upstream,
                    effective.tag_size_m,
                    cam_lit,
                    ext_lit,
                    fuse_sensors(),
                    has_lemnos_sensors(),
                )?
            }
            FEATURES_GRAPH_NAME => build_features_graph_json(socket)?,
            MAPPING_3D_GRAPH_NAME => {
                made.depth_status = Some(
                    "Atomic 3D mapping — subscribes live to AprilTag detections without duplicating detection".to_owned(),
                );
                let upstream = effective
                    .upstream_pipeline
                    .as_deref()
                    .filter(|s| !s.is_empty() && *s != name)
                    .unwrap_or(DEFAULT_GRAPH_NAME);
                build_composable_mapping_3d_graph_json_with_orientation(
                    socket,
                    upstream,
                    effective.tag_size_m,
                    cam_lit,
                    ext_lit,
                    has_lemnos_sensors(),
                )?
            }
            DEPTH_GRAPH_NAME => {
                let requested_mode = effective.depth_mode.as_deref().unwrap_or("auto");
                let pair = explicit_stereo_pair().or_else(|| {
                    if requested_mode == "stereo_dual" || requested_mode == "adaptive" {
                        match discover_stereo_source(socket) {
                            StereoSourceMode::Dual { left, right }
                                if camera_sensor_key(&left) != camera_sensor_key(&right) =>
                            {
                                Some((left, right))
                            }
                            _ => {
                                // Only auto-pair two DISTINCT physical cameras of the same class
                                // (2 distinct CSI cameras or 2 distinct USB cameras); never pair
                                // `cam0.isp0` + `cam0.isp1` of the same sensor or CSI + USB.
                                let all = list_styx_camera_sockets();
                                let mut by_sensor: Vec<String> = Vec::new();
                                for s in &all {
                                    if is_usb_or_v4l2_socket(s) != is_usb_or_v4l2_socket(socket) {
                                        continue;
                                    }
                                    if !is_usb_or_v4l2_socket(s) && !s.ends_with(".isp1.sock") {
                                        continue;
                                    }
                                    let key = camera_sensor_key(s);
                                    if !by_sensor.iter().any(|k| camera_sensor_key(k) == key) {
                                        by_sensor.push(s.clone());
                                    }
                                }
                                if by_sensor.len() >= 2 {
                                    Some((by_sensor[0].clone(), by_sensor[1].clone()))
                                } else {
                                    None
                                }
                            }
                        }
                    } else {
                        None
                    }
                });
                let pose_upstream = effective
                    .upstream_pipeline
                    .as_deref()
                    .filter(|s| !s.is_empty() && *s != name)
                    .unwrap_or(MAPPING_3D_GRAPH_NAME);
                if requested_mode == "adaptive" {
                    let (left, right) = match pair {
                        Some((l, r)) => (l, Some(r)),
                        None => (socket.to_owned(), None),
                    };
                    if let Some(ref r) = right {
                        made.cameras = vec![
                            RunCamera {
                                mount: self.mount_of(inner, &left),
                                socket: left.clone(),
                            },
                            RunCamera {
                                mount: self.mount_of(inner, r),
                                socket: r.clone(),
                            },
                        ];
                        made.depth_status = Some(format!(
                            "Adaptive Depth ({} stereo across 2 cameras, automatic mono fallback)",
                            stereo_algo.to_uppercase()
                        ));
                    } else {
                        made.depth_status = Some(
                            "Mono Plane-Sweep Depth — move camera slightly for parallax".to_owned(),
                        );
                    }
                    build_unified_depth_adaptive_graph_json(
                        &left,
                        right.as_deref(),
                        pose_upstream,
                        cam_lit,
                        ext_lit,
                        stereo_algo,
                    )?
                } else {
                    let use_dual = match requested_mode {
                        "mono" | "stereo_sbs" => false,
                        "stereo_dual" => true,
                        _ => pair.is_some(),
                    };
                    let use_sbs = match requested_mode {
                        "stereo_sbs" => true,
                        "mono" | "stereo_dual" => false,
                        _ => !use_dual && is_usb_or_v4l2_socket(socket),
                    };
                    if use_dual {
                        let (left, right) =
                            pair.unwrap_or_else(|| (socket.to_owned(), socket.to_owned()));
                        made.cameras = vec![
                            RunCamera {
                                mount: self.mount_of(inner, &left),
                                socket: left.clone(),
                            },
                            RunCamera {
                                mount: self.mount_of(inner, &right),
                                socket: right.clone(),
                            },
                        ];
                        made.depth_status = Some(format!(
                            "Unified Depth (2-camera stereo, {}): left + right separate cameras",
                            stereo_algo.to_uppercase()
                        ));
                        build_unified_depth_stereo_graph_json(
                            &left,
                            &right,
                            cam_lit,
                            ext_lit,
                            stereo_algo,
                        )?
                    } else if use_sbs {
                        let swap_eyes = effective.swap_eyes.unwrap_or(true);
                        made.depth_status = Some(format!(
                            "Unified Depth (side-by-side stereo camera, {})",
                            stereo_algo.to_uppercase()
                        ));
                        build_unified_depth_sbs_graph_json(
                            socket,
                            cam_lit,
                            ext_lit,
                            stereo_algo,
                            swap_eyes,
                        )?
                    } else {
                        made.depth_status = Some(
                            "Unified Depth (1-camera mono plane-sweep via Orion map pose; switch mode for 2-camera, SBS, or Adaptive)".to_owned(),
                        );
                        build_unified_depth_mono_graph_json(
                            socket,
                            pose_upstream,
                            cam_lit,
                            ext_lit,
                        )?
                    }
                }
            }
            MONO_DEPTH_GRAPH_NAME => {
                if let Some(model) = resolve_mono_depth_model(
                    &crate::models::models_dir(),
                    effective.model_path.as_deref(),
                    &effective.accelerator,
                ) {
                    made.model_path = Some(model.clone());
                    build_ml_mono_depth_graph_json(socket, &model, cam_lit, &effective.accelerator)?
                } else {
                    made.depth_status = Some(
                        "Monocular keyframe depth — move camera slowly to triangulate, or upload a depth model in Models".to_owned(),
                    );
                    build_mono_depth_graph_json(socket, cam_lit, ext_lit)?
                }
            }
            STEREO_DEPTH_GRAPH_NAME => {
                let mode = match explicit_stereo_pair() {
                    Some((left, right)) => StereoSourceMode::Dual { left, right },
                    None => discover_stereo_source(socket),
                };
                match mode {
                    StereoSourceMode::Dual { left, right } => {
                        made.cameras = vec![
                            RunCamera {
                                mount: self.mount_of(inner, &left),
                                socket: left.clone(),
                            },
                            RunCamera {
                                mount: self.mount_of(inner, &right),
                                socket: right.clone(),
                            },
                        ];
                        build_stereo_depth_graph_json_with_algo(
                            &left,
                            &right,
                            cam_lit,
                            stereo_algo,
                        )?
                    }
                    StereoSourceMode::SideBySide { socket: sbs } => {
                        if !is_usb_or_v4l2_socket(&sbs) {
                            made.depth_status = Some(
                                "Single camera active — select Left & Right camera inputs or connect a stereo camera".to_owned(),
                            );
                        }
                        build_stereo_depth_sbs_graph_json_with_algo(
                            &sbs,
                            cam_lit,
                            1,
                            sbs_swap,
                            stereo_algo,
                        )?
                    }
                }
            }
            STEREO_MAPPING_3D_GRAPH_NAME => {
                let mode = match explicit_stereo_pair() {
                    Some((left, right)) => StereoSourceMode::Dual { left, right },
                    None => discover_stereo_source(socket),
                };
                match mode {
                    StereoSourceMode::Dual { left, right } => {
                        made.cameras = vec![
                            RunCamera {
                                mount: self.mount_of(inner, &left),
                                socket: left.clone(),
                            },
                            RunCamera {
                                mount: self.mount_of(inner, &right),
                                socket: right.clone(),
                            },
                        ];
                        build_stereo_mapping_3d_dual_graph_json_with_algo(
                            &left,
                            &right,
                            cam_lit,
                            ext_lit,
                            stereo_algo,
                        )?
                    }
                    StereoSourceMode::SideBySide { socket: sbs } => {
                        if !is_usb_or_v4l2_socket(&sbs) {
                            made.depth_status = Some(
                                "Single camera active — select Left & Right camera inputs or connect a stereo camera".to_owned(),
                            );
                        }
                        build_stereo_mapping_3d_sbs_graph_json_with_algo(
                            &sbs,
                            cam_lit,
                            ext_lit,
                            1,
                            sbs_swap,
                            stereo_algo,
                        )?
                    }
                }
            }
            ML_GRAPH_NAME => {
                let (model, labels) = resolve_ml_paths(
                    &crate::models::models_dir(),
                    effective.model_path.as_deref(),
                    effective.labels_path.as_deref(),
                    false,
                    &effective.accelerator,
                );
                let json = build_ml_infer_graph_json(
                    socket,
                    &model,
                    &labels,
                    "auto",
                    effective.confidence,
                    effective.top_k,
                    &effective.accelerator,
                )?;
                made.model_path = (!model.is_empty()).then_some(model);
                made.labels_path = (!labels.is_empty()).then_some(labels);
                json
            }
            ML_DETECT_GRAPH_NAME | ML_CLASSIFY_GRAPH_NAME => {
                let classify = preset == ML_CLASSIFY_GRAPH_NAME;
                let (model, labels) = resolve_ml_paths(
                    &crate::models::models_dir(),
                    effective.model_path.as_deref(),
                    effective.labels_path.as_deref(),
                    classify,
                    &effective.accelerator,
                );
                let json = if classify {
                    build_ml_classify_graph_json(
                        socket,
                        &model,
                        &labels,
                        effective.top_k,
                        &effective.accelerator,
                    )?
                } else {
                    build_ml_detect_graph_json(
                        socket,
                        &model,
                        &labels,
                        effective.confidence,
                        &effective.accelerator,
                    )?
                };
                made.model_path = (!model.is_empty()).then_some(model);
                made.labels_path = (!labels.is_empty()).then_some(labels);
                json
            }
            _ => build_apriltag_graph_json_with_sensors(
                socket,
                &made.family,
                effective.tracked,
                effective.pyramid_level,
                effective.tag_size_m,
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
    ) -> Result<ActivePipeline, GraphFailure> {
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
            Err(why) => crate::faults::fault(&fault, &why.reason),
        }
        started
    }

    fn try_run(
        &self,
        inner: &mut Inner,
        name: &str,
        settings: &Settings,
        additive: bool,
    ) -> Result<ActivePipeline, GraphFailure> {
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
            GraphFailure::daemon("start", e)
        })?;
        inner.wanted.retain(|w| additive && w.name != name);
        let orion_node_topics = extract_orion_node_topics(&made.json);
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
            depth_status: made.depth_status,
            upstream_pipeline: settings.upstream_pipeline.clone(),
            orion_node_topics,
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
                a.graph == LOCALIZATION_GRAPH_NAME
                    || a.cameras
                        .iter()
                        .any(|c| crate::calibration::stream_of(&c.socket) == stream)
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
            .or_else(|| {
                inner
                    .active_runs
                    .iter()
                    .find(|a| a.graph == LOCALIZATION_GRAPH_NAME)
                    .or_else(|| inner.primary_active())
                    .map(|a| &*a.graph)
            })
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
        if let Ok(client) = self.ensure_client(inner).cloned() {
            self.publish_tag_map(&client, inner, &name);
        }
        Ok(json!({ "ok": true, "name": name, "tags": tags }))
    }

    /// `board.pipeline.tag_map`: reads, selects, creates, saves, or deletes AprilTag field/world maps
    /// and immediately publishes the active map onto Orion (`field.tag_map`) so `localization-live`
    /// and `mapping-3d-live` update live without hidden hardcoded layouts.
    fn cmd_tag_map(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());
        let preset = args
            .get("preset")
            .or_else(|| args.get("map_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tag_size_m = args
            .get("tag_size_m")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);
        let field_length_m = args
            .get("field_length_m")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0);
        let field_width_m = args
            .get("field_width_m")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0);
        let save_flag = args.get("save").and_then(Value::as_bool).unwrap_or(false)
            || action.as_deref() == Some("save");
        let custom_tags = args.get("tags").and_then(Value::as_array);

        let mut changed = false;
        if action.as_deref() == Some("delete") {
            let target = preset.ok_or("delete requires `preset` (map id)")?;
            if is_builtin_tag_map_preset(target) {
                return Err(format!("cannot delete built-in tag map preset `{target}`"));
            }
            TagMapState::delete_named(&inner.tag_map_path, target);
            if inner.tag_map.id == sanitize_map_slug(target) || inner.tag_map.id == target {
                inner.tag_map = TagMapState::from_preset("2026-rebuilt-welded", 0.1651)
                    .expect("default tag map preset");
                changed = true;
            }
        } else if let Some(items) = custom_tags {
            let default_side = tag_size_m.unwrap_or(inner.tag_map.tag_size_m);
            let mut parsed = Vec::with_capacity(items.len());
            for item in items {
                let id = item
                    .get("id")
                    .or_else(|| item.get("ID"))
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or("each tag in `tags` requires an integer `id`")?;
                let x = item
                    .get("x")
                    .or_else(|| item.pointer("/pose/translation/x"))
                    .or_else(|| item.pointer("/translation/0"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let y = item
                    .get("y")
                    .or_else(|| item.pointer("/pose/translation/y"))
                    .or_else(|| item.pointer("/translation/1"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let z = item
                    .get("z")
                    .or_else(|| item.pointer("/pose/translation/z"))
                    .or_else(|| item.pointer("/translation/2"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let roll_deg = item
                    .get("roll_deg")
                    .or_else(|| item.get("roll"))
                    .or_else(|| item.pointer("/rpy_deg/0"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let pitch_deg = item
                    .get("pitch_deg")
                    .or_else(|| item.get("pitch"))
                    .or_else(|| item.pointer("/rpy_deg/1"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let yaw_deg = item
                    .get("yaw_deg")
                    .or_else(|| item.get("yaw"))
                    .or_else(|| item.pointer("/rpy_deg/2"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let side_m = item
                    .get("side_m")
                    .or_else(|| item.get("side"))
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(default_side);
                if !(x.is_finite()
                    && y.is_finite()
                    && z.is_finite()
                    && roll_deg.is_finite()
                    && pitch_deg.is_finite()
                    && yaw_deg.is_finite())
                {
                    return Err(format!("tag {id} has non-finite pose values"));
                }
                parsed.push(TagMapEntry {
                    id,
                    x,
                    y,
                    z,
                    roll_deg,
                    pitch_deg,
                    yaw_deg,
                    side_m,
                });
            }
            let label = name.unwrap_or("Custom Tag Map").to_owned();
            let raw_id = preset.unwrap_or(if save_flag { label.as_str() } else { "custom" });
            let id = if is_builtin_tag_map_preset(raw_id) && save_flag {
                format!("{}-custom", sanitize_map_slug(raw_id))
            } else {
                sanitize_map_slug(raw_id)
            };
            inner.tag_map = TagMapState {
                id,
                name: label,
                tag_size_m: default_side,
                field_length_m: field_length_m.unwrap_or(inner.tag_map.field_length_m),
                field_width_m: field_width_m.unwrap_or(inner.tag_map.field_width_m),
                tags: parsed,
            };
            if save_flag || !is_builtin_tag_map_preset(&inner.tag_map.id) {
                inner.tag_map.save_named(&inner.tag_map_path);
            }
            changed = true;
        } else if let Some(p) = preset {
            let side = tag_size_m
                .or_else(|| default_tag_size_for_preset(p))
                .unwrap_or(inner.tag_map.tag_size_m);
            let mut next = TagMapState::from_preset(p, side)
                .or_else(|| TagMapState::load_saved(&inner.tag_map_path, p))
                .ok_or_else(|| {
                    format!(
                        "unknown tag map preset `{p}` (use 2026-rebuilt-welded, 2026-rebuilt-andymark, 2025-2026-ftc-decode, 2026-2027-ftc-biobuzz, none, or a saved map id)"
                    )
                })?;
            if let Some(label) = name {
                next.name = label.to_owned();
            }
            if let Some(len) = field_length_m {
                next.field_length_m = len;
            }
            if let Some(wid) = field_width_m {
                next.field_width_m = wid;
            }
            if save_flag && !is_builtin_tag_map_preset(&next.id) {
                next.save_named(&inner.tag_map_path);
            }
            inner.tag_map = next;
            changed = true;
        } else if tag_size_m.is_some()
            || field_length_m.is_some()
            || field_width_m.is_some()
            || name.is_some()
        {
            if let Some(side) = tag_size_m {
                inner.tag_map.tag_size_m = side;
                for tag in &mut inner.tag_map.tags {
                    tag.side_m = side;
                }
            }
            if let Some(len) = field_length_m {
                inner.tag_map.field_length_m = len;
            }
            if let Some(wid) = field_width_m {
                inner.tag_map.field_width_m = wid;
            }
            if let Some(label) = name {
                inner.tag_map.name = label.to_owned();
            }
            if save_flag && !is_builtin_tag_map_preset(&inner.tag_map.id) {
                inner.tag_map.save_named(&inner.tag_map_path);
            }
            changed = true;
        }

        if changed {
            inner.tag_map.save(&inner.tag_map_path);
            if let Ok(client) = self.ensure_client(inner).cloned() {
                self.publish_tag_map(&client, inner, LOCALIZATION_GRAPH_NAME);
            }
        }
        Ok(inner.tag_map.to_api_json(&inner.tag_map_path))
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
                active.depth_status = made.depth_status.clone();
                active.upstream_pipeline = settings.upstream_pipeline.clone();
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
                "upstream_pipeline": a.upstream_pipeline,
                "depth_status": a.depth_status,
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
        let raw_name = ["name", "graph"]
            .iter()
            .find_map(|key| args.get(key)?.as_str().filter(|s| !s.is_empty()))
            .unwrap_or(DEFAULT_GRAPH_NAME);
        // Redirect deprecated legacy preset names to their unified Orion-bus successors so old
        // clients never spawn duplicate copies of `apriltag-live`.
        let name = match raw_name {
            STEREO_DEPTH_GRAPH_NAME | MONO_DEPTH_GRAPH_NAME => DEPTH_GRAPH_NAME,
            STEREO_MAPPING_3D_GRAPH_NAME => MAPPING_3D_GRAPH_NAME,
            ML_DETECT_GRAPH_NAME | ML_CLASSIFY_GRAPH_NAME => ML_GRAPH_NAME,
            other => other,
        };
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
        let client = self.ensure_client(inner)?.clone();
        let (mut reply, start) = deploy_submission(
            name,
            flag("activate", true),
            client.put_graph(name, text),
            || {
                let stored = stored_document(&client, name)?;
                inner.store.keep_graph(name, with_requires(graph, &stored));
                // The document names its own camera, unless this call names another.
                let mut settings = inner.store.settings(name, &Value::Null);
                settings.socket.clear();
                settings.take(args);
                inner.store.keep_settings(name, &settings);
                Ok(settings)
            },
        )?;
        if let Some(settings) = start {
            match self.run(inner, name, &settings, flag("additive", false)) {
                Ok(active) => reply["run_id"] = json!(active.run_id),
                Err(why) => return why.deployment(reply),
            }
        }
        Ok(reply)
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
        // Propagate upstream changes (e.g. AprilTag family/size/pyramid) live into any active
        // downstream pipeline linked via `upstream_pipeline = name`.
        let linked_downstream: Vec<ActivePipeline> = inner
            .active_runs
            .iter()
            .filter(|r| r.graph != name && r.upstream_pipeline.as_deref() == Some(&*name))
            .cloned()
            .collect();
        for downstream in linked_downstream {
            let down_settings = inner.store.settings(&downstream.graph, &Value::Null);
            let _ = self.remake(inner, &downstream, &down_settings);
        }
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
    /// Never requires starting a pipeline (or having a live camera / optional plugin installed) just to inspect
    /// its editable graph document.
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
        let client = self.ensure_client(inner).ok().cloned();
        let document = match own {
            Some(graph) if graph.get("requires").is_some() => graph,
            Some(graph) => {
                // Reading a saved document doesn't require its plugins to be installed or daedalusd online.
                if let Some(c) = client.as_ref()
                    && c.put_graph(&name, &graph.to_string()).is_ok()
                    && let Ok(stored) = stored_document(c, &name)
                {
                    inner.store.fill_requires(&name, &stored);
                    with_requires(graph, &stored)
                } else {
                    graph
                }
            }
            None if inner.running().contains(&&*name) => {
                if let Some(c) = client.as_ref()
                    && let Ok(doc) = stored_document(c, &name)
                {
                    doc
                } else {
                    let settings = inner.store.settings(&name, &Value::Null);
                    let made = self.make_opt(client.as_ref(), inner, &name, &settings, true)?;
                    serde_json::from_str::<Value>(&made.json)
                        .map_err(|e| format!("failed to parse preset graph `{name}`: {e}"))?
                }
            }
            None => {
                let settings = inner.store.settings(&name, &Value::Null);
                let made = self.make_opt(client.as_ref(), inner, &name, &settings, true)?;
                if let Some(c) = client.as_ref()
                    && let Ok(doc) = put_graph(c, &name, &made.json)
                {
                    doc
                } else {
                    serde_json::from_str::<Value>(&made.json)
                        .map_err(|e| format!("failed to parse preset graph `{name}`: {e}"))?
                }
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

    /// Lists all currently published Orion/bus topics in `daedalusd` (`board.pipeline.channels`).
    fn cmd_channels(&self, inner: &mut Inner) -> Result<Value, String> {
        self.settle(inner);
        let Ok(client) = self.ensure_client(inner) else {
            return Ok(json!({ "channels": [] }));
        };
        let items = client
            .list_channels()
            .map_err(|e| format!("list_channels failed: {e}"))?;
        Ok(json!({ "channels": daedalus_client::json::channels(&items) }))
    }

    /// Reads newly updated local `orion.publish` topics from `daedalusd` without blocking the
    /// Orion event loop, returning `(topic, type_expr, json_text, raw_bytes)` for mirroring onto
    /// the board's real `orion-node`.
    pub(crate) fn read_published_orion_topics(
        &self,
        last_seqs: &mut BTreeMap<String, u64>,
    ) -> Vec<(String, String, String, Vec<u8>)> {
        let Ok(mut inner) = self.inner.try_lock() else {
            return Vec::new();
        };
        let Ok(client) = self.ensure_client(&mut inner) else {
            return Vec::new();
        };
        let Ok(channels) = client.list_channels() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for ch in channels {
            if !ch.peer.is_empty() || ch.topic.is_empty() {
                continue;
            }
            if last_seqs.get(&ch.topic).copied() == Some(ch.seq) {
                continue;
            }
            if let Ok(Some(sample)) = client.read_channel(&ch.topic, "") {
                last_seqs.insert(ch.topic.clone(), sample.seq);
                let json_text = sample.json.unwrap_or_default();
                out.push((ch.topic, sample.type_expr, json_text, sample.bytes));
            }
        }
        out
    }

    /// Returns `(peer, topic)` pairs requested by `orion.subscribe` nodes in active/stored graphs
    /// that need bridging from local `orion-node` or a remote peer Raze.
    pub(crate) fn desired_external_orion_subs(&self) -> Vec<(String, String)> {
        let Ok(inner) = self.inner.try_lock() else {
            return Vec::new();
        };
        let mut wanted: Vec<(String, String)> = Vec::new();
        for run in &inner.active_runs {
            let name = &run.graph;
            let Some(doc) = inner.store.get(name).and_then(|p| p.graph.as_ref()) else {
                continue;
            };
            let Some(nodes) = doc.pointer("/graph/nodes").and_then(Value::as_array) else {
                continue;
            };
            for node in nodes {
                let id = node.get("id").and_then(Value::as_str).unwrap_or("");
                if id != "orion.subscribe" && id != "daedalus:pipeline.subscribe" {
                    continue;
                }
                let peer = node
                    .pointer("/consts/peer/value")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned();
                let topic = node
                    .pointer("/consts/topic/value")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned();
                if !topic.is_empty() && !wanted.iter().any(|(p, t)| p == &peer && t == &topic) {
                    wanted.push((peer, topic));
                }
            }
        }
        wanted
    }

    /// Pushes a live sample received from real `orion-node` (local or peer Raze) into `daedalusd`'s
    /// topic bus so `orion.subscribe` nodes consume it with zero recomputation.
    pub(crate) fn push_external_orion_sample(
        &self,
        topic: &str,
        peer: &str,
        type_expr: &str,
        json_text: Option<&str>,
        raw_bytes: &[u8],
    ) {
        let Ok(mut inner) = self.inner.try_lock() else {
            return;
        };
        let Ok(client) = self.ensure_client(&mut inner) else {
            return;
        };
        let tv = if !raw_bytes.is_empty() {
            TypedValue::new(
                daedalus_client::WireType::Scalar(daedalus_types::Scalar::Bytes),
                daedalus_client::WireValue::Bytes(raw_bytes.to_vec()),
            )
        } else if let Some(text) = json_text {
            TypedValue::new(
                daedalus_client::WireType::Scalar(daedalus_types::Scalar::String),
                daedalus_client::WireValue::String(text.to_owned()),
            )
        } else {
            return;
        };
        let ty = if type_expr.trim().is_empty() {
            if !raw_bytes.is_empty() {
                "bytes"
            } else {
                "string"
            }
        } else {
            type_expr
        };
        let _ = client.push_channel(topic, peer, ty, tv);
    }

    fn resolve_tap_target(
        &self,
        inner: &mut Inner,
        args: &Value,
    ) -> Result<(String, RunId, u32, String), String> {
        self.settle(inner);
        let node = args
            .get("node")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "tap requires integer `node` index".to_owned())?;
        let port = args
            .get("port")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "tap requires non-empty `port` name".to_owned())?
            .to_owned();
        let req_run_id = args.get("run_id").and_then(Value::as_u64).unwrap_or(0);
        let req_name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let active = if req_run_id > 0 {
            inner
                .active_runs
                .iter()
                .find(|r| r.run_id == req_run_id)
                .cloned()
        } else if let Some(name) = req_name {
            inner.active_runs.iter().find(|r| r.graph == name).cloned()
        } else {
            inner.primary_active().cloned()
        };

        let Some(run) = active else {
            return Err(match req_name {
                Some(name) => format!("pipeline `{name}` is not running"),
                None => "no pipeline is currently running".to_owned(),
            });
        };
        Ok((run.graph, run.run_id, node, port))
    }

    /// Fallback for tapping retained `orion.subscribe` / `orion.publish` nodes whose retained
    /// topic already fired before the tap was attached (e.g. `field.tag_map`, `camera.*.calibration`):
    /// reads the latest retained sample directly from daedalusd's ChannelBus.
    fn retained_orion_node_sample(
        client: &Client,
        inner: &Inner,
        run_id: RunId,
        node: u32,
    ) -> Option<Value> {
        let run = inner.active_runs.iter().find(|r| r.run_id == run_id)?;
        let (topic, peer) = run.orion_node_topics.get(&node)?;
        let sample = client.read_channel(topic, peer).ok().flatten()?;
        let val = sample
            .json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or(Value::Null);
        Some(json!({
            "kind": "json",
            "seq": sample.seq,
            "timestamp_ns": sample.timestamp_ns,
            "type": sample.type_expr,
            "value": val,
        }))
    }

    fn cmd_tap(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let (graph, run_id, node, port) = self.resolve_tap_target(inner, args)?;
        let client = self.ensure_client(inner)?.clone();
        client
            .tap(run_id, node, &port)
            .map_err(|e| format!("tap failed: {e}"))?;
        let sample = client.tap_read(run_id, node, &port).ok().flatten();
        let sample_json = if sample.is_some() {
            daedalus_client::json::tap_sample(&sample)
        } else {
            Self::retained_orion_node_sample(&client, inner, run_id, node).unwrap_or(Value::Null)
        };
        Ok(json!({
            "ok": true,
            "graph": graph,
            "run_id": run_id,
            "node": node,
            "port": port,
            "sample": sample_json,
        }))
    }

    fn cmd_untap(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let (graph, run_id, node, port) = self.resolve_tap_target(inner, args)?;
        let client = self.ensure_client(inner)?.clone();
        client
            .untap(run_id, node, &port)
            .map_err(|e| format!("untap failed: {e}"))?;
        Ok(json!({
            "ok": true,
            "graph": graph,
            "run_id": run_id,
            "node": node,
            "port": port,
        }))
    }

    fn cmd_tap_read(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let (graph, run_id, node, port) = self.resolve_tap_target(inner, args)?;
        let client = self.ensure_client(inner)?.clone();
        let sample = client
            .tap_read(run_id, node, &port)
            .map_err(|e| format!("tap_read failed: {e}"))?;
        let sample_json = if sample.is_some() {
            daedalus_client::json::tap_sample(&sample)
        } else {
            Self::retained_orion_node_sample(&client, inner, run_id, node).unwrap_or(Value::Null)
        };
        Ok(json!({
            "ok": true,
            "graph": graph,
            "run_id": run_id,
            "node": node,
            "port": port,
            "sample": sample_json,
        }))
    }

    /// `board.pipeline.trigger`: fires a one-shot trigger or state value onto an Orion/Daedalus
    /// channel (e.g. `trigger.mapping.reset`, `trigger.mapping.pause`) so running graphs subscribed
    /// via `orion.subscribe` react immediately.
    fn cmd_trigger(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let topic = args
            .get("topic")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "board.pipeline.trigger requires a non-empty `topic`".to_owned())?;
        if topic.len() > 160 || topic.contains(['\n', '\r', '\0']) {
            return Err("trigger `topic` is invalid".to_owned());
        }
        let val = args.get("value").cloned().unwrap_or(json!(true));
        let (type_expr, tv) = trigger_typed_value(&val);

        // If resetting mapping/depth, clear cached map snapshot & advance mesh epoch immediately
        // so UIs drop stale points on the very next frame while daedalusd resets its state.
        let is_reset = topic.ends_with(".reset") || topic.contains("mapping.reset");
        if is_reset && val.as_bool() != Some(false) {
            if let Some(latest) = self
                .latest
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
                && let Some(obj) = latest.as_object_mut()
            {
                obj.insert("map".to_owned(), Value::Null);
            }
            self.mesh
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .start_over();
        }

        let delivered = match self.ensure_client(inner) {
            Ok(client) => client.push_channel(topic, "", type_expr, tv).is_ok(),
            Err(_) => false,
        };
        Ok(json!({
            "ok": true,
            "topic": topic,
            "value": val,
            "delivered": delivered,
        }))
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
                    None,
                    None,
                    None,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    0,
                );
                none["at_ms"] = Value::Null;
                none
            });
        with_faults(&mut answer, &faults);
        fit_detections_action_budget(&mut answer, DETECTIONS_ACTION_MAX_BYTES);
        Ok(answer)
    }
}

/// Converts a JSON trigger value into a Daedalus `TypedValue` + type expression so `orion.subscribe`
/// wired to `bool`, numeric, string, or JSON inputs receives the native type directly.
fn trigger_typed_value(val: &Value) -> (&'static str, TypedValue) {
    match val {
        Value::Bool(b) => (
            "bool",
            TypedValue::new(
                daedalus_client::WireType::Scalar(daedalus_types::Scalar::Bool),
                daedalus_client::WireValue::Bool(*b),
            ),
        ),
        Value::Number(n) if n.is_i64() => (
            "i64",
            TypedValue::new(
                daedalus_client::WireType::Scalar(daedalus_types::Scalar::Int),
                daedalus_client::WireValue::I64(n.as_i64().unwrap_or(0)),
            ),
        ),
        Value::Number(n) => (
            "f64",
            TypedValue::new(
                daedalus_client::WireType::Scalar(daedalus_types::Scalar::Float),
                daedalus_client::WireValue::F64(n.as_f64().unwrap_or(0.0)),
            ),
        ),
        Value::String(s) => (
            "string",
            TypedValue::new(
                daedalus_client::WireType::Scalar(daedalus_types::Scalar::String),
                daedalus_client::WireValue::String(s.clone()),
            ),
        ),
        _ => (
            "json",
            TypedValue::new(
                daedalus_client::WireType::Scalar(daedalus_types::Scalar::String),
                daedalus_client::WireValue::String(val.to_string()),
            ),
        ),
    }
}

/// Safe ceiling for `board.pipeline.detections` RPC action answers (Orion's action frame limit is ~65,391 B;
/// full lossless `depth.grid_b64`, `map`, and `features` blobs continue streaming on the 512 KiB `.detections` topic).
const DETECTIONS_ACTION_MAX_BYTES: usize = 58 * 1024;

fn fit_detections_action_budget(answer: &mut Value, max_bytes: usize) {
    let fits = |v: &Value| serde_json::to_vec(v).is_ok_and(|b| b.len() <= max_bytes);
    if fits(answer) {
        return;
    }
    let Some(obj) = answer.as_object_mut() else {
        return;
    };
    // 1. Strip transient 2D `features` tracks first (~22 KB, continuously re-sent at 30 Hz on `.detections` topic).
    if obj.get("features").is_some_and(|v| !v.is_null()) {
        obj.insert("features".to_owned(), Value::Null);
        if fits(answer) {
            return;
        }
    }
    let Some(obj) = answer.as_object_mut() else {
        return;
    };
    // 2. Strip heavy `depth` point/grid arrays while preserving all depth metadata (grid_w/h, point_count, status).
    if let Some(depth) = obj.get_mut("depth").and_then(Value::as_object_mut) {
        let stripped = depth.remove("grid_b64").is_some() | depth.remove("points").is_some();
        if stripped {
            depth.insert("stream_only".to_owned(), json!(true));
        }
        if fits(answer) {
            return;
        }
    }
    let Some(obj) = answer.as_object_mut() else {
        return;
    };
    // 3. Strip heavy `map` point/color arrays while preserving all map metadata, pose, and `mesh` head.
    if let Some(map) = obj.get_mut("map").and_then(Value::as_object_mut) {
        let stripped = map.remove("points").is_some()
            | map.remove("colors").is_some()
            | map.remove("deltas").is_some();
        if stripped {
            map.insert("stream_only".to_owned(), json!(true));
        }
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

/// Only a planner response has diagnostics. Lost requests and protocol errors
/// stay call errors, since in particular we cannot say whether a lost put took effect.
#[derive(Debug)]
struct GraphFailure {
    reason: String,
    diagnostics: Option<Vec<Diagnostic>>,
}

impl GraphFailure {
    fn daemon(operation: &str, error: ClientError) -> Self {
        match error {
            ClientError::Service(error) if error.code == ErrorCode::PlanningFailed => Self {
                reason: error.message,
                diagnostics: Some(error.diagnostics),
            },
            other => format!("daedalusd {operation} failed: {other}").into(),
        }
    }

    fn deployment(self, mut reply: Value) -> Result<Value, String> {
        let Some(found) = self.diagnostics else {
            return Err(self.reason);
        };
        reply["ok"] = json!(false);
        reply["reason"] = json!(self.reason);
        let mut diagnostics = djson::diagnostics(&found);
        // A successful put may have warned before a later plan failed.
        if let (Some(previous), Some(items)) =
            (reply["diagnostics"].as_array(), diagnostics.as_array_mut())
        {
            for item in previous {
                if !items.contains(item) {
                    items.push(item.clone());
                }
            }
        }
        reply["diagnostics"] = diagnostics;
        Ok(reply)
    }
}

impl From<String> for GraphFailure {
    fn from(reason: String) -> Self {
        Self {
            reason,
            diagnostics: None,
        }
    }
}

// Other board calls (activate, graph, patch) have a string error contract.
impl From<GraphFailure> for String {
    fn from(failure: GraphFailure) -> Self {
        failure.reason
    }
}

/// A Graph reply means daedalusd stored the document, even with node_missing.
/// Mirror it locally, but do not replace an active run while a plugin is missing.
fn deploy_submission(
    name: &str,
    activate: bool,
    put: Result<Vec<Diagnostic>, ClientError>,
    keep: impl FnOnce() -> Result<Settings, String>,
) -> Result<(Value, Option<Settings>), String> {
    let diags = match put {
        Ok(found) => found,
        Err(error) => {
            let rejected = GraphFailure::daemon("put_graph", error)
                .deployment(json!({ "graph": name, "stored": false }))?;
            return Ok((rejected, None));
        }
    };
    let settings = keep()?;
    let runnable = !diags.iter().any(|d| d.severity == Severity::Error);
    let mut reply = json!({ "ok": !activate || runnable, "stored": true, "graph": name });
    if !diags.is_empty() {
        reply["diagnostics"] = djson::diagnostics(&diags);
    }
    Ok((reply, (activate && runnable).then_some(settings)))
}

/// A graph to run must also have every node available.
fn put_graph(client: &Client, name: &str, json: &str) -> Result<Value, GraphFailure> {
    let diags = client
        .put_graph(name, json)
        .map_err(|e| GraphFailure::daemon("put_graph", e))?;
    if let Some(error) = diags.iter().find(|d| d.severity == Severity::Error) {
        return Err(GraphFailure {
            reason: format!("graph diagnostic: {}", error.message),
            diagnostics: Some(diags),
        });
    }
    stored_document(client, name).map_err(Into::into)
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
    let nodes = graph.pointer("/graph/nodes")?.as_array()?;
    let export = nodes
        .iter()
        .find(|node| node["id"] == "eidos:export.depth_json")
        .or_else(|| {
            nodes.iter().find(|node| {
                matches!(
                    node["id"].as_str(),
                    Some(
                        "eidos:depth.to_points" | "eidos:depth.mono_sweep" | "eidos:depth.rectify"
                    )
                )
            })
        })?;
    let Some(camera) = export
        .pointer("/consts/camera")
        .or_else(|| export.pointer("/consts/calibration"))
    else {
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
/// (`eidos:depth.stereo` or `eidos:depth.stereo_match`), "mapping" (`eidos:dense.map` or `eidos:depth.mono_sweep`,
/// from mono keyframes). None: no depth export, or a source HeliOS does not know.
fn depth_source(json: &str) -> Option<&'static str> {
    let graph: Value = serde_json::from_str(json).ok()?;
    let nodes = graph.pointer("/graph/nodes")?.as_array()?;
    let has = |id: &str| nodes.iter().any(|node| node["id"] == id);
    if !has("eidos:export.depth_json") && !has("eidos:depth.to_points") {
        return None;
    }
    [
        ("eidos:ml.depth", "ml"),
        ("eidos:depth.stereo", "stereo"),
        ("eidos:depth.stereo_match", "stereo"),
        ("eidos:dense.map", "mapping"),
        ("eidos:depth.mono_sweep", "mapping"),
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
        for name in ["known_tags", "layout", "fallback"] {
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
        let key = if node
            .pointer("/consts/known_tags/value")
            .and_then(Value::as_array)
            .is_some()
        {
            "/consts/known_tags/value"
        } else if node["id"] == "eidos:aruco.tag_map"
            && node
                .pointer("/consts/fallback/value")
                .and_then(Value::as_array)
                .is_some()
        {
            "/consts/fallback/value"
        } else {
            continue;
        };
        let Some(known) = node.pointer_mut(key).and_then(Value::as_array_mut) else {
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
        "capture_ns",
        "frame_width",
        "frame_height",
        "rate_hz",
        "camera_fps",
        "pipeline_fps",
        "latency_ms",
        "depth_status",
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

/// Per-run assembler for `apriltag-live` when serialized with generic `daedalus:data.to_json`
/// nodes (`detections_json`, `poses_json`, `camera_pose_json`, optional `fusion_status`) instead
/// of a bespoke exporter. Waits for matching frame `sequence` across present ports so detections,
/// per-tag poses, and robot pose never skew by a frame, while still working if a custom graph
/// wires only `detections_json`.
#[derive(Default)]
struct AprilTagParts {
    detections: Option<Value>,
    poses: Option<Value>,
    camera_pose: Option<Value>,
    fusion_status: Option<String>,
    seen_poses: bool,
    seen_camera_pose: bool,
    last_emitted_seq: Option<u64>,
    standalone_detections: bool,
}

impl AprilTagParts {
    fn on_detections(&mut self, value: Value, default_family: &str) -> Option<Value> {
        let next_seq = value.get("sequence").and_then(Value::as_u64);
        let prev_seq = self
            .detections
            .as_ref()
            .and_then(|v| v.get("sequence"))
            .and_then(Value::as_u64);
        if prev_seq.is_some() && next_seq != prev_seq && !self.seen_poses && !self.seen_camera_pose
        {
            self.standalone_detections = true;
        }
        self.detections = Some(value);
        self.try_assemble(default_family)
    }

    fn on_poses(&mut self, value: Value, default_family: &str) -> Option<Value> {
        self.seen_poses = true;
        self.standalone_detections = false;
        self.poses = Some(value);
        self.try_assemble(default_family)
    }

    fn on_camera_pose(&mut self, value: Value, default_family: &str) -> Option<Value> {
        self.seen_camera_pose = true;
        self.standalone_detections = false;
        self.camera_pose = Some(value);
        self.try_assemble(default_family)
    }

    fn try_assemble(&mut self, default_family: &str) -> Option<Value> {
        let det = self.detections.as_ref()?;
        let seq = det.get("sequence").and_then(Value::as_u64);
        if seq.is_some() && seq == self.last_emitted_seq {
            return None;
        }
        if !self.standalone_detections {
            if self.seen_poses {
                let p_seq = self
                    .poses
                    .as_ref()
                    .and_then(|v| v.get("sequence"))
                    .and_then(Value::as_u64);
                if p_seq != seq {
                    return None;
                }
            }
            if self.seen_camera_pose {
                let c_seq = self
                    .camera_pose
                    .as_ref()
                    .and_then(|v| v.get("sequence"))
                    .and_then(Value::as_u64);
                if c_seq != seq {
                    return None;
                }
            } else if !self.seen_poses {
                // On the very first tick of a multi-port graph, wait for `poses_json` /
                // `camera_pose_json` of the same sequence before emitting.
                return None;
            }
        }
        self.last_emitted_seq = seq;
        Some(assemble_apriltag_from_parts(
            det,
            self.poses.as_ref(),
            self.camera_pose.as_ref(),
            self.fusion_status.as_deref(),
            default_family,
        ))
    }
}

fn enum_variant_name(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("variant").and_then(Value::as_str))
}

fn se3_rotation_to_quat(rot: &Value) -> Option<[f64; 4]> {
    let rows = rot.as_array()?;
    if rows.len() != 3 {
        return None;
    }
    let mut m = [[0.0_f64; 3]; 3];
    for (r, row_val) in rows.iter().enumerate() {
        let cols = row_val.as_array()?;
        if cols.len() != 3 {
            return None;
        }
        for (c, v) in cols.iter().enumerate() {
            m[r][c] = v.as_f64()?;
        }
    }
    let trace = m[0][0] + m[1][1] + m[2][2];
    let (w, x, y, z) = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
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
    let n = (w * w + x * x + y * y + z * z).sqrt();
    if n > 1e-12 && n.is_finite() {
        Some([w / n, x / n, y / n, z / n])
    } else {
        Some([1.0, 0.0, 0.0, 0.0])
    }
}

fn se3_to_translation_quat(se3: &Value) -> Option<([f64; 3], [f64; 4])> {
    let t = se3.get("translation")?;
    let tx = t.get("x").and_then(Value::as_f64)?;
    let ty = t.get("y").and_then(Value::as_f64)?;
    let tz = t.get("z").and_then(Value::as_f64)?;
    let quat = se3_rotation_to_quat(se3.get("rotation")?)?;
    Some(([tx, ty, tz], quat))
}

/// Normalizes generic `daedalus:data.to_json` outputs of `eidos:detections`, `eidos:tag_poses`,
/// and `eidos:multi_tag_pose` into the canonical HeliOS AprilTag result schema.
fn assemble_apriltag_from_parts(
    det_val: &Value,
    poses_val: Option<&Value>,
    camera_pose_val: Option<&Value>,
    fusion_status: Option<&str>,
    default_family: &str,
) -> Value {
    let finite = |v: f64| if v.is_finite() { v } else { 0.0 };
    let seq = det_val.get("sequence").and_then(Value::as_u64).unwrap_or(0);
    let ts = det_val
        .get("timestamp_ns")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let fw = det_val
        .get("frame_width")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let fh = det_val
        .get("frame_height")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let family = det_val
        .get("family")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_family);

    let refined = det_val.get("refined").and_then(Value::as_array);
    let subpixel = det_val.get("subpixel").and_then(Value::as_array);
    let margins = det_val.get("decision_margins").and_then(Value::as_array);
    let mut detections_out = Vec::new();
    if let Some(items) = det_val.get("detections").and_then(Value::as_array) {
        for (idx, item) in items.iter().enumerate() {
            let id = item.get("id").and_then(Value::as_u64).unwrap_or(0);
            let hamming = item
                .get("hamming_distance")
                .or_else(|| item.get("hamming"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let extract_corners = |q: Option<&Value>| -> Option<Vec<Value>> {
                let arr = q?.get("corners")?.as_array()?;
                if arr.len() != 4 {
                    return None;
                }
                let mut out = Vec::with_capacity(4);
                for c in arr {
                    let x = finite(c.get("x").and_then(Value::as_f64).unwrap_or(0.0));
                    let y = finite(c.get("y").and_then(Value::as_f64).unwrap_or(0.0));
                    out.push(json!([x, y]));
                }
                Some(out)
            };
            let corners = extract_corners(
                refined
                    .and_then(|r| r.get(idx))
                    .filter(|q| q.get("refined").and_then(Value::as_bool).unwrap_or(false)),
            )
            .or_else(|| {
                extract_corners(
                    subpixel
                        .and_then(|s| s.get(idx))
                        .filter(|q| q.get("refined").and_then(Value::as_bool).unwrap_or(false)),
                )
            })
            .or_else(|| extract_corners(item.get("quad")))
            .unwrap_or_default();
            let margin = finite(
                margins
                    .and_then(|m| m.get(idx))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            );
            detections_out.push(json!({
                "id": id,
                "corners": corners,
                "decision_margin": margin,
                "hamming": hamming,
            }));
        }
    }

    let mut poses_out = Vec::new();
    if let Some(pv) = poses_val
        && let Some(items) = pv.get("poses").and_then(Value::as_array)
    {
        let reprojs = pv.get("reprojection_errors").and_then(Value::as_array);
        let ambigs = pv.get("ambiguities").and_then(Value::as_array);
        for (idx, pose) in items.iter().enumerate() {
            let id = pose.get("id").and_then(Value::as_u64).unwrap_or(0);
            let t = pose
                .get("translation")
                .and_then(Value::as_array)
                .map(|a| {
                    [
                        finite(a.first().and_then(Value::as_f64).unwrap_or(0.0)),
                        finite(a.get(1).and_then(Value::as_f64).unwrap_or(0.0)),
                        finite(a.get(2).and_then(Value::as_f64).unwrap_or(0.0)),
                    ]
                })
                .unwrap_or([0.0, 0.0, 0.0]);
            // Wire `TagPose.rotation` is `[x, y, z, w]`; JSON `"quat"` is `[w, x, y, z]`.
            let q = pose
                .get("rotation")
                .and_then(Value::as_array)
                .map(|a| {
                    [
                        finite(a.get(3).and_then(Value::as_f64).unwrap_or(1.0)),
                        finite(a.first().and_then(Value::as_f64).unwrap_or(0.0)),
                        finite(a.get(1).and_then(Value::as_f64).unwrap_or(0.0)),
                        finite(a.get(2).and_then(Value::as_f64).unwrap_or(0.0)),
                    ]
                })
                .unwrap_or([1.0, 0.0, 0.0, 0.0]);
            let reproj = finite(
                reprojs
                    .and_then(|r| r.get(idx))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            );
            let ambig = finite(
                ambigs
                    .and_then(|a| a.get(idx))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            );
            poses_out.push(json!({
                "id": id,
                "translation": t,
                "quat": q,
                "reprojection_error": reproj,
                "ambiguity": ambig,
            }));
        }
    }

    let mut out = json!({
        "sequence": seq,
        "timestamp_ns": ts,
        "frame_width": fw,
        "frame_height": fh,
        "family": family,
        "detections": detections_out,
        "poses": poses_out,
    });

    if let Some(mp) = camera_pose_val {
        out["robot_pose"] = format_robot_pose_from_multi_tag_pose(mp, fusion_status);
    }

    out
}

/// Converts a decoded `eidos:multi_tag_pose` JSON object (from `orion.publish` or `data.to_json`)
/// into the canonical HeliOS `robot_pose` JSON object.
fn format_robot_pose_from_multi_tag_pose(mp: &Value, fusion_status: Option<&str>) -> Value {
    let finite = |v: f64| if v.is_finite() { v } else { 0.0 };
    let valid = mp.get("valid").and_then(Value::as_bool).unwrap_or(false);
    let mirror = mp
        .get("mirror")
        .and_then(enum_variant_name)
        .unwrap_or("unique");
    let ambiguous = mirror == "ambiguous";
    let mut rp = serde_json::Map::new();
    if valid || ambiguous {
        let (frame_name, se3) = match mp.get("reference_from_rig").filter(|v| !v.is_null()) {
            Some(rig) => ("rig", rig),
            None => (
                "camera",
                mp.get("reference_from_camera").unwrap_or(&Value::Null),
            ),
        };
        rp.insert("valid".to_owned(), json!(valid));
        if !valid {
            rp.insert("status".to_owned(), json!("ambiguous"));
        }
        rp.insert("frame".to_owned(), json!(frame_name));
        if let Some((trans, quat)) = se3_to_translation_quat(se3) {
            rp.insert("translation".to_owned(), json!(trans));
            rp.insert("quat".to_owned(), json!(quat));
        }
        rp.insert(
            "rms_px".to_owned(),
            json!(finite(
                mp.get("rms_px").and_then(Value::as_f64).unwrap_or(0.0)
            )),
        );
        rp.insert(
            "ambiguity".to_owned(),
            json!(finite(
                mp.get("ambiguity").and_then(Value::as_f64).unwrap_or(0.0)
            )),
        );
        rp.insert(
            "inlier_tags".to_owned(),
            json!(mp.get("inlier_tags").and_then(Value::as_u64).unwrap_or(0)),
        );
        let mut inlier_ids = Vec::new();
        let mut outlier_ids = Vec::new();
        if let Some(tags) = mp.get("tags").and_then(Value::as_array) {
            for tag in tags {
                let Some(tid) = tag.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                if tag.get("inlier").and_then(Value::as_bool).unwrap_or(false) {
                    inlier_ids.push(tid);
                } else {
                    outlier_ids.push(tid);
                }
            }
        }
        rp.insert("inlier_ids".to_owned(), json!(inlier_ids));
        rp.insert("outlier_ids".to_owned(), json!(outlier_ids));
        if mirror == "disambiguated" {
            rp.insert("mirror".to_owned(), json!("disambiguated"));
        }
        if ambiguous {
            rp.insert(
                "mirror_ratio".to_owned(),
                json!(finite(
                    mp.get("mirror_ratio")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                )),
            );
            if let Some(alt) = mp.get("alternative").filter(|v| !v.is_null()) {
                let other = if frame_name == "rig" {
                    alt.get("reference_from_rig")
                        .filter(|v| !v.is_null())
                        .or_else(|| alt.get("reference_from_camera"))
                } else {
                    alt.get("reference_from_camera")
                };
                if let Some(other_se3) = other
                    && let Some((trans, quat)) = se3_to_translation_quat(other_se3)
                {
                    rp.insert(
                        "alternative".to_owned(),
                        json!({
                            "translation": trans,
                            "quat": quat,
                            "rms_px": finite(alt.get("rms_px").and_then(Value::as_f64).unwrap_or(0.0)),
                        }),
                    );
                }
            }
        }
        if let Some(cov_rows) = mp.get("covariance").and_then(Value::as_array) {
            let mut flat = Vec::with_capacity(36);
            let mut all_finite = true;
            for row in cov_rows {
                if let Some(cols) = row.as_array() {
                    for v in cols {
                        if let Some(f) = v.as_f64()
                            && f.is_finite()
                        {
                            flat.push(f);
                        } else {
                            all_finite = false;
                        }
                    }
                }
            }
            if all_finite && flat.len() == 36 {
                rp.insert("covariance".to_owned(), json!(flat));
            }
        }
    } else {
        let status_name = mp
            .get("status")
            .and_then(enum_variant_name)
            .unwrap_or("uncalibrated");
        rp.insert("valid".to_owned(), json!(false));
        rp.insert("status".to_owned(), json!(status_name));
        rp.insert("inlier_tags".to_owned(), json!(0));
    }
    if let Some(status) = fusion_status {
        let imu_fused = status.starts_with("vision+imu")
            || status.starts_with("imu_coast")
            || status.contains("IMU");
        rp.insert("source".to_owned(), json!(status));
        rp.insert("imu_fused".to_owned(), json!(imu_fused));
    }
    Value::Object(rp)
}

fn pose3_to_trans_quat(pose: &Value) -> Option<([f64; 3], [f64; 4])> {
    let t = pose.get("translation")?;
    let trans = if let Some(arr) = t.as_array() {
        [
            arr.first().and_then(Value::as_f64)?,
            arr.get(1).and_then(Value::as_f64)?,
            arr.get(2).and_then(Value::as_f64)?,
        ]
    } else {
        [
            t.get("x").and_then(Value::as_f64)?,
            t.get("y").and_then(Value::as_f64)?,
            t.get("z").and_then(Value::as_f64)?,
        ]
    };
    let q_val = pose.get("quat").or_else(|| pose.get("rotation"))?;
    let quat = if let Some(arr) = q_val.as_array() {
        [
            arr.first().and_then(Value::as_f64)?,
            arr.get(1).and_then(Value::as_f64)?,
            arr.get(2).and_then(Value::as_f64)?,
            arr.get(3).and_then(Value::as_f64)?,
        ]
    } else {
        [
            q_val.get("w").and_then(Value::as_f64).unwrap_or(1.0),
            q_val.get("x").and_then(Value::as_f64).unwrap_or(0.0),
            q_val.get("y").and_then(Value::as_f64).unwrap_or(0.0),
            q_val.get("z").and_then(Value::as_f64).unwrap_or(0.0),
        ]
    };
    Some((trans, quat))
}

fn hoist_stamp_fields(obj: &mut serde_json::Map<String, Value>) {
    if let Some(stamp) = obj.get("stamp").and_then(Value::as_object).cloned() {
        if !obj.contains_key("timestamp_ns")
            && let Some(ts) = stamp.get("timestamp_ns")
        {
            obj.insert("timestamp_ns".to_owned(), ts.clone());
        }
        if !obj.contains_key("sequence")
            && let Some(seq) = stamp.get("sequence")
        {
            obj.insert("sequence".to_owned(), seq.clone());
        }
    }
}

/// Normalizes generic `daedalus:data.to_json` output of `eidos:map_state` (and preserves legacy
/// `eidos:export.map_json` payloads) so Atlas 3D Results & PDLib see `[x,y,z]` point tuples,
/// `[x,y,z]`/`[w,x,y,z]` pose & keyframe transforms, and top-level `timestamp_ns`/`sequence`.
fn normalize_map_payload(mut payload: Value, cam_stream: &str) -> Value {
    let Some(obj) = payload.as_object_mut() else {
        return payload;
    };
    obj.insert("camera".to_owned(), json!(cam_stream));
    hoist_stamp_fields(obj);
    if !obj.contains_key("frame") || obj.get("frame").is_some_and(Value::is_u64) {
        if let Some(frame_idx) = obj.get("frame").and_then(Value::as_u64) {
            obj.insert("frame_index".to_owned(), json!(frame_idx));
        }
        // Only label a map as `field` when it is genuinely field-anchored (tag_count > 0 or
        // explicit `anchored: true`). Unanchored local VO maps stay in `robot` frame so Atlas
        // renders them right around the robot instead of 14 m behind at (0, 0, 0).
        let is_anchored = obj
            .get("anchored")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| obj.get("tag_count").and_then(Value::as_u64).unwrap_or(0) > 0);
        obj.insert("anchored".to_owned(), json!(is_anchored));
        obj.insert(
            "frame".to_owned(),
            json!(if is_anchored { "field" } else { "robot" }),
        );
    }
    let mut map_point_count: Option<usize> = None;
    if let Some(points) = obj.get_mut("points").and_then(Value::as_array_mut) {
        map_point_count = Some(points.len());
        for p in points.iter_mut() {
            if let Some(po) = p.as_object()
                && let (Some(x), Some(y), Some(z)) = (
                    po.get("x").and_then(Value::as_f64),
                    po.get("y").and_then(Value::as_f64),
                    po.get("z").and_then(Value::as_f64),
                )
            {
                let rx = (x * 1000.0).round() / 1000.0;
                let ry = (y * 1000.0).round() / 1000.0;
                let rz = (z * 1000.0).round() / 1000.0;
                *p = json!([rx, ry, rz]);
            }
        }
    }
    if let Some(total) = map_point_count
        && !obj.contains_key("point_count")
    {
        obj.insert("point_count".to_owned(), json!(total));
    }
    let mut map_kf_count: Option<usize> = None;
    if let Some(kfs) = obj.get_mut("keyframes").and_then(Value::as_array_mut) {
        map_kf_count = Some(kfs.len());
        for kf in kfs.iter_mut() {
            if let Some(ko) = kf.as_object_mut()
                && !ko.contains_key("translation")
                && let Some((trans, quat)) = ko.get("pose").and_then(pose3_to_trans_quat)
            {
                ko.insert("translation".to_owned(), json!(trans));
                ko.insert("quat".to_owned(), json!(quat));
            }
        }
    }
    if let Some(total) = map_kf_count
        && !obj.contains_key("keyframe_count")
    {
        obj.insert("keyframe_count".to_owned(), json!(total));
    }
    let tracking_state = obj
        .get("tracking_state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let has_content = obj
        .get("keyframe_count")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0
        || obj.get("tag_count").and_then(Value::as_u64).unwrap_or(0) > 0;
    let is_map_anchored = obj
        .get("anchored")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| obj.get("tag_count").and_then(Value::as_u64).unwrap_or(0) > 0);
    if let Some(pose_val) = obj.get_mut("pose")
        && let Some(po) = pose_val.as_object_mut()
        && !po.contains_key("quat")
        && let Some((trans, quat)) = pose3_to_trans_quat(&Value::Object(po.clone()))
    {
        let valid = po.get("valid").and_then(Value::as_bool).unwrap_or_else(|| {
            is_map_anchored
                && has_content
                && tracking_state != "lost"
                && tracking_state != "bootstrapping"
        });
        po.insert("valid".to_owned(), json!(valid && is_map_anchored));
        po.insert(
            "frame".to_owned(),
            json!(if is_map_anchored { "field" } else { "robot" }),
        );
        po.insert("translation".to_owned(), json!(trans));
        po.insert("quat".to_owned(), json!(quat));
    }
    payload
}

/// Normalizes generic `daedalus:data.to_json` output of `eidos:depth_point_cloud` (and preserves
/// legacy `eidos:export.depth_json` payloads) so Atlas 3D Results & Depth view render live points
/// immediately with `[x, y, z, r, g, b]` tuples, string coordinate `frame`, and `min_m`/`max_m`.
fn normalize_depth_payload(mut payload: Value, cam_stream: &str, run: &ActivePipeline) -> Value {
    let Some(obj) = payload.as_object_mut() else {
        return payload;
    };
    obj.insert("camera".to_owned(), json!(cam_stream));
    obj.insert("intrinsics".to_owned(), json!(run.intrinsics));
    obj.insert("source".to_owned(), json!(run.depth_source));
    obj.insert("run_id".to_owned(), json!(run.run_id));
    if let Some(status) = run.depth_status.as_deref()
        && !obj.contains_key("status")
    {
        obj.insert("status".to_owned(), json!(status));
    }
    hoist_stamp_fields(obj);
    if obj.get("frame").is_none_or(Value::is_u64) {
        if let Some(frame_idx) = obj.get("frame").and_then(Value::as_u64) {
            obj.insert("frame_index".to_owned(), json!(frame_idx));
        }
        // Only claim `field` frame when explicitly anchored in field space; otherwise keep
        // camera `optical` frame so depth points always sit cleanly in front of the lens.
        let world = obj
            .get("world_frame")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let anchored = obj
            .get("anchored")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        obj.insert(
            "frame".to_owned(),
            json!(if world && anchored {
                "field"
            } else {
                "optical"
            }),
        );
    }
    if !obj.contains_key("kind") {
        obj.insert("kind".to_owned(), json!("metric"));
    }
    let mut min_m = f64::INFINITY;
    let mut max_m = 0.0_f64;
    let mut point_count: Option<usize> = None;
    if let Some(points) = obj.get_mut("points").and_then(Value::as_array_mut) {
        point_count = Some(points.len());
        for p in points.iter_mut() {
            if let Some(po) = p.as_object()
                && let (Some(x), Some(y), Some(z)) = (
                    po.get("x").and_then(Value::as_f64),
                    po.get("y").and_then(Value::as_f64),
                    po.get("z").and_then(Value::as_f64),
                )
            {
                let d = (x * x + y * y + z * z).sqrt();
                if d.is_finite() && d > 0.0 {
                    min_m = min_m.min(d);
                    max_m = max_m.max(d);
                }
                let rx = (x * 1000.0).round() / 1000.0;
                let ry = (y * 1000.0).round() / 1000.0;
                let rz = (z * 1000.0).round() / 1000.0;
                let r = po.get("r").and_then(Value::as_u64).unwrap_or(200);
                let g = po.get("g").and_then(Value::as_u64).unwrap_or(200);
                let b = po.get("b").and_then(Value::as_u64).unwrap_or(200);
                *p = json!([rx, ry, rz, r, g, b]);
            }
        }
    }
    if let Some(count) = point_count
        && !obj.contains_key("point_count")
    {
        obj.insert("point_count".to_owned(), json!(count));
    }
    if min_m.is_finite() && max_m > min_m {
        if !obj.contains_key("min_m") {
            obj.insert("min_m".to_owned(), json!(min_m));
        }
        if !obj.contains_key("max_m") {
            obj.insert("max_m".to_owned(), json!(max_m));
        }
    }
    payload
}

/// Extracts node_idx -> (topic, peer) for every `orion.subscribe` / `orion.publish` node in a graph.
fn extract_orion_node_topics(graph_json: &str) -> BTreeMap<u32, (String, String)> {
    let mut out = BTreeMap::new();
    let Ok(doc) = GraphDoc::parse(graph_json) else {
        return out;
    };
    for (idx, nd) in doc.graph.nodes.iter().enumerate() {
        if nd.id != "orion.subscribe" && nd.id != "orion.publish" {
            continue;
        }
        let Some(Lit::Str(topic)) = nd.consts.get("topic") else {
            continue;
        };
        let topic = topic.trim();
        if topic.is_empty() {
            continue;
        }
        let peer = match nd.consts.get("peer") {
            Some(Lit::Str(p)) => p.trim().to_owned(),
            _ => String::new(),
        };
        out.insert(idx as u32, (topic.to_owned(), peer));
    }
    out
}

/// Converts an `eidos:dense_depth` Orion sample (`width`, `height`, `depth_mm: [u16]`) into a
/// compact lossless `grid_b64` (`u16` LE mm) payload so Atlas renders both a live 2D Turbo depth
/// map and a lossless 3D unprojected point cloud with ~45x less wire overhead than JSON tuples.
fn normalize_dense_depth_grid(payload: Value, cam_stream: &str, run: &ActivePipeline) -> Value {
    let Some(obj) = payload.as_object() else {
        return payload;
    };
    let width = obj.get("width").and_then(Value::as_u64).unwrap_or(0) as usize;
    let height = obj.get("height").and_then(Value::as_u64).unwrap_or(0) as usize;
    let total = width.saturating_mul(height);
    let mut bytes = Vec::with_capacity(total.saturating_mul(2));
    let mut valid_count: usize = 0;
    let mut min_mm: u16 = u16::MAX;
    let mut max_mm: u16 = 0;
    if let Some(arr) = obj.get("depth_mm").and_then(Value::as_array) {
        for v in arr.iter().take(total) {
            let mm = v.as_u64().unwrap_or(0).min(u16::MAX as u64) as u16;
            if mm > 0 {
                valid_count += 1;
                min_mm = min_mm.min(mm);
                max_mm = max_mm.max(mm);
            }
            bytes.extend_from_slice(&mm.to_le_bytes());
        }
    }
    // Only base64-encode and ship the 160x100 u16 depth grid when at least one pixel has
    // valid metric depth — avoids shipping 42 KB of all-zero bytes on stationary frames.
    let grid_b64 = if valid_count > 0 && total > 0 && bytes.len() == total * 2 {
        Some(crate::describe::base64_encode(&bytes))
    } else {
        None
    };
    // Approximate nominal pinhole intrinsics scaled to the depth grid so Atlas unprojects cleanly
    // even when a camera has not yet been calibrated; calibrated intrinsics override when present.
    let w_f = width.max(1) as f64;
    let h_f = height.max(1) as f64;
    let fx = obj
        .get("fx")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(w_f * 0.72);
    let fy = obj
        .get("fy")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(fx);
    let cx = obj
        .get("cx")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(w_f * 0.5);
    let cy = obj
        .get("cy")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(h_f * 0.5);
    let kind_str = match obj.get("kind").and_then(Value::as_str) {
        Some(s) if !s.is_empty() => s,
        _ => match obj.get("kind").and_then(Value::as_u64) {
            Some(1) => "relative",
            _ => "metric",
        },
    };
    let mut out = json!({
        "camera": cam_stream,
        "intrinsics": run.intrinsics,
        "source": run.depth_source,
        "run_id": run.run_id,
        "frame": "optical",
        "world_frame": false,
        "kind": kind_str,
        "width": width,
        "height": height,
        "grid_w": width,
        "grid_h": height,
        "fx": fx,
        "fy": fy,
        "cx": cx,
        "cy": cy,
        "point_count": valid_count,
        "timestamp_ns": obj.get("timestamp_ns").cloned().unwrap_or(Value::Null),
        "sequence": obj.get("sequence").cloned().unwrap_or(Value::Null),
    });
    if let Some(m) = out.as_object_mut() {
        if let Some(b64) = grid_b64 {
            m.insert("grid_b64".to_owned(), json!(b64));
        }
        if valid_count > 0 && min_mm < u16::MAX && max_mm > min_mm {
            m.insert("min_m".to_owned(), json!(f64::from(min_mm) / 1000.0));
            m.insert("max_m".to_owned(), json!(f64::from(max_mm) / 1000.0));
        }
        if let Some(status) = run.depth_status.as_deref() {
            m.insert("status".to_owned(), json!(status));
        }
    }
    out
}

/// Unified merged result across all concurrently active pipelines, carrying `apriltag`/`poses`/
/// `robot_pose`, `map`, `depth`, `ml`, `features`, and per-run `runs[]` status + FPS.
#[allow(clippy::too_many_arguments)]
fn merged_result_json(
    trigger: &ActivePipeline,
    active_runs: &[ActivePipeline],
    base_payload: &Value,
    apriltag_run: Option<&ActivePipeline>,
    localization: Option<&Value>,
    latest_map_pose: Option<&Value>,
    map: Option<&Value>,
    depth: Option<&Value>,
    ml: Option<&Value>,
    features: Option<&Value>,
    rates: &BTreeMap<RunId, f64>,
    camera_rates: &BTreeMap<RunId, f64>,
    latencies: &BTreeMap<RunId, f64>,
    taken_ns: u64,
) -> Value {
    let field = |name: &str| base_payload.get(name).filter(|v| !v.is_null()).cloned();
    let capture_ns = field("timestamp_ns").and_then(|v| v.as_u64());
    let timestamp_ns = capture_ns.or_else(|| (taken_ns > 0).then_some(taken_ns));
    let rate_hz = rates.get(&trigger.run_id).copied();
    let camera_fps = camera_rates.get(&trigger.run_id).copied().or(rate_hz);
    let latency_ms = latencies
        .get(&trigger.run_id)
        .copied()
        .or_else(|| compute_latency_ms(capture_ns, taken_ns));
    let loc_pose = localization.cloned().map(|mut v| {
        if let Some(obj) = v.as_object_mut() {
            obj.remove("_fused");
        }
        refuse_ambiguous(v)
    });
    let robot_pose = loc_pose
        .or_else(|| field("robot_pose").map(refuse_ambiguous))
        .or_else(|| {
            latest_map_pose
                .or_else(|| map.and_then(|m| m.get("pose")))
                .filter(|v| !v.is_null())
                .cloned()
        });
    let apriltag_camera = apriltag_run.map(|r| crate::calibration::stream_of(&r.socket));
    let depth_status = trigger
        .depth_status
        .clone()
        .or_else(|| active_runs.iter().find_map(|r| r.depth_status.clone()));
    let runs_json: Vec<Value> = active_runs
        .iter()
        .map(|r| {
            let run_rate = rates.get(&r.run_id).copied();
            json!({
                "graph": r.graph,
                "run_id": r.run_id,
                "camera": crate::calibration::stream_of(&r.socket),
                "cameras": r.cameras.iter().map(|c| crate::calibration::stream_of(&c.socket)).collect::<Vec<_>>(),
                "rate_hz": run_rate,
                "pipeline_fps": run_rate,
                "camera_fps": camera_rates.get(&r.run_id).copied().or(run_rate),
                "latency_ms": latencies.get(&r.run_id).copied(),
                "model_path": r.model_path,
                "accelerator": r.accelerator,
                "upstream_pipeline": r.upstream_pipeline,
                "depth_status": r.depth_status,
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
        "capture_ns": capture_ns.or(timestamp_ns),
        "ready_ns": (taken_ns > 0).then_some(taken_ns),
        "frame_width": field("frame_width"),
        "frame_height": field("frame_height"),
        "rate_hz": rate_hz,
        "pipeline_fps": rate_hz,
        "camera_fps": camera_fps,
        "latency_ms": latency_ms,
        "depth_status": depth_status,
        "at_ms": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
        "detections": field("detections").unwrap_or_else(|| json!([])),
        "poses": field("poses").unwrap_or_else(|| json!([])),
        "robot_pose": robot_pose,
        "map": map.cloned(),
        "depth": depth.cloned(),
        "ml": ml.cloned(),
        "features": features.cloned(),
        "runs": runs_json,
    });
    // Every camera by itself, of a pipeline that makes one pose of several.
    if let Some(cameras) = field("cameras") {
        result["cameras"] = cameras;
    }
    result
}

fn is_replay_socket(socket: &str) -> bool {
    let base = socket
        .rsplit('/')
        .next()
        .unwrap_or(socket)
        .to_ascii_lowercase();
    base.starts_with("replay-") || base.starts_with("replay_") || base == "replay.sock"
}

fn discover_styx_socket() -> Option<String> {
    let entries = fs::read_dir(styx_camera_dir()).ok()?;
    let mut isp1 = Vec::new();
    let mut isp0 = Vec::new();
    let mut other = Vec::new();
    let mut replay = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".sock") {
            continue;
        }
        let full = path.to_string_lossy().into_owned();
        if is_replay_socket(&full) {
            replay.push(full);
        } else if name.ends_with(".isp1.sock") {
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
    replay.sort();
    // Prefer real live cameras (isp1 -> isp0 -> other) over any replay socket.
    isp1.into_iter()
        .next()
        .or_else(|| isp0.into_iter().next())
        .or_else(|| other.into_iter().next())
        .or_else(|| replay.into_iter().next())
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

/// Converts a Daedalus graph [`Lit`] into plain JSON (for publishing camera intrinsics on Orion).
fn lit_to_json(lit: &Lit) -> Value {
    match lit {
        Lit::Unit => Value::Null,
        Lit::Bool(b) => json!(b),
        Lit::Int(i) => json!(i),
        Lit::Float(f) => json!(f),
        Lit::Str(s) => json!(s),
        Lit::Bytes(b) => json!(b),
        Lit::List(items) => Value::Array(items.iter().map(lit_to_json).collect()),
        Lit::Struct(fields) => {
            let mut map = serde_json::Map::new();
            for field in fields {
                map.insert(field.name.clone(), lit_to_json(&field.value));
            }
            Value::Object(map)
        }
        Lit::Enum { name, payload } => match payload {
            Some(inner) => json!({ "variant": name, "payload": lit_to_json(inner) }),
            None => json!(name),
        },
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

/// Physical sensor identifier for a Styx camera socket, stripping `.isp0.sock` / `.isp1.sock` / `.sock`
/// so two ISP streams of the same sensor are never misidentified as a stereo camera pair.
fn camera_sensor_key(socket: &str) -> &str {
    let base = socket.rsplit('/').next().unwrap_or(socket);
    base.strip_suffix(".isp0.sock")
        .or_else(|| base.strip_suffix(".isp1.sock"))
        .or_else(|| base.strip_suffix(".sock"))
        .unwrap_or(base)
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

/// Official 2026 FRC REBUILT (AndyMark) AprilTag `tag36h11` layout (`2026-rebuilt-andymark.json`).
const ANDYMARK_2026_FIELD_TAGS: &[(u32, f64, f64, f64, f64, f64, f64)] = &[
    (1, 11.8640, 7.4115, 0.8890, 0.0, 0.0, 180.0),
    (2, 11.9014, 4.6248, 1.1240, 0.0, 0.0, 90.0),
    (3, 11.2978, 4.3770, 1.1240, 0.0, 0.0, 180.0),
    (4, 11.2978, 4.0214, 1.1240, 0.0, 0.0, 180.0),
    (5, 11.9014, 3.4180, 1.1240, 0.0, 0.0, -90.0),
    (6, 11.8640, 0.6312, 0.8890, 0.0, 0.0, 180.0),
    (7, 11.9389, 0.6312, 0.8890, 0.0, 0.0, 0.0),
    (8, 12.2570, 3.4180, 1.1240, 0.0, 0.0, -90.0),
    (9, 12.5052, 3.6658, 1.1240, 0.0, 0.0, 0.0),
    (10, 12.5052, 4.0214, 1.1240, 0.0, 0.0, 0.0),
    (11, 12.2570, 4.6248, 1.1240, 0.0, 0.0, 90.0),
    (12, 11.9389, 7.4115, 0.8890, 0.0, 0.0, 0.0),
    (13, 16.4993, 7.3919, 0.5524, 0.0, 0.0, 180.0),
    (14, 16.4993, 6.9601, 0.5524, 0.0, 0.0, 180.0),
    (15, 16.4990, 4.3125, 0.5524, 0.0, 0.0, 180.0),
    (16, 16.4990, 3.8807, 0.5524, 0.0, 0.0, 180.0),
    (17, 4.6491, 0.6312, 0.8890, 0.0, 0.0, 0.0),
    (18, 4.6116, 3.4180, 1.1240, 0.0, 0.0, -90.0),
    (19, 5.2152, 3.6658, 1.1240, 0.0, 0.0, 0.0),
    (20, 5.2152, 4.0214, 1.1240, 0.0, 0.0, 0.0),
    (21, 4.6116, 4.6248, 1.1240, 0.0, 0.0, 90.0),
    (22, 4.6491, 7.4115, 0.8890, 0.0, 0.0, 0.0),
    (23, 4.5742, 7.4115, 0.8890, 0.0, 0.0, 180.0),
    (24, 4.2560, 4.6248, 1.1240, 0.0, 0.0, 90.0),
    (25, 4.0079, 4.3770, 1.1240, 0.0, 0.0, 180.0),
    (26, 4.0079, 4.0214, 1.1240, 0.0, 0.0, 180.0),
    (27, 4.2560, 3.4180, 1.1240, 0.0, 0.0, -90.0),
    (28, 4.5742, 0.6312, 0.8890, 0.0, 0.0, 180.0),
    (29, 0.0137, 0.6508, 0.5524, 0.0, 0.0, 0.0),
    (30, 0.0137, 1.0826, 0.5524, 0.0, 0.0, 0.0),
    (31, 0.0140, 3.7302, 0.5524, 0.0, 0.0, 0.0),
    (32, 0.0140, 4.1620, 0.5524, 0.0, 0.0, 0.0),
];

/// Official FTC 2025-2026 DECODE static AprilTags (IDs 20-24, 143.182 in = 3.6368 m square field,
/// shifted from AdvantageScope center-origin by (+1.8184, +1.8184) into [0..3.637] field coordinates).
const FTC_2025_2026_DECODE_FIELD_TAGS: &[(u32, f64, f64, f64, f64, f64, f64)] = &[
    (20, 0.4054, 3.3004, 0.749, 0.0, 0.0, -36.0),
    (21, 1.8184, 3.6364, 0.461, 0.0, 0.0, -90.0),
    (22, 1.9024, 3.7654, 0.461, 0.0, 0.0, 30.0),
    (23, 1.7484, 3.7734, 0.461, 0.0, 0.0, 150.0),
    (24, 3.2314, 3.3004, 0.749, 0.0, 0.0, -144.0),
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

/// Eidos can estimate heading about up, but these graphs do not yet supply the board's
/// `board_from_imu` transform. The Raze sensor's x axis points up. Keep the board presets
/// vision-only until the correct mount improves drive2 over the tags-only baseline.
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
struct AprilTagStages {
    detections_node: u32,
    refined_node: u32,
    rejected_node: u32,
    poses_node: u32,
    member_indices: [u32; 7],
}

struct GroupSpec<'a> {
    id: &'a str,
    name: &'a str,
    desc: &'a str,
    members: &'a [u32],
    x: i32,
    y: i32,
}

fn graph_doc_with_groups(body: GraphBody, groups: &[GroupSpec<'_>]) -> GraphDoc {
    let mut doc = GraphDoc::new(body);
    if !groups.is_empty() {
        let mut map = serde_json::Map::new();
        for g in groups {
            map.insert(
                g.id.to_owned(),
                json!({
                    "id": g.id,
                    "name": g.name,
                    "desc": g.desc,
                    "memberIndices": g.members,
                    "x": g.x,
                    "y": g.y,
                }),
            );
        }
        doc.metadata
            .insert("node_groups".to_owned(), Value::Object(map));
    }
    doc
}

/// Appends the atomic Eidos AprilTag stage chain (`pyramid.build -> aruco.mask_prep_runs ->
/// aruco.quads_from_runs -> aruco.decode -> aruco.validate -> aruco.refine -> aruco.pose`)
/// so built-in pipelines expose real editable stages inside a collapsible Node Group rather
/// than an opaque monolithic detector.
fn append_apriltag_stages(
    nodes: &mut Vec<NodeDoc>,
    edges: &mut Vec<EdgeDoc>,
    source_idx: u32,
    family: &str,
    pyramid_level: u8,
    tag_size_m: f64,
    camera: &Lit,
) -> AprilTagStages {
    let mk_edge = |from_node, from_port: &str, to_node, to_port: &str| EdgeDoc {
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

    let pyr_idx = nodes.len() as u32;
    let mut pyr = NodeDoc::new("eidos:pyramid.build");
    pyr.label = Some("Pyramid Build".to_owned());
    nodes.push(pyr);

    let mask_idx = nodes.len() as u32;
    let mut mask = NodeDoc::new("eidos:aruco.mask_prep_runs");
    mask.label = Some("Mask Prep".to_owned());
    mask.consts.insert(
        "config".to_owned(),
        Lit::Struct(vec![LitField {
            name: "pyramid_level".to_owned(),
            value: Lit::Int(i64::from(pyramid_level)),
        }]),
    );
    nodes.push(mask);

    let quads_idx = nodes.len() as u32;
    let mut quads = NodeDoc::new("eidos:aruco.quads_from_runs");
    quads.label = Some("Quad Finder".to_owned());
    nodes.push(quads);

    let decode_idx = nodes.len() as u32;
    let mut decode = NodeDoc::new("eidos:aruco.decode");
    decode.label = Some("Tag Decode".to_owned());
    decode.consts.insert(
        "config".to_owned(),
        Lit::Struct(vec![
            LitField {
                name: "dictionary".to_owned(),
                value: Lit::Str(family.to_owned()),
            },
            LitField {
                name: "validate".to_owned(),
                value: Lit::Bool(false),
            },
        ]),
    );
    nodes.push(decode);

    let validate_idx = nodes.len() as u32;
    let mut validate = NodeDoc::new("eidos:aruco.validate");
    validate.label = Some("Tag Validate".to_owned());
    validate.consts.insert(
        "config".to_owned(),
        Lit::Struct(vec![LitField {
            name: "dictionary".to_owned(),
            value: Lit::Str(family.to_owned()),
        }]),
    );
    nodes.push(validate);

    let refine_idx = nodes.len() as u32;
    let mut refine = NodeDoc::new("eidos:aruco.refine");
    refine.label = Some("Corner Refine".to_owned());
    nodes.push(refine);

    let pose_idx = nodes.len() as u32;
    let mut pose = NodeDoc::new("eidos:aruco.pose");
    pose.label = Some("Tag Pose".to_owned());
    pose.consts.insert("camera".to_owned(), camera.clone());
    pose.consts.insert(
        "config".to_owned(),
        Lit::Struct(vec![LitField {
            name: "tag_size_m".to_owned(),
            value: Lit::Float(tag_size_m),
        }]),
    );
    nodes.push(pose);

    edges.push(mk_edge(source_idx, "frame", pyr_idx, "frame"));
    edges.push(mk_edge(pyr_idx, "pyramid", mask_idx, "frame"));
    edges.push(mk_edge(mask_idx, "runs", quads_idx, "runs"));
    edges.push(mk_edge(source_idx, "frame", decode_idx, "frame"));
    edges.push(mk_edge(quads_idx, "quads", decode_idx, "quads"));
    edges.push(mk_edge(source_idx, "frame", validate_idx, "frame"));
    edges.push(mk_edge(
        decode_idx,
        "detections",
        validate_idx,
        "detections",
    ));
    edges.push(mk_edge(source_idx, "frame", refine_idx, "frame"));
    edges.push(mk_edge(
        validate_idx,
        "detections",
        refine_idx,
        "detections",
    ));
    edges.push(mk_edge(refine_idx, "detections", pose_idx, "detections"));
    edges.push(mk_edge(
        refine_idx,
        "refined_corners",
        pose_idx,
        "refined_corners",
    ));

    AprilTagStages {
        detections_node: refine_idx,
        refined_node: refine_idx,
        rejected_node: validate_idx,
        poses_node: pose_idx,
        member_indices: [
            pyr_idx,
            mask_idx,
            quads_idx,
            decode_idx,
            validate_idx,
            refine_idx,
            pose_idx,
        ],
    }
}

/// Appends an `eidos:led.play -> orion.publish` pair so a vision graph drives named LED animations
/// directly over Orion without hardcoded host-side heuristics.
#[allow(clippy::too_many_arguments)]
fn append_led_play_nodes(
    nodes: &mut Vec<NodeDoc>,
    edges: &mut Vec<EdgeDoc>,
    label: &str,
    animation: &str,
    else_animation: &str,
    queue_mode: &str,
    priority: i64,
    ttl_ms: i64,
    source: &str,
    topic: &str,
) -> (u32, u32) {
    let led_idx = nodes.len() as u32;
    let mut led = NodeDoc::new("eidos:led.play");
    led.label = Some(label.to_owned());
    led.consts
        .insert("animation".to_owned(), Lit::Str(animation.to_owned()));
    led.consts.insert(
        "else_animation".to_owned(),
        Lit::Str(else_animation.to_owned()),
    );
    led.consts
        .insert("queue_mode".to_owned(), Lit::Str(queue_mode.to_owned()));
    led.consts.insert("priority".to_owned(), Lit::Int(priority));
    led.consts.insert("ttl_ms".to_owned(), Lit::Int(ttl_ms));
    led.consts.insert("duration_ms".to_owned(), Lit::Int(0));
    led.consts.insert("brightness".to_owned(), Lit::Int(100));
    led.consts
        .insert("source".to_owned(), Lit::Str(source.to_owned()));
    nodes.push(led);

    let pub_idx = nodes.len() as u32;
    let mut pub_led = NodeDoc::new("orion.publish");
    pub_led.label = Some(format!("Orion Publish {label}"));
    pub_led
        .consts
        .insert("topic".to_owned(), Lit::Str(topic.to_owned()));
    nodes.push(pub_led);

    edges.push(EdgeDoc {
        from: PortRefDoc {
            node: led_idx,
            port: "command".to_owned(),
        },
        to: PortRefDoc {
            node: pub_idx,
            port: "value".to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    });
    (led_idx, pub_idx)
}

/// Builds the live AprilTag graph document (`apriltag-live`) from atomic Eidos stages packaged
/// into collapsible `AprilTag Detector` and `Field Localization` node groups.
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
    _tracked: bool,
    pyramid_level: u8,
    tag_size_m: f64,
    camera: Lit,
    _extrinsics: Option<Lit>,
    _fuse_sensors: bool,
) -> Result<String, String> {
    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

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

    let mut nodes = vec![source];
    let mut edges = Vec::new();

    let stages = append_apriltag_stages(
        &mut nodes,
        &mut edges,
        0,
        family,
        pyramid_level,
        tag_size_m,
        &camera,
    );

    // Pure Orion producer: publishes detections, refined subpixel corners, and per-tag 6-DOF poses
    // directly onto Orion. Field/robot localization lives in the separate `localization-live` graph.
    let pub_det_idx = nodes.len() as u32;
    let mut pub_det = NodeDoc::new("orion.publish");
    pub_det.label = Some("Orion Publish Detections".to_owned());
    pub_det.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.apriltag-live.detections".to_owned()),
    );
    nodes.push(pub_det);

    let pub_ref_idx = nodes.len() as u32;
    let mut pub_ref = NodeDoc::new("orion.publish");
    pub_ref.label = Some("Orion Publish Corners".to_owned());
    pub_ref.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.apriltag-live.refined_corners".to_owned()),
    );
    nodes.push(pub_ref);

    let pub_poses_idx = nodes.len() as u32;
    let mut pub_poses = NodeDoc::new("orion.publish");
    pub_poses.label = Some("Orion Publish Tag Poses".to_owned());
    pub_poses.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.apriltag-live.poses".to_owned()),
    );
    nodes.push(pub_poses);

    edges.push(edge(
        stages.detections_node,
        "detections",
        pub_det_idx,
        "value",
    ));
    edges.push(edge(
        stages.refined_node,
        "refined_corners",
        pub_ref_idx,
        "value",
    ));
    edges.push(edge(stages.poses_node, "poses", pub_poses_idx, "value"));

    // Graph-driven LED status: emerald `target` bloom when any tag is seen, cyan `looking` comet otherwise.
    let (led_idx, pub_led_idx) = append_led_play_nodes(
        &mut nodes,
        &mut edges,
        "LED Tag Status",
        "target",
        "looking",
        "replace",
        60,
        650,
        "apriltag-live",
        "led.apriltag-live",
    );
    edges.push(edge(
        stages.detections_node,
        "detections",
        led_idx,
        "detections",
    ));
    let _ = pub_led_idx;

    let body = GraphBody {
        nodes,
        edges,
        groups: Vec::new(),
    };
    let groups = [GroupSpec {
        id: "grp_apriltag",
        name: "AprilTag Detector",
        desc: "Atomic Eidos AprilTag pipeline: pyramid, mask prep, quads, decode, validate, refine, per-tag pose",
        members: &stages.member_indices,
        x: 288,
        y: 84,
    }];
    graph_doc_with_groups(body, &groups)
        .to_json()
        .map_err(|e| format!("failed to serialize apriltag graph: {e}"))
}

/// Generic multi-source Localization Fusion pipeline (`localization-live`):
/// pure Orion-in / Orion-out graph with NO camera source and NO `To JSON` nodes.
/// Explicitly subscribes over Orion to:
/// - AprilTag detections & corners (`vision.apriltag-live.{detections,refined_corners}`),
/// - Active Tag Map (`field.tag_map` -> `eidos:aruco.tag_map`),
/// - 3D Mapping VO pose (`vision.mapping-3d-live.pose`),
/// - Metric Depth point cloud (`vision.depth-live.depth`),
/// - Optional secondary/peer camera poses (`vision.cam1.camera_pose`), and optional board IMU.
///
/// Solves the field pose (`eidos:aruco.multi_tag_pose`), fuses all sources
/// (`eidos:localization.multi_pose_fuse`), and publishes `vision.localization-live.robot_pose`,
/// `vision.localization-live.camera_pose`, and `vision.localization-live.status` onto Orion.
#[cfg(test)]
pub fn build_localization_graph_json_with_sensors(
    upstream_pipeline: &str,
    tag_size_m: f64,
    camera: Lit,
    extrinsics: Option<Lit>,
    fuse_sensors: bool,
) -> Result<String, String> {
    build_localization_graph_json_with_orientation(
        upstream_pipeline,
        tag_size_m,
        camera,
        extrinsics,
        fuse_sensors,
        fuse_sensors,
    )
}

pub fn build_localization_graph_json_with_orientation(
    upstream_pipeline: &str,
    tag_size_m: f64,
    camera: Lit,
    extrinsics: Option<Lit>,
    fuse_imu: bool,
    fuse_orientation: bool,
) -> Result<String, String> {
    let mut sub_det = NodeDoc::new("orion.subscribe");
    sub_det.label = Some("Orion Subscribe Detections".to_owned());
    sub_det.consts.insert(
        "topic".to_owned(),
        Lit::Str(format!("vision.{upstream_pipeline}.detections")),
    );
    sub_det
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_det
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));
    sub_det.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut sub_ref = NodeDoc::new("orion.subscribe");
    sub_ref.label = Some("Orion Subscribe Corners".to_owned());
    sub_ref.consts.insert(
        "topic".to_owned(),
        Lit::Str(format!("vision.{upstream_pipeline}.refined_corners")),
    );
    sub_ref
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_ref
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));

    let mut sub_tag_map = NodeDoc::new("orion.subscribe");
    sub_tag_map.label = Some("Orion Subscribe Tag Map".to_owned());
    sub_tag_map
        .consts
        .insert("topic".to_owned(), Lit::Str("field.tag_map".to_owned()));
    sub_tag_map
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_tag_map
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(0));

    let mut tag_map = NodeDoc::new("eidos:aruco.tag_map");
    tag_map.label = Some("Tag Map".to_owned());
    tag_map
        .consts
        .insert("fallback".to_owned(), default_known_tags_lit(tag_size_m));
    tag_map
        .consts
        .insert("tag_size_m".to_owned(), Lit::Float(tag_size_m));

    let mut solver = NodeDoc::new("eidos:aruco.multi_tag_pose");
    solver.label = Some("Tag Field Solver".to_owned());
    solver.consts.insert("camera".to_owned(), camera);
    solver.consts.insert(
        "extrinsics".to_owned(),
        extrinsics.unwrap_or_else(default_flu_extrinsics_lit),
    );

    let mut sub_map_pose = NodeDoc::new("orion.subscribe");
    sub_map_pose.label = Some("Orion Subscribe Mapping VO".to_owned());
    sub_map_pose.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.mapping-3d-live.pose".to_owned()),
    );
    sub_map_pose
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_map_pose
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));

    let mut sub_depth = NodeDoc::new("orion.subscribe");
    sub_depth.label = Some("Orion Subscribe Depth".to_owned());
    sub_depth.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.depth-live.depth".to_owned()),
    );
    sub_depth
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_depth
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));

    let mut sub_peer = NodeDoc::new("orion.subscribe");
    sub_peer.label = Some("Orion Subscribe Secondary Pose".to_owned());
    sub_peer.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.cam1.camera_pose".to_owned()),
    );
    sub_peer
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_peer
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));

    let mut fuser = NodeDoc::new("eidos:localization.multi_pose_fuse");
    fuser.label = Some("Multi-Source Pose Fusion".to_owned());

    let mut pub_robot = NodeDoc::new("orion.publish");
    pub_robot.label = Some("Orion Publish Robot Pose".to_owned());
    pub_robot.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.localization-live.robot_pose".to_owned()),
    );

    let mut pub_cam = NodeDoc::new("orion.publish");
    pub_cam.label = Some("Orion Publish Camera Pose".to_owned());
    pub_cam.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.localization-live.camera_pose".to_owned()),
    );

    let mut pub_status = NodeDoc::new("orion.publish");
    pub_status.label = Some("Orion Publish Fusion Status".to_owned());
    pub_status.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.localization-live.status".to_owned()),
    );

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
        sub_det,      // 0
        sub_ref,      // 1
        sub_tag_map,  // 2
        tag_map,      // 3
        solver,       // 4
        sub_map_pose, // 5
        sub_depth,    // 6
        sub_peer,     // 7
        fuser,        // 8
        pub_robot,    // 9
        pub_cam,      // 10
        pub_status,   // 11
    ];
    let mut edges = vec![
        edge(2, "value", 3, "json"),
        edge(0, "value", 4, "detections"),
        edge(1, "value", 4, "refined_corners"),
        edge(3, "known_tags", 4, "known_tags"),
        edge(4, "camera_pose", 8, "pose_0"),
        edge(7, "value", 8, "pose_1"),
        edge(5, "value", 8, "map_pose"),
        edge(6, "value", 8, "depth"),
        edge(8, "fused_pose", 9, "value"),
        edge(4, "camera_pose", 10, "value"),
        edge(8, "status", 11, "value"),
    ];
    let mut loc_members = vec![4_u32, 8_u32];

    if fuse_imu || fuse_orientation {
        let (imu, orientation, _) = lemnos_sensor_nodes();
        if fuse_imu {
            let imu_idx = nodes.len() as u32;
            nodes.push(imu);
            edges.push(edge(imu_idx, "sample", 8, "imu"));
            loc_members.push(imu_idx);
        }
        if fuse_orientation {
            let ori_idx = nodes.len() as u32;
            nodes.push(orientation);
            edges.push(edge(ori_idx, "sample", 8, "orientation"));
            loc_members.push(ori_idx);
        }
    }

    // Graph-driven LED status: violet `tracking` comet while localization runs (lower priority than AprilTag lock).
    let _ = append_led_play_nodes(
        &mut nodes,
        &mut edges,
        "LED Tracking Status",
        "tracking",
        "",
        "replace",
        40,
        600,
        "localization-live",
        "led.localization-live",
    );

    let body = GraphBody {
        nodes,
        edges,
        groups: Vec::new(),
    };
    let desc = if fuse_imu || fuse_orientation {
        "Multi-source pose fusion combining AprilTags + Tag Map, 3D Mapping VO, Depth, peer cameras, and board IMU"
    } else {
        "Multi-source pose fusion combining AprilTags + Tag Map, 3D Mapping VO, Depth, and peer cameras"
    };
    let groups = [GroupSpec {
        id: "grp_localization",
        name: "Multi-Source Localization",
        desc,
        members: &loc_members,
        x: 420,
        y: 84,
    }];
    graph_doc_with_groups(body, &groups)
        .to_json()
        .map_err(|e| format!("failed to serialize localization graph: {e}"))
}

/// Pure Feature Detection & Tracking pipeline (`features-live`):
/// `styx.source -> eidos:features.detect -> eidos:features.track -> orion.publish("vision.features-live.tracks")`.
pub fn build_features_graph_json(socket: &str) -> Result<String, String> {
    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut detect = NodeDoc::new("eidos:features.detect");
    detect.label = Some("Feature Detect".to_owned());
    detect
        .consts
        .insert("detector".to_owned(), Lit::Str("fast".to_owned()));
    detect
        .consts
        .insert("max_features".to_owned(), Lit::Int(240));
    detect
        .consts
        .insert("detect_interval".to_owned(), Lit::Int(4));

    let mut track = NodeDoc::new("eidos:features.track");
    track.label = Some("Feature Track".to_owned());

    let mut pub_tracks = NodeDoc::new("orion.publish");
    pub_tracks.label = Some("Orion Publish Tracks".to_owned());
    pub_tracks.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.features-live.tracks".to_owned()),
    );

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

    let body = GraphBody {
        nodes: vec![source, detect, track, pub_tracks],
        edges: vec![
            edge(0, "frame", 1, "frame"),
            edge(0, "frame", 2, "frame"),
            edge(1, "keypoints", 2, "keypoints"),
            edge(2, "tracks", 3, "value"),
        ],
        groups: Vec::new(),
    };
    let groups = [GroupSpec {
        id: "grp_features",
        name: "Feature Extraction & Tracking",
        desc: "Atomic FAST/GFTT/ORB corner detection and Lucas-Kanade optical-flow tracking",
        members: &[1, 2],
        x: 288,
        y: 84,
    }];
    graph_doc_with_groups(body, &groups)
        .to_json()
        .map_err(|e| format!("failed to serialize features graph: {e}"))
}

/// Composable, non-duplicated atomic 3D Mapping pipeline (`mapping-3d-live`):
/// subscribes live to `upstream_pipeline` (`apriltag-live`), `features-live`, and `field.tag_map`
/// over Orion (ZERO duplicate feature detection or tag detection!), composes atomic VO + Tag Fuse
/// + Map Update, and publishes `pose` and `map` directly onto Orion.
#[cfg(test)]
pub fn build_composable_mapping_3d_graph_json(
    socket: &str,
    upstream_pipeline: &str,
    tag_size_m: f64,
    camera: Lit,
    extrinsics: Option<Lit>,
) -> Result<String, String> {
    build_composable_mapping_3d_graph_json_with_orientation(
        socket,
        upstream_pipeline,
        tag_size_m,
        camera,
        extrinsics,
        false,
    )
}

pub fn build_composable_mapping_3d_graph_json_with_orientation(
    socket: &str,
    upstream_pipeline: &str,
    tag_size_m: f64,
    camera: Lit,
    extrinsics: Option<Lit>,
    with_orientation: bool,
) -> Result<String, String> {
    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);
    let known_tags = default_known_tags_lit(tag_size_m);

    // Orion subscribers pulling live AprilTag, Feature Tracks, and Tag Map (zero duplicate CV!)
    let mut sub_det = NodeDoc::new("orion.subscribe");
    sub_det.label = Some("Orion Subscribe Detections".to_owned());
    sub_det.consts.insert(
        "topic".to_owned(),
        Lit::Str(format!("vision.{upstream_pipeline}.detections")),
    );
    sub_det
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_det
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));

    let mut sub_ref = NodeDoc::new("orion.subscribe");
    sub_ref.label = Some("Orion Subscribe Corners".to_owned());
    sub_ref.consts.insert(
        "topic".to_owned(),
        Lit::Str(format!("vision.{upstream_pipeline}.refined_corners")),
    );
    sub_ref
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_ref
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));

    let mut sub_tracks = NodeDoc::new("orion.subscribe");
    sub_tracks.label = Some("Orion Subscribe Tracks".to_owned());
    sub_tracks.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.features-live.tracks".to_owned()),
    );
    sub_tracks
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_tracks
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));

    let mut sub_tag_map = NodeDoc::new("orion.subscribe");
    sub_tag_map.label = Some("Orion Subscribe Tag Map".to_owned());
    sub_tag_map
        .consts
        .insert("topic".to_owned(), Lit::Str("field.tag_map".to_owned()));
    sub_tag_map
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_tag_map
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(0));

    let mut tag_map = NodeDoc::new("eidos:aruco.tag_map");
    tag_map.label = Some("Tag Map".to_owned());
    tag_map.consts.insert("fallback".to_owned(), known_tags);
    tag_map
        .consts
        .insert("tag_size_m".to_owned(), Lit::Float(tag_size_m));

    // Atomic 3D Mapping group (nodes 6..=8)
    let mut vo_pose = NodeDoc::new("eidos:mapping.vo_pose");
    vo_pose.label = Some("Visual Odometry Pose".to_owned());
    vo_pose
        .consts
        .insert("calibration".to_owned(), camera.clone());
    vo_pose
        .consts
        .insert("extrinsics".to_owned(), rig_ext.clone());

    let mut tag_fuse = NodeDoc::new("eidos:mapping.tag_fuse");
    tag_fuse.label = Some("Tag Pose Fusion".to_owned());
    tag_fuse.consts.insert("calibration".to_owned(), camera);
    tag_fuse.consts.insert("extrinsics".to_owned(), rig_ext);
    tag_fuse
        .consts
        .insert("tag_size_m".to_owned(), Lit::Float(tag_size_m));

    let mut map_update = NodeDoc::new("eidos:mapping.map_update");
    map_update.label = Some("Map Update".to_owned());

    // Publish pose & map directly onto Orion (nodes 9..=10)
    let mut pub_pose = NodeDoc::new("orion.publish");
    pub_pose.label = Some("Orion Publish Pose".to_owned());
    pub_pose.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.mapping-3d-live.pose".to_owned()),
    );

    let mut pub_map = NodeDoc::new("orion.publish");
    pub_map.label = Some("Orion Publish Map".to_owned());
    pub_map.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.mapping-3d-live.map".to_owned()),
    );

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

    let mut sub_reset = NodeDoc::new("orion.subscribe");
    sub_reset.label = Some("Trigger Reset Map".to_owned());
    sub_reset.consts.insert(
        "topic".to_owned(),
        Lit::Str("trigger.mapping.reset".to_owned()),
    );
    sub_reset
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_reset
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(250));

    let mut sub_pause = NodeDoc::new("orion.subscribe");
    sub_pause.label = Some("Trigger Pause Map".to_owned());
    sub_pause.consts.insert(
        "topic".to_owned(),
        Lit::Str("trigger.mapping.pause".to_owned()),
    );
    sub_pause
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_pause
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(0));

    let mut nodes = vec![
        source,      // 0
        sub_det,     // 1
        sub_ref,     // 2
        sub_tracks,  // 3
        sub_tag_map, // 4
        tag_map,     // 5
        vo_pose,     // 6
        tag_fuse,    // 7
        map_update,  // 8
        pub_pose,    // 9
        pub_map,     // 10
        sub_reset,   // 11
        sub_pause,   // 12
    ];
    let mut edges = vec![
        edge(4, "value", 5, "json"),
        edge(0, "frame", 6, "frame"),
        edge(3, "value", 6, "tracks"),
        edge(11, "value", 6, "reset"),
        edge(12, "value", 6, "paused"),
        edge(6, "pose", 7, "pose"),
        edge(1, "value", 7, "detections"),
        edge(2, "value", 7, "refined_corners"),
        edge(5, "known_tags", 7, "layout"),
        edge(7, "fused_pose", 9, "value"),
        edge(0, "frame", 8, "frame"),
        edge(9, "out", 8, "pose"),
        edge(6, "keyframe", 8, "keyframe"),
        edge(5, "known_tags", 8, "tag_constraints"),
        edge(11, "value", 8, "reset"),
        edge(12, "value", 8, "paused"),
        edge(8, "map_state", 10, "value"),
    ];
    if with_orientation {
        let (_, orientation, _) = lemnos_sensor_nodes();
        let ori_idx = nodes.len() as u32;
        nodes.push(orientation);
        edges.push(edge(ori_idx, "sample", 6, "orientation"));
    }

    // Graph-driven LED status: teal `mapping` sweep while 3D mapping runs (priority 30, cleanly under tag/tracking).
    let _ = append_led_play_nodes(
        &mut nodes,
        &mut edges,
        "LED Mapping Status",
        "mapping",
        "",
        "replace",
        30,
        600,
        "mapping-3d-live",
        "led.mapping-3d-live",
    );

    let body = GraphBody {
        nodes,
        edges,
        groups: Vec::new(),
    };
    let groups = [GroupSpec {
        id: "grp_mapping",
        name: "3D Mapping & VO",
        desc: "Atomic VO pose, Orion AprilTag + Feature track fusion, and keyframe map update",
        members: &[6, 7, 8],
        x: 420,
        y: 84,
    }];
    graph_doc_with_groups(body, &groups)
        .to_json()
        .map_err(|e| format!("failed to serialize composable mapping-3d graph: {e}"))
}

/// Unified Depth pipeline (`depth-live`, single-camera mono plane-sweep mode):
/// subscribes to `mapping-3d-live.pose` via `orion.subscribe`, runs atomic
/// `depth.mono_sweep -> depth.filter -> depth.to_points`, and publishes `depth` directly onto Orion.
pub fn build_unified_depth_mono_graph_json(
    socket: &str,
    pose_upstream: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
) -> Result<String, String> {
    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut sub_pose = NodeDoc::new("orion.subscribe");
    sub_pose.label = Some("Orion Subscribe Pose".to_owned());
    sub_pose.consts.insert(
        "topic".to_owned(),
        Lit::Str(format!("vision.{pose_upstream}.pose")),
    );
    sub_pose
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_pose
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut mono = NodeDoc::new("eidos:depth.mono_sweep");
    mono.label = Some("Mono Plane-Sweep".to_owned());
    mono.consts.insert("calibration".to_owned(), camera.clone());
    mono.consts.insert("extrinsics".to_owned(), rig_ext);

    let mut filter = NodeDoc::new("eidos:depth.filter");
    filter.label = Some("Depth Filter".to_owned());

    let mut to_points = NodeDoc::new("eidos:depth.to_points");
    to_points.label = Some("Depth to Point Cloud".to_owned());
    to_points.consts.insert("calibration".to_owned(), camera);

    let mut pub_depth = NodeDoc::new("orion.publish");
    pub_depth.label = Some("Orion Publish Depth".to_owned());
    pub_depth.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.depth-live.depth".to_owned()),
    );

    let mut pub_depth_map = NodeDoc::new("orion.publish");
    pub_depth_map.label = Some("Orion Publish Depth Map".to_owned());
    pub_depth_map.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.depth-live.depth_map".to_owned()),
    );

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

    let mut sub_reset = NodeDoc::new("orion.subscribe");
    sub_reset.label = Some("Trigger Reset Depth".to_owned());
    sub_reset.consts.insert(
        "topic".to_owned(),
        Lit::Str("trigger.mapping.reset".to_owned()),
    );
    sub_reset
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_reset
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(250));

    let mut sub_pause = NodeDoc::new("orion.subscribe");
    sub_pause.label = Some("Trigger Pause Depth".to_owned());
    sub_pause.consts.insert(
        "topic".to_owned(),
        Lit::Str("trigger.mapping.pause".to_owned()),
    );
    sub_pause
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_pause
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(0));

    let body = GraphBody {
        nodes: vec![
            source,        // 0
            sub_pose,      // 1
            mono,          // 2
            filter,        // 3
            to_points,     // 4
            pub_depth,     // 5
            pub_depth_map, // 6
            sub_reset,     // 7
            sub_pause,     // 8
        ],
        edges: vec![
            edge(0, "frame", 2, "frame"),
            edge(1, "value", 2, "pose"),
            edge(7, "value", 2, "reset"),
            edge(8, "value", 2, "paused"),
            edge(2, "depth_map", 3, "depth"),
            edge(2, "confidence", 3, "confidence"),
            edge(3, "filtered_depth", 4, "depth"),
            edge(0, "frame", 4, "frame"),
            edge(4, "point_cloud", 5, "value"),
            edge(3, "filtered_depth", 6, "value"),
        ],
        groups: Vec::new(),
    };
    let groups = [GroupSpec {
        id: "grp_depth",
        name: "Unified Depth (Mono)",
        desc: "Atomic monocular plane-sweep, confidence filter, and metric pointcloud unprojection",
        members: &[2, 3, 4],
        x: 320,
        y: 84,
    }];
    graph_doc_with_groups(body, &groups)
        .to_json()
        .map_err(|e| format!("failed to serialize unified mono depth graph: {e}"))
}

/// Unified Depth pipeline (`depth-live`, dual-camera stereo mode):
/// atomic `depth.rectify -> depth.stereo_match -> depth.filter -> depth.to_points` publishing
/// `depth` directly onto Orion (zero `To JSON`, zero `host` outputs).
pub fn build_unified_depth_stereo_graph_json(
    left_socket: &str,
    right_socket: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
    algorithm: &str,
) -> Result<String, String> {
    let mut left = NodeDoc::new("styx.source");
    left.label = Some("Left Camera".to_owned());
    left.consts
        .insert("socket".to_owned(), Lit::Str(left_socket.to_owned()));
    left.consts.insert("latest".to_owned(), Lit::Bool(true));
    left.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut right = NodeDoc::new("styx.source");
    right.label = Some("Right Camera".to_owned());
    right
        .consts
        .insert("socket".to_owned(), Lit::Str(right_socket.to_owned()));
    right.consts.insert("latest".to_owned(), Lit::Bool(true));
    right.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut rectify = NodeDoc::new("eidos:depth.rectify");
    rectify.label = Some("Stereo Rectify".to_owned());
    rectify.consts.insert("calibration".to_owned(), camera);
    rectify.consts.insert("extrinsics".to_owned(), rig_ext);

    let mut matcher = NodeDoc::new("eidos:depth.stereo_match");
    matcher.label = Some("Stereo Match".to_owned());
    matcher
        .consts
        .insert("algorithm".to_owned(), Lit::Str(algorithm.to_owned()));

    let mut filter = NodeDoc::new("eidos:depth.filter");
    filter.label = Some("Depth Filter".to_owned());

    let mut to_points = NodeDoc::new("eidos:depth.to_points");
    to_points.label = Some("Depth to Point Cloud".to_owned());

    let mut pub_depth = NodeDoc::new("orion.publish");
    pub_depth.label = Some("Orion Publish Depth".to_owned());
    pub_depth.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.depth-live.depth".to_owned()),
    );

    let mut pub_depth_map = NodeDoc::new("orion.publish");
    pub_depth_map.label = Some("Orion Publish Depth Map".to_owned());
    pub_depth_map.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.depth-live.depth_map".to_owned()),
    );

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

    let body = GraphBody {
        nodes: vec![
            left,          // 0
            right,         // 1
            rectify,       // 2
            matcher,       // 3
            filter,        // 4
            to_points,     // 5
            pub_depth,     // 6
            pub_depth_map, // 7
        ],
        edges: vec![
            edge(0, "frame", 2, "left"),
            edge(1, "frame", 2, "right"),
            edge(2, "left_rect", 3, "left_rect"),
            edge(2, "right_rect", 3, "right_rect"),
            edge(2, "rect_calibration", 3, "rect_calibration"),
            edge(3, "disparity", 4, "depth"),
            edge(4, "filtered_depth", 5, "depth"),
            edge(2, "rect_calibration", 5, "calibration"),
            edge(2, "left_rect", 5, "frame"),
            edge(5, "point_cloud", 6, "value"),
            edge(4, "filtered_depth", 7, "value"),
        ],
        groups: Vec::new(),
    };
    let groups = [GroupSpec {
        id: "grp_depth",
        name: "Unified Depth (Stereo)",
        desc: "Atomic stereo rectification, SGBM/BM matching, filtering, and metric pointcloud",
        members: &[2, 3, 4, 5],
        x: 320,
        y: 84,
    }];
    graph_doc_with_groups(body, &groups)
        .to_json()
        .map_err(|e| format!("failed to serialize unified stereo depth graph: {e}"))
}

/// Unified Depth pipeline (`depth-live`, single side-by-side stereo camera mode):
/// splits SBS frame via `eidos:stereo.split_sbs`, runs atomic
/// `depth.rectify -> depth.stereo_match -> depth.filter -> depth.to_points`, and publishes
/// directly onto Orion (zero `To JSON`, zero `host` outputs).
pub fn build_unified_depth_sbs_graph_json(
    socket: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
    algorithm: &str,
    swap_eyes: bool,
) -> Result<String, String> {
    let mut source = NodeDoc::new("styx.source");
    source.label = Some("SBS Stereo Camera".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut split = NodeDoc::new("eidos:stereo.split_sbs");
    split.label = Some("Split Side-by-Side".to_owned());
    split
        .consts
        .insert("swap_eyes".to_owned(), Lit::Bool(swap_eyes));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut rectify = NodeDoc::new("eidos:depth.rectify");
    rectify.label = Some("Stereo Rectify".to_owned());
    rectify.consts.insert("calibration".to_owned(), camera);
    rectify.consts.insert("extrinsics".to_owned(), rig_ext);

    let mut matcher = NodeDoc::new("eidos:depth.stereo_match");
    matcher.label = Some("Stereo Match".to_owned());
    matcher
        .consts
        .insert("algorithm".to_owned(), Lit::Str(algorithm.to_owned()));

    let mut filter = NodeDoc::new("eidos:depth.filter");
    filter.label = Some("Depth Filter".to_owned());

    let mut to_points = NodeDoc::new("eidos:depth.to_points");
    to_points.label = Some("Depth to Point Cloud".to_owned());

    let mut pub_depth = NodeDoc::new("orion.publish");
    pub_depth.label = Some("Orion Publish Depth".to_owned());
    pub_depth.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.depth-live.depth".to_owned()),
    );

    let mut pub_depth_map = NodeDoc::new("orion.publish");
    pub_depth_map.label = Some("Orion Publish Depth Map".to_owned());
    pub_depth_map.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.depth-live.depth_map".to_owned()),
    );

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

    let body = GraphBody {
        nodes: vec![
            source,        // 0
            split,         // 1
            rectify,       // 2
            matcher,       // 3
            filter,        // 4
            to_points,     // 5
            pub_depth,     // 6
            pub_depth_map, // 7
        ],
        edges: vec![
            edge(0, "frame", 1, "frame"),
            edge(1, "left", 2, "left"),
            edge(1, "right", 2, "right"),
            edge(2, "left_rect", 3, "left_rect"),
            edge(2, "right_rect", 3, "right_rect"),
            edge(2, "rect_calibration", 3, "rect_calibration"),
            edge(3, "disparity", 4, "depth"),
            edge(4, "filtered_depth", 5, "depth"),
            edge(2, "rect_calibration", 5, "calibration"),
            edge(2, "left_rect", 5, "frame"),
            edge(5, "point_cloud", 6, "value"),
            edge(4, "filtered_depth", 7, "value"),
        ],
        groups: Vec::new(),
    };
    let groups = [GroupSpec {
        id: "grp_depth",
        name: "Unified Depth (SBS Stereo)",
        desc: "Side-by-side stereo split, rectification, SGBM/BM matching, filtering, and pointcloud",
        members: &[2, 3, 4, 5],
        x: 360,
        y: 84,
    }];
    graph_doc_with_groups(body, &groups)
        .to_json()
        .map_err(|e| format!("failed to serialize unified SBS stereo depth graph: {e}"))
}

/// Adaptive Conditional Depth pipeline (`depth-live`, `adaptive` mode):
/// runs Stereo matching whenever a second camera produces frames and automatically falls back
/// to Mono plane-sweep via `daedalus:logic.coalesce` when only one camera is active, publishing
/// directly onto Orion (zero `To JSON`, zero `host` outputs).
pub fn build_unified_depth_adaptive_graph_json(
    left_socket: &str,
    right_socket: Option<&str>,
    pose_upstream: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
    algorithm: &str,
) -> Result<String, String> {
    let mut left = NodeDoc::new("styx.source");
    left.label = Some("Primary Camera".to_owned());
    left.consts
        .insert("socket".to_owned(), Lit::Str(left_socket.to_owned()));
    left.consts.insert("latest".to_owned(), Lit::Bool(true));
    left.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut sub_pose = NodeDoc::new("orion.subscribe");
    sub_pose.label = Some("Orion Subscribe Pose".to_owned());
    sub_pose.consts.insert(
        "topic".to_owned(),
        Lit::Str(format!("vision.{pose_upstream}.pose")),
    );
    sub_pose
        .consts
        .insert("peer".to_owned(), Lit::Str(String::new()));
    sub_pose
        .consts
        .insert("max_age_ms".to_owned(), Lit::Int(500));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut mono = NodeDoc::new("eidos:depth.mono_sweep");
    mono.label = Some("Mono Plane-Sweep".to_owned());
    mono.consts.insert("calibration".to_owned(), camera.clone());
    mono.consts.insert("extrinsics".to_owned(), rig_ext.clone());

    let mut coalesce = NodeDoc::new("daedalus:logic.coalesce");
    coalesce.label = Some("Adaptive Depth Switch".to_owned());

    let mut filter = NodeDoc::new("eidos:depth.filter");
    filter.label = Some("Depth Filter".to_owned());

    let mut to_points = NodeDoc::new("eidos:depth.to_points");
    to_points.label = Some("Depth to Point Cloud".to_owned());
    to_points
        .consts
        .insert("calibration".to_owned(), camera.clone());

    let mut pub_depth = NodeDoc::new("orion.publish");
    pub_depth.label = Some("Orion Publish Depth".to_owned());
    pub_depth.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.depth-live.depth".to_owned()),
    );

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
        left,     // 0
        sub_pose, // 1
        mono,     // 2
    ];
    let mut edges = vec![edge(0, "frame", 2, "frame"), edge(1, "value", 2, "pose")];

    let mut stereo_members: Vec<u32> = Vec::new();
    let stereo_match_idx = if let Some(right_sock) = right_socket {
        let right_idx = nodes.len() as u32;
        let mut right = NodeDoc::new("styx.source");
        right.label = Some("Secondary Camera".to_owned());
        right
            .consts
            .insert("socket".to_owned(), Lit::Str(right_sock.to_owned()));
        right.consts.insert("latest".to_owned(), Lit::Bool(true));
        right.consts.insert("wait_ms".to_owned(), Lit::Int(20));
        nodes.push(right);

        let rectify_idx = nodes.len() as u32;
        let mut rectify = NodeDoc::new("eidos:depth.rectify");
        rectify.label = Some("Stereo Rectify".to_owned());
        rectify.consts.insert("calibration".to_owned(), camera);
        rectify.consts.insert("extrinsics".to_owned(), rig_ext);
        nodes.push(rectify);

        let matcher_idx = nodes.len() as u32;
        let mut matcher = NodeDoc::new("eidos:depth.stereo_match");
        matcher.label = Some("Stereo Match".to_owned());
        matcher
            .consts
            .insert("algorithm".to_owned(), Lit::Str(algorithm.to_owned()));
        nodes.push(matcher);

        edges.push(edge(0, "frame", rectify_idx, "left"));
        edges.push(edge(right_idx, "frame", rectify_idx, "right"));
        edges.push(edge(rectify_idx, "left_rect", matcher_idx, "left_rect"));
        edges.push(edge(rectify_idx, "right_rect", matcher_idx, "right_rect"));
        edges.push(edge(
            rectify_idx,
            "rect_calibration",
            matcher_idx,
            "rect_calibration",
        ));
        stereo_members.extend([rectify_idx, matcher_idx]);
        Some(matcher_idx)
    } else {
        None
    };

    let coalesce_idx = nodes.len() as u32;
    nodes.push(coalesce);
    let filter_idx = nodes.len() as u32;
    nodes.push(filter);
    let to_points_idx = nodes.len() as u32;
    nodes.push(to_points);
    let pub_depth_idx = nodes.len() as u32;
    nodes.push(pub_depth);
    let mut pub_depth_map = NodeDoc::new("orion.publish");
    pub_depth_map.label = Some("Orion Publish Depth Map".to_owned());
    pub_depth_map.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.depth-live.depth_map".to_owned()),
    );
    let pub_depth_map_idx = nodes.len() as u32;
    nodes.push(pub_depth_map);

    if let Some(matcher_idx) = stereo_match_idx {
        edges.push(edge(matcher_idx, "disparity", coalesce_idx, "primary"));
    }
    edges.push(edge(2, "depth_map", coalesce_idx, "fallback"));
    edges.push(edge(coalesce_idx, "out", filter_idx, "depth"));
    edges.push(edge(2, "confidence", filter_idx, "confidence"));
    edges.push(edge(filter_idx, "filtered_depth", to_points_idx, "depth"));
    edges.push(edge(0, "frame", to_points_idx, "frame"));
    edges.push(edge(to_points_idx, "point_cloud", pub_depth_idx, "value"));
    edges.push(edge(
        filter_idx,
        "filtered_depth",
        pub_depth_map_idx,
        "value",
    ));

    let mut depth_members = vec![2, coalesce_idx, filter_idx, to_points_idx];
    depth_members.extend(stereo_members);
    let body = GraphBody {
        nodes,
        edges,
        groups: Vec::new(),
    };
    let groups = [GroupSpec {
        id: "grp_depth",
        name: "Adaptive Depth (Stereo / Mono)",
        desc: "Conditional depth pipeline: uses Stereo when 2 cameras stream, automatically falls back to Mono via logic.coalesce",
        members: &depth_members,
        x: 320,
        y: 84,
    }];
    graph_doc_with_groups(body, &groups)
        .to_json()
        .map_err(|e| format!("failed to serialize adaptive depth graph: {e}"))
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
                let full = path.to_string_lossy().into_owned();
                (!is_replay_socket(&full)).then_some(full)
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
    _tracked: bool,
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
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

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

    let mut nodes = vec![host, source];
    let mut edges = Vec::new();

    let stages = append_apriltag_stages(
        &mut nodes,
        &mut edges,
        1,
        family,
        pyramid_level,
        tag_size_m,
        &camera,
    );

    let known_tags = default_known_tags_lit(tag_size_m);
    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let loc_idx = nodes.len() as u32;
    let mut localizer = NodeDoc::new("eidos:aruco.multi_tag_pose");
    localizer.label = Some("Multi-Tag Localization".to_owned());
    localizer
        .consts
        .insert("known_tags".to_owned(), known_tags.clone());
    localizer.consts.insert("camera".to_owned(), camera.clone());
    localizer
        .consts
        .insert("extrinsics".to_owned(), rig_ext.clone());
    nodes.push(localizer);

    let mapper_idx = nodes.len() as u32;
    let mut mapper = NodeDoc::new("eidos:mapping.live_map");
    mapper.label = Some("Live 3D Mapper".to_owned());
    mapper
        .consts
        .insert("calibration".to_owned(), camera.clone());
    mapper
        .consts
        .insert("extrinsics".to_owned(), rig_ext.clone());
    mapper.consts.insert("layout".to_owned(), known_tags);
    nodes.push(mapper);

    let dense_idx = nodes.len() as u32;
    let mut dense = NodeDoc::new("eidos:dense.map");
    dense.label = Some("Dense Depth Map".to_owned());
    dense
        .consts
        .insert("calibration".to_owned(), camera.clone());
    dense.consts.insert("extrinsics".to_owned(), rig_ext);
    nodes.push(dense);

    let tag_export_idx = nodes.len() as u32;
    let mut tag_export = NodeDoc::new("eidos:export.apriltag_json");
    tag_export.label = Some("AprilTag JSON".to_owned());
    nodes.push(tag_export);

    let map_export_idx = nodes.len() as u32;
    let mut map_export = NodeDoc::new("eidos:export.map_json");
    map_export.label = Some("3D Map JSON".to_owned());
    nodes.push(map_export);

    let depth_export_idx = nodes.len() as u32;
    let mut depth_export = NodeDoc::new("eidos:export.depth_json");
    depth_export.label = Some("Depth Cloud JSON".to_owned());
    depth_export.consts.insert("camera".to_owned(), camera);
    nodes.push(depth_export);

    edges.extend([
        edge(1, "frame", mapper_idx, "frame"),
        edge(1, "frame", dense_idx, "frame"),
        edge(stages.detections_node, "detections", loc_idx, "detections"),
        edge(
            stages.refined_node,
            "refined_corners",
            loc_idx,
            "refined_corners",
        ),
        edge(
            stages.detections_node,
            "detections",
            mapper_idx,
            "detections",
        ),
        edge(
            stages.refined_node,
            "refined_corners",
            mapper_idx,
            "refined_corners",
        ),
        edge(stages.rejected_node, "rejected", mapper_idx, "rejected"),
        edge(
            stages.detections_node,
            "detections",
            tag_export_idx,
            "detections",
        ),
        edge(stages.poses_node, "poses", tag_export_idx, "poses"),
        edge(mapper_idx, "pose", dense_idx, "pose"),
        edge(mapper_idx, "pose", map_export_idx, "pose"),
        edge(mapper_idx, "snapshot", map_export_idx, "snapshot"),
        edge(mapper_idx, "delta", map_export_idx, "delta"),
        edge(mapper_idx, "pose", depth_export_idx, "pose"),
        edge(dense_idx, "depth", depth_export_idx, "depth"),
        edge(tag_export_idx, "json", 0, "apriltag_json"),
        edge(map_export_idx, "json", 0, "map_json"),
        edge(depth_export_idx, "json", 0, "depth_json"),
    ]);

    let mut loc_members = vec![loc_idx];
    if fuse_sensors {
        let (imu, orientation, fuse) = lemnos_sensor_nodes();
        let imu_idx = nodes.len() as u32;
        nodes.push(imu);
        let ori_idx = nodes.len() as u32;
        nodes.push(orientation);
        let fuse_idx = nodes.len() as u32;
        nodes.push(fuse);
        loc_members.extend([imu_idx, ori_idx, fuse_idx]);
        edges.push(edge(loc_idx, "camera_pose", fuse_idx, "camera_pose"));
        edges.push(edge(imu_idx, "sample", fuse_idx, "imu"));
        edges.push(edge(ori_idx, "sample", fuse_idx, "orientation"));
        edges.push(edge(fuse_idx, "fused_pose", tag_export_idx, "camera_pose"));
        edges.push(edge(fuse_idx, "status", tag_export_idx, "fusion_status"));
    } else {
        edges.push(edge(loc_idx, "camera_pose", tag_export_idx, "camera_pose"));
    }

    let map_members = [mapper_idx, dense_idx, map_export_idx, depth_export_idx];
    let body = GraphBody {
        nodes,
        edges,
        groups: Vec::new(),
    };
    let mut groups = vec![
        GroupSpec {
            id: "grp_apriltag",
            name: "AprilTag Detector",
            desc: "Atomic Eidos AprilTag pipeline: pyramid, mask prep, quads, decode, validate, refine, pose",
            members: &stages.member_indices,
            x: 288,
            y: 72,
        },
        GroupSpec {
            id: "grp_mapping",
            name: "Visual-Inertial Mapping",
            desc: "Live 3D visual-inertial SLAM, dense reconstruction, and map/depth export",
            members: &map_members,
            x: 560,
            y: 248,
        },
    ];
    if fuse_sensors {
        groups.push(GroupSpec {
            id: "grp_localization",
            name: "Field Localization",
            desc: "Multi-tag field localization fused with board IMU & orientation",
            members: &loc_members,
            x: 560,
            y: 72,
        });
    }
    graph_doc_with_groups(body, &groups)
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
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut mapper = NodeDoc::new("eidos:mapping.live_map");
    mapper.label = Some("Live 3D Mapper".to_owned());
    mapper
        .consts
        .insert("calibration".to_owned(), camera.clone());
    mapper
        .consts
        .insert("extrinsics".to_owned(), rig_ext.clone());

    let mut dense = NodeDoc::new("eidos:dense.map");
    dense.label = Some("Monocular Keyframe Depth".to_owned());
    dense
        .consts
        .insert("calibration".to_owned(), camera.clone());
    dense.consts.insert("extrinsics".to_owned(), rig_ext);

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
    graph_doc_with_groups(
        body,
        &[GroupSpec {
            id: "grp_mapping",
            name: "Visual-Inertial Mapping",
            desc: "Monocular visual-inertial SLAM, dense keyframe depth, and map/depth export",
            members: &[2, 3, 4, 5],
            x: 310,
            y: 84,
        }],
    )
    .to_json()
    .map_err(|e| format!("failed to serialize mono-depth graph: {e}"))
}

/// Resolves an installed monocular depth model (e.g. MiDaS / Depth Anything `.tflite`) in
/// `models_dir`, or normalizes an explicit `model_path`. Returns `None` when no depth model is
/// installed so `mono-depth-live` falls back cleanly to monocular keyframe dense depth.
fn resolve_mono_depth_model(
    models_dir: &std::path::Path,
    explicit_model: Option<&str>,
    accelerator: &str,
) -> Option<String> {
    let normalize = |raw: &str| -> String {
        if raw.starts_with('/') {
            raw.to_owned()
        } else {
            models_dir.join(raw).to_string_lossy().into_owned()
        }
    };
    if let Some(m) = explicit_model.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(normalize(m));
    }
    let rd = fs::read_dir(models_dir).ok()?;
    let mut candidates = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let is_depth = lower.contains("depth") || lower.contains("midas");
        let is_model = lower.ends_with(".tflite");
        if is_depth && is_model {
            candidates.push(path);
        }
    }
    candidates.sort();
    let fits_accelerator = |p: &std::path::PathBuf| {
        let lower = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let edgetpu = lower.contains("edgetpu");
        match accelerator.trim() {
            "npu" => edgetpu,
            "cpu" => !edgetpu,
            _ => true,
        }
    };
    candidates
        .iter()
        .find(|p| fits_accelerator(p))
        .or_else(|| candidates.first())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Single-camera ML monocular depth graph (`mono-depth-live` when a depth model is installed):
/// `styx.source -> eidos:ml.depth -> eidos:export.depth_json -> host:depth_json`.
pub fn build_ml_mono_depth_graph_json(
    socket: &str,
    model_path: &str,
    camera: Lit,
    accelerator: &str,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types
        .insert("depth_json".to_owned(), "string".to_owned());

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut ml_depth = NodeDoc::new("eidos:ml.depth");
    ml_depth.label = Some("Monocular ML Depth".to_owned());
    ml_depth
        .consts
        .insert("model_path".to_owned(), Lit::Str(model_path.to_owned()));
    ml_depth
        .consts
        .insert("calibration".to_owned(), camera.clone());
    ml_depth
        .consts
        .insert("accelerator".to_owned(), Lit::Str(accelerator.to_owned()));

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
        edge(1, "frame", 2, "frame"),
        edge(2, "depth", 3, "depth"),
        edge(3, "json", 0, "depth_json"),
    ];

    let body = GraphBody {
        nodes: vec![host, source, ml_depth, depth_export],
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize ml-mono-depth graph: {e}"))
}

/// Dual-camera timestamp-paired stereo vision & depth graph (`stereo-depth-live`):
/// `styx.stereo_source -> eidos:depth.stereo -> eidos:export.depth_json -> host:depth_json`.
#[allow(dead_code)]
pub fn build_stereo_depth_graph_json(
    left_socket: &str,
    right_socket: &str,
    camera: Lit,
) -> Result<String, String> {
    build_stereo_depth_graph_json_with_algo(left_socket, right_socket, camera, "sgbm")
}

pub fn build_stereo_depth_graph_json_with_algo(
    left_socket: &str,
    right_socket: &str,
    camera: Lit,
    algorithm: &str,
) -> Result<String, String> {
    let algo = if algorithm.eq_ignore_ascii_case("bm") {
        "bm"
    } else {
        "sgbm"
    };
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
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut stereo = NodeDoc::new("eidos:depth.stereo");
    stereo.label = Some(format!("Stereo Depth ({})", algo.to_ascii_uppercase()));
    stereo
        .consts
        .insert("calibration".to_owned(), camera.clone());
    stereo
        .consts
        .insert("extrinsics".to_owned(), default_flu_extrinsics_lit());
    stereo
        .consts
        .insert("algorithm".to_owned(), Lit::Str(algo.to_owned()));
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
    graph_doc_with_groups(
        body,
        &[GroupSpec {
            id: "grp_stereo",
            name: "Stereo Depth",
            desc: "Calibrated stereo matching (SGBM/BM) and depth cloud export",
            members: &[2, 3],
            x: 320,
            y: 84,
        }],
    )
    .to_json()
    .map_err(|e| format!("failed to serialize stereo-depth graph: {e}"))
}

/// Single-camera side-by-side stereo depth graph (`stereo-depth-live` on USB UVC SBS cameras):
/// `styx.source -> eidos:stereo.split_sbs -> eidos:depth.stereo -> eidos:export.depth_json -> host:depth_json`.
#[allow(dead_code)]
pub fn build_stereo_depth_sbs_graph_json(
    socket: &str,
    camera: Lit,
    downscale: i64,
    swap_eyes: bool,
) -> Result<String, String> {
    build_stereo_depth_sbs_graph_json_with_algo(socket, camera, downscale, swap_eyes, "sgbm")
}

pub fn build_stereo_depth_sbs_graph_json_with_algo(
    socket: &str,
    camera: Lit,
    downscale: i64,
    swap_eyes: bool,
    algorithm: &str,
) -> Result<String, String> {
    let algo = if algorithm.eq_ignore_ascii_case("bm") {
        "bm"
    } else {
        "sgbm"
    };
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
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut split = NodeDoc::new("eidos:stereo.split_sbs");
    split.label = Some("Split Side-by-Side".to_owned());
    split
        .consts
        .insert("swap_eyes".to_owned(), Lit::Bool(swap_eyes));
    split
        .consts
        .insert("downscale".to_owned(), Lit::Int(downscale.clamp(1, 4)));

    let mut stereo = NodeDoc::new("eidos:depth.stereo");
    stereo.label = Some(format!("Stereo Depth ({})", algo.to_ascii_uppercase()));
    stereo
        .consts
        .insert("calibration".to_owned(), camera.clone());
    stereo
        .consts
        .insert("extrinsics".to_owned(), default_flu_extrinsics_lit());
    stereo
        .consts
        .insert("algorithm".to_owned(), Lit::Str(algo.to_owned()));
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
    graph_doc_with_groups(
        body,
        &[GroupSpec {
            id: "grp_stereo",
            name: "Stereo Depth",
            desc: "Side-by-side stereo split, calibrated stereo matching (SGBM/BM), and depth cloud export",
            members: &[2, 3, 4],
            x: 320,
            y: 84,
        }],
    )
    .to_json()
    .map_err(|e| format!("failed to serialize stereo-depth-sbs graph: {e}"))
}

/// Live Stereo 3D Reconstruction graph for single-camera side-by-side USB stereo cameras
/// (`stereo-mapping-3d-live`):
/// `styx.source -> eidos:stereo.split_sbs -> {left -> eidos:mapping.live_map, (left, right) -> eidos:depth.stereo}`
/// emitting both `map_json` and pose-fused `depth_json`.
/// Feature-only: no tag detector and no field layout, so the map is in the camera's starting frame.
#[allow(dead_code)]
pub fn build_stereo_mapping_3d_sbs_graph_json(
    socket: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
    downscale: i64,
    swap_eyes: bool,
) -> Result<String, String> {
    build_stereo_mapping_3d_sbs_graph_json_with_algo(
        socket, camera, extrinsics, downscale, swap_eyes, "sgbm",
    )
}

pub fn build_stereo_mapping_3d_sbs_graph_json_with_algo(
    socket: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
    downscale: i64,
    swap_eyes: bool,
    algorithm: &str,
) -> Result<String, String> {
    let algo = if algorithm.eq_ignore_ascii_case("bm") {
        "bm"
    } else {
        "sgbm"
    };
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
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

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
    stereo.label = Some(format!("Stereo Depth ({})", algo.to_ascii_uppercase()));
    stereo
        .consts
        .insert("calibration".to_owned(), camera.clone());
    stereo
        .consts
        .insert("extrinsics".to_owned(), default_flu_extrinsics_lit());
    stereo
        .consts
        .insert("algorithm".to_owned(), Lit::Str(algo.to_owned()));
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
    graph_doc_with_groups(
        body,
        &[
            GroupSpec {
                id: "grp_stereo",
                name: "Stereo Depth",
                desc: "Side-by-side split, stereo matching, and depth cloud export",
                members: &[2, 4, 6],
                x: 320,
                y: 84,
            },
            GroupSpec {
                id: "grp_mapping",
                name: "Visual-Inertial Mapping",
                desc: "Live 3D visual SLAM and map export",
                members: &[3, 5],
                x: 320,
                y: 268,
            },
        ],
    )
    .to_json()
    .map_err(|e| format!("failed to serialize stereo-mapping-3d-sbs graph: {e}"))
}

/// Live Stereo 3D Reconstruction graph for dual-camera stereo pairs (`stereo-mapping-3d-live`).
/// Feature-only: no tag detector and no field layout, so the map is in the camera's starting frame.
#[allow(dead_code)]
pub fn build_stereo_mapping_3d_dual_graph_json(
    left_socket: &str,
    right_socket: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
) -> Result<String, String> {
    build_stereo_mapping_3d_dual_graph_json_with_algo(
        left_socket,
        right_socket,
        camera,
        extrinsics,
        "sgbm",
    )
}

pub fn build_stereo_mapping_3d_dual_graph_json_with_algo(
    left_socket: &str,
    right_socket: &str,
    camera: Lit,
    extrinsics: Option<Lit>,
    algorithm: &str,
) -> Result<String, String> {
    let algo = if algorithm.eq_ignore_ascii_case("bm") {
        "bm"
    } else {
        "sgbm"
    };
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
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let rig_ext = extrinsics.unwrap_or_else(default_flu_extrinsics_lit);

    let mut mapper = NodeDoc::new("eidos:mapping.live_map");
    mapper.label = Some("Live 3D Mapper".to_owned());
    mapper
        .consts
        .insert("calibration".to_owned(), camera.clone());
    mapper.consts.insert("extrinsics".to_owned(), rig_ext);

    let mut stereo = NodeDoc::new("eidos:depth.stereo");
    stereo.label = Some(format!("Stereo Depth ({})", algo.to_ascii_uppercase()));
    stereo
        .consts
        .insert("calibration".to_owned(), camera.clone());
    stereo
        .consts
        .insert("extrinsics".to_owned(), default_flu_extrinsics_lit());
    stereo
        .consts
        .insert("algorithm".to_owned(), Lit::Str(algo.to_owned()));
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
    graph_doc_with_groups(
        body,
        &[
            GroupSpec {
                id: "grp_stereo",
                name: "Stereo Depth",
                desc: "Calibrated dual-camera stereo matching and depth cloud export",
                members: &[3, 5],
                x: 320,
                y: 84,
            },
            GroupSpec {
                id: "grp_mapping",
                name: "Visual-Inertial Mapping",
                desc: "Live 3D visual SLAM and map export",
                members: &[2, 4],
                x: 320,
                y: 268,
            },
        ],
    )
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
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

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
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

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

/// Generic AI / ML Inference pipeline (`ml-live`):
/// `styx.source -> eidos:ml.infer -> orion.publish("vision.ml-live.output")`.
/// Works with any `.tflite` model (detection, classification, depth, or raw tensor output) with
/// zero `To JSON` or bespoke exporter nodes.
pub fn build_ml_infer_graph_json(
    socket: &str,
    model_path: &str,
    labels_path: &str,
    task: &str,
    confidence: f64,
    top_k: u32,
    accelerator: &str,
) -> Result<String, String> {
    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut infer = NodeDoc::new("eidos:ml.infer");
    infer.label = Some("ML Inference".to_owned());
    infer
        .consts
        .insert("model_path".to_owned(), Lit::Str(model_path.to_owned()));
    infer
        .consts
        .insert("labels_path".to_owned(), Lit::Str(labels_path.to_owned()));
    infer
        .consts
        .insert("task".to_owned(), Lit::Str(task.to_owned()));
    infer
        .consts
        .insert("confidence".to_owned(), Lit::Float(confidence));
    infer.consts.insert("nms_iou".to_owned(), Lit::Float(0.45));
    infer
        .consts
        .insert("top_k".to_owned(), Lit::Int(i64::from(top_k.max(1))));
    infer
        .consts
        .insert("accelerator".to_owned(), Lit::Str(accelerator.to_owned()));
    infer
        .consts
        .insert("draw_preview".to_owned(), Lit::Bool(false));

    let mut pub_ml = NodeDoc::new("orion.publish");
    pub_ml.label = Some("Orion Publish ML".to_owned());
    pub_ml.consts.insert(
        "topic".to_owned(),
        Lit::Str("vision.ml-live.output".to_owned()),
    );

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

    // 0: source, 1: ml.infer, 2: orion.publish, 3: eidos:led.play, 4: orion.publish(led.ml-live)
    let mut nodes = vec![source, infer, pub_ml];
    let mut edges = vec![edge(0, "frame", 1, "frame"), edge(1, "output", 2, "value")];
    let (led_idx, _) = append_led_play_nodes(
        &mut nodes,
        &mut edges,
        "LED ML Status",
        "ml_detect",
        "looking",
        "replace",
        55,
        450,
        "ml-live",
        "led.ml-live",
    );
    edges.push(edge(1, "output", led_idx, "ml"));
    let body = GraphBody {
        nodes,
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize ml-live graph: {e}"))
}

/// The fields of a detections answer a caller can ask for by name (`parts`); the others always come.
const DETECTION_PARTS: &[&str] = &[
    "detections",
    "poses",
    "robot_pose",
    "map",
    "depth",
    "ml",
    "features",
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
    fn diagnostic(code: &str) -> Diagnostic {
        Diagnostic {
            severity: Severity::Error,
            code: code.into(),
            message: format!("{code} at input"),
            node: Some("filter".into()),
            port: Some("input".into()),
        }
    }

    #[test]
    fn deploy_rejection_preserves_the_planners_diagnostics_and_previous_graph() {
        use daedalus_client::protocol::ServiceError;
        let found = vec![diagnostic("node_missing"), diagnostic("type_mismatch")];
        let why = "graph `first` was not stored: wrong input";
        let refused = ClientError::Service(ServiceError::planning(why, found.clone()));
        let (reply, start) = deploy_submission("first", true, Err(refused), || {
            panic!("a rejection must leave the stored graph untouched")
        })
        .unwrap();
        assert!(start.is_none());
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["stored"], false);
        assert_eq!(reply["reason"], why);
        assert_eq!(reply["diagnostics"], djson::diagnostics(&found));
        crate::api_check::conforms(&reply, "pipeline_deployed").unwrap();
        assert!(
            deploy_submission("first", false, Err(ClientError::UnknownDelivery), || {
                panic!("unknown delivery must not replace the local document")
            })
            .unwrap_err()
            .contains("unknown_delivery")
        );
    }

    #[test]
    fn deploy_start_failure_keeps_the_stored_status_and_the_put_warning() {
        use daedalus_client::protocol::ServiceError;
        let mut warning = diagnostic("unused_output");
        warning.severity = Severity::Warning;
        let (saved, _) =
            deploy_submission("first", true, Ok(vec![warning]), || Ok(Settings::default()))
                .unwrap();
        let why = ClientError::Service(ServiceError::planning(
            "cannot plan",
            vec![diagnostic("no_backend")],
        ));
        let reply = GraphFailure::daemon("start", why)
            .deployment(saved)
            .unwrap();
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["stored"], true);
        assert_eq!(reply["diagnostics"][0]["code"], "no_backend");
        assert_eq!(reply["diagnostics"][1]["severity"], "warning");
        crate::api_check::conforms(&reply, "pipeline_deployed").unwrap();
    }

    #[test]
    fn deploy_keeps_a_missing_node_but_never_starts_it() {
        for activate in [false, true] {
            let mut kept = false;
            let found = vec![diagnostic("node_missing")];
            let (reply, start) = deploy_submission("later", activate, Ok(found.clone()), || {
                kept = true;
                Ok(Settings::default())
            })
            .unwrap();
            assert!(kept && start.is_none());
            assert_eq!(reply["graph"], "later");
            assert_eq!(reply["ok"], !activate);
            assert_eq!(reply["stored"], true);
            assert_eq!(reply["diagnostics"], djson::diagnostics(&found));
            crate::api_check::conforms(&reply, "pipeline_deployed").unwrap();
        }
    }

    #[test]
    fn deploy_keeps_warnings_and_starts_a_runnable_graph() {
        let mut warning = diagnostic("unused_output");
        warning.severity = Severity::Warning;
        let (reply, start) =
            deploy_submission("first", true, Ok(vec![warning]), || Ok(Settings::default()))
                .unwrap();
        assert!(start.is_some());
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["stored"], true);
        assert_eq!(reply["diagnostics"][0]["severity"], "warning");
        crate::api_check::conforms(&reply, "pipeline_deployed").unwrap();
    }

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

    /// A host with an IMU still needs the mounting transform in its graph (see [`FUSE_IMU`]).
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
        // Pure AprilTag detector + Orion publishers + graph-driven LED play (zero host bridge, zero To JSON):
        // source, 7 atomic stages, 3 vision orion.publish, eidos:led.play, led orion.publish (13 nodes)
        assert_eq!(parsed.graph.nodes.len(), 13);
        assert_eq!(parsed.graph.nodes[0].id, "styx.source");
        assert_eq!(parsed.graph.nodes[1].id, "eidos:pyramid.build");
        assert_eq!(parsed.graph.nodes[2].id, "eidos:aruco.mask_prep_runs");
        assert_eq!(parsed.graph.nodes[3].id, "eidos:aruco.quads_from_runs");
        assert_eq!(parsed.graph.nodes[4].id, "eidos:aruco.decode");
        assert_eq!(parsed.graph.nodes[5].id, "eidos:aruco.validate");
        assert_eq!(parsed.graph.nodes[6].id, "eidos:aruco.refine");
        assert_eq!(parsed.graph.nodes[7].id, "eidos:aruco.pose");
        assert_eq!(parsed.graph.nodes[8].id, "orion.publish");
        assert_eq!(parsed.graph.nodes[9].id, "orion.publish");
        assert_eq!(parsed.graph.nodes[10].id, "orion.publish");
        assert_eq!(parsed.graph.nodes[11].id, "eidos:led.play");
        assert_eq!(parsed.graph.nodes[12].id, "orion.publish");
        assert!(
            !parsed
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:aruco.multi_tag_pose"
                    || n.id == "daedalus:data.to_json"
                    || n.id.starts_with("eidos:export.")
                    || n.kind == NodeKindDoc::HostBridge),
            "apriltag-live must be pure tag detection -> Orion Publish with zero To JSON / host / multi_tag_pose"
        );
        assert!(
            mounted.graph.nodes.len() == 13,
            "mounted apriltag-live keeps pure detector + LED play shape"
        );
        assert!(
            parsed.graph.edges.iter().any(|e| e.from.node == 6
                && e.from.port == "refined_corners"
                && e.to.node == 9
                && e.to.port == "value"),
            "apriltag-live publishes refined corners directly onto Orion"
        );
        assert!(
            parsed.metadata["node_groups"]["grp_apriltag"]["memberIndices"]
                .as_array()
                .is_some_and(|a| a.len() == 7),
            "apriltag preset must package its 7 atomic stages in metadata.node_groups"
        );

        // Composable presets: features-live, composable mapping-3d-live (subscribes to
        // apriltag-live & features-live via Orion with ZERO duplicate AprilTag stages), and unified depth-live.
        let feat_json =
            build_features_graph_json("/run/styx/cameras/cam0.isp1.sock").expect("features json");
        let feat_doc = GraphDoc::parse(&feat_json).expect("valid features GraphDoc");
        assert_eq!(feat_doc.graph.nodes.len(), 4);
        assert!(
            feat_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:features.detect")
        );
        assert!(
            feat_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:features.track")
        );
        assert!(feat_doc.graph.nodes.iter().any(|n| n.id == "orion.publish"));
        assert!(
            !feat_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "daedalus:data.to_json" || n.kind == NodeKindDoc::HostBridge)
        );
        assert!(
            feat_doc.metadata["node_groups"]
                .get("grp_features")
                .is_some()
        );

        let comp_map_json = build_composable_mapping_3d_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            "apriltag-live",
            0.1651,
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
        )
        .expect("composable mapping-3d json");
        let comp_map_doc = GraphDoc::parse(&comp_map_json).expect("valid composable mapping doc");
        assert!(
            !comp_map_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id.starts_with("eidos:aruco.") && n.id != "eidos:aruco.tag_map"),
            "composable mapping-3d-live must NOT duplicate AprilTag detection"
        );
        assert!(
            comp_map_doc
                .graph
                .nodes
                .iter()
                .filter(|n| n.id == "orion.subscribe")
                .count()
                == 6,
            "composable mapping-3d-live subscribes to apriltag-live detections/refined_corners, features-live tracks, field.tag_map, and reset/pause triggers over Orion"
        );
        assert!(
            comp_map_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:mapping.vo_pose")
        );
        assert!(
            comp_map_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:mapping.tag_fuse")
        );
        assert!(
            comp_map_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:mapping.map_update")
        );
        assert!(
            !comp_map_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:features.detect" || n.id == "eidos:features.track"),
            "composable mapping-3d-live must NOT duplicate feature detection/tracking"
        );
        assert!(
            comp_map_doc.metadata["node_groups"]
                .get("grp_mapping")
                .is_some()
        );

        let depth_mono_json = build_unified_depth_mono_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            "mapping-3d-live",
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
        )
        .expect("unified depth mono json");
        let depth_mono_doc = GraphDoc::parse(&depth_mono_json).expect("valid unified mono depth");
        assert!(
            depth_mono_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:depth.mono_sweep")
        );
        assert!(
            depth_mono_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:depth.filter")
        );
        assert!(
            depth_mono_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:depth.to_points")
        );
        assert!(
            depth_mono_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "orion.subscribe")
        );
        assert!(
            depth_mono_doc.metadata["node_groups"]
                .get("grp_depth")
                .is_some()
        );

        let depth_stereo_json = build_unified_depth_stereo_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            "/run/styx/cameras/cam1.isp1.sock",
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
            "sgbm",
        )
        .expect("unified depth stereo json");
        let depth_stereo_doc =
            GraphDoc::parse(&depth_stereo_json).expect("valid unified stereo depth");
        assert!(
            depth_stereo_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:depth.rectify")
        );
        assert_eq!(
            depth_stereo_doc
                .graph
                .nodes
                .iter()
                .filter(|n| n.id == "styx.source")
                .count(),
            2,
            "dual-camera unified stereo depth must support two separate camera inputs"
        );

        let depth_sbs_json = build_unified_depth_sbs_graph_json(
            "/run/styx/cameras/usb_sbs.sock",
            default_camera_lit("/run/styx/cameras/usb_sbs.sock"),
            None,
            "sgbm",
            true,
        )
        .expect("unified depth sbs json");
        let depth_sbs_doc = GraphDoc::parse(&depth_sbs_json).expect("valid unified sbs depth");
        assert!(
            depth_sbs_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:stereo.split_sbs")
        );
        assert!(
            depth_sbs_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "orion.publish")
        );
        assert!(
            depth_stereo_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:depth.stereo_match")
        );
        assert!(
            depth_stereo_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:depth.filter")
        );
        assert!(
            depth_stereo_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:depth.to_points")
        );
        assert!(
            depth_stereo_doc.metadata["node_groups"]
                .get("grp_depth")
                .is_some()
        );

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
        assert_eq!(map_doc.graph.nodes.len(), 15);
        assert_eq!(map_doc.graph.nodes[10].id, "eidos:mapping.live_map");
        assert_eq!(map_doc.graph.nodes[11].id, "eidos:dense.map");
        assert_eq!(map_doc.graph.nodes[13].id, "eidos:export.map_json");
        assert_eq!(map_doc.graph.nodes[14].id, "eidos:export.depth_json");
        assert!(
            map_doc.metadata["node_groups"]
                .get("grp_apriltag")
                .is_some()
                && map_doc.metadata["node_groups"].get("grp_mapping").is_some(),
            "mapping-3d preset must declare both AprilTag Detector and Visual-Inertial Mapping groups"
        );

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
        assert!(
            stereo_doc.metadata["node_groups"]
                .get("grp_stereo")
                .is_some()
        );

        let fused_json = build_localization_graph_json_with_sensors(
            "apriltag-live",
            0.1651,
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
            true,
        )
        .expect("sensor-fused localization graph json");
        let fused_doc = GraphDoc::parse(&fused_json).expect("valid fused localization GraphDoc");
        assert_eq!(fused_doc.graph.nodes.len(), 16);
        assert_eq!(fused_doc.graph.nodes[0].id, "orion.subscribe");
        assert_eq!(fused_doc.graph.nodes[1].id, "orion.subscribe");
        assert_eq!(fused_doc.graph.nodes[2].id, "orion.subscribe");
        assert_eq!(fused_doc.graph.nodes[3].id, "eidos:aruco.tag_map");
        assert!(fused_doc.graph.nodes[3].consts.contains_key("fallback"));
        assert_eq!(fused_doc.graph.nodes[4].id, "eidos:aruco.multi_tag_pose");
        assert!(fused_doc.graph.nodes[4].consts.contains_key("extrinsics"));
        assert_eq!(fused_doc.graph.nodes[5].id, "orion.subscribe");
        assert_eq!(fused_doc.graph.nodes[6].id, "orion.subscribe");
        assert_eq!(fused_doc.graph.nodes[7].id, "orion.subscribe");
        assert_eq!(
            fused_doc.graph.nodes[8].id,
            "eidos:localization.multi_pose_fuse"
        );
        assert_eq!(fused_doc.graph.nodes[9].id, "orion.publish");
        assert_eq!(fused_doc.graph.nodes[10].id, "orion.publish");
        assert_eq!(fused_doc.graph.nodes[11].id, "orion.publish");
        assert_eq!(fused_doc.graph.nodes[12].id, "lemnos.imu");
        assert_eq!(fused_doc.graph.nodes[13].id, "lemnos.orientation");
        assert_eq!(fused_doc.graph.nodes[14].id, "eidos:led.play");
        assert_eq!(fused_doc.graph.nodes[15].id, "orion.publish");
        assert!(
            !fused_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "daedalus:data.to_json"
                    || n.id.starts_with("eidos:export.")
                    || n.kind == NodeKindDoc::HostBridge)
        );

        let adaptive_json = build_unified_depth_adaptive_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            Some("/run/styx/cameras/cam1.isp1.sock"),
            MAPPING_3D_GRAPH_NAME,
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            None,
            "sgbm",
        )
        .expect("adaptive depth graph json");
        let adaptive_doc = GraphDoc::parse(&adaptive_json).expect("valid adaptive depth GraphDoc");
        assert!(
            adaptive_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "daedalus:logic.coalesce")
        );
        assert!(
            adaptive_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:depth.stereo_match")
        );
        assert!(
            adaptive_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "eidos:depth.mono_sweep")
        );
        assert!(
            !adaptive_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "daedalus:data.to_json" || n.kind == NodeKindDoc::HostBridge)
        );

        let ml_json = build_ml_infer_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            "/var/lib/helios/models/demo.tflite",
            "/var/lib/helios/models/labels.txt",
            "auto",
            0.25,
            5,
            "auto",
        )
        .expect("ml-live graph json");
        let ml_doc = GraphDoc::parse(&ml_json).expect("valid ml-live GraphDoc");
        assert_eq!(ml_doc.graph.nodes.len(), 5);
        assert_eq!(ml_doc.graph.nodes[0].id, "styx.source");
        assert_eq!(ml_doc.graph.nodes[1].id, "eidos:ml.infer");
        assert_eq!(ml_doc.graph.nodes[2].id, "orion.publish");
        assert_eq!(ml_doc.graph.nodes[3].id, "eidos:led.play");
        assert_eq!(ml_doc.graph.nodes[4].id, "orion.publish");
        assert!(
            !ml_doc
                .graph
                .nodes
                .iter()
                .any(|n| n.id == "daedalus:data.to_json"
                    || n.id.starts_with("eidos:export.")
                    || n.kind == NodeKindDoc::HostBridge)
        );
        assert!(
            fused_doc.metadata["node_groups"]
                .get("grp_localization")
                .is_some()
        );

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
        assert_eq!(fused_map_doc.graph.nodes.len(), 18);
        assert_eq!(fused_map_doc.graph.nodes[15].id, "lemnos.imu");
        assert_eq!(fused_map_doc.graph.nodes[16].id, "lemnos.orientation");
        assert_eq!(
            fused_map_doc.graph.nodes[17].id,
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
        let whole = build_localization_graph_json_with_sensors(
            "apriltag-live",
            0.1651,
            camera,
            None,
            false,
        )
        .unwrap();
        let ids = |json: &str| -> Vec<u64> {
            let doc: Value = serde_json::from_str(json).unwrap();
            let loc = doc["graph"]["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|n| n["id"] == "eidos:aruco.tag_map")
                .expect("tag_map node");
            loc["consts"]["fallback"]["value"]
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
            depth_status: None,
            upstream_pipeline: None,
            orion_node_topics: BTreeMap::new(),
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

    #[test]
    fn rate_meter_deduplicates_duplicate_frames_and_primary_port_never_double_counts() {
        let mut apriltag = RateMeter::default();
        let mut map = RateMeter::default();
        let mut depth = RateMeter::default();
        let mut port_hz: BTreeMap<(RunId, &'static str), f64> = BTreeMap::new();
        let step_ns = 16_666_667_u64; // 60 FPS
        for i in 1..=20_u64 {
            let cap_ns = i * step_ns;
            // Even if the same frame sequence arrives twice, RateMeter must never report 120 FPS.
            for _ in 0..2 {
                if let Some(hz) = apriltag.sample_frame(1, cap_ns, Some(i)) {
                    port_hz.insert((1, "apriltag_json"), hz);
                }
            }
            if let Some(hz) = map.sample_frame(1, cap_ns + 500_000, Some(i)) {
                port_hz.insert((1, "map_json"), hz);
            }
            if let Some(hz) = depth.sample_frame(1, cap_ns + 1_000_000, Some(i)) {
                port_hz.insert((1, "depth_json"), hz);
            }
        }
        let hz = primary_run_rate_hz(&port_hz, 1).expect("rate");
        assert!(
            (hz - 60.0).abs() < 0.5,
            "60 FPS multi-port run must report ~60 FPS, got {hz}"
        );
        assert_eq!(
            compute_latency_ms(Some(100_000_000), 108_400_000),
            Some(8.4)
        );
    }

    #[test]
    fn stopped_preset_graph_builds_without_daemon_and_supports_dual_stereo_and_ml_depth() {
        let dir = std::env::temp_dir().join(format!("helios-stopped-graph-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bridge = PipelineBridge::at(
            dir.join("missing-daedalusd.sock"),
            dir.join("calibrations"),
            &dir.join("pipelines.json"),
        );
        let mut inner = bridge.inner.lock().unwrap();
        // Every built-in preset must return a complete GraphDoc even when stopped & offline.
        for preset in PRESETS {
            let reply = bridge
                .cmd_graph(&mut inner, &json!({ "name": preset }))
                .unwrap_or_else(|e| panic!("cmd_graph({preset}) failed: {e}"));
            let nodes = reply["document"]["graph"]["nodes"]
                .as_array()
                .expect("nodes array");
            assert!(
                nodes.len() >= 3,
                "preset {preset} should have >=3 nodes, got {}",
                nodes.len()
            );
        }

        // Unified `depth-live` preset with 2 separate cameras (explicit left/right + algorithm="bm").
        let mut stereo_settings = crate::pipeline_store::Settings::default();
        stereo_settings.take(&json!({
            "depth_mode": "stereo_dual",
            "left_socket": "/run/styx/cameras/cam0.isp1.sock",
            "right_socket": "orion://raze-2/cam0",
            "stereo_algorithm": "bm",
        }));
        let made_stereo = bridge
            .make_opt(None, &inner, DEPTH_GRAPH_NAME, &stereo_settings, true)
            .expect("dual stereo");
        let stereo_doc = GraphDoc::parse(&made_stereo.json).expect("valid stereo doc");
        assert_eq!(stereo_doc.graph.nodes[0].id, "styx.source");
        assert_eq!(stereo_doc.graph.nodes[1].id, "styx.source");
        assert_eq!(
            stereo_doc.graph.nodes[1].consts.get("socket"),
            Some(&Lit::Str("orion://raze-2/cam0".to_owned()))
        );
        assert_eq!(
            stereo_doc.graph.nodes[3].consts.get("algorithm"),
            Some(&Lit::Str("bm".to_owned()))
        );

        // Unified `depth-live` preset with 1 SBS stereo camera (`depth_mode: "stereo_sbs"`).
        let mut sbs_settings = crate::pipeline_store::Settings::default();
        sbs_settings.take(&json!({
            "depth_mode": "stereo_sbs",
            "socket": "/run/styx/cameras/usb_sbs.sock",
            "stereo_algorithm": "sgbm",
        }));
        let made_sbs = bridge
            .make_opt(None, &inner, DEPTH_GRAPH_NAME, &sbs_settings, true)
            .expect("sbs stereo");
        let sbs_doc = GraphDoc::parse(&made_sbs.json).expect("valid sbs doc");
        assert_eq!(sbs_doc.graph.nodes[0].id, "styx.source");
        assert_eq!(sbs_doc.graph.nodes[1].id, "eidos:stereo.split_sbs");

        // ML mono depth model auto-detection.
        let depth_model = dir.join("midas_v21_depth.tflite");
        fs::write(&depth_model, b"fake").unwrap();
        let resolved = resolve_mono_depth_model(&dir, None, "auto").expect("depth model");
        assert!(resolved.ends_with("midas_v21_depth.tflite"));
        let ml_depth_json = build_ml_mono_depth_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            &resolved,
            default_camera_lit("/run/styx/cameras/cam0.isp1.sock"),
            "auto",
        )
        .expect("ml mono depth graph");
        assert_eq!(depth_source(&ml_depth_json), Some("ml"));

        assert!(is_replay_socket("/run/styx/cameras/replay-room.sock"));
        assert!(!is_replay_socket("/run/styx/cameras/cam0.isp1.sock"));

        drop(inner);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tag_map_supports_ftc_presets_and_multi_map_save_switch_delete() {
        let dir = std::env::temp_dir().join(format!("helios-tag-maps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bridge = PipelineBridge::at(
            dir.join("missing.sock"),
            dir.join("calibrations"),
            &dir.join("pipelines.json"),
        );
        let mut inner = bridge.inner.lock().unwrap();

        // FTC 2025-2026 DECODE & FTC 2026-2027 BIOBUZZ built-in presets
        let decode = bridge
            .cmd_tag_map(&mut inner, &json!({ "preset": "2025-2026-ftc-decode" }))
            .expect("ftc decode preset");
        assert_eq!(decode["id"], "2025-2026-ftc-decode");
        assert_eq!(decode["tag_count"], 5);
        assert_eq!(decode["field_length_m"], 3.637);
        assert_eq!(decode["field_width_m"], 3.637);

        let biobuzz = bridge
            .cmd_tag_map(&mut inner, &json!({ "preset": "2026-2027-ftc-biobuzz" }))
            .expect("ftc biobuzz preset");
        assert_eq!(biobuzz["id"], "2026-2027-ftc-biobuzz");
        assert_eq!(biobuzz["tag_count"], 0);
        assert_eq!(biobuzz["field_length_m"], 3.637);

        // Create & save a custom named map with custom field dimensions
        let created = bridge
            .cmd_tag_map(
                &mut inner,
                &json!({
                    "action": "save",
                    "name": "Lab Practice Wall",
                    "field_length_m": 6.5,
                    "field_width_m": 4.2,
                    "tag_size_m": 0.15,
                    "tags": [{ "id": 7, "x": 1.2, "y": 2.1, "z": 0.9, "yaw_deg": 180.0 }]
                }),
            )
            .expect("save custom map");
        assert_eq!(created["id"], "lab-practice-wall");
        assert_eq!(created["field_length_m"], 6.5);
        assert_eq!(created["field_width_m"], 4.2);
        assert_eq!(created["saved_maps"].as_array().unwrap().len(), 1);

        // Switch away to FRC and back to saved custom map by id
        let switched_frc = bridge
            .cmd_tag_map(&mut inner, &json!({ "preset": "2026-rebuilt-welded" }))
            .expect("switch to frc");
        assert_eq!(switched_frc["tag_size_m"], 0.1651);
        let reloaded = bridge
            .cmd_tag_map(&mut inner, &json!({ "preset": "lab-practice-wall" }))
            .expect("reload saved map");
        assert_eq!(reloaded["name"], "Lab Practice Wall");
        assert_eq!(reloaded["tag_count"], 1);
        assert_eq!(reloaded["field_length_m"], 6.5);

        // Delete saved map and confirm fallback to default
        let after_del = bridge
            .cmd_tag_map(
                &mut inner,
                &json!({ "action": "delete", "preset": "lab-practice-wall" }),
            )
            .expect("delete custom map");
        assert_eq!(after_del["id"], "2026-rebuilt-welded");
        assert_eq!(after_del["saved_maps"].as_array().unwrap().len(), 0);

        drop(inner);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unanchored_map_and_depth_stay_in_local_frame_and_encode_lossless_depth_grid() {
        let unanchored_map = normalize_map_payload(
            json!({
                "frame": 42,
                "tag_count": 0,
                "keyframe_count": 3,
                "points": [{ "x": 0.5, "y": 0.1, "z": 1.2 }],
                "pose": { "translation": { "x": 0.1, "y": 0.0, "z": 0.0 }, "rotation": { "w": 1.0, "x": 0.0, "y": 0.0, "z": 0.0 } }
            }),
            "cam0.isp1",
        );
        assert_eq!(unanchored_map["frame"], "robot");
        assert_eq!(unanchored_map["anchored"], false);
        assert_eq!(unanchored_map["pose"]["valid"], false);

        let anchored_map = normalize_map_payload(
            json!({
                "frame": 43,
                "tag_count": 2,
                "keyframe_count": 3,
                "points": [{ "x": 4.2, "y": 3.1, "z": 1.0 }],
                "pose": { "translation": { "x": 4.0, "y": 3.0, "z": 0.0 }, "rotation": { "w": 1.0, "x": 0.0, "y": 0.0, "z": 0.0 } }
            }),
            "cam0.isp1",
        );
        assert_eq!(anchored_map["frame"], "field");
        assert_eq!(anchored_map["anchored"], true);
        assert_eq!(anchored_map["pose"]["valid"], true);

        let active = ActivePipeline {
            graph: "depth-live".into(),
            made_as: "depth-live".into(),
            run_id: 3,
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
            intrinsics: Some("default"),
            depth_source: Some("mapping"),
            depth_status: Some("Mono Plane-Sweep".into()),
            upstream_pipeline: None,
            orion_node_topics: BTreeMap::new(),
        };
        let grid = normalize_dense_depth_grid(
            json!({ "width": 2, "height": 2, "depth_mm": [0, 1000, 2500, 1500] }),
            "cam0.isp1",
            &active,
        );
        assert_eq!(grid["frame"], "optical");
        assert_eq!(grid["world_frame"], false);
        assert_eq!(grid["grid_w"], 2);
        assert_eq!(grid["grid_h"], 2);
        assert_eq!(grid["point_count"], 3);
        assert_eq!(grid["min_m"], 1.0);
        assert_eq!(grid["max_m"], 2.5);
        assert!(grid["grid_b64"].as_str().unwrap().len() >= 8);

        // All-zero depth grid must omit grid_b64 (avoid shipping 42 KB of zeros when stationary)
        let empty_grid = normalize_dense_depth_grid(
            json!({ "width": 2, "height": 2, "depth_mm": [0, 0, 0, 0] }),
            "cam0.isp1",
            &active,
        );
        assert_eq!(empty_grid["point_count"], 0);
        assert!(empty_grid.get("grid_b64").is_none());

        // `give` must preserve cached `map` across depth-only ticks and vice-versa.
        let dir = std::env::temp_dir().join(format!("helios-give-preserve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bridge = PipelineBridge::at(
            dir.join("missing.sock"),
            dir.join("calibrations"),
            &dir.join("pipelines.json"),
        );
        bridge.give(
            json!({ "run_id": 1, "map": { "point_count": 42, "points": [[1.0, 2.0, 3.0]] }, "depth": null }),
            true,
        );
        bridge.give(
            json!({ "run_id": 1, "map": null, "depth": { "point_count": 15, "frame": "optical" } }),
            true,
        );
        let snap = bridge
            .latest
            .lock()
            .unwrap()
            .clone()
            .expect("cached latest");
        assert_eq!(snap["map"]["point_count"], 42);
        assert_eq!(snap["depth"]["point_count"], 15);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merged_result_keeps_map_vo_pose_when_heavy_map_blob_is_omitted() {
        let run = ActivePipeline {
            graph: "features-live".into(),
            made_as: "features-live".into(),
            run_id: 7,
            since: Instant::now(),
            family: "apriltag_36h11".into(),
            tracked: false,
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
            depth_status: None,
            upstream_pipeline: None,
            orion_node_topics: BTreeMap::new(),
        };
        let vo_pose = json!({
            "x": 1.25,
            "y": -0.5,
            "z": 0.22,
            "yaw_deg": 45.0,
            "source": "mapping_vo",
        });
        let merged = merged_result_json(
            &run,
            std::slice::from_ref(&run),
            &json!({}),
            None,
            None,
            Some(&vo_pose),
            None, // heavy map blob omitted on non-dirty tick
            None,
            None,
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            1234,
        );
        assert!(merged["map"].is_null());
        assert_eq!(merged["robot_pose"]["x"], 1.25);
        assert_eq!(merged["robot_pose"]["source"], "mapping_vo");
    }

    #[test]
    fn detections_action_budget_keeps_metadata_and_fits_under_orion_limit() {
        let mut big = json!({
            "active": true,
            "robot_pose": { "x": 1.0, "y": 2.0, "yaw_deg": 30.0 },
            "detections": [{ "id": 7 }],
            "features": { "tracks": vec![json!({"id": 1, "x": 100.123456, "y": 200.654321, "status": {"variant": "tracked"}}); 250] },
            "depth": {
                "point_count": 16000,
                "grid_w": 160,
                "grid_h": 100,
                "grid_b64": "A".repeat(44_000),
            },
            "map": {
                "point_count": 3000,
                "revision": 42,
                "points": vec![[1.0, 2.0, 3.0]; 1500],
            },
            "runs": [{ "graph": "depth-live", "rate_hz": 36.9 }],
        });
        assert!(serde_json::to_vec(&big).unwrap().len() > DETECTIONS_ACTION_MAX_BYTES);
        fit_detections_action_budget(&mut big, DETECTIONS_ACTION_MAX_BYTES);
        let final_len = serde_json::to_vec(&big).unwrap().len();
        assert!(
            final_len <= DETECTIONS_ACTION_MAX_BYTES,
            "expected <= {DETECTIONS_ACTION_MAX_BYTES}, got {final_len}"
        );
        assert_eq!(big["robot_pose"]["x"], 1.0);
        assert_eq!(big["detections"][0]["id"], 7);
        assert_eq!(big["depth"]["point_count"], 16000);
        assert_eq!(big["map"]["point_count"], 3000);
        assert_eq!(big["runs"][0]["graph"], "depth-live");
    }

    #[test]
    fn pipeline_trigger_validates_topic_and_clears_cached_map_on_reset() {
        let dir = std::env::temp_dir().join(format!("helios-trigger-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bridge = PipelineBridge::at(
            dir.join("missing.sock"),
            dir.join("calibrations"),
            &dir.join("pipelines.json"),
        );
        assert!(
            bridge
                .handle_call("board.pipeline.trigger", &json!({ "topic": "" }))
                .is_err()
        );
        bridge.give(json!({ "run_id": 1, "map": { "point_count": 50 } }), true);
        let ans = bridge
            .handle_call(
                "board.pipeline.trigger",
                &json!({ "topic": "trigger.mapping.reset", "value": true }),
            )
            .unwrap();
        assert_eq!(ans["ok"], true);
        assert_eq!(ans["topic"], "trigger.mapping.reset");
        let snap = bridge.latest.lock().unwrap().clone().unwrap();
        assert!(snap["map"].is_null());
        let _ = fs::remove_dir_all(&dir);
    }
}
