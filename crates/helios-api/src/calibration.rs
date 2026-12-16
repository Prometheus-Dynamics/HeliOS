//! Camera calibration through `daedalusd`: the `calibration.*` calls.
//!
//! A session is one run of the calibration graph, `styx.source -> eidos:calibration.camera`
//! (Eidos's `calibration_graph`, with the camera's frames coming from the graph's own Styx
//! source instead of the host). The commands are host inputs: `solve`, `capture` and `reset` are
//! held counters (a new value is a command, read on the next frame), and `drop_views` the ids to
//! drop, a consume input: a held input wakes nothing, so a held `drop_views` reached the node only
//! once (Eidos `docs/calibration-session.md`). The node
//! says what each frame gave as `frame_json` and what a solve gave as `result_json`; helios-api
//! peeks both. One session runs at a time, on its own connection to daedalusd, so a solve that
//! takes a while never holds up the live tag graph.
//!
//! Every frame's message and every solve's result also go out on the `calibration` topic
//! (Orion `<resource>.calibration`), from a daedalusd watch of the session run's outputs: each
//! one as the graph gives it, woken as it comes. While it watches, the session keeps the preview
//! image of each kept view's frame, paired with it by `timestamp_ns` (the capture time both
//! carry), for `calibration.view`, which feeds the node's `view_id` input (a consume input, like
//! `drop_views`) and answers its `view_json` with that image.
//!
//! A saved calibration is the `eidos:camera_calibration` JSON of the solve, one file per camera
//! stream and resolution: `/data/calibrations/<stream>/<width>x<height>.json`
//! (`HELIOS_CALIBRATIONS` names another root), where `<stream>` is the Styx socket's name
//! without `.sock` (`cam0.isp1`). The tag graph takes the newest one of its stream as its
//! `camera` (pipeline_bridge).

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::env;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use daedalus_client::protocol::{
    ErrorCode, EventBody, EventKinds, RunId, Severity, StartConfig, StopMode, TypedValue,
    WatchTarget,
};
use daedalus_client::{
    Client, ClientError, Endpoint, Options, Watch, WatchPoll, WireType, WireValue,
};
use daedalus_graph::{
    EdgeDoc, EdgePolicyDoc, GraphBody, GraphDoc, HostInputPolicy, Lit, LitField, NodeDoc,
    NodeKindDoc, PortRefDoc,
};
use daedalus_types::Scalar;
use serde_json::{Map, Value, json};

use crate::describe::base64_encode;
use crate::orion_bridge::RawCameraFrame;

/// Where saved calibrations are kept unless `HELIOS_CALIBRATIONS` says otherwise.
pub const DEFAULT_DIR: &str = "/data/calibrations";
/// The file a camera's mount is kept in, beside its calibrations (`<root>/<stream>/mount.json`).
const MOUNT_FILE: &str = "mount.json";
/// The calibration graph's name in daedalusd.
const GRAPH_NAME: &str = "calibration";
/// How long a capture waits for the frame that answers it.
const CAPTURE_WAIT: Duration = Duration::from_secs(3);
/// How long one call to daedalusd may take before the answer says it did not.
const CALL_WAIT: Duration = Duration::from_secs(5);
/// How long a solve is waited for before the call says it is still running.
const SOLVE_WAIT: Duration = Duration::from_secs(30);
/// How long the session watcher waits for an output before it looks again whether its run is
/// still the session's.
const WATCH_WAIT: Duration = Duration::from_millis(500);
/// How long a kept view's image is waited for while the preview has not yet published its frame
/// (it encodes on its own thread, so it may come after the frame's message).
const PREVIEW_CATCH_UP: Duration = Duration::from_millis(500);

/// Where each frame's message and solve's result go: the `calibration` topic.
pub type Sink = Box<dyn Fn(&Value) + Send + Sync>;
/// Where a kept view's image comes from: the preview of the stream (`cam0.isp1`) at a capture
/// time, the exact frame or the nearest one the preview holds.
pub type PreviewSource =
    Arc<dyn Fn(&str, u64) -> Result<Option<RawCameraFrame>, String> + Send + Sync>;

/// A kept view's preview image.
#[derive(Clone)]
struct ViewImage {
    mime: &'static str,
    bytes: Arc<[u8]>,
    timestamp_ns: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
}

/// What the session's watcher gives its updates to and takes images from.
#[derive(Default)]
struct Hooks {
    sink: Mutex<Option<Sink>>,
    preview: Mutex<Option<PreviewSource>>,
    leds: Mutex<Option<Arc<crate::led::Leds>>>,
}

/// The saved calibrations' root.
pub fn dir() -> PathBuf {
    env::var_os("HELIOS_CALIBRATIONS")
        .filter(|p| !p.is_empty())
        .map_or_else(|| PathBuf::from(DEFAULT_DIR), PathBuf::from)
}

struct Session {
    id: String,
    run_id: RunId,
    /// The camera stream (`cam0.isp1`) and its socket.
    stream: String,
    socket: String,
    capture: String,
    solve_count: u64,
    capture_count: u64,
    /// Each kept view's preview image, by view id: `None` while it is fetched, or when the
    /// preview had none. Views dropped from `kept` lose theirs.
    images: BTreeMap<u64, Option<ViewImage>>,
}

/// The two connections to daedalusd. daedalusd answers one connection's requests in order, and a
/// feed waits for the run between two ticks, so a feed may wait long. Feeds go on `commands`;
/// `control` carries only what never waits on the run (peeks, start, stop), so a stuck feed holds
/// up no other call.
#[derive(Default)]
struct Inner {
    control: Option<Arc<Client>>,
    commands: Option<Arc<Client>>,
    session: Option<Session>,
}

pub struct CalibrationBridge {
    sock_path: PathBuf,
    styx_dir: PathBuf,
    /// The saved calibrations' root ([`dir`] on a board).
    root: PathBuf,
    /// Only the session's state and the connections, each taken out and let go at once: no call to
    /// daedalusd is made while it is held, so no call waits on another.
    inner: Arc<Mutex<Inner>>,
    hooks: Arc<Hooks>,
    /// The board's nominal lenses ([`LENSES`]): what `calibration.get` answers, marked nominal, for a camera with no
    /// saved calibration. Null when the board names none.
    lenses: Value,
}

/// The board's nominal lenses, from its description (devices/): `{"cameras": [{camera, width, height, calibration,
/// nominal_from}]}`, `camera` a Styx camera id and `calibration` an eidos:camera_calibration. Only
/// `calibration.get` answers them, as nominal: no graph solves with one.
pub const LENSES: &str = "/etc/helios/lenses.json";

/// What `calibration.save` did, for the tag graph to take it up.
pub struct Saved {
    pub stream: String,
    pub answer: Value,
}

/// Which connection a call goes on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    Control,
    Commands,
}

impl CalibrationBridge {
    pub fn new(sock_path: PathBuf, styx_dir: PathBuf, root: PathBuf) -> Self {
        Self {
            sock_path,
            styx_dir,
            root,
            inner: Arc::default(),
            hooks: Arc::default(),
            lenses: fs::read(LENSES)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or(Value::Null),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        lock(&self.inner)
    }

    /// Gives every frame's message and solve's result to `sink` (the `calibration` topic).
    pub fn set_sink(&self, sink: Sink) {
        *lock(&self.hooks.sink) = Some(sink);
    }

    /// Takes kept views' images from `preview`.
    pub fn set_preview_source(&self, preview: PreviewSource) {
        *lock(&self.hooks.preview) = Some(preview);
    }

    /// Drives the LED ring's `calibrating` / `capture_ok` cues while a calibration session runs.
    pub(crate) fn set_leds(&self, leds: Arc<crate::led::Leds>) {
        *lock(&self.hooks.leds) = Some(leds);
    }

    /// Every `calibration.*` call but `calibration.save`, which [`Self::save`] answers.
    pub fn handle_call(&self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "calibration.start" => self.start(args),
            "calibration.frames" => self.frames(args),
            "calibration.capture" => self.capture(args),
            "calibration.drop_views" => self.drop_views(args),
            "calibration.view" => self.view(args),
            "calibration.reset" => self.reset(args),
            "calibration.solve" => self.solve(args),
            "calibration.get" => get(&self.root, &self.styx_dir, &self.lenses, args),
            "camera.mount.get" => self.mount_get(args),
            "calibration.stop" => self.stop(args),
            _ => Err(format!("`{name}` is not on this board")),
        }
    }

    /// The connection `line`, made when there is none.
    fn client(&self, line: Line) -> Result<Arc<Client>, String> {
        if let Some(client) = slot(&mut self.lock(), line) {
            return Ok(Arc::clone(client));
        }
        if !self.sock_path.exists() {
            return Err(format!(
                "calibration needs daedalusd, and {} is not on this board",
                self.sock_path.display()
            ));
        }
        let opts = Options {
            reconnect: true,
            ..Options::default()
        };
        let client = Client::connect(Endpoint::Unix(self.sock_path.clone()), opts)
            .map_err(|e| format!("cannot connect to daedalusd: {e}"))?;
        let mut inner = self.lock();
        Ok(Arc::clone(
            slot(&mut inner, line).get_or_insert(Arc::new(client)),
        ))
    }

    /// `call` on the connection `line`, answered within [`CALL_WAIT`]. A call that is not is left
    /// to finish on its own, and its connection is let go, since what follows it there waits too.
    fn call<T: Send + 'static>(
        &self,
        line: Line,
        what: &str,
        call: impl FnOnce(&Client) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let client = self.client(line)?;
        let (tx, rx) = mpsc::channel();
        let calling = Arc::clone(&client);
        thread::Builder::new()
            .name("calibration-call".into())
            .spawn(move || {
                let _ = tx.send(call(&calling));
            })
            .map_err(|e| format!("{what}: {e}"))?;
        match rx.recv_timeout(CALL_WAIT) {
            Ok(answer) => answer,
            Err(_) => {
                let mut inner = self.lock();
                let held = slot(&mut inner, line);
                if held.as_ref().is_some_and(|held| Arc::ptr_eq(held, &client)) {
                    *held = None;
                }
                Err(format!(
                    "daedalusd did not take {what} within {} s; the calibration graph may be too busy to take commands",
                    CALL_WAIT.as_secs()
                ))
            }
        }
    }

    /// A counter command (`solve`, `capture`), on the commands connection.
    fn feed_counter(&self, run_id: RunId, port: &'static str, count: u64) -> Result<(), String> {
        self.call(Line::Commands, &format!("`{port}`"), move |client| {
            client
                .feed(
                    run_id,
                    port,
                    TypedValue::new(WireType::Scalar(Scalar::U64), WireValue::U64(count)),
                )
                .map(|_| ())
                .map_err(|e| format!("`{port}` did not reach the calibration graph: {e}"))
        })
    }

    /// A text output's newest value. A peek reads what the run last gave and never waits on it.
    fn peek_text(&self, run_id: RunId, port: &str) -> Result<Option<String>, String> {
        peek_text(&*self.client(Line::Control)?, run_id, port)
    }

    fn peek_json(&self, run_id: RunId, port: &str) -> Result<Value, String> {
        Ok(self
            .peek_text(run_id, port)?
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null))
    }

    /// Stores and starts the calibration graph: its run's id.
    fn run_graph(&self, graph: String) -> Result<RunId, String> {
        self.call(Line::Control, "the calibration graph", move |client| {
            let diags = client
                .put_graph(GRAPH_NAME, &graph)
                .map_err(|e| format!("daedalusd did not take the calibration graph: {e}"))?;
            if let Some(err) = diags.iter().find(|d| d.severity == Severity::Error) {
                return Err(format!(
                    "the calibration graph was refused: {}",
                    err.message
                ));
            }
            client
                .start(
                    GRAPH_NAME,
                    StartConfig {
                        auto_step: true,
                        ..StartConfig::default()
                    },
                )
                .map_err(|e| format!("the calibration graph did not start: {e}"))
        })
    }

    /// Stops a run. One that is gone already is stopped.
    fn stop_run(&self, run_id: RunId) -> Result<(), String> {
        self.call(Line::Control, "the stop", move |client| {
            match client.stop(run_id, StopMode::Immediate) {
                Ok(_) => Ok(()),
                Err(ClientError::Service(e))
                    if matches!(e.code, ErrorCode::Stopped | ErrorCode::UnknownRun) =>
                {
                    Ok(())
                }
                Err(e) => Err(format!("the calibration graph did not stop: {e}")),
            }
        })
    }

    fn start(&self, args: &Value) -> Result<Value, String> {
        let camera = text(args, "camera");
        let socket = resolve_socket(&self.styx_dir, &camera)?;
        let stream = stream_of(&socket);
        let target = target_lit(args.get("target").unwrap_or(&Value::Null))?;
        let lens = choice(args, "lens", "auto", &["auto", "pinhole", "fisheye"])?;
        let capture = choice(args, "capture", "manual", &["manual", "auto"])?;
        if args.get("preview").and_then(Value::as_bool) == Some(true) {
            return Err(
                "this board does not stream the calibration preview frame yet; draw `boards` from calibration.frames"
                    .into(),
            );
        }
        let graph = build_calibration_graph_json(&socket, target, &lens, &capture)?;

        let previous = self.lock().session.take();
        if let Some(prev) = previous {
            let _ = self.stop_run(prev.run_id);
        }
        let run_id = self.run_graph(graph)?;
        let id = format!("cal-{run_id}");
        self.lock().session = Some(Session {
            id: id.clone(),
            run_id,
            stream: stream.clone(),
            socket: socket.clone(),
            capture: capture.clone(),
            solve_count: 0,
            capture_count: 0,
            images: BTreeMap::new(),
        });
        self.watch_session(id.clone(), run_id, stream.clone());
        if let Some(leds) = lock(&self.hooks.leds).as_ref() {
            leds.set_calibration_active(true);
        }
        // A calibration is for one frame size: the camera's, from its first frame.
        let first = self
            .next_frame(run_id, 0, CAPTURE_WAIT)
            .unwrap_or(Value::Null);
        Ok(json!({
            "session": id,
            "width": first["width"],
            "height": first["height"],
            "camera": stream,
            "socket": socket,
            "lens": lens,
            "capture": capture,
        }))
    }

    /// The newest frame's state (`eidos:calibration.camera`'s `frame_json`) and the last solve's
    /// result, if any. The UI asks again for the next.
    fn frames(&self, args: &Value) -> Result<Value, String> {
        let (id, run_id) = session_of(&self.lock(), args)?;
        let frame = self.peek_json(run_id, "frame_json")?;
        let result = self.peek_json(run_id, "result_json")?;
        Ok(json!({ "session": id, "frame": frame, "result": result }))
    }

    fn capture(&self, args: &Value) -> Result<Value, String> {
        let run_id = {
            let inner = self.lock();
            let (_, run_id) = session_of(&inner, args)?;
            if inner.session.as_ref().expect("checked").capture == "auto" {
                return Err("this session keeps views as they come (capture `auto`)".into());
            }
            run_id
        };
        // A capture keeps a view of the target, so with none in view there is nothing to keep.
        let now = self.peek_json(run_id, "frame_json")?;
        if now["detected"].as_bool() != Some(true) {
            return Err(no_target(&now));
        }
        let count = {
            let mut inner = self.lock();
            session_of(&inner, args)?;
            let session = inner.session.as_mut().expect("checked");
            session.capture_count += 1;
            session.capture_count
        };
        self.feed_counter(run_id, "capture", count)?;
        let fed = frame_time(&self.peek_json(run_id, "frame_json")?);
        // The answer is the message of a frame the capture reached, as the graph gives it:
        // `accepted` with its `view_id`, or the `reason` none was kept. The first frame after
        // the feed may be a tick's that read its inputs before it, so one that kept nothing is
        // followed by the next. A frame that could be kept and was not (`acceptable`, not `accepted`) is one the
        // capture has not reached, however many of those a busy board gives first.
        let until = Instant::now() + CAPTURE_WAIT;
        let mut at = fed;
        let mut seen = 0;
        let answer = loop {
            let frame = self.next_frame(run_id, at, CAPTURE_WAIT)?;
            if frame["accepted"].as_bool() == Some(true) {
                return Ok(frame);
            }
            if let Some(kept) = kept_since(&now, &frame) {
                return Ok(kept);
            }
            seen += 1;
            let unreached = frame["acceptable"].as_bool() == Some(true) && Instant::now() < until;
            if seen >= 2 && !unreached {
                break frame;
            }
            at = frame_time(&frame);
        };
        if answer["detected"].as_bool() != Some(true) {
            return Err(no_target(&answer));
        }
        Ok(answer)
    }

    /// The first frame after `after` (its `timestamp_ns`), asked for until `wait` has passed. Frames are read
    /// latest-only, so one in between can be missed.
    fn next_frame(&self, run_id: RunId, after: u64, wait: Duration) -> Result<Value, String> {
        let started = Instant::now();
        loop {
            let frame = self.peek_json(run_id, "frame_json")?;
            if frame_time(&frame) > after {
                return Ok(frame);
            }
            if started.elapsed() >= wait {
                return Err(format!(
                    "no frame came within {} s: is the camera running?",
                    wait.as_secs()
                ));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn drop_views(&self, args: &Value) -> Result<Value, String> {
        let ids: Vec<i64> = args
            .get("views")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        if ids.is_empty() {
            return Err("`views` names no view".into());
        }
        let (_, run_id) = session_of(&self.lock(), args)?;
        let value = TypedValue::new(
            WireType::Struct(vec![(
                "views".to_owned(),
                WireType::List(Box::new(WireType::Scalar(Scalar::Int))),
            )]),
            WireValue::Struct(vec![WireValue::List(
                ids.iter().map(|&id| WireValue::I64(id)).collect(),
            )]),
        );
        self.call(Line::Commands, "the views to drop", move |client| {
            client
                .feed(run_id, "drop_views", value)
                .map(|_| ())
                .map_err(|e| format!("the views were not dropped: {e}"))
        })?;
        Ok(json!({ "dropped": ids }))
    }

    /// Starts the session over: its run is stopped and the graph started again, so its kept views
    /// and solve are gone. Nothing is fed, so a reset is never held up by a command waiting on the
    /// run. The session keeps its name.
    fn reset(&self, args: &Value) -> Result<Value, String> {
        let (id, run_id) = session_of(&self.lock(), args)?;
        self.stop_run(run_id)?;
        let run = self.call(Line::Control, "the restart", move |client| {
            client
                .start(
                    GRAPH_NAME,
                    StartConfig {
                        auto_step: true,
                        ..StartConfig::default()
                    },
                )
                .map_err(|e| format!("the calibration graph did not start again: {e}"))
        })?;
        let mut inner = self.lock();
        match inner.session.as_mut() {
            Some(session) if session.id == id => {
                session.run_id = run;
                session.solve_count = 0;
                session.capture_count = 0;
                session.images.clear();
                let stream = session.stream.clone();
                drop(inner);
                self.watch_session(id, run, stream);
                Ok(Value::Null)
            }
            // Stopped or started over while this reset ran: the new run is not the session's.
            _ => {
                drop(inner);
                let _ = self.stop_run(run);
                Err(format!("`{id}` ended while it was being reset"))
            }
        }
    }

    /// Asks for a solve and gives its result (the report, and the calibration when it fitted).
    fn solve(&self, args: &Value) -> Result<Value, String> {
        let (run_id, count) = {
            let mut inner = self.lock();
            let (_, run_id) = session_of(&inner, args)?;
            let session = inner.session.as_mut().expect("checked");
            session.solve_count += 1;
            (run_id, session.solve_count)
        };
        let before = self.peek_text(run_id, "result_json")?;
        self.feed_counter(run_id, "solve", count)?;
        // The solve runs off the frame path: the frames say `solving` while it does, and the
        // result changes when it ends. A solve too short to be seen is over once frames go on
        // without it.
        let started = Instant::now();
        let mut seen_solving = false;
        let mut quiet_since: Option<Instant> = None;
        loop {
            let frame = self.peek_json(run_id, "frame_json")?;
            let result = self.peek_text(run_id, "result_json")?;
            let solving = frame["solving"].as_bool() == Some(true);
            seen_solving |= solving;
            if !solving {
                if result != before && result.is_some() {
                    return parse_result(result);
                }
                if seen_solving {
                    return parse_result(result);
                }
                let since = *quiet_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_secs(2) {
                    return parse_result(result);
                }
            }
            if started.elapsed() >= SOLVE_WAIT {
                return Err(format!(
                    "the solve has not ended after {} s; calibration.frames says `solving` until it does",
                    SOLVE_WAIT.as_secs()
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// `calibration.view`: one kept view's corners (`view_json`: as kept, and reprojected through
    /// the last solve that fitted it) with the preview image of its frame.
    fn view(&self, args: &Value) -> Result<Value, String> {
        let (id, run_id, stream) = {
            let inner = self.lock();
            let (id, run_id) = session_of(&inner, args)?;
            let stream = inner.session.as_ref().expect("checked").stream.clone();
            (id, run_id, stream)
        };
        let view_id = args
            .get("view_id")
            .and_then(Value::as_u64)
            .ok_or("`view_id` names no view")?;
        // A watch made before the feed sees the answer to it.
        let watch = self
            .client(Line::Control)?
            .watch(WatchTarget::Run(run_id), EventKinds::OUTPUT)
            .map_err(|e| format!("the calibration graph's outputs could not be watched: {e}"))?;
        let fed = self.call(Line::Commands, "`view_id`", move |client| {
            client
                .feed(
                    run_id,
                    "view_id",
                    TypedValue::new(WireType::Scalar(Scalar::U64), WireValue::U64(view_id)),
                )
                .map(|_| ())
                .map_err(|e| format!("`view_id` did not reach the calibration graph: {e}"))
        });
        let answer = fed.and_then(|()| view_answer(&watch, view_id));
        watch.close();
        let mut answer = answer?;
        if let Some(error) = answer["error"].as_str() {
            return Err(match error {
                "not_kept" => format!("no kept view has the id {view_id}"),
                other => format!("view {view_id}: {other}"),
            });
        }
        let image = answer["timestamp_ns"]
            .as_u64()
            .and_then(|at| self.view_image(&id, &stream, view_id, at));
        answer["session"] = Value::String(id);
        answer["image"] = image.map_or(Value::Null, |image| image_json(&image));
        Ok(answer)
    }

    /// The image of the kept view `view_id`, captured at `at`: the one the watcher kept, else one
    /// looked up now.
    fn view_image(&self, id: &str, stream: &str, view_id: u64, at: u64) -> Option<ViewImage> {
        let kept = self
            .lock()
            .session
            .as_ref()
            .filter(|session| session.id == id)
            .and_then(|session| session.images.get(&view_id).cloned().flatten());
        if kept.is_some() {
            return kept;
        }
        let image = fetch_image(&self.hooks, stream, at);
        if let Some(session) = self.lock().session.as_mut().filter(|s| s.id == id) {
            session.images.insert(view_id, image.clone());
        }
        image
    }

    /// Watches the session's run `run_id` on a connection of its own until the session ends or
    /// runs another: every frame's message and solve's result go to the sink, and each newly kept
    /// view's image is kept.
    fn watch_session(&self, id: String, run_id: RunId, stream: String) {
        let sock = self.sock_path.clone();
        let inner = Arc::clone(&self.inner);
        let hooks = Arc::clone(&self.hooks);
        let _ = thread::Builder::new()
            .name("calibration-watch".into())
            .spawn(move || {
                let Ok(client) = Client::connect(Endpoint::Unix(sock), Options::default()) else {
                    return;
                };
                let Ok(watch) = client.watch(WatchTarget::Run(run_id), EventKinds::OUTPUT) else {
                    return;
                };
                let ours = || {
                    lock(&inner)
                        .session
                        .as_ref()
                        .is_some_and(|s| s.id == id && s.run_id == run_id)
                };
                while ours() {
                    match watch.next_event_timeout(WATCH_WAIT) {
                        WatchPoll::Event(event) => {
                            let EventBody::Output(output) = event.body else {
                                continue;
                            };
                            let Some(json) = output
                                .value
                                .ok()
                                .and_then(|value| text_of(value.value))
                                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                            else {
                                continue;
                            };
                            if output.port == "frame_json" {
                                give(&hooks, &update(&id, &stream, Some(&json), None));
                                keep_images(&inner, &hooks, &id, &stream, &json);
                            } else if output.port == "result_json" {
                                give(&hooks, &update(&id, &stream, None, Some(&json)));
                            }
                        }
                        WatchPoll::Timeout => {}
                        WatchPoll::Ended => break,
                    }
                }
                watch.close();
            });
    }

    /// `calibration.save`: writes the last solve's calibration for its stream and resolution.
    pub fn save(&self, args: &Value) -> Result<Saved, String> {
        let (run_id, stream) = {
            let inner = self.lock();
            let (_, run_id) = session_of(&inner, args)?;
            (
                run_id,
                inner.session.as_ref().expect("checked").stream.clone(),
            )
        };
        let result = self.peek_json(run_id, "result_json")?;
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let path = save_result(&self.root, &stream, &result, force)?;
        Ok(Saved {
            answer: json!({ "camera": stream, "path": path.display().to_string() }),
            stream,
        })
    }

    /// `calibration.put`: checks an imported calibration of a camera for its image size and stores it
    /// as `calibration.save` stores a solve's.
    pub fn put(&self, args: &Value) -> Result<Saved, String> {
        let stream = camera_stream(&self.root, &self.styx_dir, &text(args, "camera"))?;
        let size = |key: &str| {
            args.get(key)
                .and_then(Value::as_u64)
                .filter(|v| *v > 0 && *v <= u64::from(u32::MAX))
        };
        let (Some(width), Some(height)) = (size("width"), size("height")) else {
            return Err(
                "`width` and `height` are the image size the calibration is for, in pixels".into(),
            );
        };
        let calibration = check_calibration(&args["calibration"], width, height)?;
        let path = store_calibration(&self.root, &stream, &calibration)?;
        Ok(Saved {
            answer: json!({ "camera": stream, "path": path.display().to_string() }),
            stream,
        })
    }

    /// `camera.mount.get`: where a camera sits on the robot, `null` before one is set.
    fn mount_get(&self, args: &Value) -> Result<Value, String> {
        let stream = camera_stream(&self.root, &self.styx_dir, &text(args, "camera"))?;
        Ok(json!({ "camera": stream, "transform": mount(&self.root, &stream) }))
    }

    /// `camera.mount.set`: keeps where a camera sits on the robot (`rig_from_camera`), or with `keep` false checks
    /// where it is to sit for now (none: as kept).
    pub fn mount_set(&self, args: &Value) -> Result<Saved, String> {
        let stream = camera_stream(&self.root, &self.styx_dir, &text(args, "camera"))?;
        if args["keep"] == false {
            let transform = match &args["transform"] {
                Value::Null => Value::Null,
                Value::Object(none) if none.is_empty() => Value::Null,
                transform => check_transform(transform)?,
            };
            return Ok(Saved {
                answer: json!({
                    "camera": stream,
                    "transform": mount(&self.root, &stream),
                    "for_now": transform,
                }),
                stream,
            });
        }
        let transform = check_transform(&args["transform"])?;
        let path = write_json(&camera_dir(&self.root, &stream)?, MOUNT_FILE, &transform)?;
        Ok(Saved {
            answer: json!({
                "camera": stream,
                "transform": transform,
                "path": path.display().to_string(),
            }),
            stream,
        })
    }

    /// Ends the session here at once, whatever else is running, then stops its run.
    fn stop(&self, args: &Value) -> Result<Value, String> {
        let session = {
            let mut inner = self.lock();
            session_of(&inner, args)?;
            inner.session.take().expect("checked")
        };
        self.stop_run(session.run_id)?;
        if let Some(leds) = lock(&self.hooks.leds).as_ref() {
            leds.set_calibration_active(false);
        }
        Ok(json!({ "stopped": session.id, "camera": session.stream, "socket": session.socket }))
    }
}

/// The connection `line` is held in.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The `view_json` that answers a feed of `view_id`, waited for on `watch` up to [`CAPTURE_WAIT`].
fn view_answer(watch: &Watch, view_id: u64) -> Result<Value, String> {
    let started = Instant::now();
    loop {
        let left = CAPTURE_WAIT.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(format!(
                "the calibration graph gave no view within {} s: is the camera running?",
                CAPTURE_WAIT.as_secs()
            ));
        }
        match watch.next_event_timeout(left) {
            WatchPoll::Event(event) => {
                if let EventBody::Output(output) = event.body
                    && output.port == "view_json"
                    && let Some(json) = output
                        .value
                        .ok()
                        .and_then(|value| text_of(value.value))
                        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    && (json["view_id"].as_u64() == Some(view_id) || json["error"].is_string())
                {
                    return Ok(json);
                }
            }
            WatchPoll::Timeout => {}
            WatchPoll::Ended => return Err("the calibration graph stopped".into()),
        }
    }
}

/// An update of the `calibration` topic: a frame's message or a solve's result, with the
/// frame's stamps beside it (`timestamp_ns` pairs it with its frame, as a tag result does).
fn update(id: &str, stream: &str, frame: Option<&Value>, result: Option<&Value>) -> Value {
    json!({
        "session": id,
        "camera": stream,
        "timestamp_ns": frame.and_then(|f| f["timestamp_ns"].as_u64()),
        "sequence": frame.and_then(|f| f["sequence"].as_u64()),
        "frame": frame,
        "result": result,
    })
}

fn give(hooks: &Hooks, update: &Value) {
    if let Some(sink) = lock(&hooks.sink).as_ref() {
        sink(update);
    }
}

/// Fetches, off the watcher, the image of each view `frame` lists as kept that has none yet, and
/// lets go of the images of views it no longer lists.
fn keep_images(
    inner: &Arc<Mutex<Inner>>,
    hooks: &Arc<Hooks>,
    id: &str,
    stream: &str,
    frame: &Value,
) {
    let Some(kept) = frame["kept"].as_array() else {
        return;
    };
    let kept: Vec<(u64, u64)> = kept
        .iter()
        .filter_map(|view| Some((view["view_id"].as_u64()?, view["timestamp_ns"].as_u64()?)))
        .collect();
    let wanted: Vec<(u64, u64)> = {
        let mut guard = lock(inner);
        let Some(session) = guard.session.as_mut().filter(|s| s.id == id) else {
            return;
        };
        session
            .images
            .retain(|view, _| kept.iter().any(|(id, _)| id == view));
        // A view is fetched once: it is marked as being fetched here.
        kept.into_iter()
            .filter(|(view, _)| match session.images.entry(*view) {
                Entry::Vacant(slot) => {
                    slot.insert(None);
                    true
                }
                Entry::Occupied(_) => false,
            })
            .collect()
    };
    if wanted.is_empty() {
        return;
    }
    let (inner, hooks, id, stream) = (
        Arc::clone(inner),
        Arc::clone(hooks),
        id.to_owned(),
        stream.to_owned(),
    );
    let _ = thread::Builder::new()
        .name("calibration-image".into())
        .spawn(move || {
            for (view, at) in wanted {
                let image = fetch_image(&hooks, &stream, at);
                if let Some(session) = lock(&inner).session.as_mut().filter(|s| s.id == id)
                    && let Some(slot) = session.images.get_mut(&view)
                {
                    *slot = image;
                }
            }
        });
}

/// The preview image of the frame `stream` captured at `at`: the exact one when the preview
/// published it, else the nearest it holds once it has gone past `at`, waited for up to
/// [`PREVIEW_CATCH_UP`] while it has not.
fn fetch_image(hooks: &Hooks, stream: &str, at: u64) -> Option<ViewImage> {
    let preview = lock(&hooks.preview).clone()?;
    let started = Instant::now();
    loop {
        let frame = preview(stream, at).ok().flatten();
        let captured = frame
            .as_ref()
            .and_then(|f| f.facts.and_then(|f| f.timestamp_ns));
        let waited = started.elapsed() >= PREVIEW_CATCH_UP;
        if let Some(frame) = frame
            && (captured.is_some_and(|c| c >= at) || waited)
        {
            let facts = frame.facts.unwrap_or_default();
            return Some(ViewImage {
                mime: frame.mime,
                bytes: frame.bytes,
                timestamp_ns: facts.timestamp_ns,
                width: facts.width,
                height: facts.height,
            });
        }
        if waited {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn image_json(image: &ViewImage) -> Value {
    json!({
        "mime": image.mime,
        "data_base64": base64_encode(&image.bytes),
        "bytes": image.bytes.len(),
        "timestamp_ns": image.timestamp_ns,
        "width": image.width,
        "height": image.height,
    })
}

fn slot(inner: &mut Inner, line: Line) -> &mut Option<Arc<Client>> {
    match line {
        Line::Control => &mut inner.control,
        Line::Commands => &mut inner.commands,
    }
}

/// A capture's refusal when the frame shows no target, in the frame's words.
fn no_target(frame: &Value) -> String {
    let why = frame["reason"].as_str().unwrap_or("not_detected");
    format!(
        "no calibration target in view (the frame says `{why}`): capture once calibration.frames shows it detected"
    )
}

/// The session `args` names, checked against the one running.
fn session_of(inner: &Inner, args: &Value) -> Result<(String, RunId), String> {
    let asked = text(args, "session");
    match &inner.session {
        None => Err("no calibration session is running: calibration.start begins one".into()),
        Some(s) if asked.is_empty() || asked == s.id => Ok((s.id.clone(), s.run_id)),
        Some(s) => Err(format!(
            "`{asked}` is not the calibration session (it is `{}`)",
            s.id
        )),
    }
}

fn text(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn choice(args: &Value, key: &str, default: &str, allowed: &[&str]) -> Result<String, String> {
    let value = text(args, key).to_ascii_lowercase();
    let value = if value.is_empty() {
        default.to_owned()
    } else {
        value
    };
    if allowed.contains(&value.as_str()) {
        Ok(value)
    } else {
        Err(format!(
            "`{key}` is `{value}`; it is one of {}",
            allowed.join(", ")
        ))
    }
}

/// The stream a Styx socket carries: its file name without `.sock` (`cam0.isp1`).
pub fn stream_of(socket: &str) -> String {
    let name = Path::new(socket)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(socket);
    name.strip_suffix(".sock").unwrap_or(name).to_owned()
}

/// Styx's socket stem for a camera id (`styx-service::camera_socket`): every byte that is not an
/// ASCII letter, digit, `-` or `_` becomes `_`, truncated to 40 bytes, followed by `-` and the
/// 64-bit FNV-1a hash of the whole id (`<sanitized>-<16hex>`).
fn styx_socket_stem(id: &str) -> String {
    let mut name: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    name.truncate(40);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{name}-{hash:016x}")
}

/// The socket of `camera` in `styx_dir`: a stream (`cam0.isp1`), a socket stem (`cam0`), or a
/// Styx camera id (`lemnos:cam0-sensor`), whose streams are taken in the tag graph's order (the
/// fast `isp1`, then `isp0`, then the rest), so a calibration is made at the size the tag graph
/// runs at. An empty camera is the first camera.
pub fn resolve_socket(styx_dir: &Path, camera: &str) -> Result<String, String> {
    let entries = fs::read_dir(styx_dir)
        .map_err(|e| format!("no camera streams: {}: {e}", styx_dir.display()))?;
    // Also accept Orion preview topic names (e.g. `styx.lemnos:cam0-sensor.preview`)
    // so calibration and mount RPCs resolve cleanly regardless of whether a client
    // passes the raw Styx id or the preview topic id.
    let normalized = camera
        .strip_prefix("styx.")
        .unwrap_or(camera)
        .strip_suffix(".preview")
        .unwrap_or_else(|| camera.strip_prefix("styx.").unwrap_or(camera));
    let stem = (!normalized.is_empty()).then(|| styx_socket_stem(normalized));
    let mut found: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|name| name.ends_with(".sock"))
        .filter(|name| {
            normalized.is_empty()
                || *name == format!("{normalized}.sock")
                || name.starts_with(&format!("{normalized}."))
                || stem.as_deref().is_some_and(|s| {
                    *name == format!("{s}.sock") || name.starts_with(&format!("{s}."))
                })
        })
        .collect();
    let rank = |name: &str| {
        if name.ends_with(".isp1.sock") {
            0
        } else if name.ends_with(".isp0.sock") {
            1
        } else {
            2
        }
    };
    found.sort_by(|a, b| rank(a).cmp(&rank(b)).then(a.cmp(b)));
    found
        .first()
        .map(|name| styx_dir.join(name).display().to_string())
        .ok_or_else(|| {
            if camera.is_empty() {
                format!("no camera streams in {}", styx_dir.display())
            } else {
                format!(
                    "`{camera}` is not a camera stream in {}",
                    styx_dir.display()
                )
            }
        })
}

/// A JSON value as a graph literal; `null` is left out of a struct.
fn json_lit(value: &Value) -> Option<Lit> {
    Some(match value {
        Value::Null => return None,
        Value::Bool(b) => Lit::Bool(*b),
        Value::Number(n) => n
            .as_i64()
            .map(Lit::Int)
            .or_else(|| n.as_f64().map(Lit::Float))?,
        Value::String(s) => Lit::Str(s.clone()),
        Value::Array(items) => Lit::List(items.iter().filter_map(json_lit).collect()),
        Value::Object(fields) => Lit::Struct(
            fields
                .iter()
                .filter_map(|(name, v)| {
                    json_lit(v).map(|value| LitField {
                        name: name.clone(),
                        value,
                    })
                })
                .collect(),
        ),
    })
}

/// The target (`eidos:calibration_target`: `{"kind": "chessboard"|"charuco"|"tags", ...}`) as
/// the node's constant.
fn target_lit(target: &Value) -> Result<Lit, String> {
    let kind = target.get("kind").and_then(Value::as_str).unwrap_or("");
    if !["chessboard", "charuco", "tags"].contains(&kind) {
        return Err(
            "`target` is an object whose `kind` is chessboard, charuco or tags (eidos:calibration_target)"
                .into(),
        );
    }
    json_lit(target).ok_or_else(|| "`target` is empty".into())
}

/// A saved calibration as the tag detector's `camera` constant.
pub fn calibration_lit(calibration: &Value) -> Option<Lit> {
    json_lit(&with_uncertainty(calibration)).filter(|lit| matches!(lit, Lit::Struct(_)))
}

/// The stated uncertainty of a calibration that carries none (one imported, or saved before solves gave theirs):
/// that of a calibration solved from a target, not Eidos's default for a camera nobody calibrated (2 % of the focal
/// length and 40 px on the centre, which makes every pose's sigma about 20 times too large). A focal length to 0.3 %,
/// the centre to 1 px, each lens coefficient to 0.005 (pinhole's p1 and p2 to 0.0005); `views` 0 says it is this
/// default and not a fit's own.
const IMPORTED_FOCAL_SIGMA: f64 = 0.003;
const IMPORTED_CENTRE_SIGMA_PX: f64 = 1.0;

/// `calibration` as the pipeline takes it: its own `uncertainty` when it has one, else the stated default for a
/// target-solved calibration ([`IMPORTED_FOCAL_SIGMA`]).
pub fn with_uncertainty(calibration: &Value) -> Value {
    let mut out = calibration.clone();
    let Some(fields) = out.as_object_mut() else {
        return out;
    };
    if fields.get("uncertainty").is_some_and(Value::is_object) {
        return out;
    }
    // To the micro-unit, so the sigma is written and read back as the same number.
    let f = |key: &str| {
        let sigma =
            IMPORTED_FOCAL_SIGMA * fields.get(key).and_then(Value::as_f64).unwrap_or(0.0).abs();
        (sigma * 1e6).round() / 1e6
    };
    let distortion = match fields.get("lens").and_then(Value::as_str) {
        Some("fisheye") => json!([0.005, 0.005, 0.005, 0.005]),
        _ => json!([0.005, 0.005, 0.0005, 0.0005, 0.005]),
    };
    let uncertainty = json!({
        "kind": "solved",
        "rms_px": 0.0,
        "views": 0,
        "sigma": {
            "fx": f("fx"),
            "fy": f("fy"),
            "cx": IMPORTED_CENTRE_SIGMA_PX,
            "cy": IMPORTED_CENTRE_SIGMA_PX,
            "distortion": distortion,
        },
    });
    fields.insert("uncertainty".to_owned(), uncertainty);
    out
}

/// Where the uncertainty the pipeline takes for `calibration` comes from: `solved`, a fit's own (from views);
/// `default`, the stated default of a calibration that carries none ([`with_uncertainty`]); `given`, any other the
/// calibration carries.
pub fn uncertainty_from(calibration: &Value) -> &'static str {
    let u = &calibration["uncertainty"];
    if !u.is_object() {
        "default"
    } else if u["kind"] == "solved" && u["views"].as_u64().is_some_and(|v| v > 0) {
        "solved"
    } else {
        "given"
    }
}

fn edge(from: u32, from_port: &str, to: u32, to_port: &str) -> EdgeDoc {
    EdgeDoc {
        from: PortRefDoc {
            node: from,
            port: from_port.to_owned(),
        },
        to: PortRefDoc {
            node: to,
            port: to_port.to_owned(),
        },
        policy: EdgePolicyDoc::LatestOnly,
    }
}

/// The calibration graph: the stream's frames into `eidos:calibration.camera`, the commands from
/// the host (the counters held, `drop_views` and `view_id` consumed), and its frame, result and
/// view JSON back to it.
pub fn build_calibration_graph_json(
    socket: &str,
    target: Lit,
    lens: &str,
    capture: &str,
) -> Result<String, String> {
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    for command in ["solve", "capture", "reset"] {
        host.port_types.insert(command.to_owned(), "u64".to_owned());
        host.host_inputs
            .insert(command.to_owned(), HostInputPolicy::Held);
    }
    // Consume inputs, the default: each feed wakes the node.
    host.port_types.insert(
        "drop_views".to_owned(),
        "eidos:calibration_view_ids".to_owned(),
    );
    host.port_types
        .insert("view_id".to_owned(), "u64".to_owned());
    for out in ["frame_json", "result_json", "view_json"] {
        host.port_types.insert(out.to_owned(), "string".to_owned());
    }

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(20));

    let mut calibration = NodeDoc::new("eidos:calibration.camera");
    calibration.label = Some("Camera Calibration".to_owned());
    calibration.consts.insert("target".to_owned(), target);
    let config = |name: &str, value: Lit| LitField {
        name: name.to_owned(),
        value,
    };
    calibration.consts.insert(
        "config".to_owned(),
        Lit::Struct(vec![
            config("lens_model", Lit::Str(lens.to_owned())),
            config("capture_mode", Lit::Str(capture.to_owned())),
            config("preview", Lit::Bool(false)),
        ]),
    );

    let mut edges = vec![edge(1, "frame", 2, "frame")];
    for command in ["solve", "capture", "reset"] {
        edges.push(edge(0, command, 2, command));
    }
    // Each drop and view request is its own: two given within one tick both reach the node, a
    // tick apart.
    for port in ["drop_views", "view_id"] {
        edges.push(EdgeDoc {
            policy: EdgePolicyDoc::Fifo,
            ..edge(0, port, 2, port)
        });
    }
    for out in ["frame_json", "result_json", "view_json"] {
        edges.push(edge(2, out, 0, out));
    }
    GraphDoc::new(GraphBody {
        nodes: vec![host, source, calibration],
        edges,
        groups: Vec::new(),
    })
    .to_json()
    .map_err(|e| format!("the calibration graph could not be written: {e}"))
}

/// A text output's newest value (an optional text's, when it has one).
fn peek_text(client: &Client, run_id: RunId, port: &str) -> Result<Option<String>, String> {
    let value = client
        .peek(run_id, port)
        .map_err(|e| format!("the calibration graph's `{port}` could not be read: {e}"))?;
    Ok(value.and_then(|typed| text_of(typed.value)))
}

fn text_of(value: WireValue) -> Option<String> {
    match value {
        WireValue::String(s) => Some(s),
        WireValue::Optional(Some(inner)) => text_of(*inner),
        _ => None,
    }
}

fn frame_time(frame: &Value) -> u64 {
    frame["timestamp_ns"].as_u64().unwrap_or(0)
}

fn parse_result(result: Option<String>) -> Result<Value, String> {
    let result = result.ok_or("the solve gave no result")?;
    serde_json::from_str(&result).map_err(|e| format!("the solve's result is not JSON: {e}"))
}

/// Writes the calibration of `result` (`{report, calibration}`) as
/// `<root>/<stream>/<width>x<height>.json`, atomically. A solve that failed its checks is kept
/// only with `force`.
fn save_result(root: &Path, stream: &str, result: &Value, force: bool) -> Result<PathBuf, String> {
    let report = &result["report"];
    let calibration = &result["calibration"];
    if !calibration.is_object() {
        let why = report["error"]
            .as_str()
            .unwrap_or("calibration.solve gives one");
        return Err(format!("there is no calibration to save: {why}"));
    }
    if report["pass"].as_bool() != Some(true) && !force {
        let reasons: Vec<&str> = report["reasons"]
            .as_array()
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        return Err(format!(
            "the solve did not pass its checks ({}); save it with `force` to keep it anyway",
            reasons.join(", ")
        ));
    }
    let path = store_calibration(root, stream, calibration)?;
    if report.is_object()
        && let (Some(width), Some(height)) = (
            calibration["width"].as_u64().filter(|w| *w > 0),
            calibration["height"].as_u64().filter(|h| *h > 0),
        )
    {
        write_json(
            &camera_dir(root, stream)?,
            &format!("{width}x{height}.report.json"),
            report,
        )?;
    }
    Ok(path)
}

/// Writes `calibration` as `<root>/<stream>/<width>x<height>.json`, its own size.
fn store_calibration(root: &Path, stream: &str, calibration: &Value) -> Result<PathBuf, String> {
    let (Some(width), Some(height)) = (
        calibration["width"].as_u64().filter(|w| *w > 0),
        calibration["height"].as_u64().filter(|h| *h > 0),
    ) else {
        return Err("the calibration names no image size".into());
    };
    write_json(
        &camera_dir(root, stream)?,
        &format!("{width}x{height}.json"),
        calibration,
    )
}

/// A camera's directory under the root, made when missing.
fn camera_dir(root: &Path, stream: &str) -> Result<PathBuf, String> {
    if stream.is_empty() || stream.contains('/') || stream.starts_with('.') {
        return Err(format!("`{stream}` cannot name a camera's directory"));
    }
    let dir = root.join(stream);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

/// Writes `value` as `<dir>/<name>`, atomically: a temporary file beside it, synced, renamed over
/// it, and the directory synced.
fn write_json(dir: &Path, name: &str, value: &Value) -> Result<PathBuf, String> {
    let path = dir.join(name);
    let tmp = dir.join(format!("{name}.tmp"));
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let written = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        File::open(dir)?.sync_all()
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(path)
}

/// Whether `path` names a saved calibration, `<width>x<height>.json` (a camera's directory also
/// holds `mount.json` and `<width>x<height>.report.json`).
fn is_calibration_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if name.ends_with(".report.json") {
        return false;
    }
    path.extension().is_some_and(|x| x == "json")
        && path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.split_once('x'))
            .is_some_and(|(w, h)| w.parse::<u32>().is_ok() && h.parse::<u32>().is_ok())
}

/// Lists all saved calibration image sizes (`"<w>x<h>"`) for `stream`, sorted ascending by pixels.
fn list_saved_sizes(root: &Path, stream: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root.join(stream)) else {
        return Vec::new();
    };
    let mut parsed: Vec<(u64, u32, u32, String)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_calibration_file(p))
        .filter_map(|p| {
            let stem = p.file_stem()?.to_str()?.to_owned();
            let (ws, hs) = stem.split_once('x')?;
            let w: u32 = ws.parse().ok()?;
            let h: u32 = hs.parse().ok()?;
            Some((u64::from(w) * u64::from(h), w, h, stem))
        })
        .collect();
    parsed.sort_by_key(|(area, w, h, _)| (*area, *w, *h));
    parsed.into_iter().map(|(_, _, _, s)| s).collect()
}

/// Loads the sidecar solve report for `width`x`height`, or synthesizes a summary report from
/// `calibration.uncertainty` for legacy files saved without a `.report.json` sidecar.
fn load_report(root: &Path, stream: &str, width: u64, height: u64, calibration: &Value) -> Value {
    if width > 0
        && height > 0
        && let Ok(bytes) = fs::read(
            root.join(stream)
                .join(format!("{width}x{height}.report.json")),
        )
        && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
        && v.is_object()
    {
        return v;
    }
    let u = &calibration["uncertainty"];
    if u.is_object()
        && let Some(views) = u.get("views").and_then(Value::as_u64)
        && views > 0
    {
        return json!({
            "pass": true,
            "rms_px": u.get("rms_px").cloned().unwrap_or(Value::Null),
            "views": views,
            "reasons": [],
            "synthetic": true,
        });
    }
    Value::Null
}

/// The newest saved calibration of `stream`, if any.
pub fn newest(root: &Path, stream: &str) -> Option<Value> {
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(root.join(stream))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_calibration_file(p))
        .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    files.sort();
    let (_, path) = files.pop()?;
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// `calibration.get`: the saved calibration of a camera (a stream, or a camera whose stream is
/// found as `calibration.start` finds it) at `width` x `height`, or its newest when they are 0.
fn get(root: &Path, styx_dir: &Path, lenses: &Value, args: &Value) -> Result<Value, String> {
    let stream = camera_stream(root, styx_dir, &text(args, "camera"))?;
    let size = |key: &str| args.get(key).and_then(Value::as_u64).unwrap_or(0);
    let (width, height) = (size("width"), size("height"));
    let calibration = if width == 0 && height == 0 {
        newest(root, &stream)
    } else {
        fs::read(root.join(&stream).join(format!("{width}x{height}.json")))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    };
    let saved_sizes = list_saved_sizes(root, &stream);
    if calibration.is_none()
        && let Some(lens) = nominal_for(lenses, &stream)
    {
        let mut ans = nominal_answer(lens, &stream, width, height)?;
        ans["saved_sizes"] = json!(saved_sizes);
        ans["report"] = Value::Null;
        return Ok(ans);
    }
    let calibration = calibration.ok_or_else(|| {
        if width == 0 && height == 0 {
            format!("no calibration is saved for `{stream}`")
        } else {
            format!("no calibration is saved for `{stream}` at {width}x{height}")
        }
    })?;
    let cal_w = calibration["width"].as_u64().unwrap_or(0);
    let cal_h = calibration["height"].as_u64().unwrap_or(0);
    let report = load_report(root, &stream, cal_w, cal_h, &calibration);
    Ok(json!({
        "camera": stream,
        "width": calibration["width"],
        "height": calibration["height"],
        "uncertainty_from": uncertainty_from(&calibration),
        "calibration": calibration,
        "report": report,
        "saved_sizes": saved_sizes,
        "nominal": false,
        "nominal_from": Value::Null,
    }))
}

/// The board's nominal lens of the camera `stream` belongs to (its socket stem, as Styx names it, with any `.isp0`
/// or `.isp1`).
fn nominal_for<'a>(lenses: &'a Value, stream: &str) -> Option<&'a Value> {
    lenses.get("cameras")?.as_array()?.iter().find(|lens| {
        lens.get("camera")
            .and_then(Value::as_str)
            .is_some_and(|id| {
                let stem = styx_socket_stem(id);
                stream == stem || stream.starts_with(&format!("{stem}."))
            })
    })
}

/// `calibration.get`'s answer from a nominal lens: at its own size (asked 0 x 0, or that size), or scaled to a size
/// of the same aspect (pixel centres kept); any other size has none.
fn nominal_answer(lens: &Value, stream: &str, width: u64, height: u64) -> Result<Value, String> {
    let size = |key: &str| lens.get(key).and_then(Value::as_u64).unwrap_or(0);
    let (own_w, own_h) = (size("width"), size("height"));
    let (w, h) = if width == 0 && height == 0 {
        (own_w, own_h)
    } else {
        (width, height)
    };
    let mut calibration = lens.get("calibration").cloned().unwrap_or(Value::Null);
    if (w, h) != (own_w, own_h) {
        if own_w == 0 || own_h == 0 || w * own_h != h * own_w {
            return Err(format!(
                "no calibration is saved for `{stream}` at {w}x{h}, and its nominal lens is for {own_w}x{own_h}"
            ));
        }
        let scale = w as f64 / own_w as f64;
        for key in ["fx", "fy", "cx", "cy"] {
            if let Some(v) = calibration.get(key).and_then(Value::as_f64) {
                let scaled = if key.starts_with('c') {
                    (v + 0.5) * scale - 0.5
                } else {
                    v * scale
                };
                calibration[key] = json!(scaled);
            }
        }
    }
    if let Some(obj) = calibration.as_object_mut() {
        obj.insert("width".to_owned(), json!(w));
        obj.insert("height".to_owned(), json!(h));
    }
    Ok(json!({
        "camera": stream,
        "width": w,
        "height": h,
        "calibration": calibration,
        "uncertainty_from": "none",
        "nominal": true,
        "nominal_from": lens.get("nominal_from").cloned().unwrap_or(Value::Null),
    }))
}

/// The stream `camera` names: a stream that has a directory under the root, else found as
/// `calibration.start` finds it (a stream or a camera; empty: the first camera).
fn camera_stream(root: &Path, styx_dir: &Path, camera: &str) -> Result<String, String> {
    if !camera.is_empty() && !camera.contains('/') && root.join(camera).is_dir() {
        return Ok(camera.to_owned());
    }
    Ok(stream_of(&resolve_socket(styx_dir, camera)?))
}

/// Where `stream`'s camera sits on the robot (`{translation, rotation}`, `rig_from_camera`), if set.
pub fn mount(root: &Path, stream: &str) -> Option<Value> {
    let bytes = fs::read(root.join(stream).join(MOUNT_FILE)).ok()?;
    check_transform(&serde_json::from_slice(&bytes).ok()?).ok()
}

/// A mount as the tag detector's `extrinsics` constant (`eidos:camera_extrinsics`).
pub fn extrinsics_lit(transform: &Value) -> Option<Lit> {
    json_lit(&json!({ "rig_from_camera": transform }))
}

/// What a mount must be: `rig_from_camera`, the camera's optical frame (`x` right, `y` down, `z`
/// forward) in the robot's frame, as `{translation: {x, y, z}` in metres, `rotation: {w, x, y, z}`
/// a quaternion`}`. Answers it with the quaternion made unit length.
fn check_transform(transform: &Value) -> Result<Value, String> {
    const SHAPE: &str = "`transform` is {\"translation\": {x, y, z} in metres, \"rotation\": {w, x, y, z} a quaternion}: the camera's optical frame (x right, y down, z forward) in the robot's frame";
    let part = |value: &Value, name: &str, keys: &[&str]| -> Result<Vec<f64>, String> {
        let fields = value.as_object().ok_or(SHAPE)?;
        if let Some(other) = fields.keys().find(|k| !keys.contains(&k.as_str())) {
            return Err(format!(
                "`transform.{name}.{other}` is not a field; {SHAPE}"
            ));
        }
        keys.iter()
            .map(|k| {
                fields
                    .get(*k)
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| format!("`transform.{name}.{k}` is a finite number"))
            })
            .collect()
    };
    let fields = transform.as_object().ok_or(SHAPE)?;
    if let Some(other) = fields
        .keys()
        .find(|k| *k != "translation" && *k != "rotation")
    {
        return Err(format!("`transform.{other}` is not a field; {SHAPE}"));
    }
    let t = part(&transform["translation"], "translation", &["x", "y", "z"])?;
    let q = part(&transform["rotation"], "rotation", &["w", "x", "y", "z"])?;
    let norm = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    if norm < 1e-9 {
        return Err("`transform.rotation` is all zero, no rotation".into());
    }
    Ok(json!({
        "translation": { "x": t[0], "y": t[1], "z": t[2] },
        "rotation": { "w": q[0] / norm, "x": q[1] / norm, "y": q[2] / norm, "z": q[3] / norm },
    }))
}

/// What an imported calibration must be: an `eidos:camera_calibration` (`lens` pinhole or fisheye,
/// `fx` and `fy` over 0, `cx` and `cy` inside the image, the rest finite numbers) for `width` x
/// `height`. Answers it with its size set.
fn check_calibration(calibration: &Value, width: u64, height: u64) -> Result<Value, String> {
    const NUMBERS: [&str; 13] = [
        "fx", "fy", "cx", "cy", "skew", "k1", "k2", "k3", "k4", "k5", "k6", "p1", "p2",
    ];
    let fields = calibration.as_object().ok_or(
        "`calibration` is an eidos:camera_calibration: {lens, fx, fy, cx, cy, skew, k1 to k6, p1, p2}",
    )?;
    let mut out = Map::new();
    for (key, value) in fields {
        match key.as_str() {
            "lens" => match value.as_str() {
                Some(lens @ ("pinhole" | "fisheye")) => {
                    out.insert(key.clone(), json!(lens));
                }
                _ => return Err("`calibration.lens` is pinhole or fisheye".into()),
            },
            "width" | "height" => {
                let given = if key == "width" { width } else { height };
                if value.as_u64() != Some(given) {
                    return Err(format!(
                        "`calibration.{key}` is {value}, not the {key} given ({given})"
                    ));
                }
            }
            "uncertainty" | "prior" if value.is_object() || value.is_null() => {
                out.insert(key.clone(), value.clone());
            }
            name if NUMBERS.contains(&name) => {
                let n = value
                    .as_f64()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| format!("`calibration.{name}` is a finite number"))?;
                out.insert(key.clone(), json!(n));
            }
            other => {
                return Err(format!(
                    "`calibration.{other}` is not a field of eidos:camera_calibration"
                ));
            }
        }
    }
    if !out.contains_key("lens") {
        return Err("`calibration.lens` is pinhole or fisheye (it says what k1 to k4 mean)".into());
    }
    let number = |key: &str| out.get(key).and_then(Value::as_f64);
    for key in ["fx", "fy"] {
        if !number(key).is_some_and(|v| v > 0.0) {
            return Err(format!(
                "`calibration.{key}` is the focal length in pixels, over 0"
            ));
        }
    }
    for (key, size) in [("cx", width), ("cy", height)] {
        if !number(key).is_some_and(|v| v > 0.0 && v < size as f64) {
            return Err(format!(
                "`calibration.{key}` is the principal point in pixels, inside the image (0 to {size})"
            ));
        }
    }
    out.insert("width".into(), json!(width));
    out.insert("height".into(), json!(height));
    Ok(Value::Object(out))
}

/// A frame read after a capture, as the capture's answer when the capture kept a view that frame is not: frames are
/// read latest-only, so the one that kept it can be passed over, and the next of the same pose says
/// `duplicate_pose`. `before` is the frame read before the capture; a view in `after`'s `kept` that was not in
/// `before`'s is the one the capture kept, and the answer is `after` saying so.
fn kept_since(before: &Value, after: &Value) -> Option<Value> {
    let ids = |frame: &Value| -> Vec<i64> {
        frame["kept"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["view_id"].as_i64())
            .collect()
    };
    let had = ids(before);
    let new = ids(after).into_iter().rev().find(|id| !had.contains(id))?;
    let mut answer = after.clone();
    answer["accepted"] = json!(true);
    answer["acceptable"] = json!(true);
    answer["view_id"] = json!(new);
    answer["reason"] = Value::Null;
    Some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A calibration with no uncertainty goes to the pipeline with the stated default of a target-solved one (not
    /// Eidos's uncalibrated prior), one with its own keeps it, and each says where its uncertainty comes from.
    #[test]
    fn a_calibration_without_uncertainty_gets_a_solved_ones_default() {
        let bare = json!({ "lens": "fisheye", "fx": 576.6, "fy": 576.6, "cx": 639.5, "cy": 399.5, "width": 1280, "height": 800 });
        let filled = with_uncertainty(&bare);
        let u = &filled["uncertainty"];
        assert_eq!(u["kind"], "solved");
        assert!((u["sigma"]["fx"].as_f64().unwrap() - 576.6 * IMPORTED_FOCAL_SIGMA).abs() < 1e-9);
        assert_eq!(u["sigma"]["cx"].as_f64(), Some(IMPORTED_CENTRE_SIGMA_PX));
        assert_eq!(
            u["sigma"]["distortion"].as_array().unwrap().len(),
            4,
            "fisheye k1 to k4"
        );
        let pinhole = with_uncertainty(&json!({ "lens": "pinhole", "fx": 600.0, "fy": 600.0 }));
        assert_eq!(
            pinhole["uncertainty"]["sigma"]["distortion"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(uncertainty_from(&bare), "default");
        let mut solved = bare.clone();
        solved["uncertainty"] =
            json!({ "kind": "solved", "rms_px": 0.3, "views": 40, "sigma": { "fx": 0.9 } });
        assert_eq!(with_uncertainty(&solved), solved, "its own is kept");
        assert_eq!(uncertainty_from(&solved), "solved");
        solved["uncertainty"] = json!({ "kind": "known" });
        assert_eq!(uncertainty_from(&solved), "given");
    }

    #[test]
    fn a_camera_with_no_saved_calibration_answers_its_nominal_lens_marked_nominal() {
        let root = scratch("nominal");
        let lenses = include_str!(
            "../../../devices/products/helios-raze/components/helios-api/files/lenses.json"
        );
        let lenses: Value = serde_json::from_str(lenses).unwrap();
        let stream = format!("{}.isp1", styx_socket_stem("lemnos:cam0-sensor"));
        fs::create_dir_all(root.join(&stream)).unwrap();
        let styx = root.join("styx");
        let ask = |w: u64, h: u64| {
            get(
                &root,
                &styx,
                &lenses,
                &json!({ "camera": stream, "width": w, "height": h }),
            )
        };
        let got = ask(0, 0).unwrap();
        assert_eq!(
            (
                got["nominal"].clone(),
                got["width"].clone(),
                got["height"].clone()
            ),
            (json!(true), json!(1280), json!(800))
        );
        assert!(got["nominal_from"].as_str().unwrap().contains("150"));
        let c = &got["calibration"];
        assert_eq!(c["lens"], "fisheye");
        // Equal-angle: the half diagonal (754.7 px) is 75 degrees, so the diagonal is 150.
        let f = c["fx"].as_f64().unwrap();
        let half_diagonal = (640f64).hypot(400.0);
        assert!(
            ((half_diagonal / f).to_degrees() - 75.0).abs() < 0.05,
            "{f}"
        );
        // Half the size: the same lens, scaled about the pixel centres.
        let half = ask(640, 400).unwrap();
        assert!((half["calibration"]["fx"].as_f64().unwrap() - f / 2.0).abs() < 1e-9);
        assert!((half["calibration"]["cx"].as_f64().unwrap() - 319.5).abs() < 1e-9);
        assert!(
            ask(1280, 720)
                .unwrap_err()
                .contains("nominal lens is for 1280x800")
        );
        // A saved calibration wins, and says it is not nominal.
        let saved = json!({ "lens": "pinhole", "fx": 900.0, "fy": 900.0, "cx": 640.0, "cy": 400.0,
            "width": 1280, "height": 800 });
        fs::write(root.join(&stream).join("1280x800.json"), saved.to_string()).unwrap();
        let got = ask(0, 0).unwrap();
        assert_eq!(
            (got["nominal"].clone(), got["calibration"]["fx"].clone()),
            (json!(false), json!(900.0))
        );
        // Another camera has no nominal lens: as before, an error.
        let other = format!("{}.isp1", styx_socket_stem("usb:cam1"));
        fs::create_dir_all(root.join(&other)).unwrap();
        assert!(get(&root, &styx, &lenses, &json!({ "camera": other })).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("helios-cal-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn a_capture_passed_over_is_answered_from_the_kept_views() {
        let view = |id: i64| json!({ "view_id": id, "tag": 0 });
        let before = json!({ "kept": [view(0), view(1)], "accepted": false });
        // The frame read after the capture is a later one of the same pose: the capture kept view 2 on a frame
        // in between, and this one says duplicate_pose.
        let later = json!({
            "kept": [view(0), view(1), view(2)],
            "accepted": false,
            "acceptable": false,
            "reason": "duplicate_pose",
        });
        let answer = kept_since(&before, &later).expect("view 2 was kept");
        assert_eq!(answer["accepted"], true);
        assert_eq!(answer["view_id"], 2);
        assert!(answer["reason"].is_null());
        // Nothing new kept: the frame stands as it is.
        assert!(kept_since(&later, &later).is_none());
    }

    #[test]
    fn a_camera_resolves_to_the_stream_the_tag_graph_uses() {
        let styx = scratch("styx");
        for name in [
            "cam0.raw.sock",
            "cam0.isp0.sock",
            "cam0.isp1.sock",
            "cam1.isp0.sock",
            "lemnos_cam0-sensor-b46698758b984a67.sock",
            "lemnos_cam0-sensor-b46698758b984a67.isp0.sock",
            "lemnos_cam0-sensor-b46698758b984a67.isp1.sock",
        ] {
            fs::write(styx.join(name), b"").unwrap();
        }
        let pick = |camera: &str| resolve_socket(&styx, camera).map(|s| stream_of(&s));
        assert_eq!(pick("cam0").unwrap(), "cam0.isp1");
        assert_eq!(pick("cam0.isp0").unwrap(), "cam0.isp0");
        assert_eq!(pick("cam1").unwrap(), "cam1.isp0");
        assert_eq!(
            pick("lemnos:cam0-sensor").unwrap(),
            "lemnos_cam0-sensor-b46698758b984a67.isp1"
        );
        assert_eq!(
            pick("styx.lemnos:cam0-sensor.preview").unwrap(),
            "lemnos_cam0-sensor-b46698758b984a67.isp1"
        );
        assert_eq!(
            pick("styx.lemnos:cam0-sensor").unwrap(),
            "lemnos_cam0-sensor-b46698758b984a67.isp1"
        );
        assert_eq!(pick("").unwrap(), "cam0.isp1");
        assert!(pick("cam2").unwrap_err().contains("not a camera stream"));
        let _ = fs::remove_dir_all(&styx);
    }

    #[test]
    fn the_graph_feeds_the_stream_and_takes_the_commands_from_the_host() {
        let target = target_lit(&json!({ "kind": "charuco", "squares_x": 7, "squares_y": 5,
            "square_m": 0.04, "marker_m": 0.03, "dictionary": "aruco_4x4_50", "layout": null }))
        .unwrap();
        let doc = build_calibration_graph_json(
            "/run/styx/cameras/cam0.isp1.sock",
            target,
            "auto",
            "manual",
        )
        .unwrap();
        let parsed = GraphDoc::parse(&doc).expect("a graph document");
        let ids: Vec<&str> = parsed.graph.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["host", "styx.source", "eidos:calibration.camera"]);
        assert_eq!(parsed.graph.edges.len(), 9);
        assert_eq!(
            parsed.graph.nodes[0].host_inputs.get("solve"),
            Some(&HostInputPolicy::Held)
        );
        let Some(Lit::Struct(fields)) = parsed.graph.nodes[2].consts.get("target") else {
            panic!("the target is a struct");
        };
        assert!(
            fields.iter().all(|f| f.name != "layout"),
            "null is left out"
        );

        assert!(target_lit(&json!({ "kind": "dots" })).is_err());
        assert!(target_lit(&Value::Null).is_err());
        assert!(
            choice(
                &json!({ "lens": "Fisheye" }),
                "lens",
                "auto",
                &["auto", "pinhole", "fisheye"]
            )
            .is_ok()
        );
        assert!(
            choice(
                &json!({ "lens": "wide" }),
                "lens",
                "auto",
                &["auto", "pinhole", "fisheye"]
            )
            .is_err()
        );
    }

    #[test]
    fn a_solve_is_saved_by_stream_and_size_and_read_back() {
        let root = scratch("save");
        let calibration = json!({ "lens": "pinhole", "fx": 580.0, "fy": 581.0, "cx": 320.0,
            "cy": 200.0, "width": 640, "height": 400 });
        let failed = json!({ "report": { "pass": false, "reasons": ["coverage"] }, "calibration": calibration });
        assert!(
            save_result(&root, "cam0.isp1", &failed, false)
                .unwrap_err()
                .contains("coverage")
        );
        let path = save_result(&root, "cam0.isp1", &failed, true).unwrap();
        assert!(path.ends_with("cam0.isp1/640x400.json"));
        assert_eq!(newest(&root, "cam0.isp1"), Some(calibration.clone()));

        let got = get(
            &root,
            &root,
            &Value::Null,
            &json!({ "camera": "cam0.isp1", "width": 640, "height": 400 }),
        )
        .unwrap();
        assert_eq!(
            (got["width"].as_u64(), got["height"].as_u64()),
            (Some(640), Some(400))
        );
        assert_eq!(got["calibration"], calibration);
        assert!(
            get(
                &root,
                &root,
                &Value::Null,
                &json!({ "camera": "cam0.isp1", "width": 1280, "height": 800 })
            )
            .is_err()
        );

        let none =
            json!({ "report": { "pass": false, "error": "too few views" }, "calibration": null });
        assert!(
            save_result(&root, "cam0.isp1", &none, true)
                .unwrap_err()
                .contains("too few views")
        );
        assert!(matches!(
            calibration_lit(&calibration),
            Some(Lit::Struct(_))
        ));
        let _ = fs::remove_dir_all(&root);
    }

    /// The calibration graph's `drop_views` input, as this module declares it, run on a Daedalus
    /// host with a stand-in for `eidos:calibration.camera` that counts the ids it is given: every
    /// drop reaches the node. Held, the second drop never did (Eidos c573d4d7). Two given within
    /// one tick (latest-only lost the first) are the conformance test's, over daedalusd.
    mod drop_views_reaches_the_node {
        use std::sync::Arc;

        use daedalus::prelude::*;
        use daedalus_cpu::CpuBackend;
        use daedalus_graph::{EdgeDoc, EdgePolicyDoc, NodeDoc, NodeKindDoc, PortRefDoc};

        use super::super::build_calibration_graph_json;
        use super::super::target_lit;

        /// `eidos:calibration_view_ids`, as Eidos declares it.
        #[derive(Type)]
        #[type_key("eidos:calibration_view_ids")]
        pub struct ViewIds {
            pub views: Vec<i64>,
        }

        #[derive(Default)]
        pub struct Dropped(u64);

        /// How many ids it has been given so far.
        #[node(
            id = "test.calibration.drops",
            inputs(drop_views),
            outputs(dropped),
            state(Dropped)
        )]
        fn drops(drop_views: &ViewIds, state: &mut Dropped) -> u64 {
            state.0 += drop_views.views.len() as u64;
            state.0
        }

        fn port(node: u32, port: &str) -> PortRefDoc {
            PortRefDoc {
                node,
                port: port.to_owned(),
            }
        }

        #[test]
        fn twice() {
            let target = target_lit(&serde_json::json!({ "kind": "charuco", "squares_x": 7,
                "squares_y": 5, "square_m": 0.04, "marker_m": 0.03, "dictionary": "aruco_4x4_50" }))
            .unwrap();
            let doc = build_calibration_graph_json(
                "/run/styx/cameras/cam0.isp1.sock",
                target,
                "auto",
                "manual",
            )
            .unwrap();
            let built = GraphDoc::parse(&doc).unwrap();
            let host_of = &built.graph.nodes[0];

            // The host side of `drop_views` exactly as the calibration graph has it.
            let mut host = NodeDoc::new("host");
            host.kind = NodeKindDoc::HostBridge;
            host.port_types.insert(
                "drop_views".to_owned(),
                host_of.port_types["drop_views"].clone(),
            );
            if let Some(policy) = host_of.host_inputs.get("drop_views") {
                host.host_inputs.insert("drop_views".to_owned(), *policy);
            }
            host.port_types
                .insert("dropped".to_owned(), "u64".to_owned());
            let graph = GraphBody {
                nodes: vec![host, NodeDoc::new("test.calibration.drops")],
                edges: vec![
                    EdgeDoc {
                        from: port(0, "drop_views"),
                        to: port(1, "drop_views"),
                        policy: built
                            .graph
                            .edges
                            .iter()
                            .find(|e| e.from.node == 0 && e.from.port == "drop_views")
                            .unwrap()
                            .policy
                            .clone(),
                    },
                    EdgeDoc {
                        from: port(1, "dropped"),
                        to: port(0, "dropped"),
                        policy: EdgePolicyDoc::Fifo,
                    },
                ],
                groups: Vec::new(),
            };
            let mut registry = Registry::new();
            registry.register_all(&[&DROPS_NODE]).unwrap();
            let planned = plan(&graph, &registry, &[&CpuBackend], &Config::default()).unwrap();
            let mut loaded = LoadedHost::load(planned, LoadOptions::default()).unwrap();
            let io = loaded.host();

            let mut seen = Vec::new();
            for views in [vec![3], vec![5, 7]] {
                io.feed_typed("drop_views", Arc::new(ViewIds { views }))
                    .unwrap();
                io.step().unwrap();
                while let Some(dropped) = io.take_copy::<u64>("dropped").unwrap() {
                    seen.push(dropped);
                }
            }
            assert_eq!(seen, [1, 3], "both drops reached the node");
        }
    }

    #[test]
    fn an_imported_calibration_is_checked_and_stored_for_its_size() {
        let root = scratch("put");
        let good = json!({ "lens": "fisheye", "fx": 431.2, "fy": 431.0, "cx": 641.5, "cy": 398.2,
            "k1": -0.035, "k2": 0.004, "k3": -0.001, "k4": 0.0002, "width": 1280, "height": 800 });
        let checked = check_calibration(&good, 1280, 800).unwrap();
        assert_eq!(checked, good);
        let path = store_calibration(&root, "cam0.isp0", &checked).unwrap();
        assert!(path.ends_with("cam0.isp0/1280x800.json"));
        assert_eq!(newest(&root, "cam0.isp0"), Some(good.clone()));

        let without_size =
            json!({ "lens": "pinhole", "fx": 580.0, "fy": 580.0, "cx": 320.0, "cy": 200.0 });
        assert_eq!(
            check_calibration(&without_size, 640, 400).unwrap()["width"],
            640
        );
        for (bad, why) in [
            (
                json!({ "fx": 1.0, "fy": 1.0, "cx": 1.0, "cy": 1.0 }),
                "lens",
            ),
            (
                json!({ "lens": "pinhole", "fx": 0.0, "fy": 1.0, "cx": 1.0, "cy": 1.0 }),
                "fx",
            ),
            (
                json!({ "lens": "pinhole", "fx": 1.0, "fy": 1.0, "cx": 700.0, "cy": 1.0 }),
                "cx",
            ),
            (
                json!({ "lens": "pinhole", "fx": 1.0, "fy": 1.0, "cx": 1.0, "cy": 1.0, "k9": 0.0 }),
                "k9",
            ),
            (
                json!({ "lens": "pinhole", "fx": 1.0, "fy": 1.0, "cx": 1.0, "cy": 1.0, "width": 320 }),
                "width",
            ),
            (
                json!({ "lens": "pinhole", "fx": "1", "fy": 1.0, "cx": 1.0, "cy": 1.0 }),
                "fx",
            ),
            (json!([1, 2]), "eidos:camera_calibration"),
        ] {
            let refused = check_calibration(&bad, 640, 400).unwrap_err();
            assert!(refused.contains(why), "{bad}: {refused}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_mount_is_kept_beside_the_calibrations_and_is_no_calibration() {
        let root = scratch("mount");
        let calibration = json!({ "lens": "pinhole", "fx": 580.0, "fy": 580.0, "cx": 320.0, "cy": 200.0,
            "width": 640, "height": 400 });
        store_calibration(&root, "cam0.isp1", &calibration).unwrap();
        let transform = check_transform(&json!({
            "translation": { "x": 0.3, "y": -0.1, "z": 0.5 },
            "rotation": { "w": 2.0, "x": 0.0, "y": 0.0, "z": 0.0 },
        }))
        .unwrap();
        assert_eq!(transform["rotation"]["w"], 1.0, "made unit length");
        write_json(
            &camera_dir(&root, "cam0.isp1").unwrap(),
            MOUNT_FILE,
            &transform,
        )
        .unwrap();
        assert_eq!(mount(&root, "cam0.isp1"), Some(transform.clone()));
        assert_eq!(mount(&root, "cam1.isp0"), None);
        assert_eq!(
            newest(&root, "cam0.isp1"),
            Some(calibration),
            "mount.json is not a calibration"
        );
        let Some(Lit::Struct(fields)) = extrinsics_lit(&transform) else {
            panic!("a struct")
        };
        assert_eq!(fields[0].name, "rig_from_camera");
        for (bad, why) in [
            (
                json!({ "translation": { "x": 0, "y": 0, "z": 0 } }),
                "rotation",
            ),
            (
                json!({ "translation": { "x": 0, "y": 0, "z": 0 }, "rotation": { "w": 0, "x": 0, "y": 0, "z": 0 } }),
                "all zero",
            ),
            (
                json!({ "translation": { "x": 0, "y": 0, "z": 0, "q": 1 }, "rotation": { "w": 1, "x": 0, "y": 0, "z": 0 } }),
                "translation.q",
            ),
            (
                json!({ "translation": { "x": 0, "y": 0 }, "rotation": { "w": 1, "x": 0, "y": 0, "z": 0 } }),
                "translation.z",
            ),
            (json!("up"), "metres"),
        ] {
            let refused = check_transform(&bad).unwrap_err();
            assert!(refused.contains(why), "{bad}: {refused}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn saved_report_and_sizes_round_trip_and_synthesize_for_legacy_files() {
        let root = scratch("report_sizes");
        let styx_dir = root.join("styx");
        let lenses = json!({ "cameras": [] });
        let result = json!({
            "calibration": {
                "lens": "pinhole",
                "fx": 600.0,
                "fy": 600.0,
                "cx": 320.0,
                "cy": 200.0,
                "width": 640,
                "height": 400,
                "uncertainty": { "kind": "solved", "rms_px": 0.24, "views": 32 },
            },
            "report": {
                "pass": true,
                "rms_px": 0.24,
                "views": 32,
                "reasons": [],
            },
        });
        save_result(&root, "cam0.isp1", &result, false).unwrap();
        assert!(root.join("cam0.isp1/640x400.report.json").is_file());
        // Legacy calibration at another resolution without a sidecar report.
        store_calibration(
            &root,
            "cam0.isp1",
            &json!({
                "lens": "fisheye",
                "fx": 580.0,
                "fy": 580.0,
                "cx": 640.0,
                "cy": 400.0,
                "width": 1280,
                "height": 800,
                "uncertainty": { "kind": "solved", "rms_px": 0.41, "views": 25 },
            }),
        )
        .unwrap();
        // Sidecar `.report.json` must not break `newest()` or show up as a calibration size.
        assert_eq!(
            list_saved_sizes(&root, "cam0.isp1"),
            vec!["640x400", "1280x800"]
        );
        let got_640 = get(
            &root,
            &styx_dir,
            &lenses,
            &json!({ "camera": "cam0.isp1", "width": 640, "height": 400 }),
        )
        .unwrap();
        assert_eq!(got_640["report"]["rms_px"], 0.24);
        assert_eq!(got_640["report"]["views"], 32);
        assert_eq!(got_640["saved_sizes"], json!(["640x400", "1280x800"]));
        let got_1280 = get(
            &root,
            &styx_dir,
            &lenses,
            &json!({ "camera": "cam0.isp1", "width": 1280, "height": 800 }),
        )
        .unwrap();
        assert_eq!(got_1280["report"]["synthetic"], true);
        assert_eq!(got_1280["report"]["rms_px"], 0.41);
        assert_eq!(got_1280["report"]["views"], 25);
        let _ = fs::remove_dir_all(&root);
    }
}
