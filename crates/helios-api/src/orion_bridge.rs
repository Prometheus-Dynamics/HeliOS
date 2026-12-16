use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use orion::actions::{ActionCall, Outcome, Target};
use orion::node::{Fact, HostNameNow, Nt4ConfigNow, Nt4ConfigUpdate};
use orion::provider::ResourceState;
use orion::topics::{
    Back, Field, FieldId, FieldType, OnSubscribe, Publisher, SampleTime, Status, Subscriber,
    TopicDecl,
};
use orion::types::ResourceName;
use orion::{Address, Options, Orion, Patience};
use orion_msg_topics::Declare;
use orion_wire::Decode;
use serde::Serialize;
use serde_json::{Value, json};

use crate::api;
use crate::describe::{
    DeviceDesc, PreviewFacts, base64_encode, extract_image_payload, parse_boots_text,
    parse_describe, preview_facts, transform_slots_json,
};
use crate::imu_fusion::{FusedAttitude, ImuFusion};
use crate::pipeline_bridge::PipelineBridge;

const FEED_KEPT: usize = 2048;
const POLL_WAIT: Duration = Duration::from_secs(20);
/// `board_fast` goes out with new samples of the board's Lemnos values (capped at ~60 Hz so
/// multi-sensor bursts never saturate the JSON feed), and at least every `FAST_TICK` (30 Hz).
const MIN_FAST_GAP: Duration = Duration::from_millis(16);
const FAST_TICK: Duration = Duration::from_millis(33);
/// How often the board's start (`system.start/1`) is asked while it is unknown or held.
const START_ASK_TICK: Duration = Duration::from_secs(3);
const FULL_TICK: Duration = Duration::from_secs(1);
/// How often a session reads the board's facts again, to see whether its serial changed.
const IDENTITY_TICK: Duration = Duration::from_secs(10);
/// How often the wait for the serial fact looks again, and how often it says it is still waiting.
const SERIAL_POLL: Duration = Duration::from_millis(500);
const SERIAL_SAY: Duration = Duration::from_secs(10);
const PEER_SCAN_TICK: Duration = Duration::from_secs(5);
/// Drop an on-demand Styx camera preview subscription once nobody has read a frame for this long,
/// so Styx's viewer count returns to 0 and idle JPEG encoding stops.
const PREVIEW_IDLE_DROP: Duration = Duration::from_secs(5);
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_EDITOR_BYTES: usize = 256 * 1024;
const HISTORY_LEN: usize = 60;
const LOG_RING_MAX: usize = 240;
const MAX_PIXELS_PER_CALL: usize = 14;
const MAX_PEERS: usize = 8;

#[derive(Clone, Debug, Serialize)]
pub struct Update {
    pub topic: String,
    pub data: Value,
}

struct FeedEntry {
    seq: u64,
    update: Update,
    /// Pre-serialized `{"topic":...,"data":...}` JSON encoded once outside the mutex so `/updates`
    /// never clones `serde_json::Value` trees or re-serializes per client under lock.
    json: Arc<String>,
}

/// Snapshot-style board topics where each entry replaces the previous snapshot of the same board
/// (superseded older ticks are coalesced on read so clients never burn CPU/bandwidth on stale frames).
#[inline]
fn is_coalescable_topic(topic: &str) -> bool {
    topic.starts_with("board_fast:") || topic.starts_with("board:")
}

#[derive(Default)]
struct FeedState {
    last: u64,
    kept: VecDeque<FeedEntry>,
}

#[derive(Default)]
struct Feed {
    state: Mutex<FeedState>,
    changed: Condvar,
}

impl Feed {
    fn push(&self, update: Update) -> u64 {
        let json: Arc<String> = Arc::new(
            serde_json::to_string(&update)
                .unwrap_or_else(|_| String::from(r#"{"topic":"","data":null}"#)),
        );
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.last += 1;
        let seq = state.last;
        state.kept.push_back(FeedEntry { seq, update, json });
        while state.kept.len() > FEED_KEPT {
            state.kept.pop_front();
        }
        self.changed.notify_all();
        seq
    }

    fn last(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).last
    }

    /// Waits up to `wait` for an update after `after`.
    fn wait(&self, after: u64, wait: Duration) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        drop(
            self.changed
                .wait_timeout_while(state, wait, |state| state.last == after),
        );
    }

    /// The newest number and the updates after `after`, oldest first, without waiting; `None` if some of
    /// them are no longer kept.
    fn since(&self, after: u64) -> (u64, Option<Vec<Update>>) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let oldest = state.kept.front().map_or(state.last + 1, |e| e.seq);
        if after > state.last || after + 1 < oldest {
            return (state.last, None);
        }
        let updates = state
            .kept
            .iter()
            .filter(|e| e.seq > after)
            .map(|e| e.update.clone())
            .collect();
        (state.last, Some(updates))
    }

    /// Returns a pre-encoded JSON body for `GET /updates?after=<n>` without cloning `Value` trees
    /// or running JSON serialization while holding the `Feed` mutex.
    fn after_json(&self, after: u64, shutdown: &AtomicBool) -> String {
        let deadline = Instant::now() + POLL_WAIT;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut num = core::fmt::NumBuffer::new();
        loop {
            let oldest = state.kept.front().map_or(state.last + 1, |e| e.seq);
            if after > state.last || after + 1 < oldest {
                let last = state.last;
                drop(state);
                let mut out = String::with_capacity(48);
                out.push_str(r#"{"resync":true,"last":"#);
                out.push_str(last.format_into(&mut num));
                out.push('}');
                return out;
            }
            if after < state.last {
                let last = state.last;
                // Collect cheap Arc<String> handles in O(N) reverse pass under lock, keeping only the
                // latest entry for coalescable board snapshot topics in chronological output order.
                let start = state.kept.partition_point(|e| e.seq <= after);
                let count = state.kept.len() - start;
                let mut picked: Vec<Arc<String>> = Vec::with_capacity(count);
                let mut seen_coalesced: Vec<&str> = Vec::with_capacity(8);
                let mut total_bytes = 32usize;
                for entry in state.kept.range(start..).rev() {
                    let topic = entry.update.topic.as_str();
                    if is_coalescable_topic(topic) {
                        if seen_coalesced.contains(&topic) {
                            continue;
                        }
                        seen_coalesced.push(topic);
                    }
                    total_bytes += entry.json.len() + 1;
                    picked.push(Arc::clone(&entry.json));
                }
                drop(state);

                let mut out = String::with_capacity(total_bytes);
                out.push_str(r#"{"last":"#);
                out.push_str(last.format_into(&mut num));
                out.push_str(r#","updates":["#);
                for (i, raw) in picked.iter().rev().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(raw);
                }
                out.push_str("]}");
                return out;
            }
            if shutdown.load(Ordering::Relaxed) {
                let last = state.last;
                drop(state);
                let mut out = String::with_capacity(40);
                out.push_str(r#"{"last":"#);
                out.push_str(last.format_into(&mut num));
                out.push_str(r#","updates":[]}"#);
                return out;
            }
            let now = Instant::now();
            if now >= deadline {
                let last = state.last;
                drop(state);
                let mut out = String::with_capacity(40);
                out.push_str(r#"{"last":"#);
                out.push_str(last.format_into(&mut num));
                out.push_str(r#","updates":[]}"#);
                return out;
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

pub struct RawCameraFrame {
    pub mime: &'static str,
    pub bytes: Arc<[u8]>,
    pub seq: u64,
    /// What the frame's Styx preview header says (its capture time first); `None` for a bare image.
    pub facts: Option<PreviewFacts>,
}

#[derive(Default)]
struct PreviewSlotState {
    latest: Option<Arc<RawCameraFrame>>,
    viewers: usize,
    worker_alive: bool,
}

#[derive(Default)]
struct PreviewSlot {
    state: Mutex<PreviewSlotState>,
    changed: Condvar,
}

impl PreviewSlot {
    fn publish(&self, frame: Arc<RawCameraFrame>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.latest = Some(frame);
        self.changed.notify_all();
    }

    fn wait_next(
        &self,
        last_seq: u64,
        shutdown: &AtomicBool,
        timeout: Duration,
    ) -> Option<Arc<RawCameraFrame>> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(frame) = guard.latest.as_ref()
                && (last_seq == 0 || frame.seq != last_seq)
            {
                return Some(Arc::clone(frame));
            }
            if shutdown.load(Ordering::Relaxed) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            guard = self
                .changed
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Active MJPEG viewer subscription handle backed by a dedicated non-blocking Orion preview pump.
/// Dropping the guard decrements the viewer count so idle Styx preview subscriptions drop after
/// `PREVIEW_IDLE_DROP`.
pub struct PreviewStreamGuard {
    slot: Arc<PreviewSlot>,
}

impl PreviewStreamGuard {
    pub fn wait_next(
        &self,
        last_seq: u64,
        shutdown: &AtomicBool,
        timeout: Duration,
    ) -> Option<Arc<RawCameraFrame>> {
        self.slot.wait_next(last_seq, shutdown, timeout)
    }
}

impl Drop for PreviewStreamGuard {
    fn drop(&mut self) {
        let mut guard = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.viewers = guard.viewers.saturating_sub(1);
        self.slot.changed.notify_all();
    }
}

#[derive(Default)]
struct PreviewHub {
    slots: Mutex<BTreeMap<(String, String, String), Arc<PreviewSlot>>>,
}

impl PreviewHub {
    fn open(
        &self,
        addr: Address,
        topic: String,
        field: String,
        shutdown: Arc<AtomicBool>,
    ) -> PreviewStreamGuard {
        let key = (addr.to_string(), topic.clone(), field.clone());
        let slot = {
            let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(map.entry(key).or_default())
        };
        let spawn = {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            st.viewers += 1;
            if !st.worker_alive {
                st.worker_alive = true;
                true
            } else {
                false
            }
        };
        if spawn {
            let worker_slot = Arc::clone(&slot);
            let _ = thread::Builder::new()
                .name("helios-preview".into())
                .spawn(move || {
                    run_preview_worker(addr, topic, field, worker_slot, shutdown);
                });
        }
        PreviewStreamGuard { slot }
    }
}

struct PreviewWorkerExitGuard<'a>(&'a PreviewSlot);

impl Drop for PreviewWorkerExitGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        st.worker_alive = false;
        self.0.changed.notify_all();
    }
}

/// Drains up to `max` already-queued Orion frames without blocking so high-rate streams never build
/// up a backlog behind a single-frame-per-tick pump.
pub(crate) fn drain_orion(orion: &Orion, max: usize) -> Result<bool, orion::Error> {
    let mut any = false;
    for _ in 0..max {
        if !orion.pump(Duration::ZERO)? {
            break;
        }
        any = true;
    }
    Ok(any)
}

fn find_bytes_field_id(sub: &mut Subscriber, field: &str) -> Option<FieldId> {
    sub.with_declaration(|decl| {
        let parsed = decl.and_then(|bytes| Declare::decode(bytes).ok())?;
        parsed
            .fields
            .iter()
            .flatten()
            .enumerate()
            .find(|(_, f)| f.ty == FieldType::Bytes && (field.is_empty() || f.name == field))
            .map(|(idx, _)| FieldId(idx as u16))
    })
}

fn run_preview_worker(
    addr: Address,
    topic: String,
    field: String,
    slot: Arc<PreviewSlot>,
    shutdown: Arc<AtomicBool>,
) {
    let _exit = PreviewWorkerExitGuard(&slot);
    let mut idle_since: Option<Instant> = None;

    while !shutdown.load(Ordering::Relaxed) {
        let viewers = slot.state.lock().unwrap_or_else(|e| e.into_inner()).viewers;
        if viewers == 0 {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= PREVIEW_IDLE_DROP {
                return;
            }
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        idle_since = None;

        let opts = Options {
            patience: Patience::Within(Duration::from_secs(3)),
            ..Options::default()
        };
        let Ok(orion) = Orion::connect_with(&addr, "helios-preview", opts) else {
            thread::sleep(Duration::from_millis(500));
            continue;
        };
        let Ok(mut sub) = orion.subscribe(&topic) else {
            thread::sleep(Duration::from_millis(500));
            continue;
        };
        let mut field_id: Option<FieldId> = None;
        let mut last_seq = 0_u64;

        while !shutdown.load(Ordering::Relaxed) {
            let viewers = slot.state.lock().unwrap_or_else(|e| e.into_inner()).viewers;
            if viewers == 0 {
                let since = *idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= PREVIEW_IDLE_DROP {
                    return;
                }
            } else {
                idle_since = None;
            }

            // Sleep on BOTH the local SHM ring doorbell eventfd and the Orion control session so
            // on-board preview frames wake up in ~34 us instead of waiting for a poll timeout.
            match sub.wait_until(Duration::from_millis(50), |s| {
                if let Some(fid) = field_id {
                    s.latest(fid).is_some_and(|sample| sample.seq != last_seq)
                } else {
                    find_bytes_field_id(s, &field).is_some()
                }
            }) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => break,
            }

            if field_id.is_none() {
                field_id = find_bytes_field_id(&mut sub, &field);
            }
            let Some(fid) = field_id else {
                continue;
            };
            let Some(sample) = sub.latest(fid) else {
                continue;
            };
            if sample.seq == last_seq {
                continue;
            }
            last_seq = sample.seq;
            if sample.payload.len() > MAX_FRAME_BYTES {
                continue;
            }
            let Some((mime, img)) = extract_image_payload(sample.payload) else {
                continue;
            };
            slot.publish(Arc::new(RawCameraFrame {
                mime,
                bytes: Arc::from(img),
                seq: sample.seq,
                facts: preview_facts(sample.payload),
            }));
        }
    }
}

enum WorkerCmd {
    CameraFrame {
        topic: String,
        field: String,
        reply: mpsc::Sender<Result<Value, String>>,
    },
    PreviewAt {
        stream: String,
        timestamp_ns: u64,
        reply: mpsc::Sender<Result<Option<RawCameraFrame>, String>>,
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
    Nt4Get {
        reply: mpsc::Sender<Result<Value, String>>,
    },
    Nt4Set {
        request: Nt4Request,
        reply: mpsc::Sender<Result<Value, String>>,
    },
    Nt4Reset {
        reply: mpsc::Sender<Result<Value, String>>,
    },
    HostnameGet {
        reply: mpsc::Sender<Result<Value, String>>,
    },
    HostnameSet {
        name: Option<String>,
        reply: mpsc::Sender<Result<Value, String>>,
    },
    /// The names of the Orion resources live on the board under `prefix`.
    Resources {
        prefix: String,
        reply: mpsc::Sender<Result<Vec<String>, String>>,
    },
    /// Takes an add-on's resource away once its provider is gone; `false` while it is not.
    Forget {
        resource: String,
        reply: mpsc::Sender<Result<bool, String>>,
    },
    /// Send the add-ons' NT4 fragments as helios-addond lists them, withdrawing the ones gone.
    AddonFragments {
        reply: mpsc::Sender<Result<(), String>>,
    },
    RefreshNow,
}

#[derive(Default)]
struct FleetRegistry {
    local_id: Option<String>,
    devices: BTreeMap<String, Value>,
    senders: BTreeMap<String, mpsc::Sender<WorkerCmd>>,
    addrs: BTreeMap<String, Address>,
    default_previews: BTreeMap<String, String>,
    peer_urls: BTreeSet<String>,
}

pub struct Bridge {
    version: String,
    feed: Arc<Feed>,
    topics: Arc<Mutex<BTreeMap<String, Value>>>,
    /// The add-ons' NT4 fragments this bridge holds on the board's gateway: owner (`addon-<name>`) to its
    /// state and reason as the gateway last answered.
    addon_nt4: Arc<Mutex<BTreeMap<String, Value>>>,
    fleet: Arc<Mutex<FleetRegistry>>,
    app_logs: Arc<Mutex<VecDeque<String>>>,
    orion_logs: Arc<Mutex<VecDeque<(u64, String)>>>,
    /// This board's clock against each peer's (`board.clock.peers`), from Orion's comparisons on the local session.
    peer_clocks: Arc<Mutex<crate::clock_sync::Peers>>,
    /// `camera.publisher.alias`: each alias's camera as asked, kept across a restart in `camera_aliases_path`.
    camera_aliases: Arc<Mutex<BTreeMap<String, String>>>,
    camera_aliases_path: PathBuf,
    /// Each alias's camera preview topic, as the local session last matched it: what `<alias>.local` is served at
    /// the root of the stream port.
    alias_previews: Arc<Mutex<BTreeMap<String, String>>>,
    settings: Arc<Mutex<crate::settings_store::Settings>>,
    /// Where `settings` is kept across a restart (settings_store).
    settings_path: PathBuf,
    local_addr: Address,
    local_tx: mpsc::Sender<WorkerCmd>,
    preview_hub: Arc<PreviewHub>,
    pipelines: Arc<PipelineBridge>,
    calibration: crate::calibration::CalibrationBridge,
    /// The LED state manager: the one that draws on this board's light ring.
    leds: Arc<crate::led::Leds>,
    shutdown: Arc<AtomicBool>,
}

/// Where the bridge finds what it talks to.
pub struct Places {
    /// The board's Orion.
    pub orion: Address,
    /// daedalusd's socket.
    pub daedalus_sock: PathBuf,
    /// Where Styx's camera sockets are.
    pub styx_dir: PathBuf,
    /// Where the settings are kept.
    pub settings: PathBuf,
    /// Where saved calibrations are kept.
    pub calibrations: PathBuf,
    /// Other boards' Orion, to watch from the start.
    pub peers: Vec<String>,
}

impl Places {
    /// The board's own, or what the environment says instead (`HELIOS_ORION_ADDR`, `DAEDALUS_SOCK`,
    /// `HELIOS_SETTINGS`, `HELIOS_PEERS`, `HELIOS_STYX_DIR`).
    pub fn from_env() -> Self {
        let orion = match env::var("HELIOS_ORION_ADDR") {
            Ok(raw) if !raw.trim().is_empty() => raw
                .trim()
                .parse::<Address>()
                .unwrap_or_else(|_| Address::default()),
            _ => Address::default(),
        };
        let daedalus_sock = env::var_os("DAEDALUS_SOCK").map_or_else(
            || PathBuf::from("/run/daedalusd/daedalusd.sock"),
            PathBuf::from,
        );
        // Optional static peer URLs (comma-separated, e.g. `orion+tcp://172.31.209.217:9200`).
        let peers = env::var("HELIOS_PEERS")
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            orion,
            daedalus_sock,
            styx_dir: crate::pipeline_bridge::styx_camera_dir(),
            settings: crate::settings_store::path(),
            calibrations: crate::calibration::dir(),
            peers,
        }
    }
}

impl Bridge {
    pub fn start(version: &str, shutdown: Arc<AtomicBool>) -> Arc<Self> {
        Self::start_at(Places::from_env(), version, shutdown)
    }

    /// Starts the bridge on `places`.
    pub fn start_at(places: Places, version: &str, shutdown: Arc<AtomicBool>) -> Arc<Self> {
        let feed = Arc::new(Feed::default());
        let topics = Arc::new(Mutex::new(BTreeMap::new()));
        let fleet = Arc::new(Mutex::new(FleetRegistry::default()));
        let app_logs = Arc::new(Mutex::new(VecDeque::new()));
        let orion_logs = Arc::new(Mutex::new(VecDeque::new()));
        let settings_path = places.settings;
        let camera_aliases_path = settings_path.with_file_name(CAMERA_ALIASES_FILE);
        let camera_aliases = fs::read(&camera_aliases_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<BTreeMap<String, String>>(&bytes).ok())
            .unwrap_or_default();
        let defaults = match json!({
            "keep_last": 3,
            "security": false,
            "channel": "next",
            // The board's web UI follows the system's light or dark until a user picks one.
            "theme": "system",
        }) {
            Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        let (mut stored, settings_said) = crate::settings_store::load(&settings_path, defaults);
        // `brightness` is an MCU board's setting (its LED and backlight): nothing here dims by it, so a choice an
        // earlier image kept is dropped, and written out with the next change.
        stored.forget("brightness");
        let settings = Arc::new(Mutex::new(stored));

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
                settings.lock().unwrap_or_else(|e| e.into_inner()).merged(),
            );
        }

        let (local_tx, local_rx) = mpsc::channel();
        let pipelines = PipelineBridge::start(
            places.daedalus_sock.clone(),
            places.calibrations.clone(),
            &settings_path.with_file_name("pipelines.json"),
            Arc::clone(&shutdown),
        );
        let leds = crate::led::Leds::new(&settings_path);
        let bridge = Arc::new(Self {
            version: version.to_owned(),
            feed: Arc::clone(&feed),
            topics: Arc::clone(&topics),
            addon_nt4: Arc::new(Mutex::new(BTreeMap::new())),
            fleet: Arc::clone(&fleet),
            app_logs: Arc::clone(&app_logs),
            orion_logs: Arc::clone(&orion_logs),
            peer_clocks: Arc::default(),
            camera_aliases: Arc::new(Mutex::new(camera_aliases)),
            camera_aliases_path,
            alias_previews: Arc::default(),
            settings: Arc::clone(&settings),
            settings_path,
            local_addr: places.orion.clone(),
            local_tx: local_tx.clone(),
            preview_hub: Arc::new(PreviewHub::default()),
            pipelines,
            calibration: crate::calibration::CalibrationBridge::new(
                places.daedalus_sock,
                places.styx_dir,
                places.calibrations,
            ),
            leds,
            shutdown: Arc::clone(&shutdown),
        });
        // Each tag result goes out as it is taken, on `detections:<this board's id>`: through the feed alone
        // (not the snapshot's topics, which a result at the camera's rate would only grow), so `/updates` and
        // Orion's `<resource>.detections` carry every one.
        {
            let (feed, fleet) = (Arc::clone(&feed), Arc::clone(&fleet));
            let cached_topic: Mutex<Option<(String, String)>> = Mutex::new(None);
            bridge.pipelines.set_result_sink(Box::new(move |result| {
                let id = fleet
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .local_id
                    .clone();
                if let Some(id) = id {
                    let topic = {
                        let mut guard = cached_topic.lock().unwrap_or_else(|e| e.into_inner());
                        match &*guard {
                            Some((prev, topic)) if *prev == id => topic.clone(),
                            _ => {
                                let t = format!("detections:{id}");
                                *guard = Some((id, t.clone()));
                                t
                            }
                        }
                    };
                    feed.push(Update {
                        topic,
                        data: result.clone(),
                    });
                }
            }));
        }
        // Each custom Daedalus host output port event goes out on `outputs:<this board's id>`
        // (`<resource>.outputs` over Orion), so PDLib and custom clients can read any user-built
        // pipeline's output ports directly.
        {
            let (feed, fleet) = (Arc::clone(&feed), Arc::clone(&fleet));
            let cached_topic: Mutex<Option<(String, String)>> = Mutex::new(None);
            bridge.pipelines.set_output_sink(Box::new(move |output| {
                let id = fleet
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .local_id
                    .clone();
                if let Some(id) = id {
                    let topic = {
                        let mut guard = cached_topic.lock().unwrap_or_else(|e| e.into_inner());
                        match &*guard {
                            Some((prev, topic)) if *prev == id => topic.clone(),
                            _ => {
                                let t = format!("outputs:{id}");
                                *guard = Some((id, t.clone()));
                                t
                            }
                        }
                    };
                    feed.push(Update {
                        topic,
                        data: output.clone(),
                    });
                }
            }));
        }

        // The board's pipelines, on each change (`pipelines`; Orion's `<resource>.pipelines`).
        {
            let weak = Arc::downgrade(&bridge);
            bridge.pipelines.set_list_sink(Box::new(move |list| {
                if let Some(bridge) = weak.upgrade() {
                    bridge.publish("pipelines", list);
                }
            }));
        }

        // Wire the LED manager into pipelines (for graph-driven `led.queue` commands) and calibration.
        bridge.pipelines.set_leds(Arc::clone(&bridge.leds));
        bridge.calibration.set_leds(Arc::clone(&bridge.leds));

        // Each calibration frame's message and solve's result, on `calibration:<this board's id>` the same way
        // (Orion's `<resource>.calibration`); a kept view's image comes from this board's camera preview.
        {
            let (feed, fleet, leds) = (
                Arc::clone(&feed),
                Arc::clone(&fleet),
                Arc::clone(&bridge.leds),
            );
            let cached_topic: Mutex<Option<(String, String)>> = Mutex::new(None);
            bridge.calibration.set_sink(Box::new(move |update| {
                if update["frame"]["accepted"].as_bool() == Some(true)
                    || update["result"]["pass"].as_bool() == Some(true)
                {
                    leds.pulse_calibration_capture();
                }
                let id = fleet
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .local_id
                    .clone();
                if let Some(id) = id {
                    let topic = {
                        let mut guard = cached_topic.lock().unwrap_or_else(|e| e.into_inner());
                        match &*guard {
                            Some((prev, topic)) if *prev == id => topic.clone(),
                            _ => {
                                let t = format!("calibration:{id}");
                                *guard = Some((id, t.clone()));
                                t
                            }
                        }
                    };
                    feed.push(Update {
                        topic,
                        data: update.clone(),
                    });
                }
            }));
            let weak = Arc::downgrade(&bridge);
            bridge
                .calibration
                .set_preview_source(Arc::new(move |stream, timestamp_ns| {
                    weak.upgrade()
                        .ok_or_else(|| "the board is shutting down".to_owned())?
                        .preview_at(stream, timestamp_ns)
                }));
        }

        if let Some(said) = settings_said {
            eprintln!("helios-api: settings: {said}");
            bridge.log_line(&format!("settings: {said}"));
        }

        let primary_addr = places.orion;

        let api_addr = primary_addr.clone();
        let worker_bridge = Arc::clone(&bridge);
        let worker_sd = Arc::clone(&shutdown);
        let _ = thread::Builder::new()
            .name("helios-orion-local".into())
            .spawn(move || {
                run_orion_worker(
                    worker_bridge,
                    primary_addr,
                    true,
                    local_tx,
                    local_rx,
                    worker_sd,
                );
            });

        {
            let (bridge, addr, shutdown) =
                (Arc::clone(&bridge), api_addr.clone(), Arc::clone(&shutdown));
            let _ = thread::Builder::new()
                .name("helios-leds".into())
                .spawn(move || {
                    crate::led::run(
                        &bridge.leds,
                        &addr,
                        || bridge.pipelines.sight(),
                        |status| bridge.publish("led", status),
                        &shutdown,
                    );
                });
        }

        crate::orion_api::spawn(
            Arc::clone(&bridge) as Arc<dyn crate::orion_api::Served>,
            api_addr,
            Arc::clone(&shutdown),
        );

        for peer in &places.peers {
            bridge.ensure_peer(peer);
        }

        bridge
    }

    /// That `target` is this board, whose LEDs the manager draws.
    fn own_leds(&self, target: Option<&str>) -> Result<(), String> {
        let fleet = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
        match target.filter(|id| !id.is_empty()) {
            Some(id) if fleet.local_id.as_deref() != Some(id) => {
                Err("a board's LED states are asked of that board".into())
            }
            _ => Ok(()),
        }
    }

    fn ensure_peer(self: &Arc<Self>, url: &str) {
        let Ok(addr) = url.parse::<Address>() else {
            return;
        };
        {
            let mut fleet = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
            if fleet.peer_urls.len() >= MAX_PEERS || !fleet.peer_urls.insert(url.to_owned()) {
                return;
            }
        }
        let (tx, rx) = mpsc::channel();
        let b = Arc::clone(self);
        let sd = Arc::clone(&self.shutdown);
        let label = format!("helios-peer-{}", url.len());
        let _ = thread::Builder::new().name(label).spawn(move || {
            run_orion_worker(b, addr, false, tx, rx, sd);
        });
    }

    fn register_device(
        &self,
        board_id: &str,
        device_json: Value,
        addr: Address,
        tx: mpsc::Sender<WorkerCmd>,
        is_primary: bool,
    ) {
        let devices: Vec<Value> = {
            let mut fleet = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
            if is_primary {
                fleet.local_id = Some(board_id.to_owned());
            }
            fleet.devices.insert(board_id.to_owned(), device_json);
            fleet.senders.insert(board_id.to_owned(), tx);
            fleet.addrs.insert(board_id.to_owned(), addr);
            fleet.devices.values().cloned().collect()
        };
        self.publish(
            "inventory",
            json!({
                "devices": devices,
                "robots": [],
                "activity": [],
            }),
        );
    }

    fn set_default_preview(&self, board_id: &str, topic: Option<&str>) {
        let mut fleet = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
        match topic {
            Some(t) if !t.is_empty() => {
                if fleet.default_previews.get(board_id).map(String::as_str) != Some(t) {
                    fleet
                        .default_previews
                        .insert(board_id.to_owned(), t.to_owned());
                }
            }
            _ => {
                fleet.default_previews.remove(board_id);
            }
        }
    }

    /// Drops a board the bridge knew under an id it no longer has.
    fn forget_device(&self, board_id: &str) {
        let devices: Vec<Value> = {
            let mut fleet = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
            fleet.devices.remove(board_id);
            fleet.senders.remove(board_id);
            fleet.addrs.remove(board_id);
            fleet.default_previews.remove(board_id);
            if fleet.local_id.as_deref() == Some(board_id) {
                fleet.local_id = None;
            }
            fleet.devices.values().cloned().collect()
        };
        self.publish(
            "inventory",
            json!({
                "devices": devices,
                "robots": [],
                "activity": [],
            }),
        );
    }

    fn update_device(&self, board_id: &str, device_json: Value) {
        let devices: Vec<Value> = {
            let mut fleet = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
            fleet.devices.insert(board_id.to_owned(), device_json);
            fleet.devices.values().cloned().collect()
        };
        self.publish(
            "inventory",
            json!({
                "devices": devices,
                "robots": [],
                "activity": [],
            }),
        );
    }

    fn mark_peer_offline(&self, board_id: &str) {
        let devices: Vec<Value> = {
            let mut fleet = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(dev) = fleet.devices.get_mut(board_id)
                && let Some(obj) = dev.as_object_mut()
            {
                obj.insert("presence".into(), json!("offline"));
                obj.insert("health".into(), json!("away"));
            }
            fleet.devices.values().cloned().collect()
        };
        self.publish(
            "inventory",
            json!({
                "devices": devices,
                "robots": [],
                "activity": [],
            }),
        );
    }

    fn sender_for(&self, id: Option<&str>) -> mpsc::Sender<WorkerCmd> {
        let fleet = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(board_id) = id.filter(|s| !s.trim().is_empty())
            && let Some(tx) = fleet.senders.get(board_id)
        {
            return tx.clone();
        }
        if let Some(local_id) = fleet.local_id.as_deref()
            && let Some(tx) = fleet.senders.get(local_id)
        {
            return tx.clone();
        }
        self.local_tx.clone()
    }

    /// The preview topic an alias's camera streams from, when `host` (a request's Host, with or without its port) is
    /// `<alias>.local`.
    pub(crate) fn alias_stream_topic(&self, host: &str) -> Option<String> {
        let name = match host.rsplit_once(':') {
            Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
            _ => host,
        };
        let name = name.trim_end_matches('.');
        let alias = name
            .len()
            .checked_sub(".local".len())
            .filter(|at| name.is_char_boundary(*at) && name[*at..].eq_ignore_ascii_case(".local"))
            .map(|at| &name[..at])?;
        self.alias_previews
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(alias))
            .map(|(_, topic)| topic.clone())
    }

    fn local_board_id(&self) -> Option<String> {
        self.fleet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_id
            .clone()
    }

    /// The updates after `after` and the newest number; after a gap, the last data of every topic instead.
    fn updates_since(&self, after: u64) -> (u64, Vec<Update>) {
        let (last, updates) = self.feed.since(after);
        let updates = updates.unwrap_or_else(|| {
            self.topics
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(topic, data)| Update {
                    topic: topic.clone(),
                    data: data.clone(),
                })
                .collect()
        });
        (last, updates)
    }

    #[cfg(test)]
    pub(crate) fn set_alias_preview_for_test(&self, alias: &str, preview_topic: &str) {
        self.alias_previews
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(alias.to_owned(), preview_topic.to_owned());
    }

    /// A topic's data as if the bridge had read it (the conformance test's real-sized board).
    #[cfg(test)]
    pub(crate) fn publish_for_test(&self, topic: &str, data: Value) {
        self.publish(topic, data);
    }

    /// A line as if Orion's log topic had carried it (the conformance test pages through them).
    #[cfg(test)]
    pub(crate) fn push_orion_log(&self, text: &str) {
        let mut logs = self.orion_logs.lock().unwrap_or_else(|e| e.into_inner());
        logs.push_back((now_ms(), text.to_owned()));
    }

    pub fn log_line(&self, line: &str) {
        let mut logs = self.app_logs.lock().unwrap_or_else(|e| e.into_inner());
        logs.push_back(format!("[{}] {line}", now_ms()));
        while logs.len() > LOG_RING_MAX {
            logs.pop_front();
        }
    }

    /// `addon.call`: one of an add-on's own calls, for who cannot reach its Orion resource (the board's web page).
    fn addon_s_call(&self, args: &Value, caller: &str) -> Result<Value, String> {
        let text = |key: &str| args[key].as_str().unwrap_or_default();
        let (name, call) = (text("name"), text("call"));
        let described = crate::addons::call(
            &crate::addons::socket(),
            "addon.describe",
            &json!({ "name": name }),
        )?;
        // A board with its security switch off is open: an add-on's own policy holds no one then.
        let places = helios_diagnostics::Places::board();
        let held = helios_diagnostics::security_on(&places.security_view).then_some(caller);
        let sent = crate::addons::arguments(&described, name, call, &args["args"], held)?;
        crate::addons::run(&self.local_addr, name, call, &sent)
    }

    /// An `addon.*` call, through helios-addond. An install is told which `addon-*` resources are already live,
    /// so a new add-on cannot take a name a program on the board offers; a change republishes `addons`.
    fn addon_call(
        &self,
        target_id: Option<&str>,
        name: &str,
        args: &Value,
    ) -> Result<Value, String> {
        if name == "addon.stage_file" {
            return Err("addon.stage_file is internal to the board's HTTP upload handler".into());
        }
        let mut args = args.clone();
        if name == "addon.install" {
            let (tx, rx) = mpsc::channel();
            self.sender_for(target_id)
                .send(WorkerCmd::Resources {
                    prefix: "addon-".into(),
                    reply: tx,
                })
                .map_err(|_| "Orion bridge worker is not running".to_owned())?;
            let live = rx
                .recv_timeout(Duration::from_secs(6))
                .map_err(|_| "timed out listing the board's resources".to_owned())??;
            args["live_resources"] = json!(live);
        }
        let sock = crate::addons::socket();
        let out = crate::addons::call(&sock, name, &args)?;
        if name == "addon.remove"
            && let Some(addon) = args["name"].as_str()
        {
            self.forget_addon(target_id, &format!("addon-{addon}"));
        }
        if crate::addons::changes(name) || name == "addon.nt4.set" {
            let (tx, rx) = mpsc::channel();
            if self
                .local_tx
                .send(WorkerCmd::AddonFragments { reply: tx })
                .is_ok()
            {
                match rx.recv_timeout(Duration::from_secs(6)) {
                    Ok(Err(err)) => {
                        self.log_line(&format!("add-on NT4 fragments not sent: {err}"));
                        crate::faults::fault("add-on NT4 fragments", &format!("not sent: {err}"));
                    }
                    Ok(Ok(())) => crate::faults::clear("add-on NT4 fragments"),
                    Err(_) => crate::faults::fault(
                        "add-on NT4 fragments",
                        "not sent: the Orion bridge did not answer within 6 s",
                    ),
                }
            }
            if let Ok(list) = crate::addons::call(&sock, "addon.list", &json!({})) {
                self.publish("addons", self.with_nt4(list));
            }
        }
        Ok(match name {
            "addon.list" => self.with_nt4(out),
            "addon.nt4.set" => {
                let owner = out["owner"].as_str().unwrap_or_default().to_owned();
                let mut out = out;
                out["nt4"] = self.nt4_of(&owner);
                out
            }
            _ => out,
        })
    }

    /// Takes a removed add-on's resource off the board's list, waiting up to 2 s for its session to have ended.
    fn forget_addon(&self, target_id: Option<&str>, resource: &str) {
        for _ in 0..10 {
            let (tx, rx) = mpsc::channel();
            let asked = self.sender_for(target_id).send(WorkerCmd::Forget {
                resource: resource.to_owned(),
                reply: tx,
            });
            let answer = match asked {
                Ok(()) => rx
                    .recv_timeout(Duration::from_secs(6))
                    .unwrap_or_else(|_| Err("the Orion bridge did not answer".into())),
                Err(_) => Err("the Orion bridge is not running".into()),
            };
            match answer {
                Ok(true) => return,
                Ok(false) => thread::sleep(Duration::from_millis(200)),
                Err(err) => {
                    self.log_line(&format!("{resource} stays on the board's list: {err}"));
                    return;
                }
            }
        }
        self.log_line(&format!(
            "{resource} stays on the board's list: something still offers it"
        ));
    }

    /// The gateway's answer for `owner`'s fragment, or `null` when none is held.
    fn nt4_of(&self, owner: &str) -> Value {
        let held = self.addon_nt4.lock().unwrap_or_else(|e| e.into_inner());
        held.get(owner).cloned().unwrap_or(Value::Null)
    }

    /// Publishes the `addons` topic whenever addon.list changes, also when nothing was asked (an add-on that stops
    /// or fails by itself), looking every 2 s on a thread of its own so a slow helper never holds up the Orion
    /// worker. A board without helios-addond publishes nothing.
    pub fn watch_addons(self: &Arc<Self>, shutdown: Arc<AtomicBool>) {
        let bridge = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("helios-addons-watch".into())
            .spawn(move || {
                let sock = crate::addons::socket();
                let mut last: Option<Value> = None;
                while !shutdown.load(Ordering::Relaxed) {
                    if sock.exists()
                        && let Ok(list) = crate::addons::call(&sock, "addon.list", &json!({}))
                    {
                        let now = bridge.with_nt4(list);
                        if last.as_ref() != Some(&now) {
                            bridge.publish("addons", now.clone());
                            last = Some(now);
                        }
                    }
                    thread::sleep(Duration::from_secs(2));
                }
            });
    }

    /// addon.list with each add-on's fragment state (`nt4`: `{state, reason}`, or `null`).
    fn with_nt4(&self, mut list: Value) -> Value {
        for item in list.as_array_mut().into_iter().flatten() {
            let owner = format!("addon-{}", item["name"].as_str().unwrap_or_default());
            item["nt4"] = self.nt4_of(&owner);
        }
        list
    }

    /// Sends the add-ons' fragments helios-addond lists and withdraws the ones it no longer lists.
    fn sync_addon_fragments(&self, orion: &Orion) -> Result<(), String> {
        let want = crate::addons::call(&crate::addons::socket(), "nt4.fragments", &json!({}))?;
        let mut held = self.addon_nt4.lock().unwrap_or_else(|e| e.into_inner());
        sync_fragments(orion, &mut held, &want);
        Ok(())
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

    pub fn updates_after_json(&self, after: u64, shutdown: &AtomicBool) -> String {
        self.feed.after_json(after, shutdown)
    }

    pub fn open_preview_stream(
        &self,
        target_id: Option<&str>,
        topic: &str,
        field: &str,
    ) -> Result<PreviewStreamGuard, String> {
        let (addr, resolved_topic) = {
            let fleet = self.fleet.lock().unwrap_or_else(|e| e.into_inner());
            let board_key = target_id
                .filter(|s| !s.trim().is_empty())
                .or(fleet.local_id.as_deref());
            let addr = board_key
                .and_then(|id| fleet.addrs.get(id).cloned())
                .unwrap_or_else(|| self.local_addr.clone());
            let resolved_topic = if topic != DEFAULT_PREVIEW {
                topic.to_owned()
            } else if let Some(t) = board_key.and_then(|id| fleet.default_previews.get(id)) {
                t.clone()
            } else {
                return Err("Styx lists no camera with a preview".to_owned());
            };
            (addr, resolved_topic)
        };
        Ok(self.preview_hub.open(
            addr,
            resolved_topic,
            field.to_owned(),
            Arc::clone(&self.shutdown),
        ))
    }

    /// This board's preview image of the frame `stream` captured at `timestamp_ns`, or the nearest
    /// one its preview still holds (see [`handle_preview_at`]).
    pub fn preview_at(
        &self,
        stream: &str,
        timestamp_ns: u64,
    ) -> Result<Option<RawCameraFrame>, String> {
        let (tx, rx) = mpsc::channel();
        self.local_tx
            .send(WorkerCmd::PreviewAt {
                stream: stream.to_owned(),
                timestamp_ns,
                reply: tx,
            })
            .map_err(|_| "Orion bridge worker is not running".to_owned())?;
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|_| "timed out reading the preview".to_owned())?
    }

    pub fn handle_call(&self, name: &str, args: Value) -> Value {
        match self.call(name, args) {
            Ok(ok) => json!({ "ok": ok, "last": self.feed.last() }),
            Err(err) => json!({ "error": err }),
        }
    }

    /// Runs call `name` of the board API, as `POST /call` does (an HTTP client, who names no one); a failure is
    /// logged.
    pub fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        self.call_as(name, args, "")
    }

    /// Runs call `name` for `caller` (Orion's name for who asked; empty for an HTTP client), as the Orion actions
    /// do; a failure is logged.
    pub fn call_as(&self, name: &str, args: Value, caller: &str) -> Result<Value, String> {
        if helios_diagnostics::security_on(&helios_diagnostics::Places::board().security_view)
            && let Some(why) = crate::addons::refused(
                name,
                &args,
                caller,
                &std::fs::read_to_string("/etc/passwd").unwrap_or_default(),
                std::path::Path::new("/data/addons"),
            )
        {
            self.log_line(&format!("CALL_ERR {name}: {caller}: {why}"));
            return Err(why);
        }
        let result = if name.starts_with("board.diagnostics.") {
            check_call(name, &args).and_then(|_| self.diagnostics_call(name, &args, caller))
        } else if name == "addon.call" {
            // Not logged: a page that is shown asks again and again, and shows the add-on's words itself.
            return check_call(name, &args).and_then(|_| self.addon_s_call(&args, caller));
        } else {
            self.dispatch_call(name, args)
        };
        result.inspect_err(|err| {
            self.log_line(&format!("CALL_ERR {name}: {err}"));
        })
    }

    /// board.diagnostics.capture and .fetch (crate::diagnostics), which answer by who asks.
    fn diagnostics_call(&self, name: &str, args: &Value, caller: &str) -> Result<Value, String> {
        let places = helios_diagnostics::Places::board();
        let u64_arg =
            |key: &str, default: u64| args.get(key).and_then(Value::as_u64).unwrap_or(default);
        match name {
            "board.diagnostics.capture" => {
                let own = |call: &str| {
                    self.dispatch_call(call, Value::Null)
                        .unwrap_or_else(|err| json!({ "error": err }))
                };
                let ask = helios_diagnostics::Ask {
                    journal_seconds: u64_arg("journal_seconds", 600),
                    helios: json!({
                        "faults": crate::faults::in_force(),
                        "snapshot": own("snapshot"),
                        "log": own("support.logs"),
                    }),
                };
                let board = self.local_board_id().unwrap_or_default();
                let answer =
                    helios_diagnostics::capture(&places, &board, crate::VERSION, caller, &ask)?;
                crate::faults::note(&format!(
                    "diagnostics: {} captured for {} ({} bytes)",
                    answer["name"].as_str().unwrap_or_default(),
                    if caller.is_empty() {
                        "an HTTP client"
                    } else {
                        caller
                    },
                    answer["bytes"]
                ));
                Ok(answer)
            }
            "board.diagnostics.fetch" => helios_diagnostics::fetch(
                &places,
                caller,
                args.get("name").and_then(Value::as_str).unwrap_or_default(),
                u64_arg("offset", 0),
                u64_arg("length", helios_diagnostics::PIECE_MAX),
            ),
            _ => Err(format!("`{name}` is not on this board")),
        }
    }

    fn dispatch_call(&self, name: &str, args: Value) -> Result<Value, String> {
        check_call(name, &args)?;
        let target_id = args.get("id").and_then(Value::as_str);
        match name {
            "snapshot" => {
                let mut topics = self
                    .topics
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                // A board's hardware, readings and their history, is most of its entry and grows with the
                // board: `board.hardware` pages it, so the snapshot stays a summary that fits an answer.
                for (topic, data) in &mut topics {
                    if topic.starts_with("board:")
                        && let Some(entry) = data.as_object_mut()
                    {
                        entry.remove("hardware");
                    }
                }
                Ok(json!({
                    "version": self.version,
                    "mode": "real",
                    "topics": topics,
                }))
            }
            "camera.publisher.alias" => {
                let name = args.get("name").and_then(Value::as_str).unwrap_or_default();
                let camera = args.get("camera").and_then(Value::as_str).unwrap_or_default();
                if !is_camera_alias_name(name) {
                    return Err(format!(
                        "`{name}` is not a camera name: 1 to 63 letters, digits, `-` or `_`"
                    ));
                }
                let mut aliases = self.camera_aliases.lock().unwrap_or_else(|e| e.into_inner());
                if camera.is_empty() {
                    aliases.remove(name);
                } else {
                    aliases.insert(name.to_owned(), camera.to_owned());
                }
                let bytes = serde_json::to_vec_pretty(&*aliases).map_err(|e| e.to_string())?;
                crate::settings_store::write_whole(&self.camera_aliases_path, &bytes)
                    .map_err(|e| format!("the aliases could not be kept: {e}"))?;
                Ok(aliases
                    .iter()
                    .map(|(name, camera)| json!({ "name": name, "camera": camera }))
                    .collect())
            }
            "board.clock.peers" => Ok(self
                .peer_clocks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .answer()),
            "board.hardware" => {
                let bid = target_id
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .or_else(|| self.local_board_id())
                    .unwrap_or_default();
                let hardware = self
                    .topics
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&format!("board:{bid}"))
                    .and_then(|board| board.get("hardware"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let after = args.get("after").and_then(Value::as_str).unwrap_or("");
                Ok(hardware_page(&hardware, after, HARDWARE_PAGE_BYTES))
            }
            "scan.now" => {
                let senders: Vec<mpsc::Sender<WorkerCmd>> = self
                    .fleet
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .senders
                    .values()
                    .cloned()
                    .collect();
                for tx in senders {
                    let _ = tx.send(WorkerCmd::RefreshNow);
                }
                Ok(Value::Null)
            }
            "scan.pause" | "scan.resume" | "board.close" | "board.busy.stop"
            | "log.first_paint" => Ok(Value::Null),
            "board.open" => {
                let _ = self.sender_for(target_id).send(WorkerCmd::RefreshNow);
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
                    if obj.contains_key("brightness") {
                        return Err("settings.set: `brightness` is an MCU board's setting; nothing on this board dims by it".to_owned());
                    }
                    let mut cur = self.settings.lock().unwrap_or_else(|e| e.into_inner());
                    cur.choose(obj);
                    let next = cur.merged();
                    // Stored while the lock is held, so two calls at once are written in the order they changed it.
                    let stored = crate::settings_store::store(&self.settings_path, &cur);
                    drop(cur);
                    self.publish("settings", next);
                    stored.map_err(|e| {
                        format!(
                            "the settings changed but were not stored in {}: {e}",
                            self.settings_path.display()
                        )
                    })?;
                }
                Ok(Value::Null)
            }
            "board.nt4.get" => {
                let (tx, rx) = mpsc::channel();
                self.sender_for(target_id)
                    .send(WorkerCmd::Nt4Get { reply: tx })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                rx.recv_timeout(Duration::from_secs(5))
                    .map_err(|_| "timed out reading NT4 configuration".to_owned())?
            }
            "board.nt4.set" => {
                let request = Nt4Request::from_args(&args)?;
                let (tx, rx) = mpsc::channel();
                self.sender_for(target_id)
                    .send(WorkerCmd::Nt4Set { request, reply: tx })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                rx.recv_timeout(Duration::from_secs(6))
                    .map_err(|_| "timed out updating NT4 configuration".to_owned())?
            }
            "board.nt4.reset" => {
                let (tx, rx) = mpsc::channel();
                self.sender_for(target_id)
                    .send(WorkerCmd::Nt4Reset { reply: tx })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                rx.recv_timeout(Duration::from_secs(6))
                    .map_err(|_| "timed out resetting NT4 configuration".to_owned())?
            }
            "board.hostname.get" => {
                let (tx, rx) = mpsc::channel();
                self.sender_for(target_id)
                    .send(WorkerCmd::HostnameGet { reply: tx })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                rx.recv_timeout(Duration::from_secs(5))
                    .map_err(|_| "timed out reading board hostname".to_owned())?
            }
            "board.hostname.set" => {
                let hname = hostname_request(&args)?;
                let (tx, rx) = mpsc::channel();
                self.sender_for(target_id)
                    .send(WorkerCmd::HostnameSet {
                        name: hname,
                        reply: tx,
                    })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                rx.recv_timeout(Duration::from_secs(6))
                    .map_err(|_| "timed out updating board hostname".to_owned())?
            }
            "controller.status" => Ok(self.build_controller_status(target_id)),
            name if name.starts_with("board.pipeline.") => self.pipelines.handle_call(name, &args),
            name if name.starts_with("addon.") => self.addon_call(target_id, name, &args),
            "calibration.save" | "calibration.put" | "camera.mount.set" => {
                let saved = match name {
                    "calibration.save" => self.calibration.save(&args)?,
                    "calibration.put" => self.calibration.put(&args)?,
                    _ => self.calibration.mount_set(&args)?,
                };
                let mut answer = saved.answer;
                // A mount kept drops the one for now, which is over it.
                let for_now = answer.get("for_now").cloned().filter(|t| !t.is_null());
                answer["tag_graph"] = match name {
                    "camera.mount.set" if args["keep"] == false => {
                        json!(self.pipelines.set_mount(&saved.stream, for_now))
                    }
                    "camera.mount.set" => {
                        match self.pipelines.set_mount(&saved.stream, None) {
                            "as it was" => json!(self.pipelines.reload_for_stream(&saved.stream)),
                            took => json!(took),
                        }
                    }
                    _ => json!(self.pipelines.reload_for_stream(&saved.stream)),
                };
                Ok(answer)
            }
            "camera.mount.get" => {
                let mut answer = self.calibration.handle_call(name, &args)?;
                let stream = answer["camera"].as_str().unwrap_or_default();
                answer["for_now"] = json!(self.pipelines.mount(stream));
                Ok(answer)
            }
            name if name.starts_with("calibration.") => self.calibration.handle_call(name, &args),
            "board.camera.frame" => {
                let topic = args
                    .get("topic")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_PREVIEW)
                    .to_owned();
                let field = args
                    .get("field")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let (tx, rx) = mpsc::channel();
                self.sender_for(target_id)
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
                self.sender_for(target_id)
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
                self.sender_for(target_id)
                    .send(WorkerCmd::Locate { reply: tx })
                    .map_err(|_| "Orion bridge worker is not running".to_owned())?;
                let out = rx
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|_| "timed out locating board".to_owned())??;
                Ok(Value::String(out))
            }
            "led.states" | "led.state.set" | "led.state.restore" | "led.request"
            | "led.release" | "led.status" | "led.animations" | "led.animation.save"
            | "led.animation.delete" | "led.queue" | "led.brightness.set" => {
                self.own_leds(target_id)?;
                self.leds.call(name, &args)
            }
            // This board's ring is the LED manager's; another's, or a named strip, is written as given.
            "board.ring.set" if args["resource"].as_str().unwrap_or("").trim().is_empty() && self.own_leds(target_id).is_ok() => {
                self.leds.call(name, &args)
            }
            "board.ring.set" => {
                let pixels = crate::led::pixels(&args)?;
                let resource = args
                    .get("resource")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let (tx, rx) = mpsc::channel();
                self.sender_for(target_id)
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
                self.sender_for(target_id)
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
            "board.slots.install" => Err(
                "board.slots.install is an MCU board's install in chunks; this board installs a Lemnos slot bundle"
                    .to_owned(),
            ),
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
                self.sender_for(target_id)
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
                    .map_or(300, |n| (n as usize).clamp(1, 2000));
                let (entries, files_read) = self.fetch_local_logs();
                logs_page(
                    entries,
                    files_read,
                    &args,
                    limit,
                    crate::journal::PAGE_BYTES,
                )
            }
            "board.journal" => crate::journal::read(&crate::journal::Ask::from_args(&args)?),
            "board.journal.units" => crate::journal::units(),
            "board.software.restart" => software_restart(Path::new(SOFTWARE_RESTART_DIR)),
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
            // The IMU calibration tool's calls: described, not yet served on a Linux board.
            "imu.stream.start"
            | "imu.stream.stop"
            | "imu.calibration.get"
            | "imu.calibration.set"
            | "imu.calibration.clear" => Err(format!(
                "`{name}` is not served on this board yet: the IMU's stream and calibration come with lemnosd's calibration contracts"
            )),
            _ => Err(format!("`{name}` is not on this board")),
        }
    }

    fn build_controller_status(&self, id: Option<&str>) -> Value {
        let bid = id
            .map(str::to_owned)
            .or_else(|| self.local_board_id())
            .unwrap_or_default();
        let topics = self.topics.lock().unwrap_or_else(|e| e.into_inner());
        let board = topics.get(&format!("board:{bid}")).cloned();
        let hw_rows: Vec<Value> = board
            .as_ref()
            .and_then(|b| b.get("hardware"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|d| {
                        let readings: Vec<Value> = d
                            .get("readings")
                            .and_then(Value::as_array)
                            .map(|rs| {
                                rs.iter()
                                    .filter(|r| {
                                        r.get("number").is_some_and(|v| !v.is_null())
                                            || r.get("text").is_some_and(|v| !v.is_null())
                                    })
                                    .map(|r| {
                                        let val = if let Some(n) =
                                            r.get("number").and_then(Value::as_f64)
                                        {
                                            if let Some(u) = r.get("unit").and_then(Value::as_str) {
                                                format!("{n:.1} {u}")
                                            } else {
                                                format!("{n:.1}")
                                            }
                                        } else {
                                            r.get("text")
                                                .and_then(Value::as_str)
                                                .unwrap_or("")
                                                .to_owned()
                                        };
                                        json!({
                                            "name": r.get("name").and_then(Value::as_str).unwrap_or(""),
                                            "value": val,
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        json!({
                            "name": d.get("name").and_then(Value::as_str).unwrap_or(""),
                            "shown": d.get("shown").and_then(Value::as_str).unwrap_or(""),
                            "kind": d.get("kind").cloned().unwrap_or(Value::Null),
                            "health": d.get("health").cloned().unwrap_or(json!("ok")),
                            "readings": readings,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        json!({
            "orion_live": true,
            "orion_version": self.version,
            "node_name": bid,
            "resources": [],
            "boards_behind": [],
            "hardware": hw_rows,
            "packages": [],
        })
    }

    /// Every log line this board can give, oldest first: Orion's, the journal's of the board's stack (its
    /// newest 2000; the units write there, not to files), then each log file's (its last 64 KiB), and the
    /// sources read. A journal that cannot be read says why in a line of its own.
    fn fetch_local_logs(&self) -> (Vec<Value>, Vec<String>) {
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

        match crate::journal::stack_lines(2000) {
            Ok(lines) => {
                entries.extend(lines);
                files_read.push("journal".to_owned());
            }
            Err(err) => entries.push(json!({
                "source": "journal",
                "unit": "helios-api",
                "level": "error",
                "text": format!("the journal was not read: {err}"),
            })),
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
                for line in text.lines().filter(|l| !l.trim().is_empty()) {
                    entries.push(json!({
                        "source": src,
                        "unit": infer_unit(line),
                        "level": infer_level(line),
                        "text": line.trim_end(),
                    }));
                }
            }
        }

        (entries, files_read)
    }
}

/// A page of `entries` (oldest first), as `board.logs.fetch` answers: at most `limit` lines, after the cursor
/// `after` (the oldest of them) or before `before` (the newest), or the newest; cut to `budget` bytes of entry
/// JSON. A cursor is a line's place in the list.
fn logs_page(
    mut entries: Vec<Value>,
    files_read: Vec<String>,
    args: &Value,
    limit: usize,
    budget: usize,
) -> Result<Value, String> {
    let cursor = |key: &str| -> Result<Option<usize>, String> {
        match args
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            None => Ok(None),
            Some(text) => text.parse().map(Some).map_err(|_| {
                format!("board.logs.fetch: `{key}` {text:?} is not a cursor of this board")
            }),
        }
    };
    let (after, before) = (cursor("after")?, cursor("before")?);
    if after.is_some() && before.is_some() {
        return Err(
            "board.logs.fetch: ask for the lines `after` a cursor or `before` one, not both".into(),
        );
    }
    // The window, as places in the list.
    let (mut start, mut end) = match (after, before) {
        (Some(a), _) => {
            let start = (a + 1).min(entries.len());
            (start, (start + limit).min(entries.len()))
        }
        (None, b) => {
            let end = b.unwrap_or(entries.len()).min(entries.len());
            (end.saturating_sub(limit), end)
        }
    };
    let size = |entry: &Value| serde_json::to_vec(entry).map_or(0, |b| b.len()) + 1;
    let mut used = 0;
    let read = end - start;
    if after.is_some() {
        let kept = entries[start..end]
            .iter()
            .take_while(|e| {
                used += size(e);
                used <= budget
            })
            .count();
        end = start + kept;
    } else {
        let kept = entries[start..end]
            .iter()
            .rev()
            .take_while(|e| {
                used += size(e);
                used <= budget
            })
            .count();
        start = end - kept;
    }
    let truncated = end - start < read;
    let older = (start > 0).then(|| start.to_string());
    // The last line's place; an empty page's is just before where it starts.
    let next = if end > start {
        Some(end - 1)
    } else {
        start.checked_sub(1)
    };
    let next = next.map(|n| n.to_string());
    let page: Vec<Value> = entries.drain(start..end).collect();
    Ok(json!({
        "entries": page,
        "roots_checked": ["orion.log", "journal", "/data/logs", "/var/log"],
        "files_read": files_read,
        "older": older,
        "next": next,
        "truncated": truncated,
    }))
}

/// Where a board that can restart its applications alone takes the ask (raze-base's raze-apps-restart.path).
const SOFTWARE_RESTART_DIR: &str = "/run/raze-apps";

/// Asks the board to restart its applications, helios-api among them, by writing `restart` in `dir`; the board waits a
/// second before it restarts them, so this answer goes out first. Orion and Lemnos stay up. A board without `dir` has
/// no such restart.
fn software_restart(dir: &Path) -> Result<Value, String> {
    if !dir.is_dir() {
        return Err(format!(
            "`board.software.restart` is not on this board (it has no {})",
            dir.display()
        ));
    }
    let ask = dir.join("restart");
    let at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    fs::write(&ask, format!("{at_ms}\n"))
        .map_err(|e| format!("the restart was not asked for: {}: {e}", ask.display()))?;
    Ok(Value::Null)
}

/// What `board.nt4.set` asks for; a field left out is left as it is ([`Nt4Request::over`]), and `off`
/// switches client mode off.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Nt4Request {
    server: Option<String>,
    name: Option<String>,
    period_ms: Option<u32>,
    max_payload: Option<u32>,
    publish: Vec<String>,
    accept: Vec<String>,
    off: bool,
}

impl Nt4Request {
    /// Keep a team selector distinct from a literal server, even its conventional address.
    /// An explicit server takes precedence. A set that changes nothing is refused.
    fn from_args(args: &Value) -> Result<Self, String> {
        let text = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let number = |key: &str| -> Result<Option<u32>, String> {
            match args.get(key).and_then(Value::as_u64) {
                None | Some(0) => Ok(None),
                Some(n) => u32::try_from(n)
                    .map(Some)
                    .map_err(|_| format!("`{key}` {n} is too large")),
            }
        };
        let off = args.get("off").and_then(Value::as_bool) == Some(true);
        let team_given = args.get("team").and_then(Value::as_u64).unwrap_or(0) != 0;
        if off && (text("server").is_some() || team_given) {
            return Err(
                "`off` switches client mode off: it does not go with a server or team".into(),
            );
        }
        let mut server = text("server");
        if server.is_none() {
            match args.get("team").and_then(Value::as_u64).unwrap_or(0) {
                0 => {}
                team @ 1..=25599 => {
                    server = Some(format!("team/{team}"));
                }
                team => return Err(format!("team {team} is not a team number (1 to 25599)")),
            }
        }
        let request = Self {
            server,
            name: text("name"),
            period_ms: number("period_ms")?,
            max_payload: number("max_payload")?,
            publish: json_str_list(args.get("publish")),
            accept: json_str_list(args.get("accept")),
            off,
        };
        if request == Self::default() {
            return Err(
                "nothing to change: give a server or team, a name, a period, a payload size, rules or off"
                    .into(),
            );
        }
        Ok(request)
    }

    /// The whole configuration to set: Orion takes one (a server or name left out is client mode off
    /// or the default name, a period or payload left out the default, empty rules none), so what this
    /// leaves out is taken from `now`. Server and name are client mode's: in server mode `server` is
    /// the listen address, not one to keep.
    fn over(&self, now: &Nt4ConfigNow) -> Nt4Request {
        let client = now.mode == "client";
        let kept = |value: &str| (client && !value.is_empty()).then(|| value.to_owned());
        let kept_number = |n: u32| (n != 0).then_some(n);
        let kept_rules = |given: &[String], now: &[String]| {
            if given.is_empty() {
                now.to_vec()
            } else {
                given.to_vec()
            }
        };
        Nt4Request {
            server: if self.off {
                None
            } else {
                self.server.clone().or_else(|| kept(&now.server))
            },
            name: self.name.clone().or_else(|| kept(&now.name)),
            period_ms: self.period_ms.or_else(|| kept_number(now.period_ms)),
            max_payload: self.max_payload.or_else(|| kept_number(now.max_payload)),
            publish: kept_rules(&self.publish, &now.publish),
            accept: kept_rules(&self.accept, &now.accept),
            off: self.off,
        }
    }
}

/// The name `board.hostname.set` gives the board, checked as one DNS label (Orion takes it as
/// lowercase); an empty name gives back the name the board had from its image.
fn hostname_request(args: &Value) -> Result<Option<String>, String> {
    let Some(name) = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let label = name.len() <= 63
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !label {
        return Err(format!(
            "`{name}` is not a network name: up to 63 letters, digits and `-`, not starting or ending with `-`"
        ));
    }
    Ok(Some(name.to_owned()))
}

fn json_str_list(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

const CAMERA_PUBLISHER_TOPIC: &str = "helios.camera_publisher";
/// Where `camera.publisher.alias`'s aliases are kept, beside the settings file.
const CAMERA_ALIASES_FILE: &str = "camera-aliases.json";

/// A `/CameraPublisher/<name>` alias, which is also a host name (`<name>.local`): 1 to 63 letters, digits, `-`, `_`.
fn is_camera_alias_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Whether `asked` names `camera` (a Styx id, `lemnos:cam0-sensor`): the id itself, or its device without the
/// `-sensor` role (`cam0`), as add-on claims name cameras.
fn names_camera(asked: &str, camera: &str) -> bool {
    let device = camera.rsplit(':').next().unwrap_or(camera);
    asked == camera || asked == device || Some(asked) == device.strip_suffix("-sensor")
}
const CAMERA_PUBLISHER_DEFAULT_FPS: u32 = 30;
const CAMERA_PUBLISHER_FIELDS: [Field<'static>; 6] = [
    Field {
        name: "streams",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    },
    Field {
        name: "source",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    },
    Field {
        name: "description",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    },
    Field {
        name: "connected",
        ty: FieldType::Bool,
        unit: "",
        type_name: "",
    },
    Field {
        name: "mode",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    },
    Field {
        name: "modes",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct CameraPublisherSnapshot {
    camera_name: String,
    streams_json: String,
    source: String,
    description: String,
    connected: bool,
    mode: String,
    modes_json: String,
}

#[derive(Default)]
struct CameraPublisherState {
    publisher: Option<Publisher>,
    last_snapshot: Option<CameraPublisherSnapshot>,
    /// Each alias's own topic (`helios.camera_publisher.<alias>`) and what it last published.
    aliases: BTreeMap<String, (Publisher, Option<CameraPublisherSnapshot>)>,
    nt4_synced_camera: Option<String>,
    nt4_retry_after: Option<Instant>,
}

type DeclCache = BTreeMap<String, (Vec<u8>, Vec<(String, FieldType)>)>;

struct SessionState {
    /// The newest sample time seen on the Lemnos value topics, and the rate they arrive at (an average).
    values_newest_ns: u128,
    values_rate_hz: Option<f64>,
    imu_fusion: ImuFusion,
    imu_started: Instant,
    board_id: String,
    board_topic: String,
    board_fast_topic: String,
    /// The serial fact the board id was made from.
    serial: String,
    node_name: String,
    hostname: String,
    model: String,
    is_local: bool,
    device_json: Value,
    topics: BTreeMap<String, Subscriber>,
    decl_cache: DeclCache,
    /// On-demand camera preview subscriptions and when each was last read, dropped after
    /// `PREVIEW_IDLE_DROP` so Styx stops JPEG-encoding previews when no HTTP viewer is attached.
    preview_subs: BTreeMap<String, (Subscriber, Instant)>,
    descriptions: BTreeMap<String, DeviceDesc>,
    history: BTreeMap<(String, String), VecDeque<f64>>,
    styx_cameras: Vec<String>,
    /// Each Styx camera's preview topic, as Styx lists it; the first is the default camera's.
    preview_topics: Vec<String>,
    camera_publisher: CameraPublisherState,
    slots_resource: Option<String>,
    ring_resource: Option<String>,
    log_sub: Option<Subscriber>,
    /// `orion.peers.clock` on the local board, its fields' names as declared, and the comparison being gathered.
    clock_sub: Option<(Subscriber, Vec<String>, crate::clock_sync::OrionClockTopic)>,
    /// Live Orion publishers mirroring `orion.publish` topics from `daedalusd` onto `orion-node`.
    vision_topic_pubs: BTreeMap<String, Publisher>,
    /// Last mirrored sequence number per local `orion.publish` topic.
    vision_topic_seqs: BTreeMap<String, u64>,
    /// Live Orion subscribers bridging external / peer-Raze Orion topics into `daedalusd` `orion.subscribe`.
    vision_topic_subs: BTreeMap<(String, String), Subscriber>,
    slots_cache: Value,
    last_slots_at: Option<Instant>,
    said: Option<Value>,
}

fn run_orion_worker(
    bridge: Arc<Bridge>,
    addr: Address,
    is_primary: bool,
    self_tx: mpsc::Sender<WorkerCmd>,
    cmd_rx: mpsc::Receiver<WorkerCmd>,
    shutdown: Arc<AtomicBool>,
) {
    let mut last_board_id: Option<String> = None;

    while !shutdown.load(Ordering::Relaxed) {
        let opts = Options {
            patience: Patience::Within(Duration::from_secs(3)),
            ..Options::default()
        };
        let orion = match Orion::connect_with(&addr, "helios-api", opts) {
            Ok(client) => client,
            Err(err) => {
                if is_primary {
                    bridge.log_line(&format!("orion connect retry ({addr}): {err}"));
                    crate::faults::fault("orion", &format!("cannot connect to {addr}: {err}"));
                } else if let Some(bid) = last_board_id.as_deref() {
                    bridge.mark_peer_offline(bid);
                }
                drain_cmds_disconnected(&cmd_rx);
                thread::sleep(Duration::from_secs(if is_primary { 1 } else { 4 }));
                continue;
            }
        };

        bridge.log_line(&format!("connected to Orion ({addr})"));
        match wait_for_serial(&orion, &bridge, &addr, &cmd_rx, &shutdown) {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => {
                bridge.log_line(&format!("orion session init failed ({addr}): {err}"));
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        }
        let mut state = match init_session(&orion, &bridge, &addr, is_primary, self_tx.clone()) {
            Ok(s) => s,
            Err(err) => {
                bridge.log_line(&format!("orion session init failed ({addr}): {err}"));
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        if let Some(old) = last_board_id.as_deref()
            && old != state.board_id
        {
            bridge.log_line(&format!(
                "board id changed from {old} to {} ({addr})",
                state.board_id
            ));
            bridge.forget_device(old);
        }
        last_board_id = Some(state.board_id.clone());
        if is_primary {
            crate::faults::clear("orion");
            // A fragment lives as long as the session that sent it: a new session sends them all again.
            bridge
                .addon_nt4
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            if let Err(err) = bridge.sync_addon_fragments(&orion) {
                bridge.log_line(&format!("add-on NT4 fragments not sent: {err}"));
            }
        }

        let mut last_identity = Instant::now();
        let mut last_full = Instant::now() - FULL_TICK;
        let mut last_fast = Instant::now() - FAST_TICK;
        let mut last_peer_scan = Instant::now() - PEER_SCAN_TICK;
        let mut last_start_ask: Option<Instant> = None;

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
                    WorkerCmd::PreviewAt {
                        stream,
                        timestamp_ns,
                        reply,
                    } => {
                        let _ = reply.send(handle_preview_at(
                            &orion,
                            &mut state,
                            &stream,
                            timestamp_ns,
                        ));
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
                    WorkerCmd::Resources { prefix, reply } => {
                        let res = orion
                            .resources(&prefix)
                            .map(|list| {
                                // One whose provider is gone stays listed, and takes no name.
                                list.iter()
                                    .filter(|r| r.state != ResourceState::Lost)
                                    .map(|r| r.name.clone())
                                    .collect()
                            })
                            .map_err(|e| e.to_string());
                        let _ = reply.send(res);
                    }
                    WorkerCmd::Forget { resource, reply } => {
                        let _ = reply.send(crate::orion_api::forget(&orion, &resource));
                    }
                    WorkerCmd::AddonFragments { reply } => {
                        let _ = reply.send(bridge.sync_addon_fragments(&orion));
                    }
                    WorkerCmd::Nt4Get { reply } => {
                        let res = handle_nt4_get(&orion);
                        let _ = reply.send(res);
                    }
                    WorkerCmd::Nt4Set { request, reply } => {
                        let _ = reply.send(handle_nt4_set(&orion, &mut state, &request));
                    }
                    WorkerCmd::Nt4Reset { reply } => {
                        let res = handle_nt4_reset(&orion, &mut state);
                        let _ = reply.send(res);
                    }
                    WorkerCmd::HostnameGet { reply } => {
                        let res = handle_hostname_get(&orion);
                        let _ = reply.send(res);
                    }
                    WorkerCmd::HostnameSet { name, reply } => {
                        let res = handle_hostname_set(&orion, &mut state, name.as_deref());
                        let _ = reply.send(res);
                        force_full = true;
                    }
                }
            }

            if let Err(err) = drain_orion(&orion, 64) {
                bridge.log_line(&format!("orion connection lost ({addr}): {err}"));
                if is_primary {
                    crate::faults::fault("orion", &format!("connection to {addr} lost: {err}"));
                }
                if !is_primary {
                    bridge.mark_peer_offline(&state.board_id);
                }
                break;
            }

            // The serial is read once the board publishes it; should it change, the session starts again
            // under the new id, and the old one is dropped.
            if last_identity.elapsed() >= IDENTITY_TICK {
                last_identity = Instant::now();
                if let Ok(node) = orion.node()
                    && let Some(serial) = board_serial(&node.facts)
                    && serial != state.serial
                {
                    bridge.log_line(&format!(
                        "the board's serial changed from {} to {serial} ({addr}): starting again",
                        state.serial
                    ));
                    break;
                }
            }

            // Primary Orion session discovers other Orion boards heard on the robot network!
            if is_primary && last_peer_scan.elapsed() >= PEER_SCAN_TICK {
                last_peer_scan = Instant::now();
                if let Ok(heard) = orion.boards() {
                    for peer in heard.boards {
                        if peer.name == state.node_name {
                            continue;
                        }
                        if let Some(best) = pick_peer_addr(&peer.addresses) {
                            let url = best.url(peer.port);
                            bridge.ensure_peer(&url);
                        }
                    }
                }
            }

            if force_full || last_full.elapsed() >= FULL_TICK {
                if let Err(err) = publish_full(&orion, &bridge, &mut state) {
                    bridge.log_line(&format!("orion read error ({addr}): {err}"));
                    if !is_primary {
                        bridge.mark_peer_offline(&state.board_id);
                    }
                    break;
                }
                last_full = Instant::now();
                last_fast = Instant::now();
            } else if (new_values_sample(&mut state) && last_fast.elapsed() >= MIN_FAST_GAP)
                || last_fast.elapsed() >= FAST_TICK
            {
                publish_fast(&bridge, &mut state);
                sync_orion_vision_topics(&orion, &mut state, &bridge.pipelines);
                last_fast = Instant::now();
            }

            if !state.preview_subs.is_empty() {
                state
                    .preview_subs
                    .retain(|_, (_, last_used)| last_used.elapsed() < PREVIEW_IDLE_DROP);
            }

            // Whether what the board ran before it restarted may start again: asked of the slots device until it says,
            // and while it holds the work (a release may come).
            if is_primary
                && last_start_ask.is_none_or(|t| t.elapsed() >= START_ASK_TICK)
                && bridge.pipelines.start.asking()
                && let Some(res) = state.slots_resource.clone()
            {
                last_start_ask = Some(Instant::now());
                if let Ok(out) = call_lemnos_method(
                    &orion,
                    &res,
                    "system.start/1",
                    "state",
                    b"",
                    Duration::from_secs(2),
                ) {
                    bridge.pipelines.start.take(&String::from_utf8_lossy(&out));
                }
            }

            let wait = Duration::from_millis(if is_primary { 8 } else { 15 });
            if let Ok(cmd) = cmd_rx.recv_timeout(wait) {
                match cmd {
                    WorkerCmd::RefreshNow => {
                        let _ = publish_full(&orion, &bridge, &mut state);
                        last_full = Instant::now();
                        last_fast = Instant::now();
                    }
                    WorkerCmd::CameraFrame {
                        topic,
                        field,
                        reply,
                    } => {
                        let res = handle_camera_frame(&orion, &mut state, &topic, &field);
                        let _ = reply.send(res);
                    }
                    other => {
                        // Re-queue onto next immediate drain pass (non-frame command).
                        let _ = self_tx.send(other);
                    }
                }
            }
        }
    }
}

/// Where fragments go: the board's gateway, or a test's record.
trait FragmentSink {
    /// Sends `owner`'s rules (none withdraws it); the gateway's state and reason.
    fn set_fragment(&self, owner: &str, publish: &[&str], accept: &[&str]) -> (String, String);
}

impl FragmentSink for Orion {
    fn set_fragment(&self, owner: &str, publish: &[&str], accept: &[&str]) -> (String, String) {
        match self.set_nt4_fragment(owner, publish, accept) {
            Ok(now) => (now.state, now.reason),
            Err(err) => ("failed".to_owned(), err.to_string()),
        }
    }
}

/// Makes `held` what `want` lists (helios-addond's `nt4.fragments`: `[{owner, publish, accept}]`): each is sent,
/// and each owner held before and not listed now is sent empty, which withdraws it.
fn sync_fragments(sink: &impl FragmentSink, held: &mut BTreeMap<String, Value>, want: &Value) {
    let mut now = BTreeMap::new();
    for f in want.as_array().into_iter().flatten() {
        let Some(owner) = f["owner"].as_str() else {
            continue;
        };
        let rules = |k: &str| -> Vec<&str> {
            f[k].as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        };
        let (state, reason) = sink.set_fragment(owner, &rules("publish"), &rules("accept"));
        now.insert(owner.to_owned(), json!({"state": state, "reason": reason}));
    }
    for gone in held.keys().filter(|o| !now.contains_key(*o)) {
        let _ = sink.set_fragment(gone, &[], &[]);
    }
    *held = now;
}

fn pick_peer_addr(addrs: &[orion::heard::HeardAt]) -> Option<&orion::heard::HeardAt> {
    addrs
        .iter()
        .find(|a| matches!(a.ip, IpAddr::V4(v4) if !v4.is_loopback()))
        .or_else(|| addrs.first())
}

fn drain_cmds_disconnected(rx: &mpsc::Receiver<WorkerCmd>) {
    while let Ok(cmd) = rx.try_recv() {
        let msg = "Orion daemon is not answering yet".to_owned();
        match cmd {
            WorkerCmd::CameraFrame { reply, .. }
            | WorkerCmd::RingSet { reply, .. }
            | WorkerCmd::Nt4Get { reply }
            | WorkerCmd::Nt4Set { reply, .. }
            | WorkerCmd::Nt4Reset { reply }
            | WorkerCmd::HostnameGet { reply }
            | WorkerCmd::HostnameSet { reply, .. } => {
                let _ = reply.send(Err(msg));
            }
            WorkerCmd::PreviewAt { reply, .. } => {
                let _ = reply.send(Err(msg));
            }
            WorkerCmd::Action { reply, .. }
            | WorkerCmd::Locate { reply }
            | WorkerCmd::PowerSwitchSet { reply, .. }
            | WorkerCmd::SlotCall { reply, .. } => {
                let _ = reply.send(Err(msg));
            }
            WorkerCmd::Resources { reply, .. } => {
                let _ = reply.send(Err(msg));
            }
            WorkerCmd::Forget { reply, .. } => {
                let _ = reply.send(Err(msg));
            }
            WorkerCmd::AddonFragments { reply } => {
                let _ = reply.send(Err(msg));
            }
            WorkerCmd::RefreshNow => {}
        }
    }
}

/// The board's serial, as lemnos-orion publishes it (`serial`, or `hardware_serial`).
fn board_serial(facts: &[Fact]) -> Option<String> {
    ["serial", "hardware_serial"].iter().find_map(|name| {
        facts
            .iter()
            .find(|f| f.name == *name)
            .and_then(|f| std::str::from_utf8(&f.value).ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

/// Waits, with no limit, until the board publishes its serial: the board id is made from it, and a
/// name guessed before it comes would be one Atlas cannot find. Calls that come meanwhile are answered
/// that the board is not ready, and the log says it is waiting. `Ok(false)` on shutdown.
fn wait_for_serial(
    orion: &Orion,
    bridge: &Bridge,
    addr: &Address,
    cmd_rx: &mpsc::Receiver<WorkerCmd>,
    shutdown: &AtomicBool,
) -> Result<bool, String> {
    let started = Instant::now();
    let mut said = None::<Instant>;
    loop {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let node = orion.node().map_err(|e| e.to_string())?;
        if board_serial(&node.facts).is_some() {
            if said.is_some() {
                bridge.log_line(&format!(
                    "the board's serial fact came after {} s ({addr})",
                    started.elapsed().as_secs()
                ));
            }
            return Ok(true);
        }
        if said.is_none_or(|at| at.elapsed() >= SERIAL_SAY) {
            said = Some(Instant::now());
            bridge.log_line(&format!(
                "waiting for the board's serial fact (lemnos-orion publishes it) before naming the board ({addr}), {} s so far",
                started.elapsed().as_secs()
            ));
        }
        drain_cmds_disconnected(cmd_rx);
        orion.pump(SERIAL_POLL).map_err(|e| e.to_string())?;
    }
}

fn init_session(
    orion: &Orion,
    bridge: &Bridge,
    addr: &Address,
    is_primary: bool,
    self_tx: mpsc::Sender<WorkerCmd>,
) -> Result<SessionState, String> {
    let node = orion.node().map_err(|e| e.to_string())?;
    let fact = |k: &str| -> Option<String> {
        node.facts
            .iter()
            .find(|f| f.name == k)
            .and_then(|f| std::str::from_utf8(&f.value).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };

    let addr_str = addr.to_string();
    let is_local = !addr_str.contains("tcp://");
    let is_systemcore = node.name.to_ascii_lowercase().contains("systemcore")
        || fact("family").is_some_and(|f| f.eq_ignore_ascii_case("systemcore"))
        || (is_local && Path::new("/etc/lemnos/systemcore.toml").is_file());

    let family = fact("family").or_else(|| fact("board")).unwrap_or_else(|| {
        if is_systemcore {
            "systemcore".to_owned()
        } else {
            "raze".to_owned()
        }
    });
    // Never a guess: the session waited for it (`wait_for_serial`).
    let serial = board_serial(&node.facts).ok_or("the board's serial fact went away")?;
    let board_id = format!("{family}:{serial}");
    let display_name = fact("hostname")
        .or_else(|| fact("product"))
        .unwrap_or_else(|| node.name.clone());
    let product = fact("product").unwrap_or_else(|| {
        if is_systemcore {
            "systemcore".to_owned()
        } else {
            "helios-raze".to_owned()
        }
    });
    let model = fact("model").unwrap_or_else(|| {
        if is_systemcore {
            "WPILib SystemCore".to_owned()
        } else {
            "HeliOS Raze".to_owned()
        }
    });
    let version = fact("version")
        .or_else(|| fact("slot"))
        .unwrap_or_else(|| bridge.version.clone());

    let ip = fact("ip")
        .or_else(|| extract_tcp_ip(&addr_str))
        .or_else(|| if is_local { detect_local_ip() } else { None });
    let link_label = if is_local {
        ip.clone().unwrap_or_else(|| "local-board".to_owned())
    } else {
        ip.clone().unwrap_or_else(|| addr_str.clone())
    };
    let link_name = if is_local { "local" } else { "orion-net" };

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
    let app_url = if is_primary {
        Value::Null
    } else {
        ip.as_ref()
            .map(|host| json!(format!("http://{host}:5800")))
            .unwrap_or(Value::Null)
    };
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
            "link": link_name,
            "address": link_label,
            "attributes": attributes,
        },
        "presence": "online",
        "health": "ok",
        "links": [{
            "link": link_name,
            "kind": { "kind": "ethernet" },
            "address": link_label,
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
        "role": if is_systemcore { json!("controller") } else { Value::Null },
        "orion_ready": true,
        "default_version": version,
        "serial": serial,
        "ip": ip,
        "mdns_host": fact("hostname").map(|h| format!("{h}.local")),
        "app_url": app_url,
    });

    bridge.register_device(
        &board_id,
        device_json.clone(),
        addr.clone(),
        self_tx,
        is_primary,
    );

    let hostname = fact("hostname").unwrap_or_else(|| node.name.clone());
    let log_sub = orion.subscribe("orion.log").ok();
    let clock_sub = is_local
        .then(|| orion.subscribe(crate::clock_sync::ORION_CLOCK_TOPIC).ok())
        .flatten()
        .map(|sub| {
            (
                sub,
                Vec::new(),
                crate::clock_sync::OrionClockTopic::default(),
            )
        });

    let board_topic = format!("board:{board_id}");
    let board_fast_topic = format!("board_fast:{board_id}");
    Ok(SessionState {
        values_newest_ns: 0,
        values_rate_hz: None,
        imu_fusion: ImuFusion::default(),
        imu_started: Instant::now(),
        board_id,
        board_topic,
        board_fast_topic,
        serial,
        node_name: node.name,
        hostname,
        model,
        is_local,
        device_json,
        topics: BTreeMap::new(),
        decl_cache: BTreeMap::new(),
        preview_subs: BTreeMap::new(),
        descriptions: BTreeMap::new(),
        history: BTreeMap::new(),
        styx_cameras: Vec::new(),
        preview_topics: Vec::new(),
        camera_publisher: CameraPublisherState::default(),
        slots_resource: None,
        ring_resource: None,
        log_sub,
        clock_sub,
        vision_topic_pubs: BTreeMap::new(),
        vision_topic_seqs: BTreeMap::new(),
        vision_topic_subs: BTreeMap::new(),
        slots_cache: Value::Null,
        last_slots_at: None,
        said: None,
    })
}

fn nt4_now_json(now: &Nt4ConfigNow) -> Value {
    // Older replies omit the peer. Only a connected client configured with a
    // literal socket address has an unambiguous fallback. Never guess a team's IP.
    let connected_server = if now.mode != "client" || !now.connected {
        None
    } else if !now.connected_server.is_empty() {
        Some(now.connected_server.as_str())
    } else {
        now.server
            .parse::<std::net::SocketAddr>()
            .is_ok()
            .then_some(now.server.as_str())
    };
    json!({
        "supported": true,
        "mode": now.mode,
        "server": if now.server.is_empty() { Value::Null } else { json!(now.server) },
        "name": now.name,
        "period_ms": now.period_ms,
        "max_payload": now.max_payload,
        "connected": now.connected,
        "connected_server": connected_server,
        "overridden": now.overridden,
        "publish": now.publish,
        "accept": now.accept,
        "sent": now.sent,
        "taken": now.taken,
        "expired": now.expired,
        "refused": now.refused,
        "status": if now.connected { "connected" } else if now.mode == "off" { "off" } else { "connecting" },
    })
}

fn handle_nt4_get(orion: &Orion) -> Result<Value, String> {
    match orion.nt4_config() {
        Ok(now) => Ok(nt4_now_json(&now)),
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("level") || msg.contains("unsupported") {
                Ok(json!({
                    "supported": false,
                    "mode": "off",
                    "server": Value::Null,
                    "name": "",
                    "period_ms": 20,
                    "max_payload": 1024,
                    "connected": false,
                    "connected_server": null,
                    "overridden": false,
                    "publish": [],
                    "accept": [],
                    "status": "unsupported",
                    "reason": msg,
                }))
            } else {
                Err(msg)
            }
        }
    }
}

/// Sets what `request` asks over the board's configuration now, read in the same turn on the connection.
fn handle_nt4_set(
    orion: &Orion,
    state: &mut SessionState,
    request: &Nt4Request,
) -> Result<Value, String> {
    let now = orion
        .nt4_config()
        .map_err(|e| format!("the board did not say its NT4 settings: {e}"))?;
    let mut whole = request.over(&now);
    let mut synced_camera: Option<String> = None;
    if state.is_local
        && (!state.preview_topics.is_empty() || state.camera_publisher.publisher.is_some())
        && !whole.off
        && (whole.server.is_some() || now.mode == "server")
    {
        let cam_name = camera_publisher_name(Some(&state.hostname), &state.node_name);
        let aliases: Vec<String> = state.camera_publisher.aliases.keys().cloned().collect();
        whole.publish = merge_camera_publisher_rules(&whole.publish, &cam_name, &aliases);
        synced_camera = Some(
            std::iter::once(cam_name)
                .chain(aliases)
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    let pub_refs: Vec<&str> = whole.publish.iter().map(String::as_str).collect();
    let acc_refs: Vec<&str> = whole.accept.iter().map(String::as_str).collect();
    let update = Nt4ConfigUpdate {
        // Orion persists team selectors and discovers the peer again on reconnect.
        server: whole.server.as_deref(),
        name: whole.name.as_deref(),
        period_ms: whole.period_ms,
        max_payload: whole.max_payload,
        publish: &pub_refs,
        accept: &acc_refs,
    };
    let updated = orion
        .set_nt4_config(&update)
        .map_err(|e| format!("the board did not take the NT4 change: {e}"))?;
    state.camera_publisher.nt4_synced_camera = synced_camera;
    state.camera_publisher.nt4_retry_after = None;
    Ok(nt4_now_json(&updated))
}

fn handle_nt4_reset(orion: &Orion, state: &mut SessionState) -> Result<Value, String> {
    let now = orion
        .reset_nt4_config()
        .map_err(|e| format!("the board did not reset its NT4 settings: {e}"))?;
    state.camera_publisher.nt4_synced_camera = None;
    state.camera_publisher.nt4_retry_after = None;
    Ok(nt4_now_json(&now))
}

fn hostname_now_json(now: &HostNameNow) -> Value {
    json!({
        "supported": true,
        "hostname": now.name,
        "default_hostname": now.default,
        "said": now.said,
    })
}

fn handle_hostname_get(orion: &Orion) -> Result<Value, String> {
    match orion.host_name() {
        Ok(now) => Ok(hostname_now_json(&now)),
        Err(err) => Ok(json!({
            "supported": false,
            "hostname": "",
            "default_hostname": "",
            "said": err.to_string(),
        })),
    }
}

fn handle_hostname_set(
    orion: &Orion,
    state: &mut SessionState,
    name: Option<&str>,
) -> Result<Value, String> {
    let now = orion
        .set_host_name(name)
        .map_err(|e| format!("the board did not take the name: {e}"))?;
    if !now.name.trim().is_empty() {
        state.hostname = now.name.trim().to_owned();
    }
    state.camera_publisher.nt4_synced_camera = None;
    state.camera_publisher.nt4_retry_after = None;
    Ok(hostname_now_json(&now))
}

// `describe` is cached for metadata. Lemnos updates the device's state, health and
// reason together on .status, including an empty reason when the device recovers.
#[derive(Default)]
struct LemnosStatus {
    from_status: bool,
    state: Option<String>,
    health: Option<String>,
    reason: Option<String>,
}

impl LemnosStatus {
    fn observe(&mut self, topic: &str, publisher: Status, fields: &[(String, FieldValue)]) {
        // Orion retains the last samples even after the publisher has gone.
        if publisher != Status::Live {
            return;
        }
        let text = |key: &str| {
            fields
                .iter()
                .find(|(name, _)| name == key)
                .and_then(|(_, (_, value))| value.as_deref())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
        };
        if topic.ends_with(".status") {
            let state = text("state");
            let health = text("health");
            if state.is_some() || health.is_some() {
                self.from_status = true;
                self.state = state;
                self.health = health;
                self.reason = text("reason");
            }
        } else if topic.ends_with(".health") && !self.from_status {
            self.health = text("health").or_else(|| text("status"));
            self.reason = text("reason");
        }
    }

    fn resolve<'a>(
        &'a self,
        desc: Option<&'a DeviceDesc>,
        resource: ResourceState,
    ) -> DeviceStatus<'a> {
        let state = self
            .state
            .as_deref()
            .or_else(|| desc.and_then(|d| d.state.as_deref()))
            .unwrap_or(match resource {
                ResourceState::Ready => "running",
                ResourceState::Pending => "off",
                _ => "retrying",
            });
        let reason = if self.from_status {
            self.reason.as_deref()
        } else {
            desc.and_then(|d| d.reason.as_deref())
        };
        // A retrying device can report "ok" for its driver. Only running devices
        // can count as healthy or held. Keep explicit failures and raw readings.
        let health = self.health.as_deref().map(|h| {
            if state != "running" && (healthy(h) || h.eq_ignore_ascii_case("held")) {
                "degraded"
            } else {
                h
            }
        });
        DeviceStatus {
            state,
            reason,
            health,
            health_reason: self.reason.as_deref(),
        }
    }
}

struct DeviceStatus<'a> {
    state: &'a str,
    reason: Option<&'a str>,
    health: Option<&'a str>,
    health_reason: Option<&'a str>,
}

impl DeviceStatus<'_> {
    fn aggregate_health(&self) -> (&str, Option<&str>) {
        let health = self.health.unwrap_or(if self.state == "running" {
            "ok"
        } else {
            "degraded"
        });
        (health, self.health_reason.or(self.reason))
    }
}

fn healthy(health: &str) -> bool {
    health.eq_ignore_ascii_case("ok") || health.eq_ignore_ascii_case("healthy")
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
    let mut held: Vec<Value> = Vec::new();
    let mut ring_json = Value::Null;
    let mut listed: BTreeSet<String> = BTreeSet::new();
    state.slots_resource = None;
    state.ring_resource = None;
    // The ring to draw on is the indicator's, whose layers keep Lemnos's own looks over ours; else the bare strip.
    let mut ring_layered = false;
    let mut ring_count = 0usize;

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
        let mut status = LemnosStatus::default();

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
                let (vals, bytes_fields) = read_topic_fields(sub, tname, &mut state.decl_cache);
                // Only treat explicit `.preview` topics as cameras here; never expose sensor/LED
                // value blobs like `lemnos.lights.values` in `board.cameras`.
                if tname.ends_with(".preview") {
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
                }
                status.observe(tname, sub.status(), &vals);
                if !tname.ends_with(".health") {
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
        let layered = contracts.iter().any(|c| c.starts_with("indicator/"));
        if let Some(tag) = contracts.iter().find(|c| c.starts_with("pixels/"))
            && (layered || !ring_layered)
        {
            ring_layered = layered;
            state.ring_resource = Some(res.name.clone());
            let count = field_values
                .iter()
                .find_map(|(k, (num, _))| {
                    let lo = k.to_ascii_lowercase();
                    if matches!(lo.as_str(), "pixel_count" | "leds" | "pixels") {
                        num.map(|v| (v.round() as usize).clamp(1, 256))
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    field_values.iter().find_map(|(k, (num, _))| {
                        if k.eq_ignore_ascii_case("count") {
                            num.map(|v| v.round() as usize)
                                .filter(|&n| n > 1 && n <= 256)
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or(16);
            ring_count = count;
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

        let device = status.resolve(desc, res.state);
        let (h, reason) = device.aggregate_health();
        total_count += 1;
        if healthy(h) {
            ok_count += 1;
        } else if h.eq_ignore_ascii_case("held") {
            // Lemnos: the stream's consumer holds every buffer. The device is running and not at fault.
            held.push(json!({ "device": short_name, "reason": reason }));
        } else {
            health_issues.push(json!({
                "device": short_name,
                "health": h,
                "reason": reason,
            }));
        }

        hardware.push(json!({
            "name": res.name,
            "shown": shown,
            "bus": desc.and_then(|d| d.bus.clone()),
            "kind": desc.and_then(|d| d.kind.clone()),
            "state": device.state,
            "reason": device.reason,
            "health": device.health,
            "health_reason": device.health_reason,
            "contracts": contracts,
            "listed": true,
            "not_answering_for": Value::Null,
            "readings": readings,
        }));
    }

    state.styx_cameras.clear();
    for res in &styx_resources {
        if res.kind == "styx.camera"
            && let Some(cid) = res.name.strip_prefix("styx.")
        {
            state.styx_cameras.push(cid.to_owned());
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

    // A camera is what Styx lists, in its order: each entry with a preview topic, named by its id. Nothing is
    // guessed from a topic's name, so an LED's or a sensor's topic is never shown as a camera. Do NOT subscribe
    // to `preview_topic` here — subscribing keeps Styx's `preview_viewers` at >= 1 forever and burns CPU
    // JPEG-encoding 120 FPS even with no viewer attached. `handle_camera_frame_raw` / `handle_preview_at`
    // subscribe on demand and drop idle preview subscriptions after `PREVIEW_IDLE_DROP`.
    let styx_listed = styx_camera_list(orion, state);
    if state.is_local {
        let aliases = bridge
            .camera_aliases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let previews = sync_camera_publisher(orion, state, &styx_listed, &aliases);
        *bridge
            .alias_previews
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = previews;
    }
    state.preview_topics = styx_listed
        .iter()
        .map(|camera| camera.preview_topic.clone())
        .collect();
    bridge.set_default_preview(
        &state.board_id,
        state.preview_topics.first().map(String::as_str),
    );
    for camera in styx_listed {
        let topic = camera.preview_topic;
        if seen_cam_topics.insert((topic.clone(), "preview".to_owned())) {
            cameras.push(json!({
                "id": topic,
                "name": camera.id,
                "camera": camera.id,
                "kind": "topic",
                "topic": topic,
                "field": "preview",
                "live": camera.live,
            }));
        }
    }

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

    if let Some((sub, fields, topic)) = state.clock_sub.as_mut() {
        if fields.is_empty() {
            *fields = sub.with_declaration(|decl| {
                decl.and_then(|bytes| Declare::decode(bytes).ok())
                    .map(|d| {
                        d.fields
                            .iter()
                            .flatten()
                            .map(|f| f.name.to_owned())
                            .collect()
                    })
                    .unwrap_or_default()
            });
        }
        let mut peers = bridge.peer_clocks.lock().unwrap_or_else(|e| e.into_inner());
        while let orion::topics::Next::Sample(sample) = sub.next() {
            let Some(field) = fields.get(usize::from(sample.field.0)) else {
                continue;
            };
            let at_ns = i64::try_from(sample.time.as_nanos()).unwrap_or(i64::MAX);
            if let Some((node, m)) = topic.feed(field, at_ns, sample.payload) {
                peers.add(&node, &m);
            }
        }
    }

    if state.slots_resource.is_some()
        && state
            .last_slots_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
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

    let health_status = board_health_status(total_count, health_issues.len(), held.len());

    let log_lines: Vec<Value> = bridge
        .orion_logs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .take(120)
        .map(|(boot_ms, text)| json!({ "wall_ms": Value::Null, "boot_ms": boot_ms, "text": text }))
        .collect();

    if state.is_local {
        bridge
            .leds
            .set_ring(state.ring_resource.clone().map(|ring| (ring, ring_count)));
    }
    let board_topic = state.board_topic.clone();
    let health = json!({
        "status": health_status,
        "ok_count": ok_count,
        "total_count": total_count,
        "issues": health_issues,
        "held": held,
    });
    bridge.publish(
        &board_topic,
        board_entry(
            state,
            BoardParts {
                hardware,
                health,
                cameras,
                ring: ring_json,
                logs: log_lines,
                actions,
            },
        ),
    );

    if let Some(obj) = state.device_json.as_object_mut() {
        obj.insert("last_seen_ms".into(), json!(now_ms()));
        obj.insert("presence".into(), json!("online"));
        obj.insert(
            "health".into(),
            json!(if !health_issues.is_empty() {
                "fault"
            } else if !held.is_empty() {
                "held"
            } else {
                "ok"
            }),
        );
    }
    bridge.update_device(&state.board_id, state.device_json.clone());

    publish_fast(bridge, state);
    Ok(())
}

/// What a board entry holds besides what the session knows.
struct BoardParts {
    hardware: Vec<Value>,
    health: Value,
    cameras: Vec<Value>,
    ring: Value,
    logs: Vec<Value>,
    actions: Vec<Value>,
}

/// The board's entry (`board:<id>`), a `board` of `api/board.toml`: who the board is, as an MCU board says
/// it too, then what this bridge reads of it.
fn board_entry(state: &SessionState, parts: BoardParts) -> Value {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_owned();
    let shown = text(state.device_json.get("name"));
    let version = text(state.device_json.pointer("/identity/versions/version"));
    let modules: Vec<&str> = api::Module::ALL.iter().map(|m| m.name()).collect();
    json!({
        "id": state.board_id,
        "shown": shown,
        "version": version,
        "api": api::API_VERSION,
        "modules": modules,
        "reach": "orion",
        "read_ms": now_ms(),
        "said": state.said,
        "connection": { "live": true },
        "hardware": parts.hardware,
        "health": parts.health,
        "cameras": parts.cameras,
        "units": ["lemnosd", "orion-comm", "styx-service", "styx-orion-bridge", "daedalusd", "helios-api", "kernel"],
        "can_locate": !parts.ring.is_null(),
        "ring": parts.ring,
        "logs": parts.logs,
        "logs_missed": 0,
        "actions": parts.actions,
        "slots": state.slots_cache,
    })
}

/// Whether a Lemnos value topic (`lemnos.<device>.values`, the IMU's among them) has a sample newer than the last
/// one seen; it also keeps the rate the samples arrive at.
fn new_values_sample(state: &mut SessionState) -> bool {
    let mut newest = state.values_newest_ns;
    let SessionState {
        topics, decl_cache, ..
    } = state;
    for (name, sub) in topics {
        if !name.starts_with("lemnos.") || !name.ends_with(".values") {
            continue;
        }
        let fields = cached_decl_fields(decl_cache, name, sub).len();
        for idx in 0..fields {
            if let Some(sample) = sub.latest(FieldId(idx as u16)) {
                newest = newest.max(u128::from(sample.time.as_nanos()));
            }
        }
    }
    if newest <= state.values_newest_ns {
        return false;
    }
    if state.values_newest_ns > 0 {
        let hz = 1e9 / (newest - state.values_newest_ns) as f64;
        state.values_rate_hz = Some(
            state
                .values_rate_hz
                .map_or(hz, |avg| avg + (hz - avg) / 8.0),
        );
    }
    state.values_newest_ns = newest;
    true
}

fn publish_fast(bridge: &Bridge, state: &mut SessionState) {
    let SessionState {
        topics,
        decl_cache,
        descriptions,
        ..
    } = state;
    let topics = topics.iter_mut().filter_map(|(name, sub)| {
        let device = name.strip_suffix(".values")?;
        if !device.starts_with("lemnos.") || sub.status() != Status::Live {
            return None;
        }
        Some(FastTopic {
            device,
            desc: descriptions.get(device),
            fields: read_topic_fields(sub, name, decl_cache).0,
        })
    });
    let pipeline = if state.is_local {
        bridge.pipelines.cached_live()
    } else {
        None
    };
    let mut frame = fast_frame(
        topics,
        &mut state.imu_fusion,
        state.imu_started.elapsed().as_secs_f64(),
        state.values_rate_hz,
        pipeline,
    );
    if state.is_local {
        let ring_pixels = bridge.leds.current_pixels();
        if !ring_pixels.is_empty()
            && let Some(obj) = frame.as_object_mut()
        {
            obj.insert("ring_pixels".to_owned(), json!(ring_pixels));
        }
    }
    bridge.publish(&state.board_fast_topic, frame);
}

struct FastTopic<'a> {
    device: &'a str,
    desc: Option<&'a DeviceDesc>,
    fields: Vec<(String, FieldValue)>,
}

fn fast_frame<'a>(
    topics: impl IntoIterator<Item = FastTopic<'a>>,
    fusion: &mut ImuFusion,
    t_s: f64,
    rate_hz: Option<f64>,
    pipeline: Option<Value>,
) -> Value {
    let mut quat: Option<[f64; 4]> = None;
    let mut accel: Option<[f64; 3]> = None;
    let mut gyro: Option<[f64; 3]> = None;
    let mut mag: Option<[f64; 3]> = None;
    let mut euler_deg: Option<[f64; 3]> = None;
    let mut board_attitude = None;
    let (mut ax, mut ay, mut az) = (None, None, None);
    let (mut gx, mut gy, mut gz) = (None, None, None);
    let (mut mx, mut my, mut mz) = (None, None, None);
    let mut euler_fused = false;
    let mut scalars = serde_json::Map::new();

    for FastTopic {
        device: dev_name,
        desc,
        fields,
    } in topics
    {
        // Lemnos declares placeholder values before the first real sample.
        if fields
            .iter()
            .any(|(name, (_, text))| name == "live" && text.as_deref() == Some("off"))
        {
            continue;
        }
        let orientation_contract = dev_name == "lemnos.orientation"
            || desc.is_some_and(|d| d.contracts.iter().any(|c| c.starts_with("orientation/")));
        let is_orient = orientation_contract
            || dev_name.contains("orientation")
            || dev_name.contains("attitude");
        // A partial reading cannot borrow axes from a different device.
        let (mut qw, mut qx, mut qy, mut qz) = (None, None, None, None);
        let (mut roll, mut pitch, mut yaw) = (None, None, None);
        for (fname, (num, _)) in fields {
            let Some(v) = num else { continue };
            if !v.is_finite() {
                continue;
            }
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
                "roll" | "roll_rad" | "roll_deg" | "pitch" | "pitch_rad" | "pitch_deg" | "yaw"
                | "yaw_rad" | "yaw_deg" => {
                    // orientation/1 is radians even before describe arrives. Respect
                    // explicit units per axis on other publishers.
                    let unit = desc
                        .and_then(|d| d.items.get(&fname))
                        .and_then(|item| item.unit.as_deref());
                    let radians = lo.ends_with("_rad")
                        || (!lo.ends_with("_deg")
                            && unit.map_or(orientation_contract, |u| {
                                u.to_ascii_lowercase().contains("rad")
                            }));
                    let angle = Some(if radians { v } else { v.to_radians() });
                    if lo.starts_with("roll") {
                        roll = angle;
                    } else if lo.starts_with("pitch") {
                        pitch = angle;
                    } else {
                        yaw = angle;
                    }
                }
                _ => {}
            }
        }

        let topic_quat = match (qw, qx, qy, qz) {
            (Some(w), Some(x), Some(y), Some(z)) => Some([w, x, y, z]),
            _ => None,
        };
        if is_orient {
            let attitude = match (roll, pitch, yaw) {
                (Some(r), Some(p), Some(y)) => Some(FusedAttitude::from_euler_rad([r, p, y])),
                _ => topic_quat.and_then(FusedAttitude::from_quat),
            };
            if dev_name == "lemnos.orientation" || board_attitude.is_none() {
                board_attitude = attitude.or(board_attitude);
            }
        } else {
            quat = topic_quat.or(quat);
            if roll.is_some() || pitch.is_some() || yaw.is_some() {
                euler_deg = Some([roll, pitch, yaw].map(|v| v.unwrap_or(0.0).to_degrees()));
            }
        }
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
    // The board has already applied its mounting, calibration and fusion mode.
    // Only a board without a complete orientation needs the API's local filter.
    if let Some(fused) =
        board_attitude.or_else(|| accel.zip(gyro).map(|(a, g)| fusion.update(t_s, a, g, mag)))
    {
        quat = Some(fused.quat);
        euler_deg = Some(fused.euler_deg);
        euler_fused = true;
        scalars.insert(
            "lemnos.orientation:mag_fused".to_owned(),
            json!(if fused.mag_used { 1.0 } else { 0.0 }),
        );
    }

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
            "rate_hz": rate_hz.map(|hz| (hz * 10.0).round() / 10.0),
        },
        "scalars": Value::Object(scalars),
        "pipeline": pipeline,
    })
}

/// A camera asked for with no topic named: the first camera Styx lists with a preview.
pub const DEFAULT_PREVIEW: &str = "";

/// The topic to read for `asked`: itself, or for [`DEFAULT_PREVIEW`] the first preview topic Styx lists.
fn preview_topic_for(state: &SessionState, asked: &str) -> Result<String, String> {
    if asked != DEFAULT_PREVIEW {
        return Ok(asked.to_owned());
    }
    state
        .preview_topics
        .first()
        .cloned()
        .ok_or_else(|| "Styx lists no camera with a preview".to_owned())
}

/// A camera Styx lists that has a preview: its id and its preview topic.
#[derive(Debug, PartialEq, Eq)]
struct StyxCamera {
    id: String,
    preview_topic: String,
    /// Whether the camera is there to be read: Styx lists it streaming, or idle (closed because nobody reads it,
    /// opened again by its first reader; Styx f5c02a74 `close_unread_after_ms`).
    live: bool,
    /// The camera's stream sockets (`socket`, `isp0_socket`, `isp1_socket`), as Styx lists them.
    sockets: Vec<String>,
}

/// The cameras with a preview out of Styx's camera list, in its order. The list is the one `styx.list` returns
/// (an array of camera entries); a camera with no preview has no `preview_topic`.
fn styx_cameras_from(cameras_json: &str) -> Vec<StyxCamera> {
    let Ok(Value::Array(cameras)) = serde_json::from_str::<Value>(cameras_json) else {
        return Vec::new();
    };
    cameras
        .iter()
        .filter_map(|camera| {
            let preview_topic = camera.get("preview_topic")?.as_str()?;
            if preview_topic.is_empty() {
                return None;
            }
            let id = camera
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(preview_topic);
            let live = matches!(
                camera.get("state").and_then(Value::as_str),
                Some("streaming" | "idle")
            );
            let sockets = ["socket", "isp0_socket", "isp1_socket"]
                .iter()
                .filter_map(|key| camera.get(key).and_then(Value::as_str))
                .filter(|socket| !socket.is_empty())
                .map(str::to_owned)
                .collect();
            Some(StyxCamera {
                id: id.to_owned(),
                preview_topic: preview_topic.to_owned(),
                live,
                sockets,
            })
        })
        .collect()
}

/// The cameras Styx has now. Styx publishes the entries of `styx.list` as state on `styx.cameras`
/// (`cameras_json`), so they are read there and nothing is polled.
fn styx_camera_list(orion: &Orion, state: &mut SessionState) -> Vec<StyxCamera> {
    const CAMERAS: &str = "styx.cameras";
    if !state.topics.contains_key(CAMERAS)
        && let Ok(sub) = orion.subscribe(CAMERAS)
    {
        state.topics.insert(CAMERAS.to_owned(), sub);
    }
    let Some(sub) = state.topics.get_mut(CAMERAS) else {
        return Vec::new();
    };
    let (fields, _) = read_topic_fields(sub, CAMERAS, &mut state.decl_cache);
    fields
        .into_iter()
        .find(|(name, _)| name == "cameras_json")
        .and_then(|(_, (_, text))| text)
        .map(|json| styx_cameras_from(&json))
        .unwrap_or_default()
}

type FieldValue = (Option<f64>, Option<String>);
type TopicReadResult = (Vec<(String, FieldValue)>, Vec<String>);

fn cached_decl_fields<'a>(
    cache: &'a mut DeclCache,
    topic: &str,
    subscriber: &mut Subscriber,
) -> &'a [(String, FieldType)] {
    subscriber.with_declaration(|decl| {
        let Some(bytes) = decl else {
            cache.remove(topic);
            return &[] as &[(String, FieldType)];
        };
        let fresh = cache
            .get(topic)
            .is_some_and(|(raw, _)| raw.as_slice() == bytes);
        if !fresh {
            let parsed = Declare::decode(bytes)
                .ok()
                .map(|d| {
                    d.fields
                        .iter()
                        .flatten()
                        .map(|f| (f.name.to_owned(), f.ty))
                        .collect()
                })
                .unwrap_or_default();
            cache.insert(topic.to_owned(), (bytes.to_vec(), parsed));
        }
        cache
            .get(topic)
            .map_or(&[][..], |(_, fields)| fields.as_slice())
    })
}

fn read_topic_fields(
    subscriber: &mut Subscriber,
    topic: &str,
    cache: &mut DeclCache,
) -> TopicReadResult {
    let declared = cached_decl_fields(cache, topic, subscriber);
    let mut vals = Vec::new();
    let mut bytes_fields = Vec::new();
    for (idx, (name, ty)) in declared.iter().enumerate() {
        if *ty == FieldType::Bytes {
            bytes_fields.push(name.clone());
            continue;
        }
        let Some(sample) = subscriber.latest(FieldId(idx as u16)) else {
            continue;
        };
        let p = sample.payload;
        let decoded = match *ty {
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
            vals.push((name.clone(), v));
        }
    }
    (vals, bytes_fields)
}

/// How many preview samples a lookup by capture time walks back over: more than a preview ring
/// holds (Styx declares 8).
const PREVIEW_WALK: usize = 16;

/// The preview image of the frame captured at `timestamp_ns` on the camera whose stream `stream`
/// is (`cam0.isp1`; Styx's camera list names each camera's stream sockets, and every stream of a
/// camera shares its preview). A preview sample is stamped when it is published, after its frame
/// was captured, so the ring is walked back from the newest by the capture time its header
/// states: the exact frame when the preview kept it (its rate cap skips some), else the nearest
/// one the ring holds; the image's own `timestamp_ns` says which. `None` when the camera has no
/// preview or it holds no frame.
fn handle_preview_at(
    orion: &Orion,
    state: &mut SessionState,
    stream: &str,
    timestamp_ns: u64,
) -> Result<Option<RawCameraFrame>, String> {
    let _ = orion.pump(Duration::ZERO);
    let listed = styx_camera_list(orion, state);
    let Some(topic) = listed
        .into_iter()
        .find(|camera| {
            camera
                .sockets
                .iter()
                .any(|socket| crate::calibration::stream_of(socket) == stream)
        })
        .map(|camera| camera.preview_topic)
    else {
        return Ok(None);
    };
    let now = Instant::now();
    let sub = if let Some(sub) = state.topics.get_mut(&topic) {
        sub
    } else {
        if !state.preview_subs.contains_key(&topic) {
            let sub = orion.subscribe(&topic).map_err(|e| e.to_string())?;
            state.preview_subs.insert(topic.clone(), (sub, now));
            let _ = orion.pump(Duration::from_millis(25));
        }
        let Some((sub, last_used)) = state.preview_subs.get_mut(&topic) else {
            return Ok(None);
        };
        *last_used = now;
        sub
    };
    let declared: Vec<FieldType> = sub.with_declaration(|decl| {
        decl.and_then(|bytes| Declare::decode(bytes).ok())
            .map(|d| d.fields.iter().flatten().map(|f| f.ty).collect())
            .unwrap_or_default()
    });
    let Some(idx) = declared.iter().position(|ty| *ty == FieldType::Bytes) else {
        return Ok(None);
    };
    let field = FieldId(idx as u16);
    let mut best: Option<(u64, RawCameraFrame)> = None;
    let mut before: Option<SampleTime> = None;
    for _ in 0..PREVIEW_WALK {
        let sample = match before {
            None => sub.latest(field),
            Some(time) => sub.at_or_before(field, time).sample(),
        };
        let Some(sample) = sample else { break };
        let Some(facts) = preview_facts(sample.payload) else {
            break;
        };
        let Some(captured) = facts.timestamp_ns else {
            break;
        };
        let distance = captured.abs_diff(timestamp_ns);
        if best.as_ref().is_none_or(|(nearest, _)| distance < *nearest)
            && sample.payload.len() <= MAX_FRAME_BYTES
            && let Some((mime, img)) = extract_image_payload(sample.payload)
        {
            best = Some((
                distance,
                RawCameraFrame {
                    mime,
                    bytes: Arc::from(img),
                    seq: sample.seq,
                    facts: Some(facts),
                },
            ));
        }
        let published = sample.time.as_nanos();
        if captured <= timestamp_ns || published == 0 {
            break;
        }
        before = Some(SampleTime::from_nanos(published - 1));
    }
    Ok(best.map(|(_, frame)| frame))
}

fn handle_camera_frame(
    orion: &Orion,
    state: &mut SessionState,
    topic: &str,
    field: &str,
) -> Result<Value, String> {
    let _ = orion.pump(Duration::ZERO);
    let topic = &preview_topic_for(state, topic)?;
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
    let facts = preview_facts(sample.payload).unwrap_or_default();
    Ok(json!({
        "mime": mime,
        "data_base64": base64_encode(img),
        "bytes": img.len(),
        "at_ms": now_ms(),
        "timestamp_ns": facts.timestamp_ns,
        "captured_ms": facts.captured_ms,
        "fps": facts.fps,
        "exposure_us": facts.exposure_us,
        "gain": facts.gain,
    }))
}

fn handle_action(
    orion: &Orion,
    state: &SessionState,
    action: &str,
    raw_args: Option<Value>,
) -> Result<String, String> {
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
    if let Some(obj) = val.as_object_mut() {
        // Normalize common aliases (`camera_id`, `id`) to Styx's expected `camera` key.
        if !obj.contains_key("camera")
            && let Some(cid) = obj
                .remove("camera_id")
                .or_else(|| obj.remove("id"))
                .and_then(|v| v.as_str().map(str::to_owned))
        {
            obj.insert("camera".into(), json!(cid));
        }
        if let Some(cam) = obj.get("camera").and_then(Value::as_str).map(str::to_owned)
            && !known_cameras.is_empty()
            && !known_cameras.iter().any(|k| k == &cam)
            && let Some(matched) = known_cameras
                .iter()
                .find(|k| k.contains(&cam))
                .or_else(|| known_cameras.first())
        {
            obj.insert("camera".into(), json!(matched));
        }
    }
    val.to_string()
}

/// How long `board.locate` flashes.
const LOCATE_S: u32 = 5;

/// Flashes the board's light over everything else it shows (Lemnos `indicator/1`), for [`LOCATE_S`].
fn handle_locate(orion: &Orion, state: &SessionState) -> Result<String, String> {
    let light = state
        .ring_resource
        .as_deref()
        .ok_or("this board has no light to flash (indicator/1)")?;
    call_lemnos_method(
        orion,
        light,
        "indicator/1",
        "locate",
        LOCATE_S.to_string().as_bytes(),
        Duration::from_secs(3),
    )?;
    Ok(format!(
        "flashing {} for {LOCATE_S} s",
        light.trim_start_matches("lemnos.")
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

pub(crate) fn send_ring_pixels(
    orion: &Orion,
    resource: &str,
    pixels: &[[u8; 4]],
) -> Result<(), String> {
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
            Duration::from_millis(800),
        )?;
    }
    call_lemnos_method(
        orion,
        resource,
        "pixels/1",
        "show",
        &[],
        Duration::from_millis(800),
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

pub(crate) fn call_lemnos_method(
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

fn extract_tcp_ip(addr: &str) -> Option<String> {
    let rest = addr.strip_prefix("orion+tcp://")?;
    let host = rest.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_owned())
    }
}

/// Reads all non-loopback, non-link-local local IPv4 addresses from `/proc/net/fib_trie`
/// (zero external deps), ordered with FRC/LAN subnets first and Docker's default `172.17.0.0/16`
/// bridge last.
fn detect_all_local_ipv4s() -> Vec<String> {
    let Ok(text) = fs::read_to_string("/proc/net/fib_trie") else {
        return Vec::new();
    };
    parse_local_ipv4s_from_fib_trie(&text)
}

fn parse_local_ipv4s_from_fib_trie(text: &str) -> Vec<String> {
    let mut in_local = false;
    let mut prev_ip: Option<Ipv4Addr> = None;
    let mut preferred = Vec::new();
    let mut other = Vec::new();
    let mut docker = Vec::new();
    let mut seen = BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Local:") {
            in_local = true;
            continue;
        }
        if !in_local {
            continue;
        }
        if let Some(ip_str) = trimmed.strip_prefix("|-- ") {
            prev_ip = ip_str.trim().parse::<Ipv4Addr>().ok();
        } else if trimmed.contains("/32 host LOCAL")
            && let Some(ip) = prev_ip
            && !ip.is_loopback()
            && !ip.is_link_local()
            && seen.insert(ip)
        {
            let oct = ip.octets();
            if oct[0] == 172 && oct[1] == 17 {
                docker.push(ip.to_string());
            } else if oct[0] == 10
                || (oct[0] == 172 && (16..=31).contains(&oct[1]))
                || (oct[0] == 192 && oct[1] == 168)
            {
                preferred.push(ip.to_string());
            } else {
                other.push(ip.to_string());
            }
        }
    }
    preferred.extend(other);
    preferred.extend(docker);
    preferred
}

fn detect_local_ip() -> Option<String> {
    detect_all_local_ipv4s().into_iter().next()
}

fn api_stream_port() -> u16 {
    env::var("HELIOS_BIND")
        .ok()
        .and_then(|bind| {
            bind.rsplit_once(':')
                .and_then(|(_, p)| p.parse::<u16>().ok())
        })
        .filter(|port| *port != 0)
        .unwrap_or(5800)
}

/// Sanitizes the board hostname into a WPILib `/CameraPublisher/<name>` segment.
fn camera_publisher_name(hostname: Option<&str>, fallback: &str) -> String {
    let raw = hostname
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .trim();
    let raw = raw.strip_suffix(".local").unwrap_or(raw).trim();
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if clean.is_empty() {
        "helios-camera".to_owned()
    } else {
        clean
    }
}

/// Builds the WPILib `/CameraPublisher/<camera_name>` fields published on `helios.camera_publisher`.
/// Stream URLs carry the `mjpg:` prefix expected by Elastic, Shuffleboard, and Glass, and default
/// to `?fps=30` so FRC field radio bandwidth stays bounded while `/stream` remains uncapped locally.
fn build_camera_publisher_snapshot(
    camera_name: &str,
    ips: &[String],
    port: u16,
    path: &str,
    model: &str,
    primary_camera_id: Option<&str>,
    connected: bool,
) -> CameraPublisherSnapshot {
    let mut urls: Vec<String> = Vec::with_capacity(ips.len() + 1);
    for ip in ips {
        let url = format!("mjpg:http://{ip}:{port}/{path}?fps={CAMERA_PUBLISHER_DEFAULT_FPS}");
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    let mdns =
        format!("mjpg:http://{camera_name}.local:{port}/{path}?fps={CAMERA_PUBLISHER_DEFAULT_FPS}");
    if !urls.contains(&mdns) {
        urls.push(mdns);
    }
    let primary_host = ips
        .first()
        .cloned()
        .unwrap_or_else(|| format!("{camera_name}.local"));
    let source =
        format!("ip:http://{primary_host}:{port}/{path}?fps={CAMERA_PUBLISHER_DEFAULT_FPS}");
    let description = match primary_camera_id.filter(|s| !s.is_empty()) {
        Some(cam_id) => format!("{model} ({cam_id})"),
        None => model.to_owned(),
    };
    let mode = format!("640x400 MJPEG {CAMERA_PUBLISHER_DEFAULT_FPS} fps");
    let modes = vec![mode.clone(), "640x400 MJPEG 15 fps".to_owned()];
    CameraPublisherSnapshot {
        camera_name: camera_name.to_owned(),
        streams_json: serde_json::to_string(&urls).unwrap_or_else(|_| "[]".to_owned()),
        source,
        description,
        connected,
        mode,
        modes_json: serde_json::to_string(&modes).unwrap_or_else(|_| "[]".to_owned()),
    }
}

/// Orion NT4 publish rules mapping `helios.camera_publisher` onto WPILib's standard
/// The board's health in a word: degraded when a device is at fault, held when the only thing wrong is a stream
/// whose consumer holds every buffer (Lemnos's `held` health: the device runs and is not at fault), ok, or unknown
/// with nothing to judge by.
fn board_health_status(total: usize, issues: usize, held: usize) -> &'static str {
    match (total, issues, held) {
        (0, _, _) => "unknown",
        (_, 0, 0) => "ok",
        (_, 0, _) => "held",
        _ => "degraded",
    }
}

/// The fields HeliOS publishes to NetworkTables that go on Orion's NT4 period (`nt4.period_ms`, 100 ms by
/// default) rather than at once: `topic:field` and why. Every other field HeliOS publishes is marked `*` (sent as
/// it changes), so a field that changes per frame or per result cannot become 10 a second unnoticed
/// (`every_published_nt4_field_is_marked_or_named_on_the_period`).
#[cfg(test)]
const NT4_ON_PERIOD: &[(&str, &str)] = &[
    (
        "helios.camera_publisher:streams",
        "state: the stream URLs change when the board's addresses do",
    ),
    (
        "helios.camera_publisher:source",
        "state: names the camera, set once",
    ),
    ("helios.camera_publisher:description", "state: set once"),
    (
        "helios.camera_publisher:connected",
        "state: changes when the camera comes or goes",
    ),
    (
        "helios.camera_publisher:mode",
        "configuration: changes when the mode is switched",
    ),
    (
        "helios.camera_publisher:modes",
        "configuration: the camera's modes",
    ),
];

/// `/CameraPublisher/<camera_name>/*` hierarchy (Elastic / Shuffleboard / Glass).
fn camera_publisher_nt4_rules(camera_name: &str) -> Vec<String> {
    camera_publisher_topic_rules(CAMERA_PUBLISHER_TOPIC, camera_name)
}

/// The same rules for the Orion topic `topic`, onto `/CameraPublisher/<camera_name>`: the board's own entry, or an
/// alias's (`helios.camera_publisher.<alias>`).
fn camera_publisher_topic_rules(topic: &str, camera_name: &str) -> Vec<String> {
    let base = format!("/CameraPublisher/{camera_name}");
    vec![
        format!("{topic}:streams=string[]@{base}/streams"),
        format!("{topic}:source=string@{base}/source"),
        format!("{topic}:description=string@{base}/description"),
        format!("{topic}:connected=boolean@{base}/connected"),
        format!("{topic}:mode=string@{base}/mode"),
        format!("{topic}:modes=string[]@{base}/modes"),
    ]
}

/// An alias's Orion topic.
fn camera_alias_topic(alias: &str) -> String {
    format!("{CAMERA_PUBLISHER_TOPIC}.{alias}")
}

/// Preserves all user NT4 publish rules while replacing any prior `helios.camera_publisher:*` rules
/// with the current `/CameraPublisher/<camera_name>/*` set.
fn merge_camera_publisher_rules(
    existing: &[String],
    camera_name: &str,
    aliases: &[String],
) -> Vec<String> {
    let own = format!("{CAMERA_PUBLISHER_TOPIC}:");
    let alias = format!("{CAMERA_PUBLISHER_TOPIC}.");
    let mut out: Vec<String> = existing
        .iter()
        .filter(|rule| {
            let rule = rule.trim_start();
            !rule.starts_with(&own) && !rule.starts_with(&alias)
        })
        .cloned()
        .collect();
    out.extend(camera_publisher_nt4_rules(camera_name));
    for name in aliases {
        out.extend(camera_publisher_topic_rules(
            &camera_alias_topic(name),
            name,
        ));
    }
    out
}

/// Publishes one `/CameraPublisher` entry's fields on `publisher` when they differ from `last`.
fn publish_camera_snapshot(
    publisher: &mut Publisher,
    last: &mut Option<CameraPublisherSnapshot>,
    snapshot: CameraPublisherSnapshot,
) {
    if last.as_ref() == Some(&snapshot) {
        return;
    }
    let at = SampleTime::from_nanos(crate::monotonic_ns());
    let connected_byte = [u8::from(snapshot.connected)];
    let published = publisher
        .publish(FieldId(0), at, snapshot.streams_json.as_bytes())
        .and_then(|()| publisher.publish(FieldId(1), at, snapshot.source.as_bytes()))
        .and_then(|()| publisher.publish(FieldId(2), at, snapshot.description.as_bytes()))
        .and_then(|()| publisher.publish(FieldId(3), at, &connected_byte))
        .and_then(|()| publisher.publish(FieldId(4), at, snapshot.mode.as_bytes()))
        .and_then(|()| publisher.publish(FieldId(5), at, snapshot.modes_json.as_bytes()));
    if published.is_ok() {
        *last = Some(snapshot);
    }
}

fn declare_camera_publisher(orion: &Orion, topic: &str) -> Option<Publisher> {
    orion
        .declare(&TopicDecl {
            name: topic,
            fields: &CAMERA_PUBLISHER_FIELDS,
            history: 4,
            expiry_ms: 0,
            max_payload: 2048,
            on_subscribe: OnSubscribe::Latest,
        })
        .ok()
}

const VISION_TOPIC_FIELDS: [Field<'static>; 3] = [
    Field {
        name: "json",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    },
    Field {
        name: "bytes",
        ty: FieldType::Bytes,
        unit: "",
        type_name: "",
    },
    Field {
        name: "type_expr",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    },
];

fn declare_vision_topic_publisher(orion: &Orion, topic: &str) -> Option<Publisher> {
    orion
        .declare(&TopicDecl {
            name: topic,
            fields: &VISION_TOPIC_FIELDS,
            history: 4,
            expiry_ms: 0,
            max_payload: 65536,
            on_subscribe: OnSubscribe::Latest,
        })
        .ok()
}

fn peer_matches_session(peer: &str, state: &SessionState) -> bool {
    let p = peer.trim();
    if p.is_empty() {
        return state.is_local;
    }
    if state.is_local {
        return false;
    }
    p.eq_ignore_ascii_case(&state.board_id)
        || p.eq_ignore_ascii_case(&state.hostname)
        || p.eq_ignore_ascii_case(&state.node_name)
        || p.eq_ignore_ascii_case(&state.serial)
        || state
            .device_json
            .get("ip")
            .and_then(Value::as_str)
            .is_some_and(|ip| !ip.is_empty() && (p == ip || p.contains(ip)))
}

/// Bridges `daedalusd` `orion.publish` / `orion.subscribe` topics onto real `orion-node` topics:
/// - On the local board, every locally published `orion.publish` topic is mirrored onto `orion-node`
///   so peer Razes, Atlas, PDLib, and NT4 can subscribe directly over Orion.
/// - On both local and peer board sessions, any `orion.subscribe` targeting that board's Orion
///   topics receives live samples pushed into `daedalusd`'s topic bus.
fn sync_orion_vision_topics(orion: &Orion, state: &mut SessionState, pipelines: &PipelineBridge) {
    // 1. Local board: mirror `orion.publish` topics from `daedalusd` -> `orion-node`.
    if state.is_local {
        let updates = pipelines.read_published_orion_topics(&mut state.vision_topic_seqs);
        let at = SampleTime::now();
        for (topic, type_expr, json_text, raw_bytes) in updates {
            if !state.vision_topic_pubs.contains_key(&topic)
                && let Some(pub_) = declare_vision_topic_publisher(orion, &topic)
            {
                state.vision_topic_pubs.insert(topic.clone(), pub_);
            }
            if let Some(pub_) = state.vision_topic_pubs.get_mut(&topic) {
                let _ = pub_.publish(FieldId(0), at, json_text.as_bytes());
                if !raw_bytes.is_empty() && raw_bytes.len() <= 65536 {
                    let _ = pub_.publish(FieldId(1), at, &raw_bytes);
                }
                let _ = pub_.publish(FieldId(2), at, type_expr.as_bytes());
            }
        }
    }

    // 2. Local OR peer board: forward matching `orion.subscribe` topics from `orion-node` -> `daedalusd`.
    let wanted: Vec<(String, String)> = pipelines
        .desired_external_orion_subs()
        .into_iter()
        .filter(|(peer, topic)| {
            peer_matches_session(peer, state)
                && !(state.is_local && state.vision_topic_pubs.contains_key(topic))
        })
        .collect();
    state
        .vision_topic_subs
        .retain(|key, _| wanted.iter().any(|w| w == key));
    for (peer, topic) in wanted {
        let key = (peer.clone(), topic.clone());
        if !state.vision_topic_subs.contains_key(&key)
            && let Ok(sub) = orion.subscribe(&topic)
        {
            state.vision_topic_subs.insert(key.clone(), sub);
        }
        if let Some(sub) = state.vision_topic_subs.get_mut(&key) {
            let mut latest_json: Option<String> = None;
            let mut latest_bytes: Vec<u8> = Vec::new();
            let mut latest_type = String::new();
            let mut got_any = false;
            while let orion::topics::Next::Sample(sample) = sub.next() {
                got_any = true;
                match sample.field.0 {
                    0 => {
                        if let Ok(s) = std::str::from_utf8(sample.payload) {
                            latest_json = Some(s.to_owned());
                        } else {
                            latest_bytes = sample.payload.to_vec();
                        }
                    }
                    1 => {
                        latest_bytes = sample.payload.to_vec();
                    }
                    2 => {
                        if let Ok(s) = std::str::from_utf8(sample.payload) {
                            latest_type = s.to_owned();
                        }
                    }
                    _ => {}
                }
            }
            if got_any {
                pipelines.push_external_orion_sample(
                    &topic,
                    &peer,
                    &latest_type,
                    latest_json.as_deref(),
                    &latest_bytes,
                );
            }
        }
    }
}

/// Keeps `helios.camera_publisher` (Orion topic with `expiry_ms: 0`) and Orion's live NT4 publish
/// rules in sync with this board's Styx cameras, local IPv4 addresses, and hostname; and each
/// `camera.publisher.alias` as an entry of its own (`helios.camera_publisher.<alias>` onto
/// `/CameraPublisher/<alias>`), its streams on its camera's preview. Answers each alias whose
/// camera is listed with that camera's preview topic.
fn sync_camera_publisher(
    orion: &Orion,
    state: &mut SessionState,
    cameras: &[StyxCamera],
    aliases: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut previews = BTreeMap::new();
    if cameras.is_empty()
        && state.camera_publisher.publisher.is_none()
        && state.camera_publisher.aliases.is_empty()
    {
        return previews;
    }
    if state.camera_publisher.publisher.is_none() {
        match declare_camera_publisher(orion, CAMERA_PUBLISHER_TOPIC) {
            Some(publisher) => state.camera_publisher.publisher = Some(publisher),
            None => return previews,
        }
    }
    let camera_name = camera_publisher_name(Some(&state.hostname), &state.node_name);
    let ips = detect_all_local_ipv4s();
    let port = api_stream_port();
    let primary_cam = cameras.first().map(|c| c.id.as_str());
    let connected = cameras.iter().any(|c| c.live);
    let snapshot = build_camera_publisher_snapshot(
        &camera_name,
        &ips,
        port,
        "stream.mjpg",
        &state.model,
        primary_cam,
        connected,
    );
    let own = &mut state.camera_publisher;
    if let Some(publisher) = own.publisher.as_mut() {
        publish_camera_snapshot(publisher, &mut own.last_snapshot, snapshot);
    }

    // An alias dropped takes its topic with it; one added is declared.
    own.aliases.retain(|name, _| aliases.contains_key(name));
    for (name, asked) in aliases {
        let camera = cameras.iter().find(|c| names_camera(asked, &c.id));
        if let Some(camera) = camera {
            previews.insert(name.clone(), camera.preview_topic.clone());
        }
        if !own.aliases.contains_key(name) {
            let Some(publisher) = declare_camera_publisher(orion, &camera_alias_topic(name)) else {
                continue;
            };
            own.aliases.insert(name.clone(), (publisher, None));
        }
        let Some((publisher, last)) = own.aliases.get_mut(name) else {
            continue;
        };
        let path = camera.map_or_else(
            || "stream.mjpg".to_owned(),
            |c| format!("stream/{}", c.preview_topic),
        );
        let snapshot = build_camera_publisher_snapshot(
            name,
            &ips,
            port,
            &path,
            &state.model,
            Some(asked),
            camera.is_some_and(|c| c.live),
        );
        publish_camera_snapshot(publisher, last, snapshot);
    }

    let alias_names: Vec<String> = own.aliases.keys().cloned().collect();
    let synced = std::iter::once(camera_name.clone())
        .chain(alias_names.iter().cloned())
        .collect::<Vec<_>>()
        .join(",");
    if own.nt4_synced_camera.as_deref() == Some(synced.as_str()) {
        return previews;
    }
    if own
        .nt4_retry_after
        .is_some_and(|until| Instant::now() < until)
    {
        return previews;
    }
    match orion.nt4_config() {
        Ok(now) => {
            if now.mode == "off" {
                own.nt4_retry_after = Some(Instant::now() + Duration::from_secs(5));
                return previews;
            }
            let merged = merge_camera_publisher_rules(&now.publish, &camera_name, &alias_names);
            if merged == now.publish {
                own.nt4_synced_camera = Some(synced);
                own.nt4_retry_after = None;
                return previews;
            }
            let client = now.mode == "client";
            let server = (client && !now.server.is_empty()).then_some(now.server.as_str());
            let name = (client && !now.name.is_empty()).then_some(now.name.as_str());
            let period_ms = (now.period_ms != 0).then_some(now.period_ms);
            let max_payload = (now.max_payload != 0).then_some(now.max_payload);
            let pub_refs: Vec<&str> = merged.iter().map(String::as_str).collect();
            let acc_refs: Vec<&str> = now.accept.iter().map(String::as_str).collect();
            let update = Nt4ConfigUpdate {
                server,
                name,
                period_ms,
                max_payload,
                publish: &pub_refs,
                accept: &acc_refs,
            };
            if orion.set_nt4_config(&update).is_ok() {
                own.nt4_synced_camera = Some(synced);
                own.nt4_retry_after = None;
            } else {
                own.nt4_retry_after = Some(Instant::now() + Duration::from_secs(5));
            }
        }
        Err(_) => {
            own.nt4_retry_after = Some(Instant::now() + Duration::from_secs(10));
        }
    }
    previews
}

/// A file root's directory and whether it is writable. A root the table offers for writing is writable only when
/// this program can write there: its unit's sandbox (`ReadWritePaths=`) and the directory's owner decide that, so
/// a root is tried once and the answer kept (neither changes while the program runs). On Raze #2, 2026-12-09, `data`
/// and `app` were offered writable and every write failed: read-only file system.
fn file_root_dir(root: &str) -> Option<(PathBuf, bool)> {
    static TRIED: [std::sync::OnceLock<bool>; 2] =
        [std::sync::OnceLock::new(), std::sync::OnceLock::new()];
    let candidates: &[(&str, &str, Option<usize>)] = &[
        ("data", "/data", Some(0)),
        ("app", "/data/app", Some(1)),
        ("config", "/etc/styx", None),
        ("logs", "/var/log", None),
        // Styx's recordings (styx.record), made by styx-orion-bridge as `styx`: listed and read, not written.
        ("recordings", "/data/recordings", None),
    ];
    for (name, path, offered) in candidates {
        if *name == root {
            let p = PathBuf::from(path);
            if p.is_dir() {
                let writable = offered.is_some_and(|i| *TRIED[i].get_or_init(|| can_write_in(&p)));
                return Some((p, writable));
            }
        }
    }
    None
}

/// Whether a file can be made in `dir`: one made and taken away again.
fn can_write_in(dir: &Path) -> bool {
    let probe = dir.join(format!(".helios-api-write-probe-{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => fs::remove_file(&probe).is_ok(),
        Err(_) => false,
    }
}

fn local_file_roots() -> Value {
    let mut roots = Vec::new();
    for name in ["data", "app", "config", "logs", "recordings"] {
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
    resolve_under(&base, rel)
}

/// `rel` under `base`, by its normal segments only: no `..`, no absolute escape.
fn resolve_under(base: &Path, rel: &str) -> Result<PathBuf, String> {
    let clean = rel.trim_start_matches('/');
    let mut out = base.to_path_buf();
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

/// An entry inside `base`, for the calls that remove or rename: a path that names the root
/// itself (empty, `/`, `.`) is refused, so no call can take a whole file root away.
fn entry_under(base: &Path, rel: &str) -> Result<PathBuf, String> {
    let out = resolve_under(base, rel)?;
    if out == base {
        return Err("a file root itself cannot be removed or renamed: name an entry in it".into());
    }
    Ok(out)
}

/// `entry_under` for a named, writable file root.
fn safe_resolve_entry(root: &str, rel: &str) -> Result<PathBuf, String> {
    let (base, writable) =
        file_root_dir(root).ok_or_else(|| format!("unknown file root `{root}`"))?;
    if !writable {
        return Err(format!("root `{root}` is read-only"));
    }
    entry_under(&base, rel)
}

fn remove_entry(target: &Path) -> Result<(), String> {
    if target.is_dir() {
        fs::remove_dir_all(target).map_err(|e| format!("{}: {e}", target.display()))
    } else {
        fs::remove_file(target).map_err(|e| format!("{}: {e}", target.display()))
    }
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
    remove_entry(&safe_resolve_entry(root, path)?)?;
    Ok(Value::Null)
}

fn local_files_rename(root: &str, from: &str, to: &str) -> Result<Value, String> {
    let src = safe_resolve_entry(root, from)?;
    let dst = safe_resolve_entry(root, to)?;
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

/// The API description's entry for a call, once its required arguments are there: an unknown name, or a
/// required argument that is missing or null, is refused before anything runs.
impl crate::orion_api::Served for Bridge {
    fn board_id(&self) -> Option<String> {
        self.local_board_id()
    }

    fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        Bridge::call(self, name, args)
    }

    fn call_as(&self, name: &str, args: Value, caller: &str) -> Result<Value, String> {
        Bridge::call_as(self, name, args, caller)
    }

    fn updates_since(&self, after: u64) -> (u64, Vec<Update>) {
        Bridge::updates_since(self, after)
    }

    fn updates_wait(&self, after: u64, wait: Duration) -> (u64, Vec<Update>) {
        self.feed.wait(after, wait);
        Bridge::updates_since(self, after)
    }

    fn current(&self) -> (u64, Vec<Update>) {
        // The number first: an update made while the topics are read comes again after it, never lost.
        let last = self
            .feed
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last;
        let topics = self.topics.lock().unwrap_or_else(|e| e.into_inner());
        let updates = topics
            .iter()
            .map(|(topic, data)| Update {
                topic: topic.clone(),
                data: data.clone(),
            })
            .collect();
        (last, updates)
    }

    fn log_line(&self, line: &str) {
        Bridge::log_line(self, line);
    }
}

/// The most bytes of hardware entries a `board.hardware` page holds (a page holds one entry at least).
const HARDWARE_PAGE_BYTES: usize = 32 * 1024;

/// The page of `hardware` after the entry named `after` ("" the first), entries up to `budget` bytes.
fn hardware_page(hardware: &[Value], after: &str, budget: usize) -> Value {
    let name = |entry: &Value| {
        entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let start = if after.is_empty() {
        0
    } else {
        hardware
            .iter()
            .position(|entry| name(entry) == after)
            .map_or(hardware.len(), |i| i + 1)
    };
    let mut used = 0;
    let mut page = Vec::new();
    for entry in &hardware[start..] {
        let len = serde_json::to_vec(entry).map_or(0, |b| b.len()) + 1;
        if !page.is_empty() && used + len > budget {
            break;
        }
        used += len;
        page.push(entry.clone());
    }
    let end = start + page.len();
    let next = (end < hardware.len())
        .then(|| page.last().map(name))
        .flatten();
    json!({ "hardware": page, "next": next })
}

fn check_call(name: &str, args: &Value) -> Result<&'static api::Call, String> {
    let call = api::call(name).ok_or_else(|| format!("`{name}` is not a call of the board API"))?;
    match call
        .required()
        .find(|a| args.get(a.name).is_none_or(Value::is_null))
    {
        Some(missing) => Err(format!("`{name}` needs `{}`", missing.name)),
        None => Ok(call),
    }
}

#[cfg(test)]
mod tests {

    fn fast_topic<'a>(device: &'a str, samples: &[(&str, f64)]) -> FastTopic<'a> {
        FastTopic {
            device,
            desc: None,
            fields: samples
                .iter()
                .map(|&(key, value)| (key.to_owned(), (Some(value), None)))
                .collect(),
        }
    }

    fn level_imu() -> FastTopic<'static> {
        fast_topic(
            "lemnos.imu",
            &[
                ("acceleration.x", 0.0),
                ("acceleration.y", 0.0),
                ("acceleration.z", 9.81),
                ("angular_rate.x", 0.0),
                ("angular_rate.y", 0.0),
                ("angular_rate.z", 0.0),
            ],
        )
    }

    #[test]
    fn board_fast_uses_lemnos_orientation_even_with_a_conflicting_magnetometer() {
        let desc = parse_describe(
            "describe 1\n\
            contract index=0 tag=orientation/1\n\
            item name=roll unit=rad\nitem name=pitch unit=rad\nitem name=yaw unit=rad\n",
        )
        .unwrap();
        let mut orientation = fast_topic(
            "lemnos.orientation",
            &[
                ("roll", 0.0),
                ("pitch", 0.0),
                ("yaw", std::f64::consts::FRAC_PI_2),
            ],
        );
        orientation.desc = Some(&desc);
        let mag = fast_topic(
            "lemnos.magnetometer",
            &[
                ("magnetic_field.x", 50e-6),
                ("magnetic_field.y", 0.0),
                ("magnetic_field.z", 0.0),
            ],
        );
        let frame = fast_frame(
            [level_imu(), mag, orientation],
            &mut Default::default(),
            1.0,
            Some(59.96),
            None,
        );
        let imu = &frame["imu"];
        assert_eq!(imu["euler"], json!([0.0, 0.0, 90.0]));
        assert_eq!(imu["euler_fused"], true);
        let s = std::f64::consts::FRAC_1_SQRT_2;
        for (i, expected) in [s, 0.0, 0.0, s].into_iter().enumerate() {
            assert!((imu["quat"][i].as_f64().unwrap() - expected).abs() < 1e-12);
        }
        assert_eq!(imu["accel"], json!([0.0, 0.0, 9.81]));
        assert_eq!(imu["gyro"], json!([0.0, 0.0, 0.0]));
        assert_eq!(imu["mag"], json!([50e-6, 0.0, 0.0]));
        assert_eq!(imu["rate_hz"], 60.0);
        assert_eq!(
            frame["scalars"]["lemnos.orientation:yaw"],
            std::f64::consts::FRAC_PI_2
        );
        assert_eq!(frame["scalars"]["lemnos.orientation:mag_fused"], 0.0);
    }

    #[test]
    fn board_fast_takes_unsuffixed_radians_before_describe_and_keeps_explicit_degrees() {
        let topic = fast_topic(
            "lemnos.orientation",
            &[
                ("roll", std::f64::consts::FRAC_PI_4),
                ("pitch_deg", -90.0),
                ("yaw_rad", std::f64::consts::PI),
            ],
        );
        let frame = fast_frame([topic], &mut ImuFusion::default(), 0.0, None, None);
        assert_eq!(frame["imu"]["euler"], json!([45.0, -90.0, 180.0]));
        assert_eq!(frame["imu"]["euler_fused"], true);
    }

    #[test]
    fn board_fast_accepts_a_complete_attitude_quaternion() {
        let topic = fast_topic(
            "lemnos.attitude",
            &[("qw", 1.0), ("qx", 0.0), ("qy", 0.0), ("qz", -1.0)],
        );
        let frame = fast_frame(
            [topic, level_imu()],
            &mut ImuFusion::default(),
            0.0,
            None,
            None,
        );
        assert!((frame["imu"]["euler"][2].as_f64().unwrap() + 90.0).abs() < 1e-10);
        assert!(
            (frame["imu"]["quat"][0].as_f64().unwrap() - std::f64::consts::FRAC_1_SQRT_2).abs()
                < 1e-12
        );
    }

    #[test]
    fn board_fast_falls_back_without_splicing_incomplete_or_inactive_topics() {
        let partial = fast_topic(
            "lemnos.orientation",
            &[("roll", 0.3), ("pitch", 0.7), ("yaw", f64::NAN)],
        );
        let yaw = fast_topic("lemnos.attitude", &[("yaw_deg", 86.0)]);
        let mut inactive = fast_topic(
            "lemnos.old_orientation",
            &[("roll", 0.4), ("pitch", 0.2), ("yaw", 0.3)],
        );
        inactive
            .fields
            .push(("live".into(), (None, Some("off".into()))));
        let frame = fast_frame(
            [partial, yaw, inactive, level_imu()],
            &mut ImuFusion::default(),
            0.0,
            None,
            None,
        );
        assert_eq!(frame["imu"]["euler"], json!([0.0, 0.0, 0.0]));
        assert_eq!(frame["imu"]["quat"], json!([1.0, 0.0, 0.0, 0.0]));
        assert_eq!(frame["imu"]["euler_fused"], true);
        let missing = fast_topic("lemnos.orientation", &[("pitch", 0.2)]);
        let frame = fast_frame([missing], &mut ImuFusion::default(), 0.0, None, None);
        assert!(frame["imu"]["euler"].is_null());
        assert!(frame["imu"]["quat"].is_null());
        assert_eq!(frame["imu"]["euler_fused"], false);
    }

    #[test]
    fn board_fast_retains_sensor_fusion_on_boards_without_orientation() {
        let mag = fast_topic(
            "lemnos.magnetometer",
            &[("mx", 0.0), ("my", 45e-6), ("mz", 0.0)],
        );
        let frame = fast_frame(
            [level_imu(), mag],
            &mut ImuFusion::default(),
            0.0,
            None,
            Some(json!({"id": 42})),
        );
        assert_eq!(frame["scalars"]["lemnos.orientation:mag_fused"], 1.0);
        assert!((frame["imu"]["euler"][2].as_f64().unwrap() + 90.0).abs() < 1e-10);
        assert_eq!(frame["pipeline"]["id"], 42);
    }

    fn status_fields(state: &str, health: &str, reason: &str) -> Vec<(String, FieldValue)> {
        [("state", state), ("health", health), ("reason", reason)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), (None, Some(v.to_owned()))))
            .collect()
    }

    #[test]
    fn lemnos_status_recovery_clears_cached_retry() {
        let desc = DeviceDesc {
            state: Some("retrying".into()),
            reason: Some("bind failed".into()),
            ..Default::default()
        };
        let mut live = LemnosStatus::default();
        let fields = status_fields("running", "ok", "");
        live.observe("lemnos.imu.status", Status::Live, &fields);
        let device = live.resolve(Some(&desc), ResourceState::Ready);
        assert_eq!(device.state, "running");
        assert_eq!(device.health, Some("ok"));
        assert_eq!((device.reason, device.health_reason), (None, None));
        assert_eq!(device.aggregate_health(), ("ok", None));
    }

    #[test]
    fn lemnos_status_keeps_running_faults_and_held_streams_distinct() {
        for health in ["degraded", "failed", "held"] {
            let mut live = LemnosStatus::default();
            let fields = status_fields("running", health, "current reason");
            live.observe("lemnos.device.status", Status::Live, &fields);
            let device = live.resolve(None, ResourceState::Ready);
            assert_eq!(device.state, "running");
            assert_eq!(device.health, Some(health));
            assert_eq!(device.reason, Some("current reason"));
            assert_eq!(device.aggregate_health(), (health, Some("current reason")));
        }
    }

    #[test]
    fn lemnos_status_retrying_is_not_healthy_even_if_the_driver_reports_ok() {
        let mut live = LemnosStatus::default();
        for (reported, expected) in [("ok", "degraded"), ("failed", "failed")] {
            let fields = status_fields("retrying", reported, "attempt 54");
            live.observe("lemnos.coral.status", Status::Live, &fields);
            let device = live.resolve(None, ResourceState::Failed);
            assert_eq!(device.state, "retrying");
            assert_eq!(device.health, Some(expected));
            assert_eq!(device.reason, Some("attempt 54"));
            assert_eq!(device.aggregate_health(), (expected, Some("attempt 54")));
        }
    }

    #[test]
    fn lemnos_status_uses_only_live_topics_and_keeps_no_sample_fallbacks() {
        let mut live = LemnosStatus::default();
        let fields = status_fields("running", "ok", "");
        live.observe("lemnos.dev.values", Status::Live, &fields);
        live.observe("lemnos.dev.status", Status::PublisherGone, &fields);
        live.observe("lemnos.dev.status", Status::Live, &[]);
        let desc = DeviceDesc {
            state: Some("retrying".into()),
            reason: Some("bind failed".into()),
            ..Default::default()
        };
        let device = live.resolve(Some(&desc), ResourceState::Ready);
        assert_eq!(device.state, "retrying");
        assert_eq!(device.health, None);
        assert_eq!(device.aggregate_health(), ("degraded", Some("bind failed")));
        assert_eq!(
            live.resolve(None, ResourceState::Ready).aggregate_health(),
            ("ok", None)
        );
        assert_eq!(live.resolve(None, ResourceState::Pending).state, "off");
        assert_eq!(live.resolve(None, ResourceState::Failed).state, "retrying");
    }

    #[test]
    fn lemnos_status_keeps_an_explicit_error_before_the_state_arrives() {
        let mut live = LemnosStatus::default();
        let fields = [
            ("health".into(), (None, Some("failed".into()))),
            ("reason".into(), (None, Some("read failed".into()))),
        ];
        live.observe("lemnos.dev.status", Status::Live, &fields);
        let device = live.resolve(None, ResourceState::Ready);
        assert_eq!(device.health, Some("failed"));
        assert_eq!(device.aggregate_health(), ("failed", Some("read failed")));
    }

    #[test]
    fn lemnos_status_takes_precedence_over_legacy_health_in_either_order() {
        let legacy = [
            ("status".into(), (None, Some("failed".into()))),
            ("reason".into(), (None, Some("old".into()))),
        ];
        let mut live = LemnosStatus::default();
        live.observe("lemnos.dev.health", Status::Live, &legacy);
        assert_eq!(
            live.resolve(None, ResourceState::Ready).aggregate_health(),
            ("failed", Some("old"))
        );
        let fields = status_fields("running", "ok", "");
        live.observe("lemnos.dev.status", Status::Live, &fields);
        live.observe("lemnos.dev.health", Status::Live, &legacy);
        assert_eq!(
            live.resolve(None, ResourceState::Ready).aggregate_health(),
            ("ok", None)
        );
    }

    /// A held stream is not a device fault: the board reads held, not degraded, unless something is at fault too.
    #[test]
    fn a_held_stream_reads_held_not_degraded() {
        assert_eq!(board_health_status(0, 0, 0), "unknown");
        assert_eq!(board_health_status(5, 0, 0), "ok");
        assert_eq!(board_health_status(5, 0, 1), "held");
        assert_eq!(board_health_status(5, 1, 1), "degraded");
        assert_eq!(board_health_status(5, 1, 0), "degraded");
    }

    /// Each field of each topic HeliOS publishes to NetworkTables is marked to go at once (`*`), or named in
    /// [`NT4_ON_PERIOD`] with the reason it may wait for the period.
    #[test]
    fn every_published_nt4_field_is_marked_or_named_on_the_period() {
        let mut faults = Vec::new();
        for rule in camera_publisher_nt4_rules("raze-front") {
            if rule.starts_with('*') {
                continue;
            }
            let field = rule.split('=').next().unwrap_or_default();
            if !NT4_ON_PERIOD.iter().any(|(named, _)| *named == field) {
                faults.push(format!(
                    "{rule}: neither marked `*` nor named in NT4_ON_PERIOD with a reason"
                ));
            }
        }
        for (named, _) in NT4_ON_PERIOD {
            assert!(
                camera_publisher_nt4_rules("raze-front")
                    .iter()
                    .any(|r| r.starts_with(&format!("{named}="))),
                "NT4_ON_PERIOD names {named}, which HeliOS no longer publishes"
            );
        }
        assert!(faults.is_empty(), "\n{}", faults.join("\n"));
    }
    use super::*;

    /// A root is writable when a file can be made in it, and the probe leaves nothing behind.
    #[test]
    fn a_root_is_writable_only_where_a_file_can_be_made() {
        let dir = env::temp_dir().join(format!("helios-api-probe-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(can_write_in(&dir));
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "the probe is taken away"
        );
        assert!(!can_write_in(&dir.join("not-there")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hardware_comes_in_pages_that_fit() {
        let hardware: Vec<Value> = (0..10)
            .map(|i| json!({ "name": format!("lemnos.d{i}"), "readings": "r".repeat(100) }))
            .collect();
        let one = serde_json::to_vec(&hardware[0]).unwrap().len() + 1;
        let mut seen = Vec::new();
        let mut after = String::new();
        loop {
            let page = hardware_page(&hardware, &after, 3 * one);
            let entries = page["hardware"].as_array().unwrap();
            assert!(!entries.is_empty() && entries.len() <= 3, "{page}");
            seen.extend(
                entries
                    .iter()
                    .map(|e| e["name"].as_str().unwrap().to_owned()),
            );
            match page["next"].as_str() {
                Some(next) => after = next.to_owned(),
                None => break,
            }
        }
        let all: Vec<String> = (0..10).map(|i| format!("lemnos.d{i}")).collect();
        assert_eq!(seen, all, "every entry once, in order");
        // An entry larger than a page still comes, alone.
        let alone = hardware_page(&hardware, "", 1);
        assert_eq!(alone["hardware"].as_array().unwrap().len(), 1);
        assert_eq!(alone["next"], "lemnos.d0");
        assert_eq!(
            hardware_page(&hardware, "lemnos.d9", 1),
            json!({ "hardware": [], "next": null })
        );
    }

    #[test]
    fn logs_come_in_pages_with_cursors_and_are_cut_to_fit() {
        let lines = |n: usize| -> Vec<Value> {
            (0..n)
                .map(|i| json!({ "text": format!("l{i:02}") }))
                .collect()
        };
        let texts = |page: &Value| -> Vec<String> {
            page["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["text"].as_str().unwrap().to_owned())
                .collect()
        };
        let newest = logs_page(lines(10), vec![], &json!({}), 3, usize::MAX).unwrap();
        assert_eq!(texts(&newest), ["l07", "l08", "l09"]);
        assert_eq!(
            (&newest["older"], &newest["next"]),
            (&json!("7"), &json!("9"))
        );
        let back = logs_page(lines(10), vec![], &json!({ "before": "7" }), 5, usize::MAX).unwrap();
        assert_eq!(texts(&back), ["l02", "l03", "l04", "l05", "l06"]);
        let oldest =
            logs_page(lines(10), vec![], &json!({ "before": "2" }), 5, usize::MAX).unwrap();
        assert_eq!(texts(&oldest), ["l00", "l01"]);
        assert_eq!(oldest["older"], Value::Null);
        let follow = logs_page(lines(10), vec![], &json!({ "after": "4" }), 2, usize::MAX).unwrap();
        assert_eq!(texts(&follow), ["l05", "l06"]);
        assert_eq!(follow["next"], "6");
        let idle = logs_page(lines(10), vec![], &json!({ "after": "9" }), 2, usize::MAX).unwrap();
        assert!(texts(&idle).is_empty());
        assert_eq!(idle["next"], "9");

        let one = serde_json::to_vec(&json!({ "text": "l00" })).unwrap().len() + 1;
        let cut = logs_page(lines(10), vec![], &json!({}), 10, 3 * one).unwrap();
        assert_eq!(texts(&cut), ["l07", "l08", "l09"]);
        assert_eq!(cut["truncated"], true);
        assert!(
            logs_page(
                lines(1),
                vec![],
                &json!({ "after": "1", "before": "2" }),
                1,
                1
            )
            .is_err()
        );
        assert!(logs_page(lines(1), vec![], &json!({ "after": "x" }), 1, 1).is_err());
    }

    /// The Linux board's entry is a `board` of `api/board.toml`, as an MCU board's is.
    #[test]
    fn the_board_entry_is_the_described_board() {
        let state = SessionState {
            values_newest_ns: 0,
            values_rate_hz: None,
            imu_fusion: ImuFusion::default(),
            imu_started: Instant::now(),
            board_id: "raze:a317bcbee5226d57".into(),
            board_topic: "board:raze:a317bcbee5226d57".into(),
            board_fast_topic: "board_fast:raze:a317bcbee5226d57".into(),
            serial: "a317bcbee5226d57".into(),
            node_name: "raze-e5226d57".into(),
            hostname: "raze-e5226d57".into(),
            model: "HeliOS Raze".into(),
            is_local: true,
            device_json: json!({
                "name": "raze-e5226d57",
                "identity": { "versions": { "version": "2026.1.0-dev.1137" } },
            }),
            topics: BTreeMap::new(),
            decl_cache: BTreeMap::new(),
            preview_subs: BTreeMap::new(),
            descriptions: BTreeMap::new(),
            history: BTreeMap::new(),
            styx_cameras: Vec::new(),
            preview_topics: Vec::new(),
            camera_publisher: CameraPublisherState::default(),
            vision_topic_pubs: BTreeMap::new(),
            vision_topic_seqs: BTreeMap::new(),
            vision_topic_subs: BTreeMap::new(),
            slots_resource: None,
            ring_resource: None,
            log_sub: None,
            clock_sub: None,
            slots_cache: json!({ "state": "ok", "list": {} }),
            last_slots_at: None,
            said: None,
        };
        let entry = board_entry(
            &state,
            BoardParts {
                hardware: vec![json!({ "id": "imu" })],
                health: json!({ "status": "ok", "ok_count": 3, "total_count": 3, "issues": [] }),
                cameras: vec![json!({ "id": "cam0" })],
                ring: Value::Null,
                logs: vec![json!({ "wall_ms": null, "boot_ms": 1200_u128, "text": "up" })],
                actions: Vec::new(),
            },
        );
        crate::api_check::conforms(&entry, "board").unwrap();
        assert_eq!(entry["shown"], "raze-e5226d57");
        assert_eq!(entry["version"], "2026.1.0-dev.1137");
        assert_eq!(
            entry["modules"].as_array().unwrap().len(),
            api::Module::ALL.len()
        );
    }

    /// The board id is made from the serial fact only: no fact, no id (the session waits for it).
    #[test]
    fn the_board_serial_is_a_published_fact_never_the_node_name() {
        let fact = |name: &str, value: &str| Fact {
            name: name.to_owned(),
            ty: 0,
            value: value.as_bytes().to_vec(),
        };
        assert_eq!(board_serial(&[]), None);
        assert_eq!(
            board_serial(&[fact("state", "running"), fact("serial", " ")]),
            None
        );
        assert_eq!(
            board_serial(&[
                fact("hardware_serial", "h1"),
                fact("serial", "a317bcbee5226d57\n")
            ]),
            Some("a317bcbee5226d57".to_owned())
        );
        assert_eq!(
            board_serial(&[fact("hardware_serial", "h1")]),
            Some("h1".to_owned())
        );
    }

    #[test]
    fn a_software_restart_writes_the_ask_or_says_the_board_has_none() {
        let dir = std::env::temp_dir().join(format!("helios-restart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let refused = software_restart(&dir).unwrap_err();
        assert!(refused.contains("is not on this board"), "{refused}");
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(software_restart(&dir).unwrap(), Value::Null);
        assert!(
            fs::read_to_string(dir.join("restart"))
                .unwrap()
                .ends_with('\n')
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_nt4_set_is_checked_before_it_goes_to_orion() {
        let team = Nt4Request::from_args(&json!({ "team": 6390, "period_ms": 0 })).unwrap();
        assert_eq!(team.server.as_deref(), Some("team/6390"));
        assert_eq!(team.period_ms, None, "0 leaves the period as it is");
        let server =
            Nt4Request::from_args(&json!({ "server": " 10.0.0.2 ", "team": 254 })).unwrap();
        assert_eq!(
            server.server.as_deref(),
            Some("10.0.0.2"),
            "a server wins over a team"
        );

        let refused = |args: Value| Nt4Request::from_args(&args).unwrap_err();
        assert!(refused(json!({ "team": 25600 })).contains("not a team number"));
        assert!(refused(json!({ "period_ms": 1u64 << 40 })).contains("too large"));
        assert!(refused(json!({ "server": "", "publish": [] })).starts_with("nothing to change"));
        assert!(refused(json!({ "off": true, "team": 254 })).contains("does not go with"));
        assert!(refused(json!({ "off": true, "server": "10.0.0.2" })).contains("does not go with"));
    }

    fn nt4_now(mode: &str, server: &str) -> Nt4ConfigNow {
        Nt4ConfigNow {
            mode: mode.into(),
            server: server.into(),
            name: if mode == "client" {
                "raze".into()
            } else {
                String::new()
            },
            period_ms: 10,
            max_payload: 4096,
            connected_server: String::new(),
            connected: true,
            overridden: true,
            publish: vec!["a:b=double@c".into()],
            accept: vec!["d:e=double@f".into()],
            sent: 0,
            taken: 0,
            expired: 0,
            refused: 0,
            skipped: 0,
            missed: 0,
            fragments: Vec::new(),
            woken: 0,
        }
    }

    #[test]
    fn nt4_partial_updates_keep_the_selector_when_the_peer_changes() {
        let mut now = nt4_now("client", "team/6390:5810");
        let patch = Nt4Request::from_args(&json!({"period_ms": 7})).unwrap();
        for peer in ["192.0.2.5:5870", "[2001:db8::42]:5810"] {
            now.connected_server = peer.into();
            let status = nt4_now_json(&now);
            crate::api_check::conforms(&status, "nt4").unwrap();
            assert_eq!(status["server"], "team/6390:5810");
            assert_eq!(status["connected_server"], peer);
            let updated = patch.over(&now);
            assert_eq!(updated.server.as_deref(), Some("team/6390:5810"));
            assert_eq!(updated.period_ms, Some(7));
            assert_eq!(updated.publish, now.publish);
            assert_eq!(updated.accept, now.accept);
        }
        now.connected = false;
        assert!(nt4_now_json(&now)["connected_server"].is_null());
        assert_eq!(patch.over(&now).server.as_deref(), Some("team/6390:5810"));
        let literal = Nt4Request::from_args(&json!({"server": "10.63.90.2:5810"})).unwrap();
        assert_eq!(literal.over(&now).server, literal.server);
        let team = Nt4Request::from_args(&json!({"team": 6390})).unwrap();
        assert_eq!(team.over(&now).server.as_deref(), Some("team/6390"));
    }

    #[test]
    fn nt4_uses_the_reported_peer_only_for_connected_clients() {
        for server in ["10.63.90.2:5810", "controller.local:5810"] {
            let mut now = nt4_now("client", server);
            now.connected_server = "192.0.2.6:5810".into();
            let status = nt4_now_json(&now);
            assert_eq!(status["server"], server);
            assert_eq!(status["connected_server"], now.connected_server);
            now.mode = "server".into();
            assert!(nt4_now_json(&now)["connected_server"].is_null());
        }
    }

    #[test]
    fn nt4_status_without_a_reported_peer_on_an_older_board() {
        let mut now = nt4_now("client", "10.63.90.2:5810");
        let connected = nt4_now_json(&now);
        assert_eq!(connected["connected_server"], "10.63.90.2:5810");
        crate::api_check::conforms(&connected, "nt4").unwrap();

        now.connected = false;
        assert!(nt4_now_json(&now)["connected_server"].is_null());
        for (mode, server) in [
            ("client", "controller.local:5810"),
            ("client", "team/6390"),
            ("server", "0.0.0.0:5810"),
            ("off", ""),
        ] {
            let now = nt4_now(mode, server);
            let status = nt4_now_json(&now);
            assert!(status["connected_server"].is_null(), "{status}");
            if mode == "client" {
                assert_eq!(status["server"], server);
                let patch = Nt4Request::from_args(&json!({"period_ms": 7})).unwrap();
                assert_eq!(patch.over(&now).server.as_deref(), Some(server));
            }
        }
    }

    #[test]
    fn an_nt4_set_keeps_what_it_leaves_out_and_off_turns_the_client_off() {
        let client = nt4_now("client", "10.63.90.2:5810");
        let period = Nt4Request::from_args(&json!({ "period_ms": 5 })).unwrap();
        assert_eq!(
            period.over(&client),
            Nt4Request {
                server: Some("10.63.90.2:5810".into()),
                name: Some("raze".into()),
                period_ms: Some(5),
                max_payload: Some(4096),
                publish: vec!["a:b=double@c".into()],
                accept: vec!["d:e=double@f".into()],
                off: false,
            }
        );
        let rules = Nt4Request::from_args(&json!({ "publish": ["x:y=double@z"] })).unwrap();
        let over = rules.over(&client);
        assert_eq!(over.publish, ["x:y=double@z"]);
        assert_eq!(
            over.accept,
            ["d:e=double@f"],
            "accept rules left out are kept"
        );

        // In server mode `server` is the listen address: never kept as a client's server.
        let server = nt4_now("server", "0.0.0.0:5810");
        let over = period.over(&server);
        assert_eq!((over.server, over.name), (None, None));
        assert_eq!(over.max_payload, Some(4096));

        let off = Nt4Request::from_args(&json!({ "off": true })).unwrap();
        let over = off.over(&client);
        assert_eq!(over.server, None, "off stops client mode");
        assert_eq!(over.period_ms, Some(10));
        assert_eq!(over.publish, ["a:b=double@c"]);
    }

    #[test]
    fn a_host_name_is_one_label_and_empty_gives_back_the_image_name() {
        assert_eq!(
            hostname_request(&json!({ "name": " raze-2 " }))
                .unwrap()
                .as_deref(),
            Some("raze-2")
        );
        assert_eq!(hostname_request(&json!({ "name": "" })).unwrap(), None);
        for bad in ["raze.local", "-raze", "raze-", "ra ze", &"a".repeat(64)] {
            assert!(hostname_request(&json!({ "name": bad })).is_err(), "{bad}");
        }
    }

    #[test]
    fn cameras_are_the_styx_list_entries_with_a_preview() {
        // Two entries as `styx.list` gives them: one with a preview, one without.
        let cameras = r#"[
            {"id":"lemnos:cam0-sensor","resource":"styx.lemnos:cam0-sensor","state":"streaming",
             "preview_topic":"styx.lemnos:cam0-sensor.preview","preview_viewers":0,"recording":false,
             "socket":"/run/styx/cam0.sock","isp0_socket":null,"isp1_socket":"/run/styx/cam0.isp1.sock"},
            {"id":"usb:cam1","resource":"styx.usb:cam1","state":"stopped","recording":false},
            {"id":"replay-room","resource":"styx.replay-room","state":"idle","preview_topic":"styx.replay-room.preview",
             "socket":"/run/styx/replay-room.sock"},
            {"id":"usb:cam2","resource":"styx.usb:cam2","state":"backoff","preview_topic":"styx.usb:cam2.preview"}
        ]"#;
        assert_eq!(
            styx_cameras_from(cameras),
            [
                StyxCamera {
                    id: "lemnos:cam0-sensor".into(),
                    preview_topic: "styx.lemnos:cam0-sensor.preview".into(),
                    live: true,
                    sockets: vec![
                        "/run/styx/cam0.sock".into(),
                        "/run/styx/cam0.isp1.sock".into()
                    ],
                },
                // Idle: nobody reads it, so Styx closed it; it is still there to read, and a reader opens it.
                StyxCamera {
                    id: "replay-room".into(),
                    preview_topic: "styx.replay-room.preview".into(),
                    live: true,
                    sockets: vec!["/run/styx/replay-room.sock".into()],
                },
                StyxCamera {
                    id: "usb:cam2".into(),
                    preview_topic: "styx.usb:cam2.preview".into(),
                    live: false,
                    sockets: vec![],
                }
            ]
        );
        assert!(styx_cameras_from("[]").is_empty());
        assert!(styx_cameras_from("not json").is_empty());
    }

    fn temp_root(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "helios-api-files-{tag}-{stamp}-{}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("sub")).expect("mkdir sub");
        fs::write(root.join("keep.txt"), b"keep").expect("write keep");
        fs::write(root.join("sub/inner.txt"), b"inner").expect("write inner");
        root
    }

    #[test]
    fn a_remove_that_names_the_root_itself_is_refused_and_removes_nothing() {
        let root = temp_root("root");
        for rel in ["", "/", "//", ".", "./", "/./."] {
            let res = entry_under(&root, rel).and_then(|target| remove_entry(&target));
            assert!(res.is_err(), "`{rel}` names the root and must be refused");
            assert!(root.join("keep.txt").is_file(), "`{rel}` removed a file");
            assert!(
                root.join("sub/inner.txt").is_file(),
                "`{rel}` removed a folder"
            );
        }
        assert!(entry_under(&root, "../outside").is_err());
        assert!(entry_under(&root, "sub/../..").is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_remove_of_an_entry_takes_only_that_entry() {
        let root = temp_root("entry");
        let sub = entry_under(&root, "/sub").expect("sub resolves");
        remove_entry(&sub).expect("remove sub");
        assert!(!root.join("sub").exists());
        assert!(root.join("keep.txt").is_file());
        let file = entry_under(&root, "keep.txt").expect("file resolves");
        remove_entry(&file).expect("remove file");
        assert!(!root.join("keep.txt").exists());
        assert!(root.is_dir(), "the root itself stays");
        let _ = fs::remove_dir_all(&root);
    }
    #[test]
    fn a_call_outside_the_description_or_without_its_arguments_is_refused() {
        assert!(check_call("snapshot", &Value::Null).is_ok());
        assert!(
            check_call("no.such.call", &json!({}))
                .unwrap_err()
                .contains("not a call")
        );
        let missing = check_call("board.files.read", &json!({ "root": "data" })).unwrap_err();
        assert!(missing.contains("`path`"), "{missing}");
        let null = check_call("board.files.read", &json!({ "root": "data", "path": null }));
        assert!(null.is_err());
        assert!(check_call("board.files.read", &json!({ "root": "data", "path": "a" })).is_ok());
    }

    #[test]
    fn every_described_call_is_dispatched() {
        let here = include_str!("orion_bridge.rs");
        let pipelines = include_str!("pipeline_bridge.rs");
        let calibration = include_str!("calibration.rs");
        let addons = include_str!("../../helios-addons/src/store.rs");
        for call in api::CALLS {
            let quoted = format!("\"{}\"", call.name);
            if call.name.starts_with("addon.") && call.name != "addon.call" {
                // Forwarded whole to helios-addond, whose store answers each by name.
                assert!(
                    addons.contains(&quoted),
                    "`{}` is in api/board.toml but helios-addond does not serve it",
                    call.name
                );
                continue;
            }
            let source = if call.name.starts_with("board.pipeline.") {
                pipelines
            } else if call.name.starts_with("calibration.")
                && !["calibration.save", "calibration.put"].contains(&call.name)
            {
                calibration
            } else {
                here
            };
            assert!(
                source.contains(&quoted),
                "`{}` is in api/board.toml but no dispatch arm names it",
                call.name
            );
        }
    }

    #[test]
    fn camera_publisher_snapshot_and_nt4_rules_match_wpilib_elastic_schema() {
        assert_eq!(
            camera_publisher_name(Some(" raze-front.local "), "fallback"),
            "raze-front"
        );
        assert_eq!(camera_publisher_name(Some(""), "raze-1"), "raze-1");

        let snap = build_camera_publisher_snapshot(
            "raze-front",
            &["10.63.90.11".into(), "172.31.209.217".into()],
            5800,
            "stream.mjpg",
            "HeliOS Raze",
            Some("lemnos:cam0-sensor"),
            true,
        );
        let streams: Vec<String> = serde_json::from_str(&snap.streams_json).expect("json array");
        assert_eq!(
            streams,
            vec![
                "mjpg:http://10.63.90.11:5800/stream.mjpg?fps=30",
                "mjpg:http://172.31.209.217:5800/stream.mjpg?fps=30",
                "mjpg:http://raze-front.local:5800/stream.mjpg?fps=30",
            ]
        );
        assert_eq!(snap.source, "ip:http://10.63.90.11:5800/stream.mjpg?fps=30");
        assert_eq!(snap.description, "HeliOS Raze (lemnos:cam0-sensor)");
        assert!(snap.connected);
        let modes: Vec<String> = serde_json::from_str(&snap.modes_json).expect("modes array");
        assert_eq!(modes.len(), 2);

        let existing = vec![
            "lemnos.imu.values:yaw=double@/Imu/yaw".into(),
            "helios.camera_publisher:streams=string[]@/CameraPublisher/old/streams".into(),
        ];
        let merged = merge_camera_publisher_rules(&existing, "raze-front", &[]);
        assert_eq!(merged[0], "lemnos.imu.values:yaw=double@/Imu/yaw");
        assert!(!merged.iter().any(|r| r.contains("/CameraPublisher/old/")));
        assert!(merged.contains(
            &"helios.camera_publisher:streams=string[]@/CameraPublisher/raze-front/streams".into()
        ));
        assert!(
            merged.contains(
                &"helios.camera_publisher:connected=boolean@/CameraPublisher/raze-front/connected"
                    .into()
            )
        );
        assert_eq!(merged.len(), 7);

        // An alias: its own entry beside the board's, its streams on its camera's preview, as Elastic reads them
        // (the first `mjpg:` URL, its prefix dropped); the path is one the stream port serves.
        let aliased = merge_camera_publisher_rules(&merged, "raze-front", &["limelight".into()]);
        assert_eq!(aliased.len(), 13);
        assert!(aliased.contains(
            &"helios.camera_publisher.limelight:streams=string[]@/CameraPublisher/limelight/streams".into()
        ));
        let dropped = merge_camera_publisher_rules(&aliased, "raze-front", &[]);
        assert_eq!(dropped, merged, "a dropped alias takes its rules with it");
        let snap = build_camera_publisher_snapshot(
            "limelight",
            &["10.63.90.11".into()],
            5800,
            "stream/styx.lemnos:cam0-sensor.preview",
            "HeliOS Raze",
            Some("cam0"),
            true,
        );
        let streams: Vec<String> = serde_json::from_str(&snap.streams_json).expect("json array");
        assert_eq!(
            streams,
            [
                "mjpg:http://10.63.90.11:5800/stream/styx.lemnos:cam0-sensor.preview?fps=30",
                "mjpg:http://limelight.local:5800/stream/styx.lemnos:cam0-sensor.preview?fps=30"
            ]
        );
        let elastic_url = streams[0].strip_prefix("mjpg:").unwrap();
        let path = &elastic_url[elastic_url.find(":5800").unwrap() + 5..];
        let served = crate::parse_stream_request(&format!(
            "GET {path} HTTP/1.1\r\nHost: 10.63.90.11:5800\r\n"
        ))
        .expect("the stream port serves the alias's URL");
        assert_eq!(served.topic, "styx.lemnos:cam0-sensor.preview");
        assert_eq!(served.max_fps, Some(30));

        assert!(names_camera("cam0", "lemnos:cam0-sensor"));
        assert!(names_camera("lemnos:cam0-sensor", "lemnos:cam0-sensor"));
        assert!(names_camera("cam0-sensor", "lemnos:cam0-sensor"));
        assert!(!names_camera("cam1", "lemnos:cam0-sensor"));
        assert!(is_camera_alias_name("limelight-front"));
        assert!(!is_camera_alias_name(""));
        assert!(!is_camera_alias_name("lime light"));
        assert!(!is_camera_alias_name("limelight.local"));
        assert!(!is_camera_alias_name(&"x".repeat(64)));
    }

    #[test]
    fn fib_trie_orders_lan_ips_before_docker_and_skips_loopback_and_link_local() {
        let trie = "\
Main:\n\
  |-- 0.0.0.0\n\
Local:\n\
  |-- 127.0.0.1\n\
     /32 host LOCAL\n\
  |-- 169.254.10.2\n\
     /32 host LOCAL\n\
  |-- 172.17.0.1\n\
     /32 host LOCAL\n\
  |-- 10.63.90.11\n\
     /32 host LOCAL\n\
  |-- 172.31.209.217\n\
     /32 host LOCAL\n\
";
        assert_eq!(
            parse_local_ipv4s_from_fib_trie(trie),
            vec!["10.63.90.11", "172.31.209.217", "172.17.0.1"]
        );
    }

    #[test]
    fn feed_after_json_coalesces_high_rate_topics_and_preserves_events() {
        let feed = Feed::default();
        let shutdown = AtomicBool::new(false);
        feed.push(Update {
            topic: "board_fast:raze".into(),
            data: json!({ "seq": 1 }),
        });
        feed.push(Update {
            topic: "detections:raze".into(),
            data: json!({ "tags": 1 }),
        });
        feed.push(Update {
            topic: "board_fast:raze".into(),
            data: json!({ "seq": 2 }),
        });
        feed.push(Update {
            topic: "board:raze".into(),
            data: json!({ "snap": 1 }),
        });
        feed.push(Update {
            topic: "board:raze".into(),
            data: json!({ "snap": 2 }),
        });
        feed.push(Update {
            topic: "detections:raze".into(),
            data: json!({ "tags": 2 }),
        });

        let raw = feed.after_json(0, &shutdown);
        let parsed: Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed["last"], json!(6));
        let updates = parsed["updates"].as_array().expect("updates array");
        assert_eq!(updates.len(), 4);
        assert_eq!(updates[0]["topic"], json!("detections:raze"));
        assert_eq!(updates[0]["data"]["tags"], json!(1));
        assert_eq!(updates[1]["topic"], json!("board_fast:raze"));
        assert_eq!(updates[1]["data"]["seq"], json!(2));
        assert_eq!(updates[2]["topic"], json!("board:raze"));
        assert_eq!(updates[2]["data"]["snap"], json!(2));
        assert_eq!(updates[3]["topic"], json!("detections:raze"));
        assert_eq!(updates[3]["data"]["tags"], json!(2));

        let resync = feed.after_json(99, &shutdown);
        let resync_val: Value = serde_json::from_str(&resync).expect("valid resync json");
        assert_eq!(resync_val, json!({ "resync": true, "last": 6 }));
    }

    #[test]
    fn preview_slot_wakes_waiter_immediately_and_tracks_viewers() {
        let slot = Arc::new(PreviewSlot::default());
        let shutdown = Arc::new(AtomicBool::new(false));
        {
            let mut st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
            st.viewers = 1;
        }
        let guard = PreviewStreamGuard {
            slot: Arc::clone(&slot),
        };
        let producer_slot = Arc::clone(&slot);
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(5));
            producer_slot.publish(Arc::new(RawCameraFrame {
                mime: "image/jpeg",
                bytes: Arc::from(&[0xff_u8, 0xd8, 0xff, 0xd9][..]),
                seq: 42,
                facts: None,
            }));
        });

        let started = Instant::now();
        let frame = guard
            .wait_next(0, &shutdown, Duration::from_secs(1))
            .expect("frame delivered");
        assert_eq!(frame.seq, 42);
        assert_eq!(&*frame.bytes, &[0xff_u8, 0xd8, 0xff, 0xd9]);
        assert!(started.elapsed() < Duration::from_millis(250));
        handle.join().expect("producer joined");

        drop(guard);
        assert_eq!(
            slot.state.lock().unwrap_or_else(|e| e.into_inner()).viewers,
            0
        );
    }

    /// What a sink was sent, in order.
    #[derive(Default)]
    struct Sent(std::cell::RefCell<Vec<(String, usize, usize)>>);

    impl FragmentSink for Sent {
        fn set_fragment(&self, owner: &str, publish: &[&str], accept: &[&str]) -> (String, String) {
            self.0
                .borrow_mut()
                .push((owner.to_owned(), publish.len(), accept.len()));
            if publish.is_empty() && accept.is_empty() {
                ("removed".to_owned(), String::new())
            } else {
                ("active".to_owned(), String::new())
            }
        }
    }

    /// The fragments are sent as listed; a new session (an empty `held`) sends them all again; one no longer
    /// listed (disabled, removed) is withdrawn with no rules.
    #[test]
    fn addon_fragments_are_sent_again_each_session_and_withdrawn_when_gone() {
        let want = json!([
            {"owner": "addon-robot-keys", "publish": ["*a.b:json=string@/limelight/json"], "accept": []},
            {"owner": "addon-photonvision", "publish": ["*c.d:json=string@/photonvision/x"], "accept": ["e.f:value=double@/photonvision/y"]},
        ]);
        let sink = Sent::default();
        let mut held = BTreeMap::new();
        sync_fragments(&sink, &mut held, &want);
        assert_eq!(held.len(), 2);
        assert_eq!(held["addon-robot-keys"]["state"], "active");
        // A reconnect: the old session's fragments died with it, so all are sent again.
        held.clear();
        sync_fragments(&sink, &mut held, &want);
        let sent = sink.0.borrow().clone();
        let first = [
            ("addon-robot-keys".to_owned(), 1, 0),
            ("addon-photonvision".to_owned(), 1, 1),
        ];
        assert_eq!(
            sent[..2],
            first[..],
            "the first session sends both, as listed"
        );
        assert_eq!(sent[2..], first[..], "the next session sends both again");
        // robot-keys disabled: no longer listed, so it is sent empty and no longer held.
        sink.0.borrow_mut().clear();
        sync_fragments(&sink, &mut held, &json!([want[1].clone()]));
        assert_eq!(
            *sink.0.borrow(),
            vec![
                ("addon-photonvision".to_owned(), 1, 1),
                ("addon-robot-keys".to_owned(), 0, 0)
            ]
        );
        assert_eq!(held.keys().collect::<Vec<_>>(), vec!["addon-photonvision"]);
    }

    #[test]
    #[ignore]
    fn bench_round2_hotpaths() {
        use std::hint::black_box;

        let shutdown = AtomicBool::new(false);
        let feed = Feed::default();

        // 1. Coalesced 2000-entry Feed::push + Feed::after_json burst (4 boards interleaved)
        let mut push_ns = 0u128;
        let mut after_ns = 0u128;
        let rounds = 50usize;
        for _ in 0..rounds {
            let t0 = Instant::now();
            for i in 0..2000usize {
                let topic = if i % 10 == 0 {
                    "detections:raze-a".to_owned()
                } else {
                    match i % 4 {
                        0 => "board_fast:raze-a".to_owned(),
                        1 => "board:raze-a".to_owned(),
                        2 => "board_fast:raze-b".to_owned(),
                        _ => "board:raze-b".to_owned(),
                    }
                };
                feed.push(Update {
                    topic,
                    data: json!({ "seq": i, "imu": { "quat": [1.0, 0.0, 0.0, 0.0] } }),
                });
            }
            push_ns += t0.elapsed().as_nanos();
            let after = feed.last().saturating_sub(2000);
            let t1 = Instant::now();
            let raw = black_box(feed.after_json(after, &shutdown));
            after_ns += t1.elapsed().as_nanos();
            assert!(!raw.is_empty());
        }

        // 2. Declare::decode baseline on a 9-field Lemnos IMU declaration
        let decl_fields = [
            orion_msg_topics::Field {
                name: "ax",
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            },
            orion_msg_topics::Field {
                name: "ay",
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            },
            orion_msg_topics::Field {
                name: "az",
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            },
            orion_msg_topics::Field {
                name: "gx",
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            },
            orion_msg_topics::Field {
                name: "gy",
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            },
            orion_msg_topics::Field {
                name: "gz",
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            },
            orion_msg_topics::Field {
                name: "qw",
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            },
            orion_msg_topics::Field {
                name: "qx",
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            },
            orion_msg_topics::Field {
                name: "qy",
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            },
        ];
        let decl = Declare {
            topic: "lemnos.imu0.values".parse().expect("topic"),
            fields: orion_wire::List::new(&decl_fields),
            history: 2,
            expiry_ms: 0,
            max_payload: 64,
            on_subscribe: OnSubscribe::default(),
        };
        let mut encoded = vec![0u8; 1024];
        let enc_len = orion_wire::body::encode_fields(&decl, &mut encoded).expect("encode decl");
        encoded.truncate(enc_len);
        let decl_iters = 20_000usize;
        let mut cache: DeclCache = BTreeMap::new();
        let cached_parse = |cache: &mut DeclCache, topic: &str, bytes: &[u8]| -> usize {
            let fresh = cache
                .get(topic)
                .is_some_and(|(raw, _)| raw.as_slice() == bytes);
            if !fresh {
                let parsed = Declare::decode(bytes)
                    .ok()
                    .map(|d| {
                        d.fields
                            .iter()
                            .flatten()
                            .map(|f| (f.name.to_owned(), f.ty))
                            .collect()
                    })
                    .unwrap_or_default();
                cache.insert(topic.to_owned(), (bytes.to_vec(), parsed));
            }
            cache.get(topic).map_or(0, |(_, f)| f.len())
        };
        let t2 = Instant::now();
        for _ in 0..decl_iters {
            black_box(cached_parse(
                &mut cache,
                "lemnos.imu0.values",
                black_box(&encoded),
            ));
        }
        let decl_ns = t2.elapsed().as_nanos();

        // 3. Cached topic reference vs per-tick format!
        let cached_board_fast = String::from("board_fast:raze:a317bcbee5226d57");
        let fmt_iters = 100_000usize;
        let t3 = Instant::now();
        for _ in 0..fmt_iters {
            black_box(cached_board_fast.as_str());
        }
        let fmt_ns = t3.elapsed().as_nanos();

        println!(
            "BENCH_ROUND2 feed_push_2k_us={:.2} feed_after_json_2k_us={:.2} decl_decode_per_call_ns={:.1} topic_format_ns={:.1}",
            push_ns as f64 / rounds as f64 / 1000.0,
            after_ns as f64 / rounds as f64 / 1000.0,
            decl_ns as f64 / decl_iters as f64,
            fmt_ns as f64 / fmt_iters as f64,
        );
    }
}
