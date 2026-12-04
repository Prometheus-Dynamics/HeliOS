use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use orion::actions::{ActionCall, Outcome, Target};
use orion::provider::ResourceState;
use orion::topics::{Back, FieldId, FieldType, Status, Subscriber, TopicsUnder, Under};
use orion::types::ResourceName;
use orion::{Address, Options, Orion, Patience};
use orion_msg_topics::Declare;
use orion_wire::Decode;
use serde::Serialize;
use serde_json::{Value, json};

use crate::describe::{
    DeviceDesc, base64_encode, extract_image_payload, parse_boots_text, parse_describe,
    transform_slots_json,
};

const FEED_KEPT: usize = 512;
const POLL_WAIT: Duration = Duration::from_secs(20);
const FAST_TICK: Duration = Duration::from_millis(33);
const FULL_TICK: Duration = Duration::from_secs(1);
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_EDITOR_BYTES: usize = 256 * 1024;
const HISTORY_LEN: usize = 60;
const LOG_RING_MAX: usize = 240;
const MAX_PIXELS_PER_CALL: usize = 14;

#[derive(Clone, Debug, Serialize)]
pub struct Update {
    pub topic: String,
    pub data: Value,
}

#[derive(Default)]
struct FeedState {
    last: u64,
    kept: VecDeque<(u64, Update)>,
}

#[derive(Default)]
struct Feed {
    state: Mutex<FeedState>,
    changed: Condvar,
}

impl Feed {
    fn push(&self, update: Update) -> u64 {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.last += 1;
        let seq = state.last;
        state.kept.push_back((seq, update));
        while state.kept.len() > FEED_KEPT {
            state.kept.pop_front();
        }
        self.changed.notify_all();
        seq
    }

    fn last(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).last
    }

    fn after(&self, after: u64, shutdown: &AtomicBool) -> Value {
        let deadline = Instant::now() + POLL_WAIT;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let oldest = state
                .kept
                .front()
                .map_or(state.last + 1, |(number, _)| *number);
            if after > state.last || after + 1 < oldest {
                return json!({ "resync": true, "last": state.last });
            }
            if after < state.last {
                let updates: Vec<&Update> = state
                    .kept
                    .iter()
                    .filter(|(n, _)| *n > after)
                    .map(|(_, u)| u)
                    .collect();
                return json!({ "last": state.last, "updates": updates });
            }
            if shutdown.load(Ordering::Relaxed) {
                return json!({ "last": state.last, "updates": [] });
            }
            let now = Instant::now();
            if now >= deadline {
                return json!({ "last": state.last, "updates": [] });
            }
            let wait = (deadline - now).min(Duration::from_millis(500));
            state = self
                .changed
                .wait_timeout(state, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

enum WorkerCmd {
    CameraFrame {
        topic: String,
        field: String,
        reply: mpsc::Sender<Result<Value, String>>,
    },
    Action {
        action: String,
        args: Option<Value>,
        reply: mpsc::Sender<Result<String, String>>,
    },
    Locate {
        reply: mpsc::Sender<Result<String, String>>,
    },
    RingSet {
        pixels: Vec<[u8; 4]>,
        resource: Option<String>,
        reply: mpsc::Sender<Result<Value, String>>,
    },
    PowerSwitchSet {
        resource: String,
        on: bool,
        reply: mpsc::Sender<Result<String, String>>,
    },
    SlotCall {
        method: String,
        args: String,
        reply: mpsc::Sender<Result<String, String>>,
    },
    RefreshNow,
}

pub struct Bridge {
    version: String,
    feed: Arc<Feed>,
    topics: Arc<Mutex<BTreeMap<String, Value>>>,
    app_logs: Arc<Mutex<VecDeque<String>>>,
    orion_logs: Arc<Mutex<VecDeque<(u64, String)>>>,
    settings: Arc<Mutex<Value>>,
    cmd_tx: mpsc::Sender<WorkerCmd>,
}

impl Bridge {
    pub fn start(version: &str, shutdown: Arc<AtomicBool>) -> Arc<Self> {
        let feed = Arc::new(Feed::default());
        let topics = Arc::new(Mutex::new(BTreeMap::new()));
        let app_logs = Arc::new(Mutex::new(VecDeque::new()));
        let orion_logs = Arc::new(Mutex::new(VecDeque::new()));
        let settings = Arc::new(Mutex::new(json!({
            "keep_last": 3,
            "security": false,
            "channel": "next",
            "theme": "dark",
        })));

        // Seed initial shell topics so the UI renders immediately even before Orion answers.
        {
            let mut map = topics.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                "inventory".into(),
                json!({ "devices": [], "robots": [], "activity": [] }),
            );
            map.insert(
                "scan".into(),
                json!({ "paused": false, "links": [], "first_round_done": true, "problems": [] }),
            );
            map.insert("jobs".into(), json!([]));
            map.insert(
                "settings".into(),
                settings.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            );
        }

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let bridge = Arc::new(Self {
            version: version.to_owned(),
            feed: Arc::clone(&feed),
            topics: Arc::clone(&topics),
            app_logs: Arc::clone(&app_logs),
            orion_logs: Arc::clone(&orion_logs),
            settings: Arc::clone(&settings),
            cmd_tx,
        });

        let worker_bridge = Arc::clone(&bridge);
        let _ = thread::Builder::new()
            .name("helios-orion".into())
            .spawn(move || run_orion_worker(worker_bridge, cmd_rx, shutdown));

        bridge
    }

    pub fn log_line(&self, line: &str) {
        let mut logs = self.app_logs.lock().unwrap_or_else(|e| e.into_inner());
        logs.push_back(format!("[{}] {line}", now_ms()));
        while logs.len() > LOG_RING_MAX {
            logs.pop_front();
        }
    }

    fn publish(&self, topic: &str, data: Value) {
        {
            let mut map = self.topics.lock().unwrap_or_else(|e| e.into_inner());
            if data.is_null() {
                map.remove(topic);
            } else {
                map.insert(topic.to_owned(), data.clone());
            }
        }
        self.feed.push(Update {
            topic: topic.to_owned(),
            data,
        });
    }

    pub fn updates_after(&self, after: u64, shutdown: &AtomicBool) -> Value {
        self.feed.after(after, shutdown)
    }

    pub fn handle_call(&self, name: &str, args: Value) -> Value {
        match self.dispatch_call(name, args) {
            Ok(ok) => json!({ "ok": ok, "last": self.feed.last() }),
            Err(err) => {
                self.log_line(&format!("CALL_ERR {name}: {err}"));
                json!({ "error": err })
            }
        }
    }

    fn dispatch_call(&self, name: &str, args: Value) -> Result<Value, String> {
        match name {
            "snapshot" => {
                let topics = self
                    .topics
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                Ok(json!({
                    "version": self.version,
                    "mode": "real",
                    "topics": topics,
                }))
            }
            "scan.now" => {
                let _ = self.cmd_tx.send(WorkerCmd::RefreshNow);
                Ok(Value::Null)
            }
            "scan.pause" | "scan.resume" | "board.close" | "board.busy.stop"
            | "log.first_paint" => Ok(Value::Null),
            "board.open" => {
                let _ = self.cmd_tx.send(WorkerCmd::RefreshNow);
                Ok(Value::Null)
            }
            "log.ui_error" => {
                let place = args.get("place").and_then(Value::as_str).unwrap_or("ui");
                let msg = args.get("message").and_then(Value::as_str).unwrap_or("");
                self.log_line(&format!("UI_ERROR [{place}] {msg}"));
                Ok(Value::Null)
            }
            "log.breadcrumb" => {
                let msg = args.get("message").and_then(Value::as_str).unwrap_or("");
                if !msg.is_empty() {
                    self.log_line(&format!("BREADCRUMB {msg}"));
                }
                Ok(Value::Null)
            }
            "support.logs" => {
                let logs = self.app_logs.lock().unwrap_or_else(|e| e.into_inner());
                let lines: Vec<String> = logs.iter().cloned().collect();
                Ok(json!({
                    "path": "/var/log/helios-api.log",
                    "lines": lines,
                    "text": lines.join("\n"),
                }))
            }
            "settings.set" => {
                if let Some(obj) = args.as_object() {
                    let mut cur = self.settings.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(cur_obj) = cur.as_object_mut() {
                        for (k, v) in obj {
                            cur_obj.insert(k.clone(), v.clone());
                        }
                    }
                    let next = cur.clone();
                    drop(cur);
                    self.publish("settings", next);
                }
                Ok(Value::Null)
            }
            "board.camera.frame" => {
                let topic = args
                    .get("topic")
                    .and_then(Value::as_str)
                    .unwrap_or("styx.cam0.preview")
                    .to_owned();
                let field = args
                    .get("field")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let (tx, rx) = mpsc::channel();
                self.cmd_tx
                    .send(WorkerCmd::CameraFrame {
                        topic,
                        field,
                        reply: tx,
                    })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                rx.recv_timeout(Duration::from_secs(3))
                    .map_err(|_| "timed out reading camera frame".to_owned())?
            }
            "board.action" => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "board.action requires `action`".to_owned())?
                    .to_owned();
                let raw_args = args.get("args").cloned();
                let (tx, rx) = mpsc::channel();
                self.cmd_tx
                    .send(WorkerCmd::Action {
                        action,
                        args: raw_args,
                        reply: tx,
                    })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                let out = rx
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|_| "timed out waiting for board action".to_owned())??;
                Ok(Value::String(out))
            }
            "board.locate" => {
                let (tx, rx) = mpsc::channel();
                self.cmd_tx
                    .send(WorkerCmd::Locate { reply: tx })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                let out = rx
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|_| "timed out locating board".to_owned())??;
                Ok(Value::String(out))
            }
            "board.ring.set" => {
                let raw_pixels = args
                    .get("pixels")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "board.ring.set requires `pixels` array".to_owned())?;
                let mut pixels = Vec::with_capacity(raw_pixels.len());
                for p in raw_pixels {
                    let arr = p
                        .as_array()
                        .ok_or_else(|| "each pixel must be [r,g,b,w]".to_owned())?;
                    if arr.len() != 4 {
                        return Err("each pixel must have 4 components [r,g,b,w]".to_owned());
                    }
                    let mut rgbw = [0u8; 4];
                    for (i, ch) in arr.iter().enumerate() {
                        rgbw[i] = ch
                            .as_u64()
                            .and_then(|n| u8::try_from(n).ok())
                            .ok_or_else(|| "pixel channel must be 0..=255".to_owned())?;
                    }
                    pixels.push(rgbw);
                }
                if pixels.is_empty() || pixels.len() > 256 {
                    return Err("pixels must contain between 1 and 256 RGBW entries".to_owned());
                }
                let resource = args
                    .get("resource")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let (tx, rx) = mpsc::channel();
                self.cmd_tx
                    .send(WorkerCmd::RingSet {
                        pixels,
                        resource,
                        reply: tx,
                    })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                rx.recv_timeout(Duration::from_secs(6))
                    .map_err(|_| "timed out writing LED ring".to_owned())?
            }
            "board.power_switch.set" => {
                let resource = args
                    .get("resource")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "board.power_switch.set requires `resource`".to_owned())?
                    .to_owned();
                let on = args
                    .get("on")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| "board.power_switch.set requires `on`".to_owned())?;
                let (tx, rx) = mpsc::channel();
                self.cmd_tx
                    .send(WorkerCmd::PowerSwitchSet {
                        resource,
                        on,
                        reply: tx,
                    })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                let out = rx
                    .recv_timeout(Duration::from_secs(6))
                    .map_err(|_| "timed out toggling power switch".to_owned())??;
                Ok(Value::String(out))
            }
            "board.slots.default"
            | "board.slots.remove"
            | "board.slots.pin"
            | "board.slots.unpin"
            | "board.slots.confirm"
            | "board.slots.rollback"
            | "board.slots.keep" => {
                let (method, slot_args) = match name {
                    "board.slots.default" => (
                        "set_default",
                        args.get("slot")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                    "board.slots.remove" => (
                        "remove",
                        args.get("slot")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ),
                    "board.slots.pin" => (
                        "pin",
                        format!(
                            "{} true",
                            args.get("slot").and_then(Value::as_str).unwrap_or("")
                        ),
                    ),
                    "board.slots.unpin" => (
                        "pin",
                        format!(
                            "{} false",
                            args.get("slot").and_then(Value::as_str).unwrap_or("")
                        ),
                    ),
                    "board.slots.confirm" => ("confirm", String::new()),
                    "board.slots.rollback" => ("rollback", String::new()),
                    "board.slots.keep" => (
                        "set_keep",
                        args.get("keep")
                            .and_then(Value::as_u64)
                            .unwrap_or(3)
                            .to_string(),
                    ),
                    _ => unreachable!(),
                };
                let (tx, rx) = mpsc::channel();
                self.cmd_tx
                    .send(WorkerCmd::SlotCall {
                        method: method.to_owned(),
                        args: slot_args,
                        reply: tx,
                    })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                let out = rx
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|_| "timed out on slot operation".to_owned())??;
                Ok(Value::String(out))
            }
            "board.logs.fetch" => {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map_or(300, |n| (n as usize).clamp(20, 2000));
                Ok(self.fetch_local_logs(limit))
            }
            "board.files.roots" => Ok(local_file_roots()),
            "board.files.list" => {
                let root = args.get("root").and_then(Value::as_str).unwrap_or("");
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                local_files_list(root, path)
            }
            "board.files.read" => {
                let root = args.get("root").and_then(Value::as_str).unwrap_or("");
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                local_files_read(root, path)
            }
            "board.files.write" => {
                let root = args.get("root").and_then(Value::as_str).unwrap_or("");
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                local_files_write(root, path, text)
            }
            "board.files.mkdir" => {
                let root = args.get("root").and_then(Value::as_str).unwrap_or("");
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                local_files_mkdir(root, path)
            }
            "board.files.remove" => {
                let root = args.get("root").and_then(Value::as_str).unwrap_or("");
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                local_files_remove(root, path)
            }
            "board.files.rename" => {
                let root = args.get("root").and_then(Value::as_str).unwrap_or("");
                let from = args.get("from").and_then(Value::as_str).unwrap_or("");
                let to = args.get("to").and_then(Value::as_str).unwrap_or("");
                local_files_rename(root, from, to)
            }
            _ => Err(format!("`{name}` is not available in on-board web mode")),
        }
    }

    fn fetch_local_logs(&self, limit: usize) -> Value {
        let mut entries: Vec<Value> = Vec::new();
        let mut files_read: Vec<String> = Vec::new();

        {
            let orion_logs = self.orion_logs.lock().unwrap_or_else(|e| e.into_inner());
            for (_, text) in orion_logs.iter() {
                entries.push(json!({
                    "source": "orion.log",
                    "unit": infer_unit(text),
                    "level": infer_level(text),
                    "text": text,
                }));
            }
        }

        for dir in ["/data/logs", "/var/log"] {
            let Ok(rd) = fs::read_dir(dir) else { continue };
            for item in rd.flatten().take(8) {
                let p = item.path();
                if !p.is_file() {
                    continue;
                }
                let fname = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !(fname.ends_with(".log")
                    || fname.ends_with(".txt")
                    || fname.contains("dmesg")
                    || fname.contains("kern")
                    || fname.contains("messages"))
                {
                    continue;
                }
                let Ok(bytes) = fs::read(&p) else { continue };
                let slice = if bytes.len() > 64 * 1024 {
                    &bytes[bytes.len() - 64 * 1024..]
                } else {
                    &bytes
                };
                let text = String::from_utf8_lossy(slice);
                let src = p.display().to_string();
                files_read.push(src.clone());
                for line in text.lines().filter(|l| !l.trim().is_empty()).take(limit) {
                    entries.push(json!({
                        "source": src,
                        "unit": infer_unit(line),
                        "level": infer_level(line),
                        "text": line.trim_end(),
                    }));
                }
            }
        }

        if entries.len() > limit {
            entries.drain(0..entries.len() - limit);
        }
        json!({
            "entries": entries,
            "roots_checked": ["orion.log", "/data/logs", "/var/log"],
            "files_read": files_read,
        })
    }
}

struct SessionState {
    board_id: String,
    is_local: bool,
    device_json: Value,
    topics: BTreeMap<String, Subscriber>,
    preview_watches: Vec<TopicsUnder>,
    descriptions: BTreeMap<String, DeviceDesc>,
    history: BTreeMap<(String, String), VecDeque<f64>>,
    styx_cameras: Vec<String>,
    slots_resource: Option<String>,
    ring_resource: Option<String>,
    log_sub: Option<Subscriber>,
    slots_cache: Value,
    last_slots_at: Option<Instant>,
    said: Option<Value>,
}

fn run_orion_worker(
    bridge: Arc<Bridge>,
    cmd_rx: mpsc::Receiver<WorkerCmd>,
    shutdown: Arc<AtomicBool>,
) {
    let addr = match env::var("HELIOS_ORION_ADDR") {
        Ok(raw) if !raw.trim().is_empty() => match raw.trim().parse::<Address>() {
            Ok(parsed) => parsed,
            Err(err) => {
                bridge.log_line(&format!("invalid HELIOS_ORION_ADDR {raw:?}: {err}"));
                Address::default()
            }
        },
        _ => Address::default(),
    };

    while !shutdown.load(Ordering::Relaxed) {
        let opts = Options {
            patience: Patience::Within(Duration::from_secs(3)),
            ..Options::default()
        };
        let orion = match Orion::connect_with(&addr, "helios-api", opts) {
            Ok(client) => client,
            Err(err) => {
                bridge.log_line(&format!("orion connect retry ({addr}): {err}"));
                drain_cmds_disconnected(&cmd_rx);
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };

        bridge.log_line(&format!("connected to Orion ({addr})"));
        let mut state = match init_session(&orion, &bridge, &addr) {
            Ok(s) => s,
            Err(err) => {
                bridge.log_line(&format!("orion session init failed: {err}"));
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };

        let mut last_full = Instant::now() - FULL_TICK;
        let mut last_fast = Instant::now() - FAST_TICK;

        while !shutdown.load(Ordering::Relaxed) {
            let mut force_full = false;
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    WorkerCmd::RefreshNow => {
                        force_full = true;
                    }
                    WorkerCmd::CameraFrame {
                        topic,
                        field,
                        reply,
                    } => {
                        let res = handle_camera_frame(&orion, &mut state, &topic, &field);
                        let _ = reply.send(res);
                    }
                    WorkerCmd::Action {
                        action,
                        args,
                        reply,
                    } => {
                        let res = handle_action(&orion, &state, &action, args);
                        record_said(&mut state, &action, &res);
                        let _ = reply.send(res);
                        force_full = true;
                    }
                    WorkerCmd::Locate { reply } => {
                        let res = handle_locate(&orion, &state);
                        record_said(&mut state, "locate", &res);
                        let _ = reply.send(res);
                        force_full = true;
                    }
                    WorkerCmd::RingSet {
                        pixels,
                        resource,
                        reply,
                    } => {
                        let res = handle_ring_set(&orion, &state, &pixels, resource.as_deref());
                        let _ = reply.send(res);
                    }
                    WorkerCmd::PowerSwitchSet {
                        resource,
                        on,
                        reply,
                    } => {
                        let arg = if on {
                            b"true".as_slice()
                        } else {
                            b"false".as_slice()
                        };
                        let res = call_lemnos_method(
                            &orion,
                            &resource,
                            "power-switch/1",
                            "set",
                            arg,
                            Duration::from_secs(4),
                        )
                        .map(|_| {
                            if on {
                                "turned on".into()
                            } else {
                                "turned off".into()
                            }
                        });
                        record_said(&mut state, &format!("{resource} power"), &res);
                        let _ = reply.send(res);
                        force_full = true;
                    }
                    WorkerCmd::SlotCall {
                        method,
                        args,
                        reply,
                    } => {
                        let res = handle_slot_call(&orion, &state, &method, &args);
                        record_said(&mut state, &format!("slots.{method}"), &res);
                        state.last_slots_at = None;
                        let _ = reply.send(res);
                        force_full = true;
                    }
                }
            }

            if let Err(err) = orion.pump(Duration::ZERO) {
                bridge.log_line(&format!("orion connection lost: {err}"));
                break;
            }

            if force_full || last_full.elapsed() >= FULL_TICK {
                if let Err(err) = publish_full(&orion, &bridge, &mut state) {
                    bridge.log_line(&format!("orion read error: {err}"));
                    break;
                }
                last_full = Instant::now();
                last_fast = Instant::now();
            } else if last_fast.elapsed() >= FAST_TICK {
                publish_fast(&bridge, &mut state);
                last_fast = Instant::now();
            }

            thread::sleep(Duration::from_millis(12));
        }
    }
}

fn drain_cmds_disconnected(rx: &mpsc::Receiver<WorkerCmd>) {
    while let Ok(cmd) = rx.try_recv() {
        let msg = "local Orion daemon is not answering yet".to_owned();
        match cmd {
            WorkerCmd::CameraFrame { reply, .. } | WorkerCmd::RingSet { reply, .. } => {
                let _ = reply.send(Err(msg));
            }
            WorkerCmd::Action { reply, .. }
            | WorkerCmd::Locate { reply }
            | WorkerCmd::PowerSwitchSet { reply, .. }
            | WorkerCmd::SlotCall { reply, .. } => {
                let _ = reply.send(Err(msg));
            }
            WorkerCmd::RefreshNow => {}
        }
    }
}

fn init_session(orion: &Orion, bridge: &Bridge, addr: &Address) -> Result<SessionState, String> {
    let node = orion.node().map_err(|e| e.to_string())?;
    let fact = |k: &str| -> Option<String> {
        node.facts
            .iter()
            .find(|f| f.name == k)
            .and_then(|f| std::str::from_utf8(&f.value).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };

    let family = fact("family")
        .or_else(|| fact("board"))
        .unwrap_or_else(|| "raze".to_owned());
    let serial = fact("serial")
        .or_else(|| fact("hardware_serial"))
        .unwrap_or_else(|| node.name.clone());
    let board_id = format!("{family}:{serial}");
    let display_name = fact("hostname")
        .or_else(|| fact("product"))
        .unwrap_or_else(|| node.name.clone());
    let product = fact("product").unwrap_or_else(|| "helios-raze".to_owned());
    let model = fact("model").unwrap_or_else(|| "HeliOS Raze".to_owned());
    let version = fact("version")
        .or_else(|| fact("slot"))
        .unwrap_or_else(|| bridge.version.clone());
    let mut versions = serde_json::Map::new();
    versions.insert("product".into(), json!(product));
    versions.insert("version".into(), json!(version));
    if let Some(slot) = fact("slot") {
        versions.insert("slot".into(), json!(slot));
    }

    let mut attributes = serde_json::Map::new();
    for f in &node.facts {
        if let Ok(text) = std::str::from_utf8(&f.value) {
            attributes.insert(f.name.clone(), json!(text));
        }
    }

    let now = now_ms();
    let device_json = json!({
        "id": board_id,
        "key": { "family": family, "serial": serial },
        "name": display_name,
        "identity": {
            "key": { "family": family, "serial": serial },
            "model": model,
            "state": node.state().unwrap_or("running"),
            "lemnos": { "state": "answering" },
            "versions": versions,
            "name": node.name,
            "link": "local-orion",
            "address": addr.to_string(),
            "attributes": attributes,
        },
        "presence": "online",
        "health": "ok",
        "links": [{
            "link": "local-orion",
            "kind": { "kind": "ethernet" },
            "address": addr.to_string(),
            "last_seen_ms": now,
        }],
        "first_seen_ms": now,
        "last_seen_ms": now,
        "label": Value::Null,
        "robot": Value::Null,
        "shown": [
            "info", "telemetry", "actions", "logs", "hardware-control", "slots", "files"
        ],
        "offers_reported": true,
        "model_name": model,
        "role": Value::Null,
        "default_version": version,
        "serial": serial,
        "ip": fact("ip"),
        "mdns_host": fact("hostname").map(|h| format!("{h}.local")),
        "app_url": Value::Null,
    });

    bridge.publish(
        "inventory",
        json!({
            "devices": [device_json.clone()],
            "robots": [],
            "activity": [],
        }),
    );

    let mut preview_watches = Vec::new();
    for prefix in ["styx.", "camera."] {
        if let Ok(w) = orion.watch(prefix) {
            preview_watches.push(w);
        }
    }
    let log_sub = orion.subscribe("orion.log").ok();

    Ok(SessionState {
        board_id,
        is_local: !addr.to_string().contains("tcp://"),
        device_json,
        topics: BTreeMap::new(),
        preview_watches,
        descriptions: BTreeMap::new(),
        history: BTreeMap::new(),
        styx_cameras: Vec::new(),
        slots_resource: None,
        ring_resource: None,
        log_sub,
        slots_cache: Value::Null,
        last_slots_at: None,
        said: None,
    })
}

fn publish_full(orion: &Orion, bridge: &Bridge, state: &mut SessionState) -> Result<(), String> {
    let lemnos_resources = orion.resources("lemnos.").map_err(|e| e.to_string())?;
    let styx_resources = orion.resources("styx.").unwrap_or_default();

    let mut hardware: Vec<Value> = Vec::new();
    let mut cameras: Vec<Value> = Vec::new();
    let mut seen_cam_topics: BTreeSet<(String, String)> = BTreeSet::new();
    let mut actions: Vec<Value> = Vec::new();
    let mut seen_actions: BTreeSet<String> = BTreeSet::new();
    let mut ok_count = 0usize;
    let mut total_count = 0usize;
    let mut health_issues: Vec<Value> = Vec::new();
    let mut ring_json = Value::Null;
    let mut listed: BTreeSet<String> = BTreeSet::new();
    state.slots_resource = None;
    state.ring_resource = None;

    for res in &lemnos_resources {
        if res.kind != "lemnos.device" {
            continue;
        }
        listed.insert(res.name.clone());

        if !state.descriptions.contains_key(&res.name)
            && let Ok(bytes) =
                call_lemnos_raw(orion, &res.name, b"describe", Duration::from_secs(2))
            && let Ok(text) = std::str::from_utf8(&bytes)
            && let Some(parsed) = parse_describe(text)
        {
            state.descriptions.insert(res.name.clone(), parsed);
        }

        let mut field_values: BTreeMap<String, (Option<f64>, Option<String>)> = BTreeMap::new();
        let mut device_health: Option<String> = None;
        let mut device_health_reason: Option<String> = None;

        for tname in &res.topics {
            if !state.topics.contains_key(tname) {
                let back = Back {
                    within: Duration::ZERO,
                    count: 1,
                    after: None,
                };
                if let Ok(sub) = orion
                    .subscribe_back(tname, &back)
                    .or_else(|_| orion.subscribe(tname))
                {
                    state.topics.insert(tname.clone(), sub);
                }
            }
            if let Some(sub) = state.topics.get_mut(tname) {
                let (vals, bytes_fields) = read_topic_fields(sub);
                for bfield in bytes_fields {
                    if seen_cam_topics.insert((tname.clone(), bfield.clone())) {
                        cameras.push(json!({
                            "id": tname,
                            "name": tname.trim_start_matches("lemnos.").trim_end_matches(".preview"),
                            "kind": "topic",
                            "topic": tname,
                            "field": bfield,
                            "live": sub.status() == Status::Live,
                        }));
                    }
                }
                if tname.ends_with(".health") {
                    for (fname, (_, txt)) in &vals {
                        if fname == "health" || fname == "status" {
                            device_health = txt.clone();
                        } else if fname == "reason" {
                            device_health_reason = txt.clone();
                        }
                    }
                } else {
                    for (fname, val) in vals {
                        if fname != "live" && fname != "generation" {
                            field_values.insert(fname, val);
                        }
                    }
                }
            }
        }

        let desc = state.descriptions.get(&res.name);
        let short_name = res.name.trim_start_matches("lemnos.");
        let shown = desc
            .and_then(|d| d.label.clone())
            .unwrap_or_else(|| short_name.to_owned());
        let contracts = desc.map(|d| d.contracts.clone()).unwrap_or_default();

        if contracts.iter().any(|c| c.starts_with("system.slots/")) {
            state.slots_resource = Some(res.name.clone());
        }
        if let Some(tag) = contracts.iter().find(|c| c.starts_with("pixels/")) {
            state.ring_resource = Some(res.name.clone());
            let count = field_values
                .iter()
                .find_map(|(k, (num, _))| {
                    let lo = k.to_ascii_lowercase();
                    if matches!(lo.as_str(), "pixels" | "pixel_count" | "count" | "leds") {
                        num.map(|v| (v.round() as usize).clamp(1, 256))
                    } else {
                        None
                    }
                })
                .unwrap_or(16);
            ring_json = json!({
                "resource": res.name,
                "contract": tag,
                "pixel_count": count,
            });
        }

        if let Some(d) = desc {
            for m in &d.methods {
                if !m.contract.starts_with("system.") {
                    continue;
                }
                let base = m.contract.split('/').next().unwrap_or(&m.contract);
                let aname = format!("{base}.{}", m.name);
                if seen_actions.insert(aname.clone()) {
                    actions.push(json!({
                        "name": aname,
                        "label": m.label,
                        "description": Value::Null,
                        "direct": m.job == Some(false),
                        "args": m.params_count,
                    }));
                }
            }
        }

        let mut readings: Vec<Value> = Vec::new();
        let mut all_names: BTreeSet<String> = field_values.keys().cloned().collect();
        if let Some(d) = desc {
            for k in d.items.keys() {
                all_names.insert(k.clone());
            }
        }
        for rname in all_names {
            let (mut num, txt) = field_values.get(&rname).cloned().unwrap_or((None, None));
            if num.is_none()
                && state.is_local
                && res.name == "lemnos.stats"
                && rname == "mem_total_kib"
            {
                num = read_local_mem_total_kib();
            }
            let item = desc.and_then(|d| d.items.get(&rname));
            let series: Vec<f64> = if let Some(v) = num {
                let q = state
                    .history
                    .entry((res.name.clone(), rname.clone()))
                    .or_default();
                q.push_back(v);
                while q.len() > HISTORY_LEN {
                    q.pop_front();
                }
                q.iter().copied().collect()
            } else {
                Vec::new()
            };
            readings.push(json!({
                "name": rname,
                "number": num,
                "text": txt,
                "unit": item.and_then(|i| i.unit.clone()),
                "kind": item.and_then(|i| i.reading.clone()),
                "item": item.and_then(|i| i.kind.clone()),
                "low": item.and_then(|i| i.min),
                "high": item.and_then(|i| i.max),
                "warn_low": item.and_then(|i| i.warn_low),
                "warn_high": item.and_then(|i| i.warn_high),
                "settable": item.and_then(|i| i.settable),
                "history": series,
            }));
        }

        let dev_state = desc
            .and_then(|d| d.state.clone())
            .unwrap_or_else(|| match res.state {
                ResourceState::Ready => "running".into(),
                ResourceState::Pending => "off".into(),
                _ => "retrying".into(),
            });
        let h = device_health.clone().unwrap_or_else(|| {
            if dev_state == "running" {
                "ok".into()
            } else {
                "degraded".into()
            }
        });
        total_count += 1;
        if h.eq_ignore_ascii_case("ok") || h.eq_ignore_ascii_case("healthy") {
            ok_count += 1;
        } else {
            health_issues.push(json!({
                "device": short_name,
                "health": h,
                "reason": device_health_reason,
            }));
        }

        hardware.push(json!({
            "name": res.name,
            "shown": shown,
            "bus": desc.and_then(|d| d.bus.clone()),
            "kind": desc.and_then(|d| d.kind.clone()),
            "state": dev_state,
            "reason": desc.and_then(|d| d.reason.clone()),
            "health": device_health,
            "health_reason": device_health_reason,
            "contracts": contracts,
            "listed": true,
            "not_answering_for": Value::Null,
            "readings": readings,
        }));
    }

    // Discover Styx cameras & bridge actions
    state.styx_cameras.clear();
    let mut cam_candidates: BTreeSet<String> = BTreeSet::new();
    for res in &styx_resources {
        if res.kind == "styx.camera"
            && let Some(cid) = res.name.strip_prefix("styx.")
        {
            state.styx_cameras.push(cid.to_owned());
        }
        for t in &res.topics {
            if t.contains("preview") || t.contains("frame") {
                cam_candidates.insert(t.clone());
            }
        }
    }
    if !styx_resources.is_empty() {
        for (aname, label) in [
            ("styx.list", "List Styx cameras"),
            ("styx.modes", "List sensor modes"),
            ("styx.switch_mode", "Switch sensor mode"),
            ("styx.controls", "List camera controls"),
            ("styx.set_control", "Set camera control"),
            ("styx.set_preview", "Tune live preview"),
            ("styx.set_isp_outputs", "Configure ISP outputs"),
            ("styx.record.start", "Start recording"),
            ("styx.record.stop", "Stop recording"),
            ("styx.record.status", "Recording status"),
        ] {
            if seen_actions.insert(aname.to_owned()) {
                actions.push(json!({
                    "name": aname,
                    "label": label,
                    "description": Value::Null,
                    "direct": true,
                    "args": 1,
                }));
            }
        }
    }

    for watch in &mut state.preview_watches {
        for _ in 0..64 {
            if matches!(watch.next(), Under::Empty) {
                break;
            }
        }
        for name in watch.names() {
            if name.ends_with(".preview") || name.contains("preview") {
                cam_candidates.insert(name.to_owned());
            }
        }
    }
    for res_name in &listed {
        if let Some(stem) = res_name.strip_prefix("lemnos.")
            && stem.starts_with("cam")
        {
            let cam_id = stem.split('-').next().unwrap_or(stem);
            if !cam_id.is_empty() {
                cam_candidates.insert(format!("styx.{cam_id}.preview"));
            }
        }
    }
    for cname in cam_candidates {
        if !state.topics.contains_key(&cname)
            && let Ok(sub) = orion.subscribe(&cname)
        {
            state.topics.insert(cname.clone(), sub);
        }
        if let Some(sub) = state.topics.get_mut(&cname) {
            let (_, bytes_fields) = read_topic_fields(sub);
            for bfield in bytes_fields {
                if seen_cam_topics.insert((cname.clone(), bfield.clone())) {
                    let label = cname
                        .trim_start_matches("styx.")
                        .trim_end_matches(".preview")
                        .to_owned();
                    cameras.push(json!({
                        "id": cname,
                        "name": label,
                        "kind": "topic",
                        "topic": cname,
                        "field": bfield,
                        "live": sub.status() == Status::Live,
                    }));
                }
            }
        }
    }

    // Drain Orion log lines
    if let Some(log_sub) = state.log_sub.as_mut() {
        let mut guard = bridge.orion_logs.lock().unwrap_or_else(|e| e.into_inner());
        while let orion::topics::Next::Sample(sample) = log_sub.next() {
            let text = String::from_utf8_lossy(sample.payload).trim().to_owned();
            if !text.is_empty() {
                guard.push_back((sample.time.as_nanos() / 1_000_000, text));
                while guard.len() > LOG_RING_MAX {
                    guard.pop_front();
                }
            }
        }
    }

    // Refresh slots every 5 s (or on demand)
    if state.slots_resource.is_some()
        && state
            .last_slots_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
    {
        state.last_slots_at = Some(Instant::now());
        if let Some(res) = state.slots_resource.clone() {
            match call_lemnos_method(
                orion,
                &res,
                "system.slots/1",
                "list",
                &[],
                Duration::from_secs(3),
            ) {
                Ok(bytes) => {
                    let raw = String::from_utf8_lossy(&bytes);
                    if let Some(list_json) = transform_slots_json(&raw) {
                        if let Some(def_id) = list_json.get("default").and_then(Value::as_str)
                            && let Some(slots_arr) =
                                list_json.get("slots").and_then(Value::as_array)
                            && let Some(ver) = slots_arr
                                .iter()
                                .find(|s| s.get("id").and_then(Value::as_str) == Some(def_id))
                                .and_then(|s| s.get("version").and_then(Value::as_str))
                                .filter(|v| !v.is_empty())
                            && let Some(obj) = state.device_json.as_object_mut()
                        {
                            obj.insert("default_version".into(), json!(ver));
                        }
                        let mut slot_entry = json!({
                            "state": "ok",
                            "list": list_json,
                        });
                        if let Ok(boots_bytes) = call_lemnos_method(
                            orion,
                            &res,
                            "system.slots/1",
                            "boots",
                            &[],
                            Duration::from_secs(3),
                        ) {
                            let boots_text = String::from_utf8_lossy(&boots_bytes);
                            let boots = parse_boots_text(&boots_text);
                            if !boots.is_empty() {
                                slot_entry["boots"] = Value::Array(boots);
                            }
                        }
                        state.slots_cache = slot_entry;
                    }
                }
                Err(err) => {
                    state.slots_cache = json!({ "state": "error", "error": err });
                }
            }
        }
    }

    let health_status = if total_count == 0 {
        "unknown"
    } else if health_issues.is_empty() {
        "ok"
    } else {
        "degraded"
    };

    let log_lines: Vec<Value> = bridge
        .orion_logs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .take(120)
        .map(|(boot_ms, text)| json!({ "wall_ms": Value::Null, "boot_ms": boot_ms, "text": text }))
        .collect();

    let board_topic = format!("board:{}", state.board_id);
    bridge.publish(
        &board_topic,
        json!({
            "id": state.board_id,
            "reach": "orion",
            "read_ms": now_ms(),
            "said": state.said,
            "connection": { "live": true },
            "hardware": hardware,
            "health": {
                "status": health_status,
                "ok_count": ok_count,
                "total_count": total_count,
                "issues": health_issues,
            },
            "cameras": cameras,
            "units": ["lemnosd", "orion-comm", "styx-service", "styx-orion-bridge", "daedalusd", "helios-api", "kernel"],
            "ring": ring_json,
            "can_locate": !ring_json.is_null(),
            "logs": log_lines,
            "logs_missed": 0,
            "actions": actions,
            "slots": state.slots_cache,
        }),
    );

    // Keep inventory device fresh
    if let Some(obj) = state.device_json.as_object_mut() {
        obj.insert("last_seen_ms".into(), json!(now_ms()));
    }
    bridge.publish(
        "inventory",
        json!({
            "devices": [state.device_json.clone()],
            "robots": [],
            "activity": [],
        }),
    );

    publish_fast(bridge, state);
    Ok(())
}

fn publish_fast(bridge: &Bridge, state: &mut SessionState) {
    let mut quat: Option<[f64; 4]> = None;
    let mut accel: Option<[f64; 3]> = None;
    let mut gyro: Option<[f64; 3]> = None;
    let mut mag: Option<[f64; 3]> = None;
    let mut euler_deg: Option<[f64; 3]> = None;
    let (mut qw, mut qx, mut qy, mut qz) = (None, None, None, None);
    let (mut ax, mut ay, mut az) = (None, None, None);
    let (mut gx, mut gy, mut gz) = (None, None, None);
    let (mut mx, mut my, mut mz) = (None, None, None);
    let (mut roll, mut pitch, mut yaw) = (None, None, None);
    let mut euler_is_rad = false;
    let mut euler_fused = false;
    let mut scalars = serde_json::Map::new();

    for (tname, sub) in &mut state.topics {
        if !tname.starts_with("lemnos.") || !tname.ends_with(".values") {
            continue;
        }
        let dev_name = tname.trim_end_matches(".values");
        let is_orient = dev_name.contains("orientation") || dev_name.contains("attitude");
        let desc = state.descriptions.get(dev_name);
        let (vals, _) = read_topic_fields(sub);
        for (fname, (num, _)) in vals {
            let Some(v) = num else { continue };
            if !v.is_finite() {
                continue;
            }
            let unit_lo = desc
                .and_then(|d| d.items.get(&fname))
                .and_then(|i| i.unit.as_deref())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            scalars.insert(format!("{dev_name}:{fname}"), json!(v));
            let lo = fname.to_ascii_lowercase();
            match lo.as_str() {
                "quaternion.w" | "qw" | "quat_w" | "orientation.w" => qw = Some(v),
                "quaternion.x" | "qx" | "quat_x" | "orientation.x" => qx = Some(v),
                "quaternion.y" | "qy" | "quat_y" | "orientation.y" => qy = Some(v),
                "quaternion.z" | "qz" | "quat_z" | "orientation.z" => qz = Some(v),
                "acceleration.x" | "accel_x" | "accel.x" | "ax" => ax = Some(v),
                "acceleration.y" | "accel_y" | "accel.y" | "ay" => ay = Some(v),
                "acceleration.z" | "accel_z" | "accel.z" | "az" => az = Some(v),
                "angular_rate.x" | "gyro_x" | "gyro.x" | "gx" => gx = Some(v),
                "angular_rate.y" | "gyro_y" | "gyro.y" | "gy" => gy = Some(v),
                "angular_rate.z" | "gyro_z" | "gyro.z" | "gz" => gz = Some(v),
                "magnetic_field.x" | "mag_x" | "mag.x" | "mx" => mx = Some(v),
                "magnetic_field.y" | "mag_y" | "mag.y" | "my" => my = Some(v),
                "magnetic_field.z" | "mag_z" | "mag.z" | "mz" => mz = Some(v),
                "roll" | "roll_rad" | "roll_deg" => {
                    roll = Some(v);
                    if is_orient {
                        euler_fused = true;
                    }
                    if unit_lo.contains("rad") || lo.ends_with("_rad") {
                        euler_is_rad = true;
                    }
                }
                "pitch" | "pitch_rad" | "pitch_deg" => {
                    pitch = Some(v);
                    if is_orient {
                        euler_fused = true;
                    }
                    if unit_lo.contains("rad") || lo.ends_with("_rad") {
                        euler_is_rad = true;
                    }
                }
                "yaw" | "yaw_rad" | "yaw_deg" => {
                    yaw = Some(v);
                    if is_orient {
                        euler_fused = true;
                    }
                    if unit_lo.contains("rad") || lo.ends_with("_rad") {
                        euler_is_rad = true;
                    }
                }
                _ => {}
            }
        }
    }

    if let (Some(w), Some(x), Some(y), Some(z)) = (qw, qx, qy, qz) {
        quat = Some([w, x, y, z]);
    }
    if let (Some(x), Some(y), Some(z)) = (ax, ay, az) {
        accel = Some([x, y, z]);
    }
    if let (Some(x), Some(y), Some(z)) = (gx, gy, gz) {
        gyro = Some([x, y, z]);
    }
    if let (Some(x), Some(y), Some(z)) = (mx, my, mz) {
        mag = Some([x, y, z]);
    }
    if roll.is_some() || pitch.is_some() || yaw.is_some() {
        let scale = if euler_is_rad {
            180.0 / std::f64::consts::PI
        } else {
            1.0
        };
        euler_deg = Some([
            roll.unwrap_or(0.0) * scale,
            pitch.unwrap_or(0.0) * scale,
            yaw.unwrap_or(0.0) * scale,
        ]);
    }

    bridge.publish(
        &format!("board_fast:{}", state.board_id),
        json!({
            "ts_ms": now_ms(),
            "live": true,
            "imu": {
                "quat": quat,
                "accel": accel,
                "gyro": gyro,
                "mag": mag,
                "euler": euler_deg,
                "euler_fused": euler_fused,
            },
            "scalars": Value::Object(scalars),
        }),
    );
}

type FieldValue = (Option<f64>, Option<String>);
type TopicReadResult = (Vec<(String, FieldValue)>, Vec<String>);

fn read_topic_fields(subscriber: &mut Subscriber) -> TopicReadResult {
    let declared: Vec<(String, FieldType)> = subscriber.with_declaration(|decl| {
        decl.and_then(|bytes| Declare::decode(bytes).ok())
            .map(|d| {
                d.fields
                    .iter()
                    .flatten()
                    .map(|f| (f.name.to_owned(), f.ty))
                    .collect()
            })
            .unwrap_or_default()
    });
    let mut vals = Vec::new();
    let mut bytes_fields = Vec::new();
    for (idx, (name, ty)) in declared.into_iter().enumerate() {
        if ty == FieldType::Bytes {
            bytes_fields.push(name);
            continue;
        }
        let Some(sample) = subscriber.latest(FieldId(idx as u16)) else {
            continue;
        };
        let p = sample.payload;
        let decoded = match ty {
            FieldType::Float => p
                .try_into()
                .ok()
                .map(|b| (Some(f64::from_le_bytes(b)), None)),
            FieldType::Int => p
                .try_into()
                .ok()
                .map(|b| (Some(i64::from_le_bytes(b) as f64), None)),
            FieldType::Bool => p
                .first()
                .map(|b| (None, Some(if *b != 0 { "on".into() } else { "off".into() }))),
            FieldType::Text => std::str::from_utf8(p)
                .ok()
                .map(|s| (None, Some(s.to_owned()))),
            _ => None,
        };
        if let Some(v) = decoded {
            vals.push((name, v));
        }
    }
    (vals, bytes_fields)
}

fn handle_camera_frame(
    orion: &Orion,
    state: &mut SessionState,
    topic: &str,
    field: &str,
) -> Result<Value, String> {
    let _ = orion.pump(Duration::ZERO);
    if !state.topics.contains_key(topic) {
        let sub = orion.subscribe(topic).map_err(|e| e.to_string())?;
        state.topics.insert(topic.to_owned(), sub);
    }
    let Some(sub) = state.topics.get_mut(topic) else {
        return Ok(Value::Null);
    };
    let declared: Vec<(String, FieldType)> = sub.with_declaration(|decl| {
        decl.and_then(|bytes| Declare::decode(bytes).ok())
            .map(|d| {
                d.fields
                    .iter()
                    .flatten()
                    .map(|f| (f.name.to_owned(), f.ty))
                    .collect()
            })
            .unwrap_or_default()
    });
    let Some((idx, _)) = declared
        .iter()
        .enumerate()
        .find(|(_, (name, ty))| *ty == FieldType::Bytes && (field.is_empty() || name == field))
    else {
        return Ok(Value::Null);
    };
    let Some(sample) = sub.latest(FieldId(idx as u16)) else {
        return Ok(Value::Null);
    };
    if sample.payload.len() > MAX_FRAME_BYTES {
        return Err(format!("camera frame exceeds {MAX_FRAME_BYTES} bytes"));
    }
    let (mime, img) = extract_image_payload(sample.payload)
        .ok_or_else(|| "camera frame is not JPEG/PNG/WebP/SPV1".to_owned())?;
    Ok(json!({
        "mime": mime,
        "data_base64": base64_encode(img),
        "bytes": img.len(),
        "at_ms": now_ms(),
    }))
}

fn handle_action(
    orion: &Orion,
    state: &SessionState,
    action: &str,
    raw_args: Option<Value>,
) -> Result<String, String> {
    // Route Styx actions (`styx.*`) directly to the Orion node action handler.
    if action.starts_with("styx.") {
        let payload = build_styx_payload(raw_args, &state.styx_cameras);
        let node = orion.welcomed().node;
        let mut run = orion
            .run(&ActionCall {
                name: action,
                target: Target::Node(node),
                args: payload.as_bytes(),
                deadline_ms: 0,
                detached: false,
            })
            .map_err(|e| e.to_string())?;
        let finished = run
            .finish(Duration::from_secs(6))
            .map_err(|e| e.to_string())?;
        return match finished.outcome {
            Outcome::Succeeded => {
                let out = String::from_utf8_lossy(&finished.output).trim().to_owned();
                Ok(if out.is_empty() { finished.detail } else { out })
            }
            other => {
                let d = finished.detail.trim();
                Err(if d.is_empty() {
                    format!("{action} returned {other:?}")
                } else {
                    d.to_owned()
                })
            }
        };
    }

    // Route Lemnos `system.<contract>.<method>` actions.
    if let Some((prefix, method)) = action.rsplit_once('.') {
        let wanted_tag = format!("{prefix}/1");
        if let Some((res_name, _)) = state
            .descriptions
            .iter()
            .find(|(_, d)| d.contracts.iter().any(|c| c == &wanted_tag))
        {
            let words = match raw_args {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s,
                Some(Value::Array(arr)) => arr
                    .into_iter()
                    .filter_map(|v| match v {
                        Value::String(s) => Some(s),
                        Value::Number(n) => Some(n.to_string()),
                        Value::Bool(b) => Some(b.to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(other) => other.to_string(),
            };
            let bytes = call_lemnos_method(
                orion,
                res_name,
                &wanted_tag,
                method,
                words.as_bytes(),
                Duration::from_secs(6),
            )?;
            return Ok(String::from_utf8_lossy(&bytes).trim().to_owned());
        }
    }

    Err(format!("this board does not offer `{action}`"))
}

fn build_styx_payload(raw_args: Option<Value>, known_cameras: &[String]) -> String {
    let raw_str = match raw_args {
        None | Some(Value::Null) => return "{}".to_owned(),
        Some(Value::String(s)) => s,
        Some(other) => other.to_string(),
    };
    let Ok(mut val) = serde_json::from_str::<Value>(&raw_str) else {
        return raw_str;
    };
    if let Some(obj) = val.as_object_mut()
        && let Some(cam) = obj.get("camera").and_then(Value::as_str).map(str::to_owned)
        && !known_cameras.is_empty()
        && !known_cameras.iter().any(|k| k == &cam)
        && let Some(matched) = known_cameras
            .iter()
            .find(|k| k.contains(&cam))
            .or_else(|| known_cameras.first())
    {
        obj.insert("camera".into(), json!(matched));
    }
    val.to_string()
}

fn handle_locate(orion: &Orion, state: &SessionState) -> Result<String, String> {
    let Some(res) = state.ring_resource.as_deref() else {
        return Err("this board has no addressable LED ring (pixels/1)".into());
    };
    let count = call_lemnos_method(
        orion,
        res,
        "pixels/1",
        "pixel_count",
        &[],
        Duration::from_secs(2),
    )
    .ok()
    .and_then(|b| String::from_utf8_lossy(&b).trim().parse::<usize>().ok())
    .map_or(16, |n| n.clamp(1, 256));
    let crimson = vec![[255_u8, 16, 16, 40]; count];
    let bright = vec![[255_u8, 255, 255, 220]; count];
    let off = vec![[0_u8, 0, 0, 0]; count];
    for _ in 0..4 {
        send_ring_pixels(orion, res, &crimson)?;
        thread::sleep(Duration::from_millis(120));
        send_ring_pixels(orion, res, &bright)?;
        thread::sleep(Duration::from_millis(100));
        send_ring_pixels(orion, res, &off)?;
        thread::sleep(Duration::from_millis(80));
    }
    Ok(format!(
        "flashed {} ({count} LEDs)",
        res.trim_start_matches("lemnos.")
    ))
}

fn handle_ring_set(
    orion: &Orion,
    state: &SessionState,
    pixels: &[[u8; 4]],
    resource: Option<&str>,
) -> Result<Value, String> {
    let res = resource
        .filter(|s| !s.trim().is_empty())
        .or(state.ring_resource.as_deref())
        .ok_or_else(|| "this board has no addressable LED ring (pixels/1)".to_owned())?;
    send_ring_pixels(orion, res, pixels)?;
    Ok(json!({ "ok": true, "resource": res, "count": pixels.len() }))
}

fn send_ring_pixels(orion: &Orion, resource: &str, pixels: &[[u8; 4]]) -> Result<(), String> {
    for (idx, chunk) in pixels.chunks(MAX_PIXELS_PER_CALL).enumerate() {
        let offset = idx * MAX_PIXELS_PER_CALL;
        let mut payload = String::with_capacity(8 + chunk.len() * 8);
        let _ = write!(payload, "{offset} ");
        for [r, g, b, w] in chunk {
            let _ = write!(payload, "{r:02x}{g:02x}{b:02x}{w:02x}");
        }
        call_lemnos_method(
            orion,
            resource,
            "pixels/1",
            "set",
            payload.as_bytes(),
            Duration::from_secs(3),
        )?;
    }
    call_lemnos_method(
        orion,
        resource,
        "pixels/1",
        "show",
        &[],
        Duration::from_secs(3),
    )?;
    Ok(())
}

fn handle_slot_call(
    orion: &Orion,
    state: &SessionState,
    method: &str,
    args: &str,
) -> Result<String, String> {
    let Some(res) = state.slots_resource.as_deref() else {
        return Err("this board does not offer system.slots/1".into());
    };
    let out = call_lemnos_method(
        orion,
        res,
        "system.slots/1",
        method,
        args.as_bytes(),
        Duration::from_secs(8),
    )?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

fn call_lemnos_method(
    orion: &Orion,
    resource: &str,
    contract: &str,
    method: &str,
    words: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let mut args = format!("{contract}:{method}").into_bytes();
    if !words.is_empty() {
        args.push(b' ');
        args.extend_from_slice(words);
    }
    call_lemnos_raw(orion, resource, &args, timeout)
}

fn call_lemnos_raw(
    orion: &Orion,
    resource: &str,
    args: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let target_name: ResourceName = resource
        .parse()
        .map_err(|_| format!("invalid resource `{resource}`"))?;
    let action_name = format!("{resource}.call");
    let mut run = orion
        .run(&ActionCall {
            name: &action_name,
            target: Target::Resource(target_name),
            args,
            deadline_ms: 0,
            detached: false,
        })
        .map_err(|e| e.to_string())?;
    let finished = run.finish(timeout).map_err(|e| e.to_string())?;
    match finished.outcome {
        Outcome::Succeeded => Ok(finished.output),
        other => {
            let d = finished.detail.trim();
            Err(if d.is_empty() {
                format!("{action_name} returned {other:?}")
            } else {
                d.to_owned()
            })
        }
    }
}

fn record_said(state: &mut SessionState, what: &str, res: &Result<String, String>) {
    let (ok, words) = match res {
        Ok(w) => (true, w.clone()),
        Err(w) => (false, w.clone()),
    };
    state.said = Some(json!({
        "what": what,
        "ok": ok,
        "words": words,
        "at_ms": now_ms(),
    }));
}

fn file_root_dir(root: &str) -> Option<(PathBuf, bool)> {
    let candidates: &[(&str, &str, bool)] = &[
        ("data", "/data", true),
        ("app", "/data/app", true),
        ("config", "/etc/styx", false),
        ("logs", "/var/log", false),
    ];
    for (name, path, writable) in candidates {
        if *name == root {
            let p = PathBuf::from(path);
            if p.is_dir() {
                return Some((p, *writable));
            }
        }
    }
    None
}

fn local_file_roots() -> Value {
    let mut roots = Vec::new();
    for name in ["data", "app", "config", "logs"] {
        if let Some((_, writable)) = file_root_dir(name) {
            roots.push(json!({ "name": name, "writable": writable }));
        }
    }
    json!({
        "offered": !roots.is_empty(),
        "roots": roots,
    })
}

fn safe_resolve(root: &str, rel: &str, need_write: bool) -> Result<PathBuf, String> {
    let (base, writable) =
        file_root_dir(root).ok_or_else(|| format!("unknown file root `{root}`"))?;
    if need_write && !writable {
        return Err(format!("root `{root}` is read-only"));
    }
    let clean = rel.trim_start_matches('/');
    let mut out = base.clone();
    if !clean.is_empty() {
        for comp in Path::new(clean).components() {
            match comp {
                Component::Normal(seg) => out.push(seg),
                Component::CurDir => {}
                _ => return Err("path traversal is not allowed".into()),
            }
        }
    }
    Ok(out)
}

fn local_files_list(root: &str, path: &str) -> Result<Value, String> {
    let dir = safe_resolve(root, path, false)?;
    let rd = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        let meta = item.metadata().ok();
        let kind = if meta.as_ref().is_some_and(|m| m.is_dir()) {
            "dir"
        } else {
            "file"
        };
        let size = meta.as_ref().map_or(0, |m| m.len());
        let mtime = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        entries.push((kind != "dir", name, kind, size, mtime));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(json!({
        "root": root,
        "path": path,
        "entries": entries.into_iter().map(|(_, name, kind, size, mtime)| json!({
            "name": name,
            "kind": kind,
            "size": size,
            "mtime": mtime,
            "too_long": false,
        })).collect::<Vec<_>>(),
    }))
}

fn local_files_read(root: &str, path: &str) -> Result<Value, String> {
    let file = safe_resolve(root, path, false)?;
    let bytes = fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    if bytes.len() > MAX_EDITOR_BYTES {
        return Err(format!("file exceeds {MAX_EDITOR_BYTES} byte editor limit"));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(json!({ "root": root, "path": path, "text": text }))
}

fn local_files_write(root: &str, path: &str, text: &str) -> Result<Value, String> {
    let file = safe_resolve(root, path, true)?;
    if text.len() > MAX_EDITOR_BYTES {
        return Err(format!("file exceeds {MAX_EDITOR_BYTES} byte editor limit"));
    }
    fs::write(&file, text.as_bytes()).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(json!({ "root": root, "path": path, "bytes": text.len() }))
}

fn local_files_mkdir(root: &str, path: &str) -> Result<Value, String> {
    let dir = safe_resolve(root, path, true)?;
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(Value::Null)
}

fn local_files_remove(root: &str, path: &str) -> Result<Value, String> {
    let target = safe_resolve(root, path, true)?;
    if target.is_dir() {
        fs::remove_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    } else {
        fs::remove_file(&target).map_err(|e| format!("{}: {e}", target.display()))?;
    }
    Ok(Value::Null)
}

fn local_files_rename(root: &str, from: &str, to: &str) -> Result<Value, String> {
    let src = safe_resolve(root, from, true)?;
    let dst = safe_resolve(root, to, true)?;
    fs::rename(&src, &dst).map_err(|e| format!("{}: {e}", src.display()))?;
    Ok(Value::Null)
}

fn infer_unit(line: &str) -> &'static str {
    let lo = line.to_ascii_lowercase();
    for unit in [
        "lemnosd",
        "styx-service",
        "styx-orion-bridge",
        "daedalusd",
        "orion-comm",
        "helios-api",
        "systemd",
        "kernel",
    ] {
        if lo.contains(unit) {
            return unit;
        }
    }
    "system"
}

fn infer_level(line: &str) -> &'static str {
    let up = line.to_ascii_uppercase();
    if up.contains("ERROR") || up.contains("FATAL") || up.contains("PANIC") {
        "ERROR"
    } else if up.contains("WARN") {
        "WARN"
    } else {
        "INFO"
    }
}

fn read_local_mem_total_kib() -> Option<f64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let val = rest.split_whitespace().next()?.parse::<f64>().ok()?;
            return Some(val);
        }
    }
    None
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
