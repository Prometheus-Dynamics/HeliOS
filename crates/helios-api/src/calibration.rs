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
//! A saved calibration is the `eidos:camera_calibration` JSON of the solve, one file per camera
//! stream and resolution: `/data/calibrations/<stream>/<width>x<height>.json`
//! (`HELIOS_CALIBRATIONS` names another root), where `<stream>` is the Styx socket's name
//! without `.sock` (`cam0.isp1`). The tag graph takes the newest one of its stream as its
//! `camera` (pipeline_bridge).

use std::env;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use daedalus_client::protocol::{RunId, Severity, StartConfig, StopMode, TypedValue};
use daedalus_client::{Client, Endpoint, Options, WireType, WireValue};
use daedalus_graph::{
    EdgeDoc, EdgePolicyDoc, GraphBody, GraphDoc, HostInputPolicy, Lit, LitField, NodeDoc,
    NodeKindDoc, PortRefDoc,
};
use daedalus_types::Scalar;
use serde_json::{Value, json};

/// Where saved calibrations are kept unless `HELIOS_CALIBRATIONS` says otherwise.
pub const DEFAULT_DIR: &str = "/data/calibrations";
/// The calibration graph's name in daedalusd.
const GRAPH_NAME: &str = "calibration";
/// How long a capture waits for the frame that answers it.
const CAPTURE_WAIT: Duration = Duration::from_secs(3);
/// How long a solve is waited for before the call says it is still running.
const SOLVE_WAIT: Duration = Duration::from_secs(30);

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
    reset_count: u64,
}

#[derive(Default)]
struct Inner {
    client: Option<Client>,
    session: Option<Session>,
}

pub struct CalibrationBridge {
    sock_path: PathBuf,
    styx_dir: PathBuf,
    inner: Mutex<Inner>,
}

/// What `calibration.save` did, for the tag graph to take it up.
pub struct Saved {
    pub stream: String,
    pub answer: Value,
}

impl CalibrationBridge {
    pub fn new(sock_path: PathBuf, styx_dir: PathBuf) -> Self {
        Self {
            sock_path,
            styx_dir,
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every `calibration.*` call but `calibration.save`, which [`Self::save`] answers.
    pub fn handle_call(&self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "calibration.start" => self.start(args),
            "calibration.frames" => self.frames(args),
            "calibration.capture" => self.capture(args),
            "calibration.drop_views" => self.drop_views(args),
            "calibration.reset" => self.reset(args),
            "calibration.solve" => self.solve(args),
            "calibration.get" => get(&dir(), &self.styx_dir, args),
            "calibration.stop" => self.stop(args),
            _ => Err(format!("`{name}` is not on this board")),
        }
    }

    fn client<'a>(&self, inner: &'a mut Inner) -> Result<&'a Client, String> {
        if inner.client.is_none() {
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
            inner.client = Some(client);
        }
        inner
            .client
            .as_ref()
            .ok_or_else(|| "not connected to daedalusd".into())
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

        let mut inner = self.lock();
        if let Some(prev) = inner.session.take()
            && let Some(client) = inner.client.as_ref()
        {
            let _ = client.stop(prev.run_id, StopMode::Immediate);
        }
        let client = self.client(&mut inner)?;
        let diags = client
            .put_graph(GRAPH_NAME, &graph)
            .map_err(|e| format!("daedalusd did not take the calibration graph: {e}"))?;
        if let Some(err) = diags.iter().find(|d| d.severity == Severity::Error) {
            return Err(format!(
                "the calibration graph was refused: {}",
                err.message
            ));
        }
        let run_id = client
            .start(
                GRAPH_NAME,
                StartConfig {
                    auto_step: true,
                    ..StartConfig::default()
                },
            )
            .map_err(|e| format!("the calibration graph did not start: {e}"))?;
        let id = format!("cal-{run_id}");
        let answer_id = id.clone();
        let (answer_stream, answer_socket) = (stream.clone(), socket.clone());
        let answer_lens_capture = (lens, capture.clone());
        inner.session = Some(Session {
            id,
            run_id,
            stream,
            socket,
            capture,
            solve_count: 0,
            capture_count: 0,
            reset_count: 0,
        });
        drop(inner);
        // A calibration is for one frame size: the camera's, from its first frame.
        let first = self
            .next_frame(run_id, 0, CAPTURE_WAIT)
            .unwrap_or(Value::Null);
        Ok(json!({
            "session": answer_id,
            "width": first["width"],
            "height": first["height"],
            "camera": answer_stream,
            "socket": answer_socket,
            "lens": answer_lens_capture.0,
            "capture": answer_lens_capture.1,
        }))
    }

    /// The newest frame's state (`eidos:calibration.camera`'s `frame_json`) and the last solve's
    /// result, if any. The UI asks again for the next.
    fn frames(&self, args: &Value) -> Result<Value, String> {
        let mut inner = self.lock();
        let (id, run_id) = session_of(&inner, args)?;
        let client = self.client(&mut inner)?;
        let frame = peek_json(client, run_id, "frame_json")?;
        let result = peek_json(client, run_id, "result_json")?;
        Ok(json!({ "session": id, "frame": frame, "result": result }))
    }

    fn capture(&self, args: &Value) -> Result<Value, String> {
        let (run_id, before) = {
            let mut inner = self.lock();
            let (_, run_id) = session_of(&inner, args)?;
            let session = inner.session.as_mut().expect("checked");
            if session.capture == "auto" {
                return Err("this session keeps views as they come (capture `auto`)".into());
            }
            session.capture_count += 1;
            let count = session.capture_count;
            let client = self.client(&mut inner)?;
            let before = frame_time(&peek_json(client, run_id, "frame_json")?);
            feed_counter(client, run_id, "capture", count)?;
            (run_id, before)
        };
        // The answer is the next frame's message as the graph gives it: `accepted` with its
        // `view_id`, or the `reason` none was kept.
        self.next_frame(run_id, before, CAPTURE_WAIT)
    }

    /// The first frame after `after` (its `timestamp_ns`), asked for until `wait` has passed.
    fn next_frame(&self, run_id: RunId, after: u64, wait: Duration) -> Result<Value, String> {
        let started = Instant::now();
        loop {
            {
                let mut inner = self.lock();
                let client = self.client(&mut inner)?;
                let frame = peek_json(client, run_id, "frame_json")?;
                if frame_time(&frame) > after {
                    return Ok(frame);
                }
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
        let mut inner = self.lock();
        let (_, run_id) = session_of(&inner, args)?;
        let client = self.client(&mut inner)?;
        let value = TypedValue::new(
            WireType::Struct(vec![(
                "views".to_owned(),
                WireType::List(Box::new(WireType::Scalar(Scalar::Int))),
            )]),
            WireValue::Struct(vec![WireValue::List(
                ids.iter().map(|&id| WireValue::I64(id)).collect(),
            )]),
        );
        client
            .feed(run_id, "drop_views", value)
            .map_err(|e| format!("the views were not dropped: {e}"))?;
        Ok(json!({ "dropped": ids }))
    }

    fn reset(&self, args: &Value) -> Result<Value, String> {
        let mut inner = self.lock();
        let (_, run_id) = session_of(&inner, args)?;
        let session = inner.session.as_mut().expect("checked");
        session.reset_count += 1;
        let count = session.reset_count;
        let client = self.client(&mut inner)?;
        feed_counter(client, run_id, "reset", count)?;
        Ok(Value::Null)
    }

    /// Asks for a solve and gives its result (the report, and the calibration when it fitted).
    fn solve(&self, args: &Value) -> Result<Value, String> {
        let (run_id, before) = {
            let mut inner = self.lock();
            let (_, run_id) = session_of(&inner, args)?;
            let session = inner.session.as_mut().expect("checked");
            session.solve_count += 1;
            let count = session.solve_count;
            let client = self.client(&mut inner)?;
            let before = peek_text(client, run_id, "result_json")?;
            feed_counter(client, run_id, "solve", count)?;
            (run_id, before)
        };
        // The solve runs off the frame path: the frames say `solving` while it does, and the
        // result changes when it ends. A solve too short to be seen is over once frames go on
        // without it.
        let started = Instant::now();
        let mut seen_solving = false;
        let mut quiet_since: Option<Instant> = None;
        loop {
            let (frame, result) = {
                let mut inner = self.lock();
                let client = self.client(&mut inner)?;
                (
                    peek_json(client, run_id, "frame_json")?,
                    peek_text(client, run_id, "result_json")?,
                )
            };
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

    /// `calibration.save`: writes the last solve's calibration for its stream and resolution.
    pub fn save(&self, args: &Value) -> Result<Saved, String> {
        let (result, stream) = {
            let mut inner = self.lock();
            let (_, run_id) = session_of(&inner, args)?;
            let stream = inner.session.as_ref().expect("checked").stream.clone();
            let client = self.client(&mut inner)?;
            (peek_json(client, run_id, "result_json")?, stream)
        };
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let path = save_result(&dir(), &stream, &result, force)?;
        Ok(Saved {
            answer: json!({ "camera": stream, "path": path.display().to_string() }),
            stream,
        })
    }

    fn stop(&self, args: &Value) -> Result<Value, String> {
        let mut inner = self.lock();
        session_of(&inner, args)?;
        let session = inner.session.take().expect("checked");
        if let Some(client) = inner.client.as_ref() {
            client
                .stop(session.run_id, StopMode::Immediate)
                .map_err(|e| format!("the calibration graph did not stop: {e}"))?;
        }
        Ok(json!({ "stopped": session.id, "camera": session.stream, "socket": session.socket }))
    }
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

/// The socket of `camera` in `styx_dir`: a stream (`cam0.isp1`) or a camera (`cam0`), whose
/// streams are taken in the tag graph's order (the fast `isp1`, then `isp0`, then the rest), so
/// a calibration is made at the size the tag graph runs at. An empty camera is the first camera.
pub fn resolve_socket(styx_dir: &Path, camera: &str) -> Result<String, String> {
    let entries = fs::read_dir(styx_dir)
        .map_err(|e| format!("no camera streams: {}: {e}", styx_dir.display()))?;
    let mut found: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|name| name.ends_with(".sock"))
        .filter(|name| {
            camera.is_empty()
                || *name == format!("{camera}.sock")
                || name.starts_with(&format!("{camera}."))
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
    json_lit(calibration).filter(|lit| matches!(lit, Lit::Struct(_)))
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
/// the host (the counters held, `drop_views` consumed), and its frame and result JSON back to it.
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
    // A consume input, the default: each feed wakes the node.
    host.port_types.insert(
        "drop_views".to_owned(),
        "eidos:calibration_view_ids".to_owned(),
    );
    for out in ["frame_json", "result_json"] {
        host.port_types.insert(out.to_owned(), "string".to_owned());
    }

    let mut source = NodeDoc::new("styx.source");
    source.label = Some("Camera Input".to_owned());
    source
        .consts
        .insert("socket".to_owned(), Lit::Str(socket.to_owned()));
    source.consts.insert("latest".to_owned(), Lit::Bool(true));
    source.consts.insert("wait_ms".to_owned(), Lit::Int(16));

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
    for command in ["solve", "capture", "reset", "drop_views"] {
        edges.push(edge(0, command, 2, command));
    }
    for out in ["frame_json", "result_json"] {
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

fn feed_counter(client: &Client, run_id: RunId, port: &str, count: u64) -> Result<(), String> {
    client
        .feed(
            run_id,
            port,
            TypedValue::new(WireType::Scalar(Scalar::U64), WireValue::U64(count)),
        )
        .map(|_| ())
        .map_err(|e| format!("`{port}` did not reach the calibration graph: {e}"))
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

fn peek_json(client: &Client, run_id: RunId, port: &str) -> Result<Value, String> {
    Ok(peek_text(client, run_id, port)?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null))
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
    let (Some(width), Some(height)) = (
        calibration["width"].as_u64().filter(|w| *w > 0),
        calibration["height"].as_u64().filter(|h| *h > 0),
    ) else {
        return Err("the calibration names no image size".into());
    };
    if stream.is_empty() || stream.contains('/') || stream.starts_with('.') {
        return Err(format!("`{stream}` cannot name a calibration"));
    }
    let dir = root.join(stream);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(format!("{width}x{height}.json"));
    let tmp = dir.join(format!("{width}x{height}.json.tmp"));
    let bytes = serde_json::to_vec_pretty(calibration).map_err(|e| e.to_string())?;
    let written = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        File::open(&dir)?.sync_all()
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(path)
}

/// The newest saved calibration of `stream`, if any.
pub fn newest(root: &Path, stream: &str) -> Option<Value> {
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(root.join(stream))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    files.sort();
    let (_, path) = files.pop()?;
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// `calibration.get`: the saved calibration of a camera (a stream, or a camera whose stream is
/// found as `calibration.start` finds it) at `width` x `height`, or its newest when they are 0.
fn get(root: &Path, styx_dir: &Path, args: &Value) -> Result<Value, String> {
    let camera = text(args, "camera");
    let stream = if !camera.is_empty() && root.join(&camera).is_dir() {
        camera.clone()
    } else {
        stream_of(&resolve_socket(styx_dir, &camera)?)
    };
    let size = |key: &str| args.get(key).and_then(Value::as_u64).unwrap_or(0);
    let (width, height) = (size("width"), size("height"));
    let calibration = if width == 0 && height == 0 {
        newest(root, &stream)
    } else {
        fs::read(root.join(&stream).join(format!("{width}x{height}.json")))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    };
    let calibration = calibration.ok_or_else(|| {
        if width == 0 && height == 0 {
            format!("no calibration is saved for `{stream}`")
        } else {
            format!("no calibration is saved for `{stream}` at {width}x{height}")
        }
    })?;
    Ok(json!({
        "camera": stream,
        "width": calibration["width"],
        "height": calibration["height"],
        "calibration": calibration,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("helios-cal-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn a_camera_resolves_to_the_stream_the_tag_graph_uses() {
        let styx = scratch("styx");
        for name in [
            "cam0.raw.sock",
            "cam0.isp0.sock",
            "cam0.isp1.sock",
            "cam1.isp0.sock",
        ] {
            fs::write(styx.join(name), b"").unwrap();
        }
        let pick = |camera: &str| resolve_socket(&styx, camera).map(|s| stream_of(&s));
        assert_eq!(pick("cam0").unwrap(), "cam0.isp1");
        assert_eq!(pick("cam0.isp0").unwrap(), "cam0.isp0");
        assert_eq!(pick("cam1").unwrap(), "cam1.isp0");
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
        assert_eq!(parsed.graph.edges.len(), 7);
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
    /// drop reaches the node. Held, the second drop never did (Eidos c573d4d7).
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
                        policy: EdgePolicyDoc::LatestOnly,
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
}
