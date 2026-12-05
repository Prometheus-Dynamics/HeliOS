//! Live `daedalusd` pipeline runtime bridge for `helios-api`.
//!
//! Connects lazily to `/run/daedalusd/daedalusd.sock` (when present, e.g. on `helios-raze`),
//! deploys & manages real `styx.source -> eidos:detectors.apriltag_pose` vision graphs with
//! continuous zero-pacing `auto_step = true`, exposes live per-node timing heatmaps + edge
//! transfer/conversion metadata (`plan_explain`), and peeks structured AprilTag detections &
//! 6-DOF poses non-destructively for Atlas Pipelines, Camera overlay, and 3D Localization.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use daedalus_client::protocol::{
    InspectTarget, Inspection, RunId, Severity, StartConfig, StopMode, TelemetryLevel,
};
use daedalus_client::{Client, Endpoint, Options, json as djson};
use daedalus_graph::{
    EdgeDoc, EdgePolicyDoc, GraphBody, GraphDoc, Lit, LitField, NodeDoc, NodeKindDoc, PortRefDoc,
};
use serde_json::{Value, json};

pub(crate) const STYX_CAMERA_DIR: &str = "/run/styx/cameras";
const DEFAULT_GRAPH_NAME: &str = "apriltag-live";

#[derive(Clone, Debug)]
struct ActivePipeline {
    graph: String,
    run_id: RunId,
    family: String,
    tracked: bool,
    pyramid_level: u8,
    tag_size_m: f64,
    socket: String,
}

#[derive(Default)]
struct Inner {
    client: Option<Client>,
    last_connect_attempt: Option<Instant>,
    active: Option<ActivePipeline>,
    auto_booted: bool,
}

pub struct PipelineBridge {
    sock_path: PathBuf,
    /// The saved calibrations' root: the tag graph takes its camera's newest.
    calibrations: PathBuf,
    inner: Mutex<Inner>,
    cached_live: Mutex<Option<Value>>,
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
            cached_live: Mutex::new(None),
        })
    }

    fn run_poller(&self, shutdown: Arc<AtomicBool>) {
        while !shutdown.load(Ordering::Relaxed) {
            if !self.sock_path.exists() {
                thread::sleep(Duration::from_secs(2));
                continue;
            }
            let snap = self.poll_live_tags();
            let active = snap.is_some();
            if let Ok(mut slot) = self.cached_live.lock() {
                *slot = snap;
            }
            thread::sleep(if active {
                Duration::from_millis(33)
            } else {
                Duration::from_secs(2)
            });
        }
    }

    /// Non-blocking latest cached AprilTag detections & poses for `board_fast:<id>`.
    pub fn cached_live(&self) -> Option<Value> {
        self.cached_live.try_lock().ok().and_then(|g| g.clone())
    }

    /// Returns latest live AprilTag detections & 6-DOF poses if a `daedalusd` pipeline is active
    /// (and lazily auto-starts the default AprilTag pipeline once when `daedalusd` + Styx are up).
    pub fn poll_live_tags(&self) -> Option<Value> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.auto_booted && self.ensure_default_running(&mut guard).is_ok() {
            guard.auto_booted = true;
        }
        let active = guard.active.clone()?;
        let client = guard.client.as_ref()?;
        let payload = peek_apriltag_json(client, active.run_id).ok()?;
        Some(json!({
            "active": true,
            "graph": active.graph,
            "run_id": active.run_id,
            "family": active.family,
            "tracked": active.tracked,
            "tag_size_m": active.tag_size_m,
            "socket": active.socket,
            "frame_width": payload.get("frame_width").cloned().unwrap_or(Value::Null),
            "frame_height": payload.get("frame_height").cloned().unwrap_or(Value::Null),
            "detections": payload.get("detections").cloned().unwrap_or_else(|| json!([])),
            "poses": payload.get("poses").cloned().unwrap_or_else(|| json!([])),
        }))
    }

    pub fn handle_call(&self, name: &str, args: &Value) -> Result<Value, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match name {
            "board.pipeline.list" => self.cmd_list(&mut guard),
            "board.pipeline.catalog" => self.cmd_catalog(&mut guard, args),
            "board.pipeline.activate" => self.cmd_activate(&mut guard, args),
            "board.pipeline.stop" => self.cmd_stop(&mut guard),
            "board.pipeline.deploy" => self.cmd_deploy(&mut guard, args),
            "board.pipeline.patch" => self.cmd_patch(&mut guard, args),
            "board.pipeline.rename" => self.cmd_rename(&mut guard, args),
            "board.pipeline.delete" => self.cmd_delete(&mut guard, args),
            "board.pipeline.heatmap" => self.cmd_heatmap(&mut guard),
            "board.pipeline.detections" => self.cmd_detections(&mut guard),
            _ => Err(format!("unknown pipeline call `{name}`")),
        }
    }

    fn ensure_client<'a>(&self, inner: &'a mut Inner) -> Result<&'a Client, String> {
        if inner.client.is_some() {
            return inner.client.as_ref().ok_or_else(|| "disconnected".into());
        }
        if !self.sock_path.exists() {
            return Err(format!(
                "daedalusd socket {} is not present on this device",
                self.sock_path.display()
            ));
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
        let client = Client::connect(Endpoint::Unix(self.sock_path.clone()), opts)
            .map_err(|e| format!("cannot connect to daedalusd: {e}"))?;
        inner.client = Some(client);
        inner.client.as_ref().ok_or_else(|| "disconnected".into())
    }

    fn ensure_default_running(&self, inner: &mut Inner) -> Result<(), String> {
        if inner.active.is_some() {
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
    ) -> Result<ActivePipeline, String> {
        let canonical_family = normalize_family(family);
        let graph_json = build_apriltag_graph_json(
            socket,
            &canonical_family,
            tracked,
            pyramid_level,
            tag_size_m,
            camera_lit(&self.calibrations, socket),
            crate::calibration::mount(&self.calibrations, &crate::calibration::stream_of(socket))
                .and_then(|transform| crate::calibration::extrinsics_lit(&transform)),
        )?;

        if let Some(prev) = inner.active.take()
            && let Some(c) = inner.client.as_ref()
        {
            let _ = c.stop(prev.run_id, StopMode::Immediate);
        }

        let client = self.ensure_client(inner)?;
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
        let run_id = client
            .start(graph_name, cfg)
            .map_err(|e| format!("daedalusd start failed: {e}"))?;

        let active = ActivePipeline {
            graph: graph_name.to_owned(),
            run_id,
            family: canonical_family,
            tracked,
            pyramid_level,
            tag_size_m,
            socket: socket.to_owned(),
        };
        inner.active = Some(active.clone());
        Ok(active)
    }

    /// After a calibration or the mount of `stream` is stored: runs the tag graph again when it
    /// reads that stream, so it takes them (its camera, its extrinsics). Says which it did.
    pub fn reload_for_stream(&self, stream: &str) -> &'static str {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.active.clone() else {
            return "not running";
        };
        if crate::calibration::stream_of(&active.socket) != stream {
            return "running on another camera";
        }
        match self.deploy_and_start_apriltag(
            &mut guard,
            &active.graph,
            &active.family,
            active.tracked,
            active.pyramid_level,
            active.tag_size_m,
            &active.socket,
        ) {
            Ok(_) => "reloaded with it",
            Err(_) => "not reloaded",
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
                    "camera_socket": discover_styx_socket(),
                }));
            }
        };
        let host_json = match client.inspect(InspectTarget::Host) {
            Ok(insp) => djson::inspection(&insp),
            Err(e) => return Err(format!("daedalusd inspect host failed: {e}")),
        };
        let active_val = inner.active.as_ref().map(|a| {
            json!({
                "graph": a.graph,
                "run_id": a.run_id,
                "family": a.family,
                "tracked": a.tracked,
                "pyramid_level": a.pyramid_level,
                "tag_size_m": a.tag_size_m,
                "socket": a.socket,
            })
        });
        // The host's stored graphs, its runs and its plugins, each as board.toml has it.
        let part = |key: &str| host_json.get(key).cloned().unwrap_or_else(|| json!([]));
        Ok(json!({
            "available": true,
            "graphs": part("graphs"),
            "runs": part("runs"),
            "plugins": part("plugins"),
            "active": active_val,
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
        let socket = args
            .get("socket")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(discover_styx_socket)
            .ok_or_else(|| "no live Styx camera socket found under /run/styx/cameras".to_owned())?;

        let active = self.deploy_and_start_apriltag(
            inner,
            name,
            family,
            tracked,
            pyramid_level,
            tag_size_m,
            &socket,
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
        }))
    }

    fn cmd_stop(&self, inner: &mut Inner) -> Result<Value, String> {
        if let Some(prev) = inner.active.take()
            && let Some(client) = inner.client.as_ref()
        {
            let _ = client.stop(prev.run_id, StopMode::Immediate);
            return Ok(json!({ "ok": true, "stopped": prev.graph, "run_id": prev.run_id }));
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
            let prev_active = if activate { inner.active.take() } else { None };
            let client = self.ensure_client(inner)?;
            let diags = client
                .put_graph(name, raw_json)
                .map_err(|e| format!("put_graph failed: {e}"))?;
            let diag_json = djson::diagnostics(&diags);
            if diags.iter().any(|d| d.severity == Severity::Error) {
                if let Some(prev) = prev_active {
                    inner.active = Some(prev);
                }
                return Ok(json!({ "ok": false, "diagnostics": diag_json }));
            }
            if activate {
                if let Some(prev) = prev_active {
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
                let run_id = client
                    .start(name, cfg)
                    .map_err(|e| format!("start failed: {e}"))?;
                inner.active = Some(ActivePipeline {
                    graph: name.to_owned(),
                    run_id,
                    family: "apriltag_36h11".to_owned(),
                    tracked: true,
                    pyramid_level: 1,
                    tag_size_m: 0.1651,
                    socket: discover_styx_socket().unwrap_or_default(),
                });
                return Ok(json!({ "ok": true, "graph": name, "run_id": run_id }));
            }
            return Ok(json!({ "ok": true, "graph": name }));
        }
        self.cmd_activate(inner, args)
    }

    fn cmd_patch(&self, inner: &mut Inner, args: &Value) -> Result<Value, String> {
        let cur = inner.active.clone();
        let name = args
            .get("name")
            .and_then(Value::as_str)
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
        let socket = cur
            .as_ref()
            .map(|a| a.socket.clone())
            .filter(|s| !s.is_empty())
            .or_else(discover_styx_socket)
            .ok_or_else(|| "no Styx camera socket found".to_owned())?;

        let active = self.deploy_and_start_apriltag(
            inner,
            &name,
            &family,
            tracked,
            pyramid_level,
            tag_size_m,
            &socket,
        )?;
        Ok(json!({
            "ok": true,
            "graph": active.graph,
            "run_id": active.run_id,
            "family": active.family,
            "tracked": active.tracked,
            "pyramid_level": active.pyramid_level,
            "tag_size_m": active.tag_size_m,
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
        if let Some(active) = inner.active.as_mut()
            && active.graph == from
        {
            active.graph = to.to_owned();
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

    fn cmd_heatmap(&self, inner: &mut Inner) -> Result<Value, String> {
        if !inner.auto_booted && self.ensure_default_running(inner).is_ok() {
            inner.auto_booted = true;
        }
        let Some(active) = inner.active.clone() else {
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

    fn cmd_detections(&self, inner: &mut Inner) -> Result<Value, String> {
        if !inner.auto_booted && self.ensure_default_running(inner).is_ok() {
            inner.auto_booted = true;
        }
        let Some(active) = inner.active.clone() else {
            return Ok(json!({ "active": false, "detections": [], "poses": [] }));
        };
        let client = self.ensure_client(inner)?;
        let payload = peek_apriltag_json(client, active.run_id)?;
        Ok(json!({
            "active": true,
            "graph": active.graph,
            "run_id": active.run_id,
            "family": active.family,
            "tracked": active.tracked,
            "frame_width": payload.get("frame_width").cloned().unwrap_or(Value::Null),
            "frame_height": payload.get("frame_height").cloned().unwrap_or(Value::Null),
            "detections": payload.get("detections").cloned().unwrap_or_else(|| json!([])),
            "poses": payload.get("poses").cloned().unwrap_or_else(|| json!([])),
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

fn peek_apriltag_json(client: &Client, run_id: RunId) -> Result<Value, String> {
    let raw = client
        .peek(run_id, "apriltag_json")
        .map_err(|e| format!("peek apriltag_json failed: {e}"))?;
    let wrapped = djson::typed(&raw);
    let Some(text) = wrapped
        .get("value")
        .and_then(|v| v.get("value"))
        .and_then(Value::as_str)
    else {
        return Ok(json!({ "detections": [], "poses": [] }));
    };
    serde_json::from_str::<Value>(text).map_err(|e| format!("invalid apriltag_json payload: {e}"))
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

fn default_camera_lit(socket: &str) -> Lit {
    // Nominal Raze OV9782 intrinsics (width=0, height=0 accepts any resolution);
    // scaled for 640x400 (isp1) vs 1280x800 (isp0) so 6-DOF poses work immediately
    // out of the box before a per-unit calibration is uploaded.
    let (fx, fy, cx, cy) = if socket.ends_with(".isp1.sock") {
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

pub fn build_apriltag_graph_json(
    socket: &str,
    family: &str,
    tracked: bool,
    pyramid_level: u8,
    tag_size_m: f64,
    camera: Lit,
    extrinsics: Option<Lit>,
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
    detector.consts.insert("camera".to_owned(), camera);
    // Where the camera sits on the robot (camera.mount.set): the pose gains the robot's frame.
    if let Some(extrinsics) = extrinsics {
        detector.consts.insert("extrinsics".to_owned(), extrinsics);
    }

    let mut exporter = NodeDoc::new("eidos:export.apriltag_json");
    exporter.label = Some("AprilTag JSON".to_owned());

    let edges = vec![
        EdgeDoc {
            from: PortRefDoc {
                node: 1,
                port: "frame".to_owned(),
            },
            to: PortRefDoc {
                node: 2,
                port: "frame".to_owned(),
            },
            policy: EdgePolicyDoc::LatestOnly,
        },
        EdgeDoc {
            from: PortRefDoc {
                node: 2,
                port: "detections".to_owned(),
            },
            to: PortRefDoc {
                node: 3,
                port: "detections".to_owned(),
            },
            policy: EdgePolicyDoc::LatestOnly,
        },
        EdgeDoc {
            from: PortRefDoc {
                node: 2,
                port: "poses".to_owned(),
            },
            to: PortRefDoc {
                node: 3,
                port: "poses".to_owned(),
            },
            policy: EdgePolicyDoc::LatestOnly,
        },
        EdgeDoc {
            from: PortRefDoc {
                node: 3,
                port: "json".to_owned(),
            },
            to: PortRefDoc {
                node: 0,
                port: "apriltag_json".to_owned(),
            },
            policy: EdgePolicyDoc::LatestOnly,
        },
    ];

    let body = GraphBody {
        nodes: vec![host, source, detector, exporter],
        edges,
        groups: Vec::new(),
    };
    GraphDoc::new(body)
        .to_json()
        .map_err(|e| format!("failed to serialize apriltag graph: {e}"))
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
        assert_eq!(parsed.graph.nodes.len(), 4);
        assert_eq!(parsed.graph.edges.len(), 4);
        assert_eq!(parsed.graph.nodes[1].id, "styx.source");
        assert_eq!(parsed.graph.nodes[2].id, "eidos:detectors.apriltag_pose");
        assert_eq!(parsed.graph.nodes[3].id, "eidos:export.apriltag_json");
    }

    #[test]
    fn normalizes_short_tag_family_names() {
        assert_eq!(normalize_family("tag36h11"), "apriltag_36h11");
        assert_eq!(normalize_family("16h5"), "apriltag_16h5");
        assert_eq!(normalize_family("aruco4x4"), "aruco_4x4_50");
    }
}
