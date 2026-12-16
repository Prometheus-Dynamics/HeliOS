//! The one LED state & animation queue manager (docs/led-states.md).
//!
//! Owns the light ring's application layer (Lemnos `pixels/1`) and plays named animations requested
//! by graphs (via Orion `led.queue`), LED Studio (`led.animation.save` / `led.queue` / `board.ring.set`),
//! calibration, and OS fallback states (`idle`, `fault`). Nothing else in HeliOS writes the ring.
//! Lemnos draws its own layers above it (booting, updating, lamp test, `locate`, brightness ceiling)
//! and those always win.
//!
//! Strict single-winner arbitration (`Board < Graph < Alert < Illuminate < Api`, ordered by
//! `(class, priority, seq)`) plus a FIFO playback queue for one-shot / sequenced animations ensures
//! two states never mix or flicker together.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lemnos_driver_indicator::pattern::{self, Pattern};
use orion::{Address, Options, Orion, Patience};
use serde_json::{Map, Value, json};

use crate::orion_bridge::{call_lemnos_method, drain_orion, send_ring_pixels};
use crate::settings_store::{self, Settings};

/// The standard named animations shipped in the image (promo-video inspired, comfortable low default
/// brightness so bench LEDs look crisp without blinding, and pure hues with zero blue/green bleed).
const SHIPPED: [(&str, &str); 12] = [
    ("idle", "breathe #1055ff period=4200 floor=24 brightness=12"),
    ("looking", "comet #00d4ff period=1300 tail=7 brightness=14"),
    ("target", "bloom #00ff18 period=260 brightness=16"),
    ("tracking", "comet #7a4cff period=1600 tail=6 brightness=13"),
    ("mapping", "comet #00e89a period=1500 tail=6 brightness=13"),
    ("ml_detect", "bloom #e030ff period=280 brightness=15"),
    (
        "calibrating",
        "comet #ffaa10 period=1100 tail=5 brightness=14",
    ),
    ("capture_ok", "bloom #00ff20 period=220 brightness=18"),
    (
        "prometheus",
        "comet #e5484d period=1400 tail=7 brightness=15",
    ),
    ("fault", "halves #ff5500 #1a0600 period=1100 brightness=16"),
    // Clean neutral white for reflective targets (scaled by `level`, default ~25%).
    ("illuminate", "solid #ffffff brightness=64"),
    ("off", "off"),
];

/// How often a moving look is drawn: 25 frames a second. A frame like the last is not sent.
const MOVING: Duration = Duration::from_millis(40);
/// How often what the board is doing is looked at while the look is still.
const STILL: Duration = Duration::from_millis(100);
/// A still frame is shown again this often: lemnos-orion drops a caller it has not heard from for a minute.
const KEEP_ALIVE: Duration = Duration::from_secs(20);
/// How often Lemnos's layer over ours is read when idle (skipped during active ring writes so streaming never stalls).
const OVER_TICK: Duration = Duration::from_secs(5);
/// Skip `OVER_TICK` polling for this long after an API `board.ring.set` write so live LED control stays low-latency.
const STREAM_QUIET_OVER: Duration = Duration::from_secs(3);
/// Maximum keyframes in a single timeline animation.
const MAX_TIMELINE_FRAMES: usize = 120;
/// Maximum queued one-shot animations waiting in the FIFO queue.
const MAX_QUEUE_LEN: usize = 16;
/// Default duration for a queued/one-shot pattern animation when `duration_ms` is 0.
const DEFAULT_ONESHOT_MS: u64 = 1200;
/// How long a fault lasts before it shows.
const FAULT_AFTER_S: u64 = 3;
/// How long the API's ask shows when it does not say.
const HOLD_S: u64 = 60;

/// Who may ask, lowest first: the highest class shows, then highest priority, then newest seq.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Class {
    Board,
    Graph,
    Alert,
    Illuminate,
    Api,
}

impl Class {
    fn name(self) -> &'static str {
        match self {
            Class::Board => "board",
            Class::Graph => "graph",
            Class::Alert => "alert",
            Class::Illuminate => "illuminate",
            Class::Api => "api",
        }
    }
}

/// Transition curve between consecutive timeline keyframes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Easing {
    Linear,
    Ease,
    Cut,
}

impl Easing {
    fn name(self) -> &'static str {
        match self {
            Easing::Linear => "linear",
            Easing::Ease => "ease",
            Easing::Cut => "cut",
        }
    }
}

/// One keyframe of an on-device LED ring timeline animation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Keyframe {
    pixels: Vec<[u8; 4]>,
    duration_ms: u32,
    easing: Easing,
}

impl Keyframe {
    fn to_json(&self) -> Value {
        json!({
            "pixels": self.pixels,
            "duration_ms": self.duration_ms,
            "easing": self.easing.name(),
        })
    }
}

/// A named animation stored in `/data/helios/led-animations.json` (created by LED Studio or CLI).
#[derive(Clone, Debug, PartialEq, Eq)]
enum SavedAnim {
    Pattern(String),
    Timeline {
        frames: Vec<Keyframe>,
        looping: bool,
    },
}

impl SavedAnim {
    fn to_json(&self) -> Value {
        match self {
            SavedAnim::Pattern(look) => json!({
                "kind": "pattern",
                "look": look,
            }),
            SavedAnim::Timeline { frames, looping } => json!({
                "kind": "timeline",
                "loop": looping,
                "frames": frames.iter().map(Keyframe::to_json).collect::<Vec<_>>(),
            }),
        }
    }

    fn from_json(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        if let Some(look) = obj
            .get("look")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            pattern::parse(look, 255).ok()?;
            return Some(SavedAnim::Pattern(look.to_owned()));
        }
        if obj.get("frames").is_some() {
            let frames = timeline_frames(val).ok()?;
            let looping = obj.get("loop").and_then(Value::as_bool).unwrap_or(true);
            return Some(SavedAnim::Timeline { frames, looping });
        }
        None
    }

    fn cycle_duration_ms(&self) -> u64 {
        match self {
            SavedAnim::Pattern(_) => DEFAULT_ONESHOT_MS,
            SavedAnim::Timeline { frames, .. } => frames
                .iter()
                .map(|f| u64::from(f.duration_ms.max(16)))
                .sum::<u64>()
                .max(120),
        }
    }
}

/// One persistent / TTL-held request for the ring.
#[derive(Clone, Debug)]
struct Ask {
    source: String,
    class: Class,
    /// Priority within a class (`0..=100`); higher strictly wins without mixing.
    priority: u8,
    state: String,
    /// Per-request brightness scale (`0..=100`).
    level: u8,
    /// A raw static frame (`custom`), in place of a named animation.
    frame: Option<Vec<[u8; 4]>>,
    /// A one-off Lemnos pattern look (`board.ring.set` with `look`).
    custom_look: Option<String>,
    /// A one-off on-device keyframe timeline (`board.ring.set` with `frames`), plus whether it loops.
    timeline: Option<(Vec<Keyframe>, bool)>,
    /// When the ask ends by itself.
    until: Option<Instant>,
    /// Set when an explicit `active: true` replace command starts a TTL hold.
    active_hold: bool,
    /// Fallback `(animation, priority, level, ttl_ms)` to transition to if an `active_hold` expires cleanly.
    after_hold: Option<(String, u8, u8, u64)>,
    seq: u64,
}

impl Ask {
    /// A light a pipeline detects by outranks everything but a person at the API.
    fn rank(&self) -> (Class, u8, u64) {
        let class = if self.state == "illuminate" {
            self.class.max(Class::Illuminate)
        } else {
            self.class
        };
        (class, self.priority, self.seq)
    }
}

/// One item in the FIFO playback queue (`mode = "queue" | "interrupt" | "once"`).
#[derive(Clone, Debug)]
struct QueuedItem {
    source: String,
    class: Class,
    priority: u8,
    animation: String,
    level: u8,
    duration: Duration,
    started_at: Option<Instant>,
    seq: u64,
}

impl QueuedItem {
    fn rank(&self) -> (Class, u8, u64) {
        (self.class, self.priority, self.seq)
    }
}

/// What Lemnos shows over our layer.
#[derive(Clone, Debug, Default, PartialEq)]
struct Over {
    layer: Option<String>,
    ceiling: Option<String>,
    holder: Option<String>,
}

struct Inner {
    looks: Settings,
    path: PathBuf,
    anims_path: PathBuf,
    custom_anims: BTreeMap<String, SavedAnim>,
    /// Global brightness scale percent (`5..=100`, default `100` of the already-dim defaults).
    brightness_pct: u8,
    asks: Vec<Ask>,
    queue: VecDeque<QueuedItem>,
    /// Last rising-edge counter seen per graph source (dedups 120 Hz steady frames in `queue`/`interrupt`/`once`).
    last_graph_edge: BTreeMap<String, u64>,
    seq: u64,
    /// Bumped on every write so the player thread wakes immediately without sleeping behind an in-flight write.
    dirty_gen: u64,
    /// Last time `board.ring.set` / `led.queue` wrote a frame/animation.
    last_api_write: Option<Instant>,
    /// The ring's Orion resource and its LEDs.
    ring: Option<(String, usize)>,
    /// Latest RGBW pixel frame drawn onto the physical ring (shared with `board_fast` and `led.status`).
    current_pixels: Vec<[u8; 4]>,
    /// Whether the active scene is animating (moving Lemnos pattern or multi-keyframe timeline).
    animating: bool,
    over: Over,
    /// Why the ring cannot be drawn on.
    refused: Option<String>,
}

/// What to draw now.
#[derive(Clone, Debug, PartialEq)]
enum Draw {
    Look {
        state: String,
        text: String,
        level: u8,
        global_pct: u8,
    },
    Frame {
        pixels: Vec<[u8; 4]>,
        global_pct: u8,
    },
    Timeline {
        state: String,
        frames: Vec<Keyframe>,
        looping: bool,
        level: u8,
        global_pct: u8,
    },
}

pub(crate) struct Leds {
    inner: Mutex<Inner>,
    changed: Condvar,
}

fn shipped() -> Map<String, Value> {
    SHIPPED
        .iter()
        .map(|(name, look)| ((*name).to_owned(), json!(look)))
        .collect()
}

fn load_animations_file(path: &std::path::Path) -> (BTreeMap<String, SavedAnim>, u8) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (BTreeMap::new(), 100);
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return (BTreeMap::new(), 100);
    };
    let brightness_pct = val
        .get("brightness_pct")
        .and_then(Value::as_u64)
        .map_or(100, |v| v.clamp(5, 100) as u8);
    let mut map = BTreeMap::new();
    if let Some(anims) = val.get("animations").and_then(Value::as_object) {
        for (k, v) in anims {
            if validate_anim_name(k).is_ok()
                && let Some(parsed) = SavedAnim::from_json(v)
            {
                map.insert(k.clone(), parsed);
            }
        }
    }
    (map, brightness_pct)
}

fn store_animations_file(
    path: &std::path::Path,
    anims: &BTreeMap<String, SavedAnim>,
    brightness_pct: u8,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot prepare {}: {e}", parent.display()))?;
    }
    let mut anim_obj = Map::new();
    for (k, v) in anims {
        anim_obj.insert(k.clone(), v.to_json());
    }
    let doc = json!({
        "brightness_pct": brightness_pct,
        "animations": anim_obj,
    });
    let text =
        serde_json::to_string_pretty(&doc).map_err(|e| format!("serialize led animations: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

fn validate_anim_name(name: &str) -> Result<&str, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 48 {
        return Err("animation name must be 1 to 48 characters".into());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err("animation name may use letters, digits, `_`, `-`, `.` only".into());
    }
    Ok(trimmed)
}

impl Leds {
    /// The manager, with the user's looks and saved named animations from beside the settings file.
    pub(crate) fn new(settings: &std::path::Path) -> Arc<Self> {
        let path = settings.with_file_name("led-states.json");
        let anims_path = settings.with_file_name("led-animations.json");
        let (looks, said) = settings_store::load(&path, shipped());
        if let Some(said) = said {
            crate::faults::note(&format!("led states: {said}"));
        }
        let (custom_anims, brightness_pct) = load_animations_file(&anims_path);
        Arc::new(Self {
            inner: Mutex::new(Inner {
                looks,
                path,
                anims_path,
                custom_anims,
                brightness_pct,
                asks: vec![Ask {
                    source: "the board".into(),
                    class: Class::Board,
                    priority: 0,
                    state: "idle".into(),
                    level: 100,
                    frame: None,
                    custom_look: None,
                    timeline: None,
                    until: None,
                    active_hold: false,
                    after_hold: None,
                    seq: 0,
                }],
                queue: VecDeque::new(),
                last_graph_edge: BTreeMap::new(),
                seq: 0,
                dirty_gen: 0,
                last_api_write: None,
                ring: None,
                current_pixels: Vec::new(),
                animating: false,
                over: Over::default(),
                refused: None,
            }),
            changed: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The latest RGBW pixels drawn onto the physical light ring (empty when no ring has been drawn yet).
    pub(crate) fn current_pixels(&self) -> Vec<[u8; 4]> {
        self.lock().current_pixels.clone()
    }

    /// The board's ring as Lemnos offers it now, or none.
    pub(crate) fn set_ring(&self, ring: Option<(String, usize)>) {
        let mut inner = self.lock();
        if inner.ring != ring {
            inner.ring = ring;
            self.changed.notify_all();
        }
    }

    /// Handles a graph-published LED command from `daedalusd`'s Orion ChannelBus (`led.queue` / `led.*`).
    ///
    /// Accepts either a plain animation name string (`"target"`) or a JSON object/string produced by
    /// `eidos:led.play`:
    /// `{"animation":"target","mode":"replace|queue|interrupt|once|release|clear","priority":60,"ttl_ms":450,"duration_ms":0,"brightness":100,"source":"apriltag-live","edge":1}`.
    pub(crate) fn enqueue_graph_command(&self, default_source: &str, raw: &Value) {
        let parsed: Value = match raw {
            Value::String(s) => {
                let t = s.trim();
                if t.starts_with('{') {
                    serde_json::from_str(t).unwrap_or(Value::Null)
                } else if !t.is_empty() {
                    json!({ "animation": t, "mode": "replace" })
                } else {
                    return;
                }
            }
            Value::Object(_) => raw.clone(),
            _ => return,
        };
        let Some(obj) = parsed.as_object() else {
            return;
        };
        let source = obj
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_source)
            .to_owned();
        let mode = obj
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("replace")
            .to_ascii_lowercase();
        let now = Instant::now();
        let mut inner = self.lock();
        if inner.expire(now) {
            inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
        }

        match mode.as_str() {
            "release" => {
                if inner.end(&source, Class::Graph) {
                    inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    drop(inner);
                    self.changed.notify_all();
                }
                return;
            }
            "clear" => {
                let a = inner.end(&source, Class::Graph);
                let q = inner.clear_queue_source(&source);
                if a || q {
                    inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    drop(inner);
                    self.changed.notify_all();
                }
                return;
            }
            _ => {}
        }

        let active = obj.get("active").and_then(Value::as_bool);
        let Some(anim) = obj
            .get("animation")
            .or_else(|| obj.get("state"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            if active == Some(false)
                && let Some(existing) = inner
                    .asks
                    .iter_mut()
                    .find(|a| a.source == source && a.class == Class::Graph)
                && existing.active_hold
                && existing.until.is_some_and(|at| at > now)
            {
                existing.after_hold = None;
                return;
            }
            if inner.end(&source, Class::Graph) {
                inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                drop(inner);
                self.changed.notify_all();
            }
            return;
        };
        if !inner.has_animation(anim) {
            return;
        }
        let priority = obj
            .get("priority")
            .and_then(Value::as_i64)
            .unwrap_or(50)
            .clamp(0, 100) as u8;
        let level = obj
            .get("brightness")
            .or_else(|| obj.get("level"))
            .and_then(Value::as_f64)
            .unwrap_or(100.0);
        let ttl_ms = obj
            .get("ttl_ms")
            .and_then(Value::as_i64)
            .unwrap_or(500)
            .clamp(0, 60_000) as u64;
        let duration_ms = obj
            .get("duration_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(0, 60_000) as u64;
        let edge = obj.get("edge").and_then(Value::as_u64);
        let trigger = obj.get("trigger").and_then(Value::as_bool);

        match mode.as_str() {
            "queue" | "interrupt" | "once" => {
                // Only enqueue once per rising edge when `edge`/`trigger` is present.
                if trigger == Some(false) {
                    return;
                }
                if let Some(e) = edge {
                    if e == 0 {
                        return;
                    }
                    if inner.last_graph_edge.get(&source).copied() == Some(e) {
                        return;
                    }
                    inner.last_graph_edge.insert(source.clone(), e);
                }
                let dur = if duration_ms > 0 {
                    Duration::from_millis(duration_ms)
                } else {
                    Duration::from_millis(inner.animation_duration_ms(anim))
                };
                inner.push_queue(
                    &source,
                    Class::Graph,
                    priority,
                    anim,
                    level,
                    dur,
                    mode == "interrupt",
                    mode == "once",
                );
                inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                drop(inner);
                self.changed.notify_all();
            }
            _ => {
                let level_u8 = level.clamp(0.0, 100.0) as u8;
                // Keep an active detection hold alive across brief 1-frame dropouts (`active: false`)
                // instead of cancelling its animation mid-bloom and replaying on the next frame.
                if active == Some(false)
                    && let Some(existing) = inner
                        .asks
                        .iter_mut()
                        .find(|a| a.source == source && a.class == Class::Graph)
                    && existing.active_hold
                    && existing.until.is_some_and(|at| at > now)
                {
                    existing.after_hold = Some((anim.to_owned(), priority, level_u8, ttl_ms));
                    return;
                }
                let until = (ttl_ms > 0).then(|| now + Duration::from_millis(ttl_ms));
                let prev_state = inner
                    .asks
                    .iter()
                    .find(|a| a.source == source && a.class == Class::Graph)
                    .map(|a| (a.state.clone(), a.priority, a.level));
                inner.ask(
                    &source,
                    Class::Graph,
                    priority,
                    anim,
                    level,
                    None,
                    None,
                    None,
                    until,
                );
                if active == Some(true)
                    && ttl_ms > 0
                    && let Some(a) = inner
                        .asks
                        .iter_mut()
                        .find(|a| a.source == source && a.class == Class::Graph)
                {
                    a.active_hold = true;
                    a.after_hold = None;
                }
                let changed = prev_state
                    .as_ref()
                    .is_none_or(|(s, p, l)| s != anim || *p != priority || *l != level_u8);
                if changed {
                    inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    drop(inner);
                    self.changed.notify_all();
                }
            }
        }
    }

    /// Releases all LED requests and queued items owned by a stopped graph source.
    pub(crate) fn release_graph_source(&self, source: &str) {
        let mut inner = self.lock();
        let a = inner.end(source, Class::Graph);
        let q = inner.clear_queue_source(source);
        inner.last_graph_edge.remove(source);
        if a || q {
            inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
            drop(inner);
            self.changed.notify_all();
        }
    }

    /// Drives calibration LED cues (`calibrating` while session runs, `capture_ok` one-shot on kept view).
    pub(crate) fn set_calibration_active(&self, active: bool) {
        let mut inner = self.lock();
        if active {
            inner.ask(
                "calibration",
                Class::Graph,
                70,
                "calibrating",
                100.0,
                None,
                None,
                None,
                None,
            );
        } else {
            inner.end("calibration", Class::Graph);
            inner.clear_queue_source("calibration");
        }
        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
        drop(inner);
        self.changed.notify_all();
    }

    /// Queues a crisp one-shot celebration bloom when a calibration view is captured or solve succeeds.
    pub(crate) fn pulse_calibration_capture(&self) {
        let mut inner = self.lock();
        inner.push_queue(
            "calibration",
            Class::Graph,
            80,
            "capture_ok",
            100.0,
            Duration::from_millis(450),
            true,
            false,
        );
        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
        drop(inner);
        self.changed.notify_all();
    }

    /// The calls of the board API that are the manager's.
    pub(crate) fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        let now = Instant::now();
        let answer = {
            let mut inner = self.lock();
            match name {
                "led.states" => Ok(inner.states()),
                "led.state.set" => {
                    let res = inner.edit(text_arg(args, "name")?, Some(text_arg(args, "look")?));
                    if res.is_ok() {
                        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    }
                    res
                }
                "led.state.restore" => {
                    let res = inner.edit(text_arg(args, "name")?, None);
                    if res.is_ok() {
                        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    }
                    res
                }
                "led.animations" => Ok(inner.animations_list()),
                "led.animation.save" => {
                    let anim_name = validate_anim_name(text_arg(args, "name")?)?.to_owned();
                    let saved = if args.get("frames").is_some() {
                        let frames = timeline_frames(args)?;
                        let looping = args.get("loop").and_then(Value::as_bool).unwrap_or(true);
                        SavedAnim::Timeline { frames, looping }
                    } else if let Some(look) = args
                        .get("look")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        pattern::parse(look, 255).map_err(|e| e.0.to_owned())?;
                        SavedAnim::Pattern(look.to_owned())
                    } else {
                        return Err("led.animation.save requires `look` or `frames`".into());
                    };
                    let mut next = inner.custom_anims.clone();
                    next.insert(anim_name.clone(), saved.clone());
                    store_animations_file(&inner.anims_path, &next, inner.brightness_pct)?;
                    inner.custom_anims = next;
                    inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    Ok(inner.animation_entry(&anim_name))
                }
                "led.animation.delete" => {
                    let anim_name = validate_anim_name(text_arg(args, "name")?)?.to_owned();
                    let mut next = inner.custom_anims.clone();
                    let removed = next.remove(&anim_name).is_some();
                    if removed {
                        store_animations_file(&inner.anims_path, &next, inner.brightness_pct)?;
                        inner.custom_anims = next;
                        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    }
                    // If it's a shipped state, also restore any legacy led-states.json override.
                    if SHIPPED.iter().any(|(n, _)| *n == anim_name) {
                        let _ = inner.edit(&anim_name, None);
                    }
                    Ok(json!({ "deleted": removed, "name": anim_name }))
                }
                "led.brightness.set" => {
                    let pct = args
                        .get("brightness")
                        .or_else(|| args.get("brightness_pct"))
                        .and_then(Value::as_u64)
                        .ok_or("`brightness` must be an integer 5..=100")?
                        .clamp(5, 100) as u8;
                    store_animations_file(&inner.anims_path, &inner.custom_anims, pct)?;
                    inner.brightness_pct = pct;
                    inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    Ok(json!({ "brightness_pct": pct }))
                }
                "led.queue" => {
                    inner.expire(now);
                    let mode = args
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("queue")
                        .to_ascii_lowercase();
                    let source = args
                        .get("source")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("the API")
                        .to_owned();
                    if mode == "clear" {
                        let a = inner.end(&source, Class::Api);
                        let q = inner.clear_queue_source(&source);
                        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                        return Ok(json!({
                            "ok": true,
                            "cleared": a || q,
                            "queue_len": inner.queue.len(),
                        }));
                    }
                    let anim = text_arg(args, "animation")
                        .or_else(|_| text_arg(args, "state"))?
                        .trim()
                        .to_owned();
                    if !inner.has_animation(&anim) {
                        return Err(format!("there is no LED animation `{anim}`"));
                    }
                    let priority = args
                        .get("priority")
                        .and_then(Value::as_u64)
                        .unwrap_or(50)
                        .clamp(0, 100) as u8;
                    let level = args
                        .get("brightness")
                        .or_else(|| args.get("level"))
                        .and_then(Value::as_f64)
                        .unwrap_or(100.0);
                    let duration_ms = args
                        .get("duration_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .clamp(0, 60_000);
                    if matches!(mode.as_str(), "queue" | "interrupt" | "once") {
                        let dur = if duration_ms > 0 {
                            Duration::from_millis(duration_ms)
                        } else {
                            Duration::from_millis(inner.animation_duration_ms(&anim))
                        };
                        inner.push_queue(
                            &source,
                            Class::Api,
                            priority,
                            &anim,
                            level,
                            dur,
                            mode == "interrupt",
                            mode == "once",
                        );
                        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                        inner.last_api_write = Some(now);
                        Ok(json!({
                            "ok": true,
                            "animation": anim,
                            "mode": mode,
                            "queue_len": inner.queue.len(),
                        }))
                    } else {
                        let until = hold(args, now);
                        let seq = inner.ask(
                            &source,
                            Class::Api,
                            priority,
                            &anim,
                            level,
                            None,
                            None,
                            None,
                            until,
                        );
                        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                        inner.last_api_write = Some(now);
                        Ok(inner.told(seq))
                    }
                }
                "led.status" => {
                    inner.expire(now);
                    Ok(inner.status())
                }
                "led.request" => {
                    let state = text_arg(args, "state")?;
                    if !inner.has_animation(state) {
                        return Err(format!("there is no LED state `{state}`"));
                    }
                    let level = args.get("level").and_then(Value::as_f64).unwrap_or(100.0);
                    let until = hold(args, now);
                    let seq = inner.ask(
                        "the API",
                        Class::Api,
                        50,
                        state,
                        level,
                        None,
                        None,
                        None,
                        until,
                    );
                    inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    Ok(inner.told(seq))
                }
                "led.release" => {
                    let released = inner.end("the API", Class::Api);
                    let q = inner.clear_queue_source("the API");
                    inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                    Ok(json!({ "released": released || q }))
                }
                "board.ring.set" => {
                    let Some((resource, ring_leds)) = inner.ring.clone() else {
                        return Err("this board has no light ring".into());
                    };
                    let until = hold(args, now);
                    if args.get("frames").is_some() {
                        let frames = timeline_frames(args)?;
                        let looping = args.get("loop").and_then(Value::as_bool).unwrap_or(true);
                        let frame_count = frames.len();
                        let count = frames.first().map_or(ring_leds, |f| f.pixels.len());
                        inner.ask(
                            "the API",
                            Class::Api,
                            80,
                            "custom",
                            100.0,
                            None,
                            None,
                            Some((frames, looping)),
                            until,
                        );
                        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                        inner.last_api_write = Some(now);
                        Ok(json!({
                            "ok": true,
                            "resource": resource,
                            "count": count,
                            "frames": frame_count,
                            "loop": looping,
                        }))
                    } else if let Some(look) = args
                        .get("look")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        pattern::parse(look, 255).map_err(|e| e.0.to_owned())?;
                        inner.ask(
                            "the API",
                            Class::Api,
                            80,
                            "custom",
                            100.0,
                            None,
                            Some(look.to_owned()),
                            None,
                            until,
                        );
                        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                        inner.last_api_write = Some(now);
                        Ok(json!({
                            "ok": true,
                            "resource": resource,
                            "count": ring_leds,
                            "look": look,
                        }))
                    } else {
                        let frame = pixels(args)?;
                        let count = frame.len();
                        inner.ask(
                            "the API",
                            Class::Api,
                            80,
                            "custom",
                            100.0,
                            Some(frame),
                            None,
                            None,
                            until,
                        );
                        inner.dirty_gen = inner.dirty_gen.wrapping_add(1);
                        inner.last_api_write = Some(now);
                        Ok(json!({ "ok": true, "resource": resource, "count": count }))
                    }
                }
                _ => Err(format!("unknown LED call `{name}`")),
            }
        };
        self.changed.notify_all();
        answer
    }

    /// Resolves the single winning animation (strict priority + FIFO queue, zero state mixing).
    ///
    /// Once graphs run, graphs drive vision animations directly via `Class::Graph` (`led.queue`);
    /// `Class::Board` provides only the calm `"idle"` OS fallback when no graph requests the ring.
    fn scene(
        &self,
        now: Instant,
        _running: bool,
        _seen: bool,
        fault: Option<&str>,
    ) -> (Draw, Option<(String, usize)>, Value) {
        let mut inner = self.lock();
        inner.expire(now);
        inner.ask(
            "the board",
            Class::Board,
            0,
            "idle",
            100.0,
            None,
            None,
            None,
            None,
        );
        match fault {
            Some(why) => {
                inner.ask(
                    why,
                    Class::Alert,
                    50,
                    "fault",
                    100.0,
                    None,
                    None,
                    None,
                    None,
                );
                inner
                    .asks
                    .retain(|a| a.class != Class::Alert || a.source == why);
            }
            None => inner.asks.retain(|a| a.class != Class::Alert),
        }
        let draw = inner.active_draw();
        (draw, inner.ring.clone(), inner.status())
    }
}

impl Inner {
    fn has_animation(&self, name: &str) -> bool {
        self.custom_anims.contains_key(name) || SHIPPED.iter().any(|(n, _)| *n == name)
    }

    fn animation_duration_ms(&self, name: &str) -> u64 {
        if let Some(anim) = self.custom_anims.get(name) {
            return anim.cycle_duration_ms();
        }
        DEFAULT_ONESHOT_MS
    }

    /// The pattern look of `state` (for shipped states and pattern custom animations).
    fn look(&self, state: &str) -> Result<String, String> {
        if let Some(SavedAnim::Pattern(look)) = self.custom_anims.get(state) {
            return Ok(look.clone());
        }
        let (_, plain) = SHIPPED
            .iter()
            .find(|(name, _)| *name == state)
            .ok_or_else(|| format!("there is no LED state `{state}`"))?;
        let kept = self.looks.merged()[state].as_str().map(str::to_owned);
        Ok(kept
            .filter(|text| pattern::parse(text, 255).is_ok())
            .unwrap_or_else(|| (*plain).to_owned()))
    }

    fn draw_for_name(&self, name: &str, level: u8) -> Draw {
        let global_pct = self.brightness_pct;
        if let Some(anim) = self.custom_anims.get(name) {
            return match anim {
                SavedAnim::Pattern(text) => Draw::Look {
                    state: name.to_owned(),
                    text: text.clone(),
                    level,
                    global_pct,
                },
                SavedAnim::Timeline { frames, looping } => Draw::Timeline {
                    state: name.to_owned(),
                    frames: frames.clone(),
                    looping: *looping,
                    level,
                    global_pct,
                },
            };
        }
        Draw::Look {
            text: self.look(name).unwrap_or_else(|_| "off".into()),
            state: name.to_owned(),
            level,
            global_pct,
        }
    }

    fn active_draw(&self) -> Draw {
        let global_pct = self.brightness_pct;
        if let Some(q) = self.winning_queue_head() {
            return self.draw_for_name(&q.animation, q.level);
        }
        let top = self.top();
        if let Some((frames, looping)) = &top.timeline {
            Draw::Timeline {
                state: top.state.clone(),
                frames: frames.clone(),
                looping: *looping,
                level: top.level,
                global_pct,
            }
        } else if let Some(text) = &top.custom_look {
            Draw::Look {
                state: top.state.clone(),
                text: text.clone(),
                level: top.level,
                global_pct,
            }
        } else if let Some(frame) = &top.frame {
            Draw::Frame {
                pixels: frame.clone(),
                global_pct,
            }
        } else {
            self.draw_for_name(&top.state, top.level)
        }
    }

    fn winning_queue_head(&self) -> Option<&QueuedItem> {
        let head = self.queue.front()?;
        let top = self.top();
        // Queue head plays unless a strictly higher-class Ask (e.g. illuminate, alert, or API override) outranks it.
        if top.rank().0 > head.class {
            return None;
        }
        Some(head)
    }

    fn states(&self) -> Value {
        SHIPPED
            .iter()
            .map(|(name, plain)| {
                let look = self.look(name).unwrap_or_else(|_| (*plain).to_owned());
                json!({
                    "name": name,
                    "look": look,
                    "shipped": plain,
                    "default": !self.custom_anims.contains_key(*name) && look == *plain,
                })
            })
            .collect()
    }

    fn animation_entry(&self, name: &str) -> Value {
        let shipped_look = SHIPPED.iter().find(|(n, _)| *n == name).map(|(_, l)| *l);
        if let Some(custom) = self.custom_anims.get(name) {
            let mut obj = match custom.to_json() {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            obj.insert("name".into(), json!(name));
            obj.insert("builtin".into(), json!(shipped_look.is_some()));
            obj.insert("default".into(), json!(false));
            if let Some(s) = shipped_look {
                obj.insert("shipped".into(), json!(s));
            }
            return Value::Object(obj);
        }
        let look = self.look(name).unwrap_or_else(|_| "off".into());
        json!({
            "name": name,
            "kind": "pattern",
            "look": look,
            "shipped": shipped_look,
            "builtin": shipped_look.is_some(),
            "default": shipped_look.is_some_and(|s| s == look),
        })
    }

    fn animations_list(&self) -> Value {
        let mut out = Vec::new();
        for (name, _) in SHIPPED {
            out.push(self.animation_entry(name));
        }
        for name in self.custom_anims.keys() {
            if !SHIPPED.iter().any(|(n, _)| *n == name.as_str()) {
                out.push(self.animation_entry(name));
            }
        }
        json!({
            "brightness_pct": self.brightness_pct,
            "animations": out,
        })
    }

    /// Keeps `look` for `name`, or, with none, gives the shipped one back. Any look Lemnos can draw is taken.
    fn edit(&mut self, name: &str, look: Option<&str>) -> Result<Value, String> {
        let _ = SHIPPED
            .iter()
            .find(|(n, _)| *n == name)
            .ok_or_else(|| format!("there is no LED state `{name}`"))?;
        if let Some(text) = look {
            pattern::parse(text, 255).map_err(|e| e.0.to_owned())?;
        }
        // Clear any custom timeline/pattern override of the same name when editing via led.state.set/restore.
        if self.custom_anims.remove(name).is_some() {
            let _ =
                store_animations_file(&self.anims_path, &self.custom_anims, self.brightness_pct);
        }
        let mut looks = self.looks.clone();
        looks.choose(&Map::from_iter([(name.to_owned(), json!(look))]));
        settings_store::store(&self.path, &looks)
            .map_err(|e| format!("cannot keep the look in {}: {e}", self.path.display()))?;
        self.looks = looks;
        let states = self.states();
        Ok(states
            .as_array()
            .and_then(|all| all.iter().find(|s| s["name"] == name))
            .cloned()
            .unwrap_or_default())
    }

    /// Puts an ask in, in place of the source's last in that class. One that changes nothing keeps its place.
    #[allow(clippy::too_many_arguments)]
    fn ask(
        &mut self,
        source: &str,
        class: Class,
        priority: u8,
        state: &str,
        level: f64,
        frame: Option<Vec<[u8; 4]>>,
        custom_look: Option<String>,
        timeline: Option<(Vec<Keyframe>, bool)>,
        until: Option<Instant>,
    ) -> u64 {
        let level = level.clamp(0.0, 100.0) as u8;
        if let Some(ask) = self
            .asks
            .iter_mut()
            .find(|a| a.source == source && a.class == class)
        {
            if ask.state != state || ask.priority != priority {
                self.seq += 1;
                ask.seq = self.seq;
                state.clone_into(&mut ask.state);
                ask.priority = priority;
            }
            (
                ask.level,
                ask.frame,
                ask.custom_look,
                ask.timeline,
                ask.until,
            ) = (level, frame, custom_look, timeline, until);
            ask.active_hold = false;
            ask.after_hold = None;
            return ask.seq;
        }
        self.seq += 1;
        self.asks.push(Ask {
            source: source.to_owned(),
            class,
            priority,
            state: state.to_owned(),
            level,
            frame,
            custom_look,
            timeline,
            until,
            active_hold: false,
            after_hold: None,
            seq: self.seq,
        });
        self.seq
    }

    #[allow(clippy::too_many_arguments)]
    fn push_queue(
        &mut self,
        source: &str,
        class: Class,
        priority: u8,
        animation: &str,
        level: f64,
        duration: Duration,
        interrupt: bool,
        once_only_if_empty: bool,
    ) {
        if once_only_if_empty
            && self
                .queue
                .iter()
                .any(|q| q.source == source && q.animation == animation)
        {
            return;
        }
        self.seq += 1;
        let item = QueuedItem {
            source: source.to_owned(),
            class,
            priority,
            animation: animation.to_owned(),
            level: level.clamp(0.0, 100.0) as u8,
            duration: duration.max(Duration::from_millis(80)),
            started_at: None,
            seq: self.seq,
        };
        if interrupt {
            // Pause any currently-running front item cleanly behind the interrupt.
            if let Some(front) = self.queue.front_mut() {
                front.started_at = None;
            }
            self.queue.push_front(item);
        } else {
            self.queue.push_back(item);
        }
        while self.queue.len() > MAX_QUEUE_LEN {
            self.queue.pop_back();
        }
    }

    fn end(&mut self, source: &str, class: Class) -> bool {
        let had = self.asks.len();
        self.asks.retain(|a| a.source != source || a.class != class);
        self.asks.len() != had
    }

    fn clear_queue_source(&mut self, source: &str) -> bool {
        let had = self.queue.len();
        self.queue.retain(|q| q.source != source);
        self.queue.len() != had
    }

    fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let mut i = 0;
        while i < self.asks.len() {
            if self.asks[i].until.is_some_and(|at| at <= now) {
                changed = true;
                if let Some((next_state, next_prio, next_level, next_ttl_ms)) =
                    self.asks[i].after_hold.take()
                {
                    self.seq += 1;
                    let seq = self.seq;
                    let ask = &mut self.asks[i];
                    ask.seq = seq;
                    ask.state = next_state;
                    ask.priority = next_prio;
                    ask.level = next_level;
                    ask.frame = None;
                    ask.custom_look = None;
                    ask.timeline = None;
                    ask.active_hold = false;
                    ask.until = (next_ttl_ms > 0).then(|| now + Duration::from_millis(next_ttl_ms));
                    i += 1;
                } else {
                    self.asks.remove(i);
                }
            } else {
                i += 1;
            }
        }
        while let Some(front) = self.queue.front_mut() {
            match front.started_at {
                Some(began) if now.saturating_duration_since(began) >= front.duration => {
                    self.queue.pop_front();
                    changed = true;
                }
                None => {
                    front.started_at = Some(now);
                    changed = true;
                    break;
                }
                Some(_) => break,
            }
        }
        changed
    }

    /// The ask that shows when no queue item outranks it. The board's own never ends, so there is one.
    fn top(&self) -> &Ask {
        self.asks
            .iter()
            .max_by_key(|a| a.rank())
            .expect("the board's own ask never ends")
    }

    /// What an asker is told: whether it shows, and if not, what covers it.
    fn told(&self, seq: u64) -> Value {
        let top = self.top();
        if top.seq != seq {
            return json!({
                "showing": false,
                "because": format!("covered by {} ({})", top.source, top.rank().0.name()),
            });
        }
        match self.covered() {
            Some(why) => json!({ "showing": false, "because": why }),
            None => json!({ "showing": true, "because": null }),
        }
    }

    /// Why the ring does not show our top ask, if it does not.
    fn covered(&self) -> Option<String> {
        if self.ring.is_none() {
            return Some("this board has no light ring".into());
        }
        if let Some(why) = &self.refused {
            return Some(why.clone());
        }
        match self.over.layer.as_deref() {
            Some("state") => return Some("Lemnos shows the board's update over it".into()),
            Some("lamp") => return Some("Lemnos runs the lamp test over it".into()),
            Some("locate") => return Some("the board is being located".into()),
            _ => {}
        }
        match self.over.ceiling.as_deref() {
            Some("0") => Some(format!(
                "the ring is held dark by {}",
                self.over.holder.as_deref().unwrap_or("another caller")
            )),
            _ => None,
        }
    }

    fn status(&self) -> Value {
        let top = self.top();
        let active_q = self.winning_queue_head();
        let (active_state, active_source, active_class) = match active_q {
            Some(q) => (q.animation.as_str(), q.source.as_str(), q.rank().0.name()),
            None => (top.state.as_str(), top.source.as_str(), top.rank().0.name()),
        };
        let mut waiting: Vec<&Ask> = self
            .asks
            .iter()
            .filter(|a| active_q.is_some() || a.seq != top.seq)
            .collect();
        waiting.sort_by_key(|a| std::cmp::Reverse(a.rank()));
        let queued: Vec<Value> = self
            .queue
            .iter()
            .map(|q| {
                json!({
                    "animation": q.animation,
                    "source": q.source,
                    "class": q.class.name(),
                    "priority": q.priority,
                    "duration_ms": q.duration.as_millis() as u64,
                })
            })
            .collect();
        json!({
            "state": active_state,
            "source": active_source,
            "class": active_class,
            "covered": self.covered(),
            "waiting": waiting
                .iter()
                .map(|a| json!({
                    "state": a.state,
                    "source": a.source,
                    "class": a.rank().0.name(),
                    "priority": a.priority,
                }))
                .collect::<Vec<_>>(),
            "queue": queued,
            "brightness_pct": self.brightness_pct,
            "leds": self.ring.as_ref().map_or(0, |(_, leds)| *leds),
            "ceiling": self.over.ceiling.as_deref().and_then(|c| c.parse::<u8>().ok()),
            "pixels": if self.current_pixels.is_empty() { Value::Null } else { json!(self.current_pixels) },
            "animating": self.animating,
        })
    }
}

fn text_arg<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    args.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{name}` is a string"))
}

/// When an ask of the API ends: `hold_s` from now, 0 for never.
fn hold(args: &Value, now: Instant) -> Option<Instant> {
    match args.get("hold_s").and_then(Value::as_u64).unwrap_or(HOLD_S) {
        0 => None,
        s => Some(now + Duration::from_secs(s.min(86_400))),
    }
}

/// `board.ring.set`'s pixels: 1 to 256 of [r, g, b, w].
pub(crate) fn pixels(args: &Value) -> Result<Vec<[u8; 4]>, String> {
    parse_pixel_array(
        args.get("pixels")
            .ok_or("board.ring.set requires `pixels`, `frames`, or `look`")?,
    )
}

fn parse_pixel_array(val: &Value) -> Result<Vec<[u8; 4]>, String> {
    let all = val
        .as_array()
        .ok_or("pixels must be an array of [r, g, b, w] entries")?;
    if all.is_empty() || all.len() > 256 {
        return Err("pixels must contain between 1 and 256 RGBW entries".into());
    }
    all.iter()
        .map(|p| {
            serde_json::from_value(p.clone())
                .map_err(|_| "each pixel is [r,g,b,w], 0 to 255".into())
        })
        .collect()
}

/// `board.ring.set` / `led.animation.save`'s `frames`: 1 to 120 keyframes played natively on-device.
fn timeline_frames(args: &Value) -> Result<Vec<Keyframe>, String> {
    let raw = args
        .get("frames")
        .and_then(Value::as_array)
        .ok_or("`frames` must be a non-empty array")?;
    if raw.is_empty() || raw.len() > MAX_TIMELINE_FRAMES {
        return Err(format!(
            "frames must contain between 1 and {MAX_TIMELINE_FRAMES} keyframes"
        ));
    }
    raw.iter()
        .map(|item| {
            let pixels = parse_pixel_array(
                item.get("pixels")
                    .ok_or("each keyframe requires a `pixels` array")?,
            )?;
            let duration_ms = item
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(200)
                .clamp(16, 60_000) as u32;
            let easing = match item
                .get("easing")
                .and_then(Value::as_str)
                .unwrap_or("linear")
                .to_ascii_lowercase()
                .as_str()
            {
                "cut" | "step" | "hold" => Easing::Cut,
                "ease" | "smooth" | "smoothstep" => Easing::Ease,
                _ => Easing::Linear,
            };
            Ok(Keyframe {
                pixels,
                duration_ms,
                easing,
            })
        })
        .collect()
}

fn scale_pixels(frame: &mut [[u8; 4]], pct: u8) {
    if pct >= 100 {
        return;
    }
    let scale = u16::from(pct);
    for px in frame {
        for c in px.iter_mut() {
            *c = ((u16::from(*c) * scale + 50) / 100) as u8;
        }
    }
}

fn eval_timeline(frames: &[Keyframe], looping: bool, elapsed_ms: u64, leds: usize) -> Vec<[u8; 4]> {
    if frames.is_empty() {
        return vec![[0; 4]; leds];
    }
    if frames.len() == 1 {
        let mut out = frames[0].pixels.clone();
        out.resize(leds, [0; 4]);
        return out;
    }
    let total_ms: u64 = frames
        .iter()
        .map(|f| u64::from(f.duration_ms.max(16)))
        .sum::<u64>()
        .max(1);
    if !looping && elapsed_ms >= total_ms {
        let mut out = frames.last().expect("non-empty").pixels.clone();
        out.resize(leds, [0; 4]);
        return out;
    }
    let pos_ms = if looping {
        elapsed_ms % total_ms
    } else {
        elapsed_ms
    };
    let mut acc = 0u64;
    let mut idx = frames.len() - 1;
    for (i, f) in frames.iter().enumerate() {
        let dur = u64::from(f.duration_ms.max(16));
        if pos_ms < acc + dur {
            idx = i;
            break;
        }
        acc += dur;
    }
    let cur = &frames[idx];
    let next_idx = if idx + 1 < frames.len() {
        idx + 1
    } else if looping {
        0
    } else {
        idx
    };
    let nxt = &frames[next_idx];
    let dur = u64::from(cur.duration_ms.max(16));
    let raw_t = ((pos_ms.saturating_sub(acc)) as f32 / dur as f32).clamp(0.0, 1.0);
    let t = match cur.easing {
        Easing::Cut => 0.0,
        Easing::Linear => raw_t,
        Easing::Ease => raw_t * raw_t * (3.0 - 2.0 * raw_t),
    };
    let mut out = Vec::with_capacity(leds);
    for i in 0..leds {
        let a = cur.pixels.get(i).copied().unwrap_or([0; 4]);
        let b = nxt.pixels.get(i).copied().unwrap_or([0; 4]);
        if t <= 0.0 || a == b {
            out.push(a);
        } else {
            out.push([
                (a[0] as f32 + (b[0] as f32 - a[0] as f32) * t)
                    .round()
                    .clamp(0.0, 255.0) as u8,
                (a[1] as f32 + (b[1] as f32 - a[1] as f32) * t)
                    .round()
                    .clamp(0.0, 255.0) as u8,
                (a[2] as f32 + (b[2] as f32 - a[2] as f32) * t)
                    .round()
                    .clamp(0.0, 255.0) as u8,
                (a[3] as f32 + (b[3] as f32 - a[3] as f32) * t)
                    .round()
                    .clamp(0.0, 255.0) as u8,
            ]);
        }
    }
    out
}

/// A look being drawn: its time and, for a breath, where it is in it.
struct Player {
    draw: Draw,
    pattern: Pattern,
    began: Instant,
    last: Instant,
    phase: u32,
}

impl Player {
    fn new(draw: Draw, now: Instant) -> Self {
        let text = match &draw {
            Draw::Look { text, .. } => text.as_str(),
            Draw::Frame { .. } | Draw::Timeline { .. } => "off",
        };
        let mut pattern = pattern::parse(text, 255)
            .unwrap_or_else(|_| pattern::parse("off", 255).expect("Lemnos draws `off`"));
        if let Draw::Look {
            state,
            level,
            global_pct,
            ..
        } = &draw
        {
            let eff_scale = if state == "illuminate" {
                u32::from(*level)
            } else {
                (u32::from(*level) * u32::from(*global_pct) + 50) / 100
            };
            pattern.brightness = ((u32::from(pattern.brightness) * eff_scale) / 100).min(255) as u8;
        }
        Self {
            draw,
            pattern,
            began: now,
            last: now,
            phase: 0,
        }
    }

    fn is_moving(&self, leds: usize) -> bool {
        match &self.draw {
            Draw::Frame { .. } => false,
            Draw::Timeline { frames, .. } => frames.len() > 1,
            Draw::Look { .. } => pattern::next_change(&self.pattern, leds.max(1), 0).is_some(),
        }
    }

    fn frame(&mut self, now: Instant, leds: usize) -> Vec<[u8; 4]> {
        match &self.draw {
            Draw::Frame { pixels, global_pct } => {
                let mut frame = pixels.clone();
                frame.resize(leds, [0; 4]);
                scale_pixels(&mut frame, *global_pct);
                return frame;
            }
            Draw::Timeline {
                frames,
                looping,
                level,
                global_pct,
                ..
            } => {
                let elapsed = now.duration_since(self.began).as_millis() as u64;
                let mut frame = eval_timeline(frames, *looping, elapsed, leds);
                let pct = ((u16::from(*level) * u16::from(*global_pct) + 50) / 100) as u8;
                scale_pixels(&mut frame, pct);
                return frame;
            }
            Draw::Look { .. } => {}
        }
        if let Some(breath) = self.pattern.breath() {
            let dt = now.duration_since(self.last).as_nanos() as u64;
            self.phase = pattern::advance(self.phase, dt, breath.period_at(None));
        }
        self.last = now;
        let mut bytes = vec![0; leds * 4];
        let elapsed = now.duration_since(self.began).as_millis() as u64;
        pattern::draw(&self.pattern, leds, None, elapsed, self.phase, &mut bytes);
        bytes.as_chunks::<4>().0.to_vec()
    }
}

/// The fault that shows, if one a user must act on has lasted: a pipeline that cannot run or gives nothing, or
/// daedalusd gone.
fn fault_shown(faults: &[Value]) -> Option<String> {
    faults.iter().find_map(|f| {
        let name = f["name"].as_str()?;
        let acts = name == "daedalusd" || name.starts_with("pipeline ");
        (acts && f["seconds"].as_u64()? >= FAULT_AFTER_S).then(|| name.to_owned())
    })
}

/// The manager's thread: draws until `shutdown`, on an Orion connection of its own, so the ring's layer is its alone
/// and a busy call elsewhere never stills a look. `sight` gives whether a pipeline runs and how many milliseconds
/// ago one last saw a target (retained for compatibility; vision graphs now drive LEDs directly via `led.queue`);
/// `publish` sends the status when it changes.
pub(crate) fn run(
    leds: &Leds,
    addr: &Address,
    sight: impl Fn() -> (bool, Option<u64>),
    publish: impl Fn(Value),
    shutdown: &AtomicBool,
) {
    let mut status = Value::Null;
    let mut orion: Option<Orion> = None;
    let mut player: Option<Player> = None;
    // The frame the ring shows, where, and when it was sent.
    let mut sent: Option<(String, Vec<[u8; 4]>, Instant)> = None;
    let mut over_at: Option<Instant> = None;
    let mut retry_at = Instant::now();

    while !shutdown.load(Ordering::Relaxed) {
        let now = Instant::now();
        let (seen_gen, recently_written) = {
            let g = leds.lock();
            (
                g.dirty_gen,
                g.last_api_write
                    .is_some_and(|at| now.saturating_duration_since(at) < STREAM_QUIET_OVER),
            )
        };
        let (running, seen) = sight();
        let seen = seen.is_some_and(|ms| ms < 300);
        let fault = fault_shown(&crate::faults::in_force());
        let (draw, ring, says) = leds.scene(now, running, seen, fault.as_deref());
        // Publish status topic when state/meta changes (do not flood the `led` topic on every animation tick;
        // live per-frame RGBW pixels stream on `board_fast` at 25-60 Hz).
        let status_meta = {
            let mut m = says.clone();
            if let Some(o) = m.as_object_mut() {
                o.remove("pixels");
            }
            m
        };
        if status_meta != status {
            publish(says);
            status = status_meta;
        }

        let lost = orion.as_ref().is_some_and(|o| drain_orion(o, 64).is_err());
        if lost || ring.is_none() {
            orion = None;
            sent = None;
            over_at = None;
        }
        let mut ring_count = 16usize;
        if let Some((resource, count)) = ring
            && now >= retry_at
        {
            ring_count = count;
            if orion.is_none() {
                let opts = Options {
                    patience: Patience::Within(Duration::from_secs(3)),
                    ..Options::default()
                };
                match Orion::connect_with(addr, "helios-api-leds", opts) {
                    Ok(made) => orion = Some(made),
                    Err(_) => retry_at = now + Duration::from_secs(2),
                }
            }
            if let Some(orion) = &orion {
                if player.as_ref().is_none_or(|p| p.draw != draw) {
                    player = Some(Player::new(draw, now));
                }
                let is_anim = player.as_ref().is_some_and(|p| p.is_moving(count));
                let frame = player
                    .as_mut()
                    .map(|p| p.frame(now, count))
                    .unwrap_or_default();
                let stale = sent.as_ref().is_none_or(|(on, was, at)| {
                    *on != resource || *was != frame || now.duration_since(*at) >= KEEP_ALIVE
                });
                if stale {
                    let refused = send_ring_pixels(orion, &resource, &frame).err();
                    if refused.is_some() {
                        retry_at = now + Duration::from_secs(2);
                        sent = None;
                    } else {
                        sent = Some((resource.clone(), frame.clone(), now));
                    }
                    let mut inner = leds.lock();
                    inner.refused = refused;
                    inner.animating = is_anim;
                    if inner.refused.is_none() {
                        inner.current_pixels = frame;
                    }
                } else {
                    leds.lock().animating = is_anim;
                }
                if !recently_written && over_at.is_none_or(|at| now.duration_since(at) >= OVER_TICK)
                {
                    over_at = Some(now);
                    let read = |what| {
                        call_lemnos_method(
                            orion,
                            &resource,
                            "indicator/1",
                            what,
                            &[],
                            Duration::from_millis(400),
                        )
                        .ok()
                        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
                    };
                    let over = Over {
                        layer: read("layer"),
                        ceiling: read("ceiling"),
                        holder: read("ceiling_holder"),
                    };
                    leds.lock().over = over;
                }
            }
        }

        let moving = player.as_ref().is_some_and(|p| p.is_moving(ring_count));
        let wait = if moving { MOVING } else { STILL };
        let spent = now.elapsed();
        let guard = leds.lock();
        if guard.dirty_gen != seen_gen {
            continue;
        }
        drop(
            leds.changed
                .wait_timeout(
                    guard,
                    wait.saturating_sub(spent).max(Duration::from_millis(5)),
                )
                .map(|(guard, _)| guard)
                .unwrap_or_else(|e| e.into_inner().0),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leds(tag: &str) -> Arc<Leds> {
        let dir = std::env::temp_dir().join(format!("helios-led-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let leds = Leds::new(&dir.join("settings.json"));
        leds.set_ring(Some(("lemnos.lights".into(), 16)));
        leds
    }

    fn state(leds: &Leds) -> String {
        leds.lock().top().state.clone()
    }

    #[test]
    fn graphs_drive_vision_states_with_strict_priority_and_zero_mixing() {
        let leds = leds("graph-prio");
        let now = Instant::now();
        // Without any graph requests, board falls back cleanly to calm `idle`.
        let (draw, ring, status) = leds.scene(now, false, false, None);
        assert!(matches!(draw, Draw::Look { state, .. } if state == "idle"));
        assert_eq!(status["state"], "idle");
        assert_eq!(ring, Some(("lemnos.lights".into(), 16)));

        // Lower-priority mapping graph requests `mapping` (prio 30).
        leds.enqueue_graph_command(
            "mapping-3d-live",
            &json!({ "animation": "mapping", "mode": "replace", "priority": 30, "ttl_ms": 5000 }),
        );
        let (_, _, st) = leds.scene(now, true, false, None);
        assert_eq!(st["state"], "mapping");
        assert_eq!(st["source"], "mapping-3d-live");

        // Higher-priority apriltag graph requests `target` (prio 60) -> strictly wins, zero mixing!
        leds.enqueue_graph_command(
            "apriltag-live",
            &json!({ "animation": "target", "mode": "replace", "priority": 60, "ttl_ms": 5000 }),
        );
        let (_, _, st) = leds.scene(now, true, true, None);
        assert_eq!(st["state"], "target");
        assert_eq!(st["source"], "apriltag-live");

        // When apriltag-live stops, ring falls cleanly back to `mapping`, then `idle`.
        leds.release_graph_source("apriltag-live");
        let (_, _, st) = leds.scene(now, true, false, None);
        assert_eq!(st["state"], "mapping");
        leds.release_graph_source("mapping-3d-live");
        let (_, _, st) = leds.scene(now, false, false, None);
        assert_eq!(st["state"], "idle");
    }

    #[test]
    fn fifo_queue_and_named_custom_animations_roundtrip() {
        let leds = leds("queue-custom");
        let now = Instant::now();
        // Save a custom keyframe animation by name from LED Studio.
        let saved = leds
            .call(
                "led.animation.save",
                &json!({
                    "name": "score_flash",
                    "loop": false,
                    "frames": [
                        { "duration_ms": 150, "easing": "linear", "pixels": [[0, 20, 0, 0]] },
                        { "duration_ms": 150, "easing": "cut", "pixels": [[0, 40, 0, 0]] },
                    ]
                }),
            )
            .unwrap();
        assert_eq!(saved["name"], "score_flash");
        assert_eq!(saved["kind"], "timeline");
        assert_eq!(saved["builtin"], false);

        // Reload from disk and verify persistence.
        let path = leds.lock().path.clone();
        let reloaded = Leds::new(&path.with_file_name("settings.json"));
        reloaded.set_ring(Some(("lemnos.lights".into(), 16)));
        assert!(reloaded.lock().has_animation("score_flash"));

        // Queue two animations in order from a graph with rising-edge dedup.
        reloaded.enqueue_graph_command(
            "apriltag-live",
            &json!({ "animation": "score_flash", "mode": "queue", "duration_ms": 300, "edge": 1 }),
        );
        // Same edge repeated at 120 Hz must NOT duplicate in queue.
        reloaded.enqueue_graph_command(
            "apriltag-live",
            &json!({ "animation": "score_flash", "mode": "queue", "duration_ms": 300, "edge": 1 }),
        );
        reloaded.enqueue_graph_command(
            "apriltag-live",
            &json!({ "animation": "prometheus", "mode": "queue", "duration_ms": 300, "edge": 2 }),
        );
        let (_, _, s0) = reloaded.scene(now, true, false, None);
        assert_eq!(s0["state"], "score_flash");
        assert_eq!(s0["queue"].as_array().unwrap().len(), 2);

        // After 350 ms, pops to `prometheus`.
        let (_, _, s1) = reloaded.scene(now + Duration::from_millis(350), true, false, None);
        assert_eq!(s1["state"], "prometheus");
        assert_eq!(s1["queue"].as_array().unwrap().len(), 1);

        // After another 350 ms, queue is empty -> back to `idle`.
        let (_, _, s2) = reloaded.scene(now + Duration::from_millis(700), true, false, None);
        assert_eq!(s2["state"], "idle");
        assert!(s2["queue"].as_array().unwrap().is_empty());

        // Delete custom animation cleanly.
        assert_eq!(
            reloaded
                .call("led.animation.delete", &json!({ "name": "score_flash" }))
                .unwrap()["deleted"],
            true
        );
    }

    #[test]
    fn a_fault_shows_over_the_board_and_goes_when_it_ends() {
        let leds = leds("fault");
        let now = Instant::now();
        leds.enqueue_graph_command(
            "apriltag-live",
            &json!({ "animation": "target", "mode": "replace", "priority": 60, "ttl_ms": 5000 }),
        );
        leds.scene(now, true, true, Some("pipeline apriltag-live"));
        assert_eq!(state(&leds), "fault");
        let (_, _, status) = leds.scene(now, true, true, Some("daedalusd"));
        assert_eq!(status["source"], "daedalusd");
        leds.scene(now, true, true, None);
        assert_eq!(state(&leds), "target");
        let of = |name: &str, seconds: u64| json!({ "name": name, "seconds": seconds });
        assert_eq!(fault_shown(&[of("orion", 90), of("pipeline a", 1)]), None);
        assert_eq!(
            fault_shown(&[of("orion", 90), of("pipeline a", 3)]),
            Some("pipeline a".into())
        );
    }

    #[test]
    fn two_ask_and_the_one_covered_is_told_and_gets_the_ring_back() {
        let leds = leds("two");
        let mut inner = leds.lock();
        let a = inner.ask(
            "graph a",
            Class::Graph,
            50,
            "looking",
            100.0,
            None,
            None,
            None,
            None,
        );
        assert_eq!(inner.told(a)["showing"], true);
        let b = inner.ask(
            "graph b",
            Class::Graph,
            50,
            "target",
            100.0,
            None,
            None,
            None,
            None,
        );
        assert_eq!(inner.told(b)["showing"], true);
        assert_eq!(inner.told(a)["because"], "covered by graph b (graph)");
        // Asking for the same again is no newer.
        inner.ask(
            "graph a",
            Class::Graph,
            50,
            "looking",
            100.0,
            None,
            None,
            None,
            None,
        );
        assert_eq!(inner.top().source, "graph b");
        assert!(inner.end("graph b", Class::Graph));
        assert_eq!(inner.told(a)["showing"], true);
    }

    #[test]
    fn a_light_a_pipeline_detects_by_stays_through_a_fault() {
        let leds = leds("light");
        leds.lock().ask(
            "graph a",
            Class::Graph,
            50,
            "illuminate",
            50.0,
            None,
            None,
            None,
            None,
        );
        let (draw, _, status) = leds.scene(Instant::now(), true, false, Some("daedalusd"));
        assert!(matches!(draw, Draw::Look { state, level: 50, .. } if state == "illuminate"));
        assert_eq!(status["waiting"][0]["state"], "fault");
        let mut player = Player::new(
            Draw::Look {
                state: "illuminate".into(),
                text: "solid #ffffff brightness=255".into(),
                level: 50,
                global_pct: 100,
            },
            Instant::now(),
        );
        let frame = player.frame(Instant::now(), 16);
        assert!(
            frame.iter().all(|p| (126..=128).contains(&p[0])),
            "{frame:?}"
        );
    }

    #[test]
    fn an_api_ask_ends_by_itself_or_on_release() {
        let leds = leds("api");
        let now = Instant::now();
        let told = leds
            .call("led.request", &json!({ "state": "off", "hold_s": 5 }))
            .unwrap();
        assert_eq!(told["showing"], true);
        leds.scene(now + Duration::from_secs(4), true, true, Some("daedalusd"));
        assert_eq!(state(&leds), "off");
        leds.scene(now + Duration::from_secs(6), false, false, None);
        assert_eq!(state(&leds), "idle");

        let dots = json!({ "pixels": [[1, 2, 3, 4]], "hold_s": 0 });
        let set = leds.call("board.ring.set", &dots).unwrap();
        assert_eq!(set["count"], 1);
        let (draw, _, _) = leds.scene(now + Duration::from_secs(90_000), false, false, None);
        let frame = Player::new(draw, now).frame(now, 3);
        assert_eq!(frame, [[1, 2, 3, 4], [0; 4], [0; 4]]);
        assert_eq!(
            leds.call("led.release", &json!({})).unwrap()["released"],
            true
        );
        assert_eq!(
            leds.call("led.release", &json!({})).unwrap()["released"],
            false
        );

        for bad in [
            json!([]),
            json!([[1, 2, 3]]),
            json!([[1, 2, 3, 256]]),
            json!(7),
        ] {
            assert!(
                leds.call("board.ring.set", &json!({ "pixels": bad }))
                    .is_err()
            );
        }
        assert!(
            leds.call("led.request", &json!({ "state": "party" }))
                .is_err()
        );
    }

    #[test]
    fn an_asker_is_told_what_lemnos_shows_over_it() {
        let leds = leds("over");
        let ask = || {
            leds.call("led.request", &json!({ "state": "target" }))
                .unwrap()
        };
        leds.lock().over.layer = Some("locate".into());
        assert_eq!(ask()["because"], "the board is being located");
        leds.lock().over = Over {
            layer: Some("app".into()),
            ceiling: Some("0".into()),
            holder: Some("caller 7".into()),
        };
        assert_eq!(ask()["because"], "the ring is held dark by caller 7");
        leds.lock().over.ceiling = Some("none".into());
        assert_eq!(ask()["showing"], true);
        leds.set_ring(None);
        assert_eq!(ask()["because"], "this board has no light ring");
    }

    #[test]
    fn a_look_is_edited_kept_and_restored() {
        let leds = leds("edit");
        let dark = json!({ "name": "fault", "look": "solid #ff0000 brightness=0" });
        assert_eq!(leds.call("led.state.set", &dark).unwrap()["default"], false);
        let path = leds.lock().path.clone();
        let again = Leds::new(&path.with_file_name("settings.json"));
        assert_eq!(
            again.lock().look("fault").unwrap(),
            "solid #ff0000 brightness=0"
        );
        let back = again
            .call("led.state.restore", &json!({ "name": "fault" }))
            .unwrap();
        assert_eq!(back["default"], true);
        for (name, look) in [("fault", "sparkle #fff"), ("party", "off")] {
            let args = json!({ "name": name, "look": look });
            assert!(leds.call("led.state.set", &args).is_err());
        }
        assert_eq!(
            leds.call("led.states", &json!({}))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            SHIPPED.len()
        );
    }

    #[test]
    fn every_shipped_look_parses_and_stays_comfortably_dim() {
        let now = Instant::now();
        for (name, text) in SHIPPED {
            let parsed = pattern::parse(text, 255)
                .unwrap_or_else(|e| panic!("shipped `{name}` failed parse: {}", e.0));
            if name != "illuminate" && name != "off" {
                assert!(
                    parsed.brightness <= 20,
                    "shipped `{name}` too bright: {}",
                    parsed.brightness
                );
            }
            let draw = Draw::Look {
                state: name.into(),
                text: text.into(),
                level: 100,
                global_pct: 100,
            };
            let mut player = Player::new(draw, now);
            let f0 = player.frame(now, 16);
            let f_late = player.frame(now + Duration::from_millis(500), 16);
            assert_eq!(f0.len(), 16);
            if name == "target" {
                // Pure emerald green, zero red, tiny/zero blue (no blue/green muddiness!).
                assert!(f_late.iter().all(|p| p[0] == 0 && p[1] >= 12 && p[2] <= 2));
            }
            if name == "off" {
                assert!(f0.iter().all(|p| *p == [0; 4]));
            }
        }
    }

    #[test]
    fn ring_set_supports_on_device_timeline_and_look_animations() {
        let leds = leds("timeline");
        let now = Instant::now();
        let set = leds
            .call(
                "board.ring.set",
                &json!({
                    "hold_s": 0,
                    "loop": true,
                    "frames": [
                        { "duration_ms": 200, "easing": "linear", "pixels": [[0, 0, 0, 0], [100, 0, 0, 0]] },
                        { "duration_ms": 200, "easing": "cut", "pixels": [[200, 100, 0, 0], [0, 200, 0, 0]] },
                    ]
                }),
            )
            .unwrap();
        assert_eq!(set["ok"], true);
        assert_eq!(set["frames"], 2);
        assert_eq!(set["loop"], true);

        let (draw, _, _) = leds.scene(now, false, false, None);
        let mut player = Player::new(draw, now);
        assert!(player.is_moving(2));
        let f0 = player.frame(now, 2);
        assert_eq!(f0, vec![[0, 0, 0, 0], [100, 0, 0, 0]]);
        let f_mid = player.frame(now + Duration::from_millis(100), 2);
        assert_eq!(f_mid, vec![[100, 50, 0, 0], [50, 100, 0, 0]]);
        let f_cut = player.frame(now + Duration::from_millis(300), 2);
        assert_eq!(f_cut, vec![[200, 100, 0, 0], [0, 200, 0, 0]]);
        let f_loop = player.frame(now + Duration::from_millis(400), 2);
        assert_eq!(f_loop, f0);
    }

    #[test]
    fn active_hold_survives_transient_inactive_frames_without_replaying() {
        let leds = leds("hold");
        // Tag seen: starts active hold on `"target"`.
        leds.enqueue_graph_command(
            "apriltag-live",
            &json!({
                "source": "apriltag-live",
                "animation": "target",
                "mode": "replace",
                "priority": 60,
                "ttl_ms": 650,
                "active": true,
            }),
        );
        let initial_seq = {
            let inner = leds.lock();
            let ask = inner.top();
            assert_eq!(ask.state, "target");
            assert!(ask.active_hold);
            ask.seq
        };

        // Brief 1-frame dropout: `"looking"` with `active: false` must NOT overwrite `"target"`.
        leds.enqueue_graph_command(
            "apriltag-live",
            &json!({
                "source": "apriltag-live",
                "animation": "looking",
                "mode": "replace",
                "priority": 60,
                "ttl_ms": 650,
                "active": false,
            }),
        );
        {
            let inner = leds.lock();
            let ask = inner.top();
            assert_eq!(ask.state, "target");
            assert_eq!(ask.seq, initial_seq);
            assert!(ask.after_hold.is_some());
        }

        // Tag returns before TTL expires: same `seq`, no animation restart.
        leds.enqueue_graph_command(
            "apriltag-live",
            &json!({
                "source": "apriltag-live",
                "animation": "target",
                "mode": "replace",
                "priority": 60,
                "ttl_ms": 650,
                "active": true,
            }),
        );
        {
            let inner = leds.lock();
            let ask = inner.top();
            assert_eq!(ask.state, "target");
            assert_eq!(ask.seq, initial_seq);
            assert!(ask.after_hold.is_none());
        }

        // After a real dropout and TTL expiry, `expire` transitions cleanly to `"looking"`.
        leds.enqueue_graph_command(
            "apriltag-live",
            &json!({
                "source": "apriltag-live",
                "animation": "looking",
                "mode": "replace",
                "priority": 60,
                "ttl_ms": 650,
                "active": false,
            }),
        );
        {
            let mut inner = leds.lock();
            let expired = inner.expire(Instant::now() + Duration::from_millis(700));
            assert!(expired);
            let ask = inner.top();
            assert_eq!(ask.state, "looking");
            assert!(!ask.active_hold);
            assert!(ask.seq > initial_seq);
        }
    }
}
