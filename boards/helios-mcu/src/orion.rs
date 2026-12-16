//! The board as an Orion device on its USB serial port. A computer's Orion finds it by its hello (Orion's
//! `orion-serial-ports`: every USB CDC-ACM port is listened to for 3 s) and makes it a resource named after it,
//! `helios-<board>-<chip id>`.
//!
//! - Each call of `api/board.toml` whose module the board has is an action of that resource, of the same name:
//!   its arguments are the call's arguments as a JSON object (absent or empty: each takes its default), its
//!   output the call's result as JSON; a failed call fails with the error as its detail.
//! - The update topics are topics of the device, one text field of JSON each: `<name>.board_fast` (the API's
//!   `board_fast:<name>`), `<name>.board` (`board:<name>`) and `<name>.settings` (`settings`).
//!
//! The port carries nothing else: the board's log is [`crate::log`].

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;

use orion_device_actions::{ActionSpec, Actions, Heard as ActionHeard, Outcome};
use orion_device_core::{DeviceConfig, Event, INTERFACE_REVISION, SendError, StreamDevice};
use orion_device_topics::{Field, FieldType, Heard as TopicHeard, PublishError, TopicSpec, Topics};

use crate::api::{self, Call, Module};
use crate::imu::{self, ImuCal, ImuFacts, ImuStream, Sensor};
use crate::json;
use crate::log::{self, LogLine, Page, PageAsk};
use crate::slots::{self, Install, SlotStore, Step, Trial};
use crate::stored::SettingsStore;

/// The longest frame the board takes, and the longest it sends.
pub const RX: usize = 4608;
pub const TX: usize = 4608;
/// What an answer leaves of a frame for the result's header and the link's framing. The longest answer (a
/// call's JSON) is the session's longest frame (the smaller of [`TX`] and what the host's welcome takes) less
/// this ([`Calls::answer_max`]). A call whose answer can be longer pages it ([`crate::log::page`]); one that
/// would still be longer fails in words rather than being lost.
pub const ANSWER_OVERHEAD: usize = 256;
/// The room a log page's other members and cursors take in an answer, beside its entries.
const PAGE_MEMBERS: usize = 256;
/// How many actions the board can register: at least every call of the modules it serves.
const MAX_ACTIONS: usize = 48;
/// The topics, in their declaration order.
const TOPIC_BOARD_FAST: usize = 0;
const TOPIC_BOARD: usize = 1;
const TOPIC_SETTINGS: usize = 2;
const TOPIC_IMU: usize = 3;
const TOPIC_COUNT: usize = 4;
static TOPIC_FIELDS: [Field; 1] = [Field::new("json", FieldType::Text, "")];
/// The modules whose calls this core answers.
#[cfg(feature = "vision")]
const ANSWERED: &[Module] = &[
    Module::Core,
    Module::Board,
    Module::Slots,
    Module::Camera,
    Module::Vision,
    Module::Imu,
];
#[cfg(not(feature = "vision"))]
const ANSWERED: &[Module] = &[Module::Core, Module::Board, Module::Slots, Module::Imu];
/// The journal's one unit.
const UNIT: &str = "helios-mcu";
/// The longest a restart (or the bench build's panic) waits, once its answer is written, for the port to say the
/// answer has left the board ([`SerialPort::sent`]): a port that never says so (its host gone mid-answer) must not
/// hold the restart for ever.
const ENDING_WAIT_MS: u32 = 1_000;
/// The journal of a unit this board does not have.
const NO_LINES: &str = r#"{"entries":[],"cursor":null,"older":null,"next":null,"truncated":false}"#;

/// `support.panic`: a bench build's call (feature `bench-panic`), never in a shipping image
/// (scripts/build-product.sh fails one that holds it). It answers, then panics once the answer has left
/// the port, so a bench run sees the panic path: the backtrace on the port as its `last_fault`, then a
/// fresh hello after the restart.
#[cfg(feature = "bench-panic")]
pub static BENCH_PANIC: Call = Call {
    name: "support.panic",
    module: Module::Core,
    summary: "Bench builds only: answers, then panics on purpose (the board prints its backtrace and restarts)",
    args: &[],
    ok: "null",
};

/// The board API's call `name`, and the bench build's own calls.
fn find_call(name: &str) -> Option<&'static Call> {
    #[cfg(feature = "bench-panic")]
    if name == BENCH_PANIC.name {
        return Some(&BENCH_PANIC);
    }
    api::call(name)
}

/// The cursor argument `key` of a log call (a line number this board gave), `None` when absent or empty.
fn cursor_arg(name: &str, args: &str, key: &str) -> Result<Option<u64>, String> {
    match json::member(args, key).and_then(json::as_str) {
        None => Ok(None),
        Some(text) if text.is_empty() => Ok(None),
        Some(text) => text
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("{name}: `{key}` {text:?} is not a cursor of this board")),
    }
}

/// A log call's page: `lines` lines after its `after` cursor or before its `before` one (not both), or the newest.
fn page_ask(name: &str, args: &str, lines: usize) -> Result<PageAsk, String> {
    let ask = PageAsk {
        after: cursor_arg(name, args, "after")?,
        before: cursor_arg(name, args, "before")?,
        lines,
    };
    if ask.after.is_some() && ask.before.is_some() {
        return Err(format!(
            "{name}: ask for the lines `after` a cursor or `before` one, not both"
        ));
    }
    Ok(ask)
}

/// A page's entries as a JSON array.
fn push_entries(out: &mut String, page: &Page) {
    out.push('[');
    for (i, entry) in page.entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(entry);
    }
    out.push(']');
}

/// A page's `older`, `next` and `truncated` members, each after a comma.
fn push_cursors(out: &mut String, page: &Page) {
    match page.older {
        Some(older) => {
            let _ = write!(out, ",\"older\":\"{older}\"");
        }
        None => out.push_str(",\"older\":null"),
    }
    let _ = write!(
        out,
        ",\"next\":\"{}\",\"truncated\":{}",
        page.next, page.truncated
    );
}

/// What a board's serial port does for the link: read what came, write what fits, neither waiting.
pub trait SerialPort {
    /// Reads what the host sent, up to `buf.len()` bytes; gives the number read.
    fn read(&mut self, buf: &mut [u8]) -> usize;
    /// Writes what the port takes now of `bytes`; gives the number taken.
    fn write(&mut self, bytes: &[u8]) -> usize;
    /// Whether everything written has left the board. A port that buffers what it takes (rings behind an
    /// interrupt) says so here, and a restart waits for it, so its answer is not cut off.
    fn sent(&self) -> bool {
        true
    }
    /// What the port has counted (bytes read past its FIFO's count, bytes lost), when it counts.
    fn stats(&self) -> Option<crate::serial::UartStats> {
        None
    }
}

/// Who the board is, for its hello, its `board` topic and `controller.status`.
#[derive(Clone, Copy, Debug)]
pub struct Identity {
    /// The board's id (`esp32-c5-147`).
    pub board: &'static str,
    /// The board's name on its dashboard (`ESP32-C5 1.47`).
    pub shown: &'static str,
    pub chip: &'static str,
    /// The chip's unique id (its factory MAC address).
    pub chip_id: u64,
    /// The modules the board states.
    pub modules: &'static [Module],
    /// Whether `board.software.restart` can restart it.
    pub can_restart: bool,
}

impl Identity {
    /// The device's name: `helios-<board>-<chip id as 12 hex digits>`, at most 48 bytes of `[A-Za-z0-9._:-]`.
    pub fn device_name(&self) -> String {
        let mut name = String::from("helios-");
        name.extend(self.board.chars().map(|c| {
            if c.is_ascii_alphanumeric() || "._:-".contains(c) {
                c
            } else {
                '-'
            }
        }));
        let _ = write!(name, "-{:012x}", self.chip_id & 0xFFFF_FFFF_FFFF);
        name.truncate(orion_device_core::NAME_MAX);
        name
    }
}

/// The UI settings, as `settings.set` takes them and the `settings` topic carries them. `brightness` (percent) is
/// the board's own: its status LED and its screen's backlight. The board keeps what a user chose
/// ([`Settings::chosen_json`]) across a restart; the defaults are the firmware's, so a changed default reaches every
/// board whose user never picked that setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub theme: String,
    pub keep_last: u32,
    pub security: bool,
    pub channel: String,
    pub brightness: u8,
    /// The settings a user chose, a bit each in the order above.
    chosen: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "dark".to_string(),
            keep_last: 50,
            security: false,
            channel: "stable".to_string(),
            brightness: 100,
            chosen: 0,
        }
    }
}

const THEME: u8 = 1;
const KEEP_LAST: u8 = 2;
const SECURITY: u8 = 4;
const CHANNEL: u8 = 8;
const BRIGHTNESS: u8 = 16;

impl Settings {
    fn to_json(&self) -> String {
        self.json_of(u8::MAX)
    }

    /// What a user chose, as a JSON object of those settings alone: what the board keeps.
    pub fn chosen_json(&self) -> String {
        self.json_of(self.chosen)
    }

    /// The settings in `which` as a JSON object.
    fn json_of(&self, which: u8) -> String {
        let mut out = String::from("{");
        let sep = |out: &mut String, key: &str| {
            if out.len() > 1 {
                out.push(',');
            }
            json::push_str(out, key);
            out.push(':');
        };
        if which & THEME != 0 {
            sep(&mut out, "theme");
            json::push_str(&mut out, &self.theme);
        }
        if which & KEEP_LAST != 0 {
            sep(&mut out, "keep_last");
            let _ = write!(out, "{}", self.keep_last);
        }
        if which & SECURITY != 0 {
            sep(&mut out, "security");
            let _ = write!(out, "{}", self.security);
        }
        if which & CHANNEL != 0 {
            sep(&mut out, "channel");
            json::push_str(&mut out, &self.channel);
        }
        if which & BRIGHTNESS != 0 {
            sep(&mut out, "brightness");
            let _ = write!(out, "{}", self.brightness);
        }
        out.push('}');
        out
    }

    /// Takes the members of `args` it knows, a `null` going back to the default. Nothing changes when one is
    /// refused.
    fn apply(&mut self, args: &str) -> Result<(), String> {
        let default = Settings::default();
        let mut next = self.clone();
        let mut error = None;
        let ok = json::for_each_member(args, |key, value| {
            let null = json::is_null(value);
            let bad = || Some(format!("settings.set: `{key}` has the wrong type"));
            let bit = match key {
                "theme" => THEME,
                "keep_last" => KEEP_LAST,
                "security" => SECURITY,
                "channel" => CHANNEL,
                "brightness" => BRIGHTNESS,
                _ => return,
            };
            if null {
                next.chosen &= !bit;
            } else {
                next.chosen |= bit;
            }
            match key {
                "theme" if null => next.theme = default.theme.clone(),
                "theme" => match json::as_str(value) {
                    Some(v) => next.theme = v,
                    None => error = bad(),
                },
                "keep_last" if null => next.keep_last = default.keep_last,
                "keep_last" => match json::as_u64(value).and_then(|v| u32::try_from(v).ok()) {
                    Some(v) => next.keep_last = v,
                    None => error = bad(),
                },
                "security" if null => next.security = default.security,
                "security" => match json::as_bool(value) {
                    Some(v) => next.security = v,
                    None => error = bad(),
                },
                "channel" if null => next.channel = default.channel.clone(),
                "channel" => match json::as_str(value) {
                    Some(v) => next.channel = v,
                    None => error = bad(),
                },
                "brightness" if null => next.brightness = default.brightness,
                "brightness" => match json::as_u64(value).filter(|v| *v <= 100) {
                    Some(v) => next.brightness = v as u8,
                    None => {
                        error =
                            Some("settings.set: `brightness` is a percent, 0 to 100".to_string())
                    }
                },
                _ => {}
            }
        });
        match error {
            Some(error) => Err(error),
            None if ok => {
                *self = next;
                Ok(())
            }
            None => Err("settings.set takes an object".to_string()),
        }
    }
}

/// A pipeline control request from an Orion `board.pipeline.*` action.
#[cfg(feature = "vision")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McuPipelineCmd {
    /// Start or switch the active pipeline (optional graph name / family / decimate).
    Activate {
        name: Option<String>,
        family: Option<crate::node_proto::TagFamily>,
        decimate: Option<u8>,
        graph_spec: Option<String>,
    },
    /// Pause the active vision pipeline.
    Stop,
}

/// Snapshot of the board's live vision pipeline, refreshed once per second for `board.pipeline.*`.
#[cfg(feature = "vision")]
#[derive(Clone, Debug)]
pub struct McuPipelineState {
    pub active: bool,
    pub graph: String,
    pub camera: &'static str,
    pub family: &'static str,
    pub decimate: u8,
    pub width: u16,
    pub height: u16,
    pub fps_x10: u32,
    pub avg_us: u32,
    pub p50_us: u32,
    pub p90_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
    pub calls: u64,
    pub seq: u32,
    pub ts_ms: u64,
    pub detections: Vec<(u16, [[i16; 2]; 4])>,
}

#[cfg(feature = "vision")]
impl Default for McuPipelineState {
    fn default() -> Self {
        Self {
            active: true,
            graph: String::from("apriltag-live"),
            camera: "virtual",
            family: "apriltag_16h5",
            decimate: 2,
            width: 160,
            height: 120,
            fps_x10: 0,
            avg_us: 0,
            p50_us: 0,
            p90_us: 0,
            p99_us: 0,
            max_us: 0,
            calls: 0,
            seq: 0,
            ts_ms: 0,
            detections: Vec::new(),
        }
    }
}

/// What the link asks of the loop after a pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Requests {
    /// `board.locate`: flash the lights.
    pub locate: bool,
    /// `board.software.restart`, answered and sent: restart now.
    pub restart: bool,
    /// `board.action` (`led.set`): `Some(Some([r,g,b]))` locks LED to color; `Some(None)` clears override.
    pub led_override: Option<Option<[u8; 3]>>,
    /// `board.pipeline.*`: start, stop, patch, or deploy pipeline on the loop.
    #[cfg(feature = "vision")]
    pub pipeline_cmd: Option<McuPipelineCmd>,
}

/// A finished call the link has not taken yet.
struct Answer {
    call: u64,
    outcome: Outcome,
    output: Vec<u8>,
    detail: String,
    then: Then,
    /// It is the short error that stands in for an answer the link could not send.
    stand_in: bool,
}

/// What a call asks for once its answer has left the port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Then {
    Nothing,
    Restart,
    /// `support.panic` (feature `bench-panic`).
    #[cfg(feature = "bench-panic")]
    Panic,
}

/// The calls, settings and topic values behind the device: everything but the wire, so it can be tested alone.
pub struct Calls {
    identity: Identity,
    name: String,
    settings: Settings,
    board_fast: Option<String>,
    readings: Vec<(&'static str, String)>,
    /// JSON array of real physical hardware entries (`[{"name":...,"shown":...,"kind":...,"health":"ok","readings":[...]}]`).
    hardware_array_json: Option<String>,
    pub(crate) settings_dirty: bool,
    /// A user's choices changed since the board last kept them.
    settings_to_store: bool,
    pub(crate) board_dirty: bool,
    locate: bool,
    led_override: Option<Option<[u8; 3]>>,
    #[cfg(feature = "vision")]
    pipeline: McuPipelineState,
    #[cfg(feature = "vision")]
    pipeline_cmd: Option<McuPipelineCmd>,
    /// The longest answer the session carries now.
    answer_max: usize,
    /// The text of the panic that ended the boot before, for the whole of this boot (the `board` topic's
    /// `last_panic`).
    last_panic: Option<String>,
    /// The answer of `board.camera.frame`: the newest preview the loop made (hardware or virtual camera).
    #[cfg(feature = "vision")]
    camera_frame: Option<String>,
    /// `board.camera.frame` was asked since the loop last made a preview.
    #[cfg(feature = "vision")]
    camera_frame_asked: bool,
    /// The board's firmware slots (`None`: it keeps none), and the install under way.
    slots: Option<Box<dyn SlotStore>>,
    install: Option<Install>,
    /// The `board` topic's `slots`, as the slots last stood.
    slots_json: Option<String>,
    /// A call asked for the board to restart once its answer is out (an install done, a rollback).
    restart_after: bool,
    /// The link's clock at the last service, ms: the IMU stream's lease runs on it.
    now_ms: u32,
    /// The board's IMU ([`crate::Board::IMU`]) and the rate the loop reads it at.
    imu_facts: Option<ImuFacts>,
    imu_nominal_hz: f32,
    /// The calibration the IMU applies, and a change the loop has yet to take.
    imu_cal: ImuCal,
    imu_cal_changed: bool,
    /// The IMU's sample stream: its lease and its batches.
    pub(crate) imu: ImuStream,
}

impl Calls {
    pub fn new(identity: Identity) -> Self {
        Self {
            name: identity.device_name(),
            identity,
            settings: Settings::default(),
            board_fast: None,
            readings: Vec::new(),
            hardware_array_json: None,
            settings_dirty: true,
            settings_to_store: false,
            board_dirty: true,
            locate: false,
            led_override: None,
            #[cfg(feature = "vision")]
            pipeline: McuPipelineState::default(),
            #[cfg(feature = "vision")]
            pipeline_cmd: None,
            answer_max: TX - ANSWER_OVERHEAD,
            last_panic: None,
            #[cfg(feature = "vision")]
            camera_frame: None,
            #[cfg(feature = "vision")]
            camera_frame_asked: false,
            slots: None,
            install: None,
            slots_json: None,
            restart_after: false,
            now_ms: 0,
            imu_facts: None,
            imu_nominal_hz: 0.0,
            imu_cal: ImuCal::default(),
            imu_cal_changed: false,
            imu: ImuStream::default(),
        }
    }

    /// The board's IMU and the rate its loop reads it at, for the `imu` module.
    pub fn set_imu(&mut self, facts: Option<ImuFacts>, nominal_hz: f32) {
        self.imu_facts = facts;
        self.imu_nominal_hz = nominal_hz;
    }

    /// Whether the IMU's stream runs now (a lease that ran out stops it).
    #[inline]
    pub fn imu_streaming(&mut self) -> bool {
        self.imu.on(self.now_ms)
    }

    /// A sample the loop read at `t_ns` (as the sensor gave it), for the stream, through the calibration the loop
    /// applies.
    pub fn imu_push(&mut self, t_ns: u64, accel_mg: [i32; 3], gyro_mdps: [i32; 3], cal: &ImuCal) {
        if let Some(facts) = &self.imu_facts {
            self.imu.push(facts, t_ns, accel_mg, gyro_mdps, cal);
        }
    }

    /// The calibration the IMU is to apply, once after each change (a set, a clear, the kept one at start). The
    /// stream's open batches are closed first, so none spans the change.
    pub fn take_imu_cal(&mut self) -> Option<ImuCal> {
        if !core::mem::take(&mut self.imu_cal_changed) {
            return None;
        }
        self.imu.close_all();
        Some(self.imu_cal)
    }

    /// `imu.calibration.get`'s answer.
    fn imu_calibration_json(&self) -> String {
        let mut out = String::from("{\"sensors\":{");
        for (i, sensor) in imu::SENSORS.into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let present = self.imu_facts.is_some_and(|f| f.has(sensor));
            let _ = write!(out, "\"{}\":{{\"present\":{present},\"part\":", imu::name(sensor));
            match self.imu_facts.filter(|_| present) {
                Some(f) => json::push_str(&mut out, f.part),
                None => out.push_str("null"),
            }
            let _ = write!(
                out,
                ",\"cal_id\":{},\"keys\":{}}}",
                self.imu_cal.id(sensor),
                self.imu_cal.keys_json(sensor)
            );
        }
        // An MCU fuses its accelerometer and gyroscope; it keeps the calibration with its settings, in no file.
        let mode = if self.imu_facts.is_some() { "\"6axis\"" } else { "null" };
        let _ = write!(out, "}},\"mode\":{mode},\"file\":null,\"health\":null}}");
        out
    }

    /// `imu.calibration.set` (`correction` Some) and `.clear` (None) of the sensor `name` names.
    fn imu_calibration_change(
        &mut self,
        call: &str,
        sensor: &str,
        correction: impl FnOnce(Sensor) -> Result<Option<imu::Correction>, String>,
    ) -> Result<String, String> {
        let Some(s) = imu::sensor_named(sensor) else {
            return Err(format!("{call}: `sensor` is accel, gyro or mag, not `{sensor}`"));
        };
        if !self.imu_facts.is_some_and(|f| f.has(s)) {
            return Err(format!("{call}: this board has no {sensor} sensor"));
        }
        let c = correction(s).map_err(|e| format!("{call}: {e}"))?;
        if self.imu_cal.get(s) != c.as_ref() {
            self.imu_cal.set(s, c);
            self.imu_cal_changed = true;
            self.settings_to_store = true;
        }
        Ok(self.imu_calibration_json())
    }

    /// Keeps the board's firmware slots in `store` (`crate::slots`).
    pub fn keep_slots_in(&mut self, store: Box<dyn SlotStore>) {
        self.slots = Some(store);
        self.refresh_slots();
    }

    /// The `board` topic's `slots` again, after they changed.
    fn refresh_slots(&mut self) {
        let Some(store) = self.slots.as_mut() else {
            return;
        };
        self.slots_json = store
            .layout()
            .ok()
            .map(|layout| slots::slots_json(store.as_mut(), &layout));
        self.board_dirty = true;
    }

    /// The slots as they stand, or why the board has none.
    fn layout(&mut self, name: &str) -> Result<slots::Layout, String> {
        let store = self
            .slots
            .as_mut()
            .ok_or_else(|| format!("{name}: this board keeps no firmware slots"))?;
        store.layout().map_err(|e| format!("{name}: {e}"))
    }

    fn store(&mut self) -> &mut dyn SlotStore {
        self.slots.as_mut().expect("the layout was read").as_mut()
    }

    /// `board.slots.install`: a chunk of a bundle's image (`crate::slots`).
    fn slots_install(&mut self, args: &str) -> Result<String, String> {
        const NAME: &str = "board.slots.install";
        let layout = self.layout(NAME)?;
        let number = |key: &str| json::member(args, key).and_then(json::as_u64).unwrap_or(0);
        let text = |key: &str| {
            json::member(args, key)
                .and_then(json::as_str)
                .unwrap_or_default()
        };
        let (offset, total, sha256) = (number("offset"), number("total"), text("sha256"));
        let data = slots::base64_decode(&text("data"))
            .ok_or_else(|| format!("{NAME}: `data` is not base64"))?;
        if offset == 0 {
            let running = slots::image(self.store(), layout.slots[layout.running]);
            let boot_at = slots::bootloader_at(self.store());
            self.install = Some(
                Install::begin(&layout, running.as_ref(), boot_at, total, &sha256)
                    .map_err(|e| format!("{NAME}: {e}"))?,
            );
        }
        let install = self
            .install
            .as_ref()
            .ok_or_else(|| format!("{NAME}: no install is under way: one starts at offset 0"))?;
        if !install.is_of(total, &sha256) {
            return Err(format!(
                "{NAME}: `total` and `sha256` are not those of the install under way"
            ));
        }
        install
            .fits(offset, data.len())
            .map_err(|e| format!("{NAME}: {e}"))?;
        let mut install = self.install.take().expect("checked");
        let target = slots::NAMES[install.target()];
        let max_chunk = slots::max_chunk(self.answer_max);
        let step = install.take(self.store(), &layout, offset, &data);
        let (next, done) = match step {
            Ok(Step::Next(next)) => {
                self.install = Some(install);
                (u64::from(next), false)
            }
            Ok(Step::Done) => {
                self.restart_after = self.identity.can_restart;
                self.refresh_slots();
                (total, true)
            }
            Err(e) => {
                self.refresh_slots();
                return Err(format!("{NAME}: {e}"));
            }
        };
        let mut out = String::from("{\"slot\":");
        json::push_str(&mut out, target);
        let _ = write!(
            out,
            ",\"next\":{next},\"total\":{total},\"max_chunk\":{max_chunk},\"done\":{done},\"restarting\":{}}}",
            done && self.restart_after
        );
        Ok(out)
    }

    /// `board.slots.confirm`: keeps the slot on trial.
    fn slots_confirm(&mut self) -> Result<String, String> {
        const NAME: &str = "board.slots.confirm";
        let layout = self.layout(NAME)?;
        let slot = slots::NAMES[layout.selected];
        match layout.trial {
            Trial::OnTrial if self.store().confirm() => {
                self.refresh_slots();
                Ok(format!("\"slot {slot} kept\""))
            }
            Trial::OnTrial => Err(format!("{NAME}: otadata could not be written")),
            Trial::Waiting => Err(format!(
                "{NAME}: slot {slot} is installed and boots on the next restart; it is kept once it has run"
            )),
            Trial::Kept => Err(format!("{NAME}: no slot is on trial")),
        }
    }

    /// `board.slots.rollback`: back to the slot before the one on trial.
    fn slots_rollback(&mut self) -> Result<String, String> {
        const NAME: &str = "board.slots.rollback";
        let layout = self.layout(NAME)?;
        let (trial, back) = (layout.selected, 1 - layout.selected);
        match layout.trial {
            Trial::OnTrial => {
                if !(self.store().fail_selected() && self.store().boot_kept(back)) {
                    return Err(format!("{NAME}: otadata could not be written"));
                }
                self.restart_after = self.identity.can_restart;
                self.refresh_slots();
                Ok(format!(
                    "\"back to slot {}{}\"",
                    slots::NAMES[back],
                    if self.restart_after {
                        ": restarting"
                    } else {
                        " on the next restart"
                    }
                ))
            }
            Trial::Waiting => {
                if !self.store().boot_kept(layout.running) {
                    return Err(format!("{NAME}: otadata could not be written"));
                }
                self.refresh_slots();
                Ok(format!(
                    "\"slot {} will not boot; slot {} stays\"",
                    slots::NAMES[trial],
                    slots::NAMES[layout.running]
                ))
            }
            Trial::Kept => Err(format!("{NAME}: no slot is on trial")),
        }
    }

    /// `board.slots.default`: the slot that boots on the next restart, kept.
    fn slots_default(&mut self, name: &str) -> Result<String, String> {
        const NAME: &str = "board.slots.default";
        let layout = self.layout(NAME)?;
        let slot = slots::named(name).map_err(|e| format!("{NAME}: {e}"))?;
        if layout.trial != Trial::Kept {
            return Err(format!(
                "{NAME}: slot {} is on trial: confirm it or roll it back first",
                slots::NAMES[layout.selected]
            ));
        }
        if slot == layout.selected {
            return Ok(format!("\"slot {name} already boots\""));
        }
        match slots::image(self.store(), layout.slots[slot]) {
            Some(found) if found.chip_id == layout.chip_id => {}
            _ => return Err(format!("{NAME}: slot {name} holds no image for this chip")),
        }
        if !self.store().boot_kept(slot) {
            return Err(format!("{NAME}: otadata could not be written"));
        }
        self.refresh_slots();
        Ok(format!("\"slot {name} boots on the next restart\""))
    }

    /// `board.slots.remove`: erases the slot not running.
    fn slots_remove(&mut self, name: &str) -> Result<String, String> {
        const NAME: &str = "board.slots.remove";
        let layout = self.layout(NAME)?;
        let slot = slots::named(name).map_err(|e| format!("{NAME}: {e}"))?;
        if slot == layout.running {
            return Err(format!("{NAME}: slot {name} is running"));
        }
        if layout.selected == slot && !self.store().boot_kept(layout.running) {
            return Err(format!("{NAME}: otadata could not be written"));
        }
        self.install = None;
        if !self.store().rewrite_sector(layout.slots[slot].offset, &[]) {
            return Err(format!("{NAME}: the erase failed"));
        }
        self.refresh_slots();
        Ok(format!("\"slot {name} removed\""))
    }

    /// Whether `board.camera.frame` was asked since the last call of this: the loop then makes a new preview,
    /// so a client that keeps asking gets frames no older than its last ask.
    #[cfg(feature = "vision")]
    pub fn take_camera_frame_ask(&mut self) -> bool {
        core::mem::take(&mut self.camera_frame_asked)
    }

    /// The newest preview, as `board.camera.frame` answers it ([`crate::camera::frame_json`]).
    #[cfg(feature = "vision")]
    pub fn set_camera_frame(&mut self, frame_json: String) {
        self.camera_frame = Some(frame_json);
    }

    /// The longest answer (a call's JSON) the session carries now.
    pub fn answer_max(&self) -> usize {
        self.answer_max
    }

    /// The device's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The calls the board serves: those of the modules it states that this core answers.
    pub fn served(&self) -> impl Iterator<Item = &'static Call> + '_ {
        #[cfg(feature = "bench-panic")]
        let bench: &[Call] = core::slice::from_ref(&BENCH_PANIC);
        #[cfg(not(feature = "bench-panic"))]
        let bench: &[Call] = &[];
        api::CALLS.iter().chain(bench).filter(|call| {
            self.identity.modules.contains(&call.module) && ANSWERED.contains(&call.module)
        })
    }

    /// The `board` topic's data: who the board is and what it serves.
    pub fn board_json(&self) -> String {
        let mut out = String::from("{\"id\":");
        json::push_str(&mut out, &self.name);
        out.push_str(",\"board\":");
        json::push_str(&mut out, self.identity.board);
        out.push_str(",\"shown\":");
        json::push_str(&mut out, self.identity.shown);
        out.push_str(",\"chip\":");
        json::push_str(&mut out, self.identity.chip);
        out.push_str(",\"version\":");
        json::push_str(&mut out, crate::FW_VERSION);
        let _ = write!(out, ",\"api\":{},\"modules\":[", api::API_VERSION);
        for (i, module) in self.identity.modules.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            json::push_str(&mut out, module.name());
        }
        out.push(']');
        if let Some(text) = &self.last_panic {
            out.push_str(",\"last_panic\":");
            json::push_str(&mut out, text);
        }
        if let Some(slots) = &self.slots_json {
            out.push_str(",\"slots\":");
            out.push_str(slots);
        }
        out.push('}');
        out
    }

    /// The `settings` topic's data.
    pub fn settings_json(&self) -> String {
        self.settings.to_json()
    }

    /// The brightness setting: the status LED's and the backlight's, in percent.
    pub fn brightness(&self) -> u8 {
        self.settings.brightness
    }

    /// Takes the choices the board kept ([`Settings::chosen_json`] at the last store) as the user's settings.
    pub fn restore_settings(&mut self, stored: &str) -> Result<(), String> {
        let mut settings = Settings::default();
        settings.apply(stored)?;
        self.settings = settings;
        self.settings_dirty = true;
        let (cal, refused) = ImuCal::from_settings(stored);
        if let Some(why) = refused {
            crate::log!("WARNING: the kept IMU calibration was refused, that sensor reads uncalibrated: {why}");
        }
        if cal != ImuCal::default() {
            self.imu_cal = cal;
            self.imu_cal_changed = true;
        }
        Ok(())
    }

    /// A user's choices, once after each change: what the board keeps.
    pub fn take_settings_to_store(&mut self) -> Option<String> {
        core::mem::take(&mut self.settings_to_store).then(|| {
            // The choices, and the IMU's calibration under its settings' own names.
            let mut kept = self.settings.chosen_json();
            kept.pop();
            self.imu_cal.push_settings(&mut kept);
            kept.push('}');
            kept
        })
    }

    /// The last `board_fast` data the loop gave.
    pub fn board_fast_json(&self) -> Option<&str> {
        self.board_fast.as_deref()
    }

    /// The loop's newest telemetry: the `board_fast` data, and the readings `controller.status` lists.
    pub fn set_telemetry(&mut self, board_fast: String, readings: Vec<(&'static str, String)>) {
        self.board_fast = Some(board_fast);
        self.readings = readings;
    }

    /// Updates the JSON array of physical hardware entries returned by `board.hardware` and `controller.status`.
    pub fn set_hardware_array_json(&mut self, hardware_array_json: String) {
        self.hardware_array_json = Some(hardware_array_json);
    }

    /// Updates the live vision pipeline snapshot served by `board.pipeline.*`.
    #[cfg(feature = "vision")]
    pub fn set_pipeline_state(&mut self, state: McuPipelineState) {
        self.pipeline = state;
    }

    /// Answers call `name` with `args` (a JSON object, or empty): its result as JSON, or the error.
    pub fn answer(&mut self, name: &str, args: &str) -> Result<String, String> {
        let args = if args.trim().is_empty() { "{}" } else { args };
        if !json::for_each_member(args, |_, _| {}) {
            return Err(format!("{name}: the arguments are not a JSON object"));
        }
        let call = find_call(name).ok_or_else(|| format!("no call `{name}`"))?;
        if !self.identity.modules.contains(&call.module) || !ANSWERED.contains(&call.module) {
            return Err(format!("{name} is not on this board"));
        }
        let text_arg = |key: &str, default: &str| -> String {
            json::member(args, key)
                .and_then(json::as_str)
                .unwrap_or_else(|| default.to_string())
        };
        let u64_arg = |key: &str, default: u64| -> u64 {
            json::member(args, key)
                .and_then(json::as_u64)
                .unwrap_or(default)
        };
        match name {
            "snapshot" => {
                let mut out = String::from("{\"version\":");
                json::push_str(&mut out, crate::FW_VERSION);
                out.push_str(",\"mode\":\"real\",\"topics\":{\"settings\":");
                out.push_str(&self.settings_json());
                let _ = write!(out, ",\"board:{}\":{}", self.name, self.board_json());
                if let Some(fast) = &self.board_fast {
                    let _ = write!(out, ",\"board_fast:{}\":{fast}", self.name);
                }
                out.push_str("}}");
                Ok(out)
            }
            "scan.now" | "board.open" => {
                self.board_dirty = true;
                self.settings_dirty = true;
                Ok("null".to_string())
            }
            "scan.pause" | "scan.resume" | "log.first_paint" | "board.close"
            | "board.busy.stop" => Ok("null".to_string()),
            "log.ui_error" => {
                crate::log!(
                    "[ui] error at {}: {}",
                    text_arg("place", "ui"),
                    text_arg("message", "")
                );
                Ok("null".to_string())
            }
            "log.breadcrumb" => {
                crate::log!("[ui] {}", text_arg("message", ""));
                Ok("null".to_string())
            }
            "support.logs" => {
                // The newest lines, each twice (in `lines` and in `text`), as many as fit.
                let page = log::page(
                    PageAsk {
                        lines: usize::MAX,
                        ..PageAsk::default()
                    },
                    (self.answer_max - PAGE_MEMBERS) / 2,
                    |line| line.text.clone(),
                );
                let mut lines = String::from("[");
                let mut text = String::new();
                for (i, line) in page.entries.iter().enumerate() {
                    if i > 0 {
                        lines.push(',');
                    }
                    json::push_str(&mut lines, line);
                    text.push_str(line);
                    text.push('\n');
                }
                lines.push(']');
                let mut out = String::from("{\"path\":\"memory\",\"lines\":");
                out.push_str(&lines);
                out.push_str(",\"text\":");
                json::push_str(&mut out, &text);
                let _ = write!(out, ",\"truncated\":{}}}", page.truncated);
                Ok(out)
            }
            "settings.set" => {
                let mut next = self.settings.clone();
                next.apply(args)?;
                if next != self.settings {
                    self.settings_to_store |= next.chosen_json() != self.settings.chosen_json();
                    self.settings = next;
                    self.settings_dirty = true;
                }
                Ok("null".to_string())
            }
            "controller.status" => {
                let mut out = String::from("{\"orion_live\":true,\"orion_version\":");
                json::push_str(&mut out, &format!("device interface {INTERFACE_REVISION}"));
                out.push_str(",\"node_name\":");
                json::push_str(&mut out, &self.name);
                out.push_str(",\"resources\":[],\"boards_behind\":[],\"hardware\":");
                if let Some(hw) = &self.hardware_array_json {
                    out.push_str(hw);
                } else {
                    out.push_str("[{\"name\":");
                    json::push_str(&mut out, self.identity.board);
                    out.push_str(",\"shown\":");
                    json::push_str(&mut out, self.identity.shown);
                    out.push_str(",\"kind\":\"mcu\",\"health\":\"ok\",\"readings\":[");
                    for (i, (reading, value)) in self.readings.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        out.push_str("{\"name\":");
                        json::push_str(&mut out, reading);
                        out.push_str(",\"value\":");
                        json::push_str(&mut out, value);
                        out.push('}');
                    }
                    out.push_str("]}]");
                }
                out.push_str(",\"packages\":[{\"name\":\"helios-mcu\",\"version\":");
                json::push_str(&mut out, crate::FW_VERSION);
                out.push_str("}]}");
                Ok(out)
            }
            "board.action" => {
                let act = text_arg("action", "");
                if act == "led.set" || act == "set" || act == "led" {
                    let keep_override = json::member(args, "override")
                        .and_then(json::as_bool)
                        .unwrap_or(true);
                    if !keep_override {
                        self.led_override = Some(None);
                        Ok("{\"ok\":true,\"override\":false}".to_string())
                    } else {
                        let r = u64_arg("r", 0).min(255) as u8;
                        let g = u64_arg("g", 0).min(255) as u8;
                        let b = u64_arg("b", 0).min(255) as u8;
                        self.led_override = Some(Some([r, g, b]));
                        Ok(format!(
                            "{{\"ok\":true,\"override\":true,\"rgb\":[{r},{g},{b}]}}"
                        ))
                    }
                } else {
                    Err(format!(
                        "board.action: {} has no resources to run `{act}` on",
                        self.name,
                    ))
                }
            }
            "board.locate" => {
                self.locate = true;
                Ok("\"flashing the lights\"".to_string())
            }
            "board.logs.fetch" => {
                let ask = page_ask(
                    name,
                    args,
                    usize::try_from(u64_arg("limit", 300)).unwrap_or(usize::MAX),
                )?;
                let page = log::page(ask, self.answer_max - PAGE_MEMBERS, |line| {
                    let mut entry = String::from(
                        "{\"source\":\"memory\",\"unit\":\"helios-mcu\",\"level\":\"info\",\"text\":",
                    );
                    json::push_str(&mut entry, &line.text);
                    entry.push('}');
                    entry
                });
                let mut out = String::from("{\"entries\":");
                push_entries(&mut out, &page);
                out.push_str(",\"roots_checked\":[],\"files_read\":[]");
                push_cursors(&mut out, &page);
                out.push('}');
                Ok(out)
            }
            "board.journal" => {
                let unit = text_arg("unit", "");
                if !unit.is_empty() && unit != UNIT {
                    return Ok(NO_LINES.to_string());
                }
                let ask = page_ask(
                    name,
                    args,
                    usize::try_from(u64_arg("lines", 300)).unwrap_or(usize::MAX),
                )?;
                let page = log::page(ask, self.answer_max - PAGE_MEMBERS, |line: &LogLine| {
                    let mut entry = format!(
                        "{{\"source\":\"memory\",\"ts_ms\":{},\"unit\":\"{UNIT}\",\"ident\":null,\"level\":\"info\",\"text\":",
                        line.ts_ms
                    );
                    json::push_str(&mut entry, &line.text);
                    entry.push('}');
                    entry
                });
                let mut out = String::from("{\"entries\":");
                push_entries(&mut out, &page);
                let _ = write!(out, ",\"cursor\":\"{}\"", page.next);
                push_cursors(&mut out, &page);
                out.push('}');
                Ok(out)
            }
            "board.journal.units" => Ok(format!("{{\"units\":[\"{UNIT}\"]}}")),
            "board.hardware" => {
                let mut out = String::from("{\"hardware\":");
                if let Some(hw) = &self.hardware_array_json {
                    out.push_str(hw);
                } else {
                    out.push_str("[]");
                }
                out.push_str(",\"next\":null}");
                Ok(out)
            }
            #[cfg(feature = "vision")]
            "board.pipeline.list" => Ok(self.pipeline_list_json()),
            #[cfg(feature = "vision")]
            "board.pipeline.catalog" => Ok(Self::pipeline_catalog_json(&text_arg("after", ""))),
            #[cfg(feature = "vision")]
            "board.pipeline.activate" => self.pipeline_activate(args),
            #[cfg(feature = "vision")]
            "board.pipeline.stop" => {
                let stopped = self.pipeline.graph.clone();
                self.pipeline.active = false;
                self.pipeline_cmd = Some(McuPipelineCmd::Stop);
                let mut out = String::from("{\"ok\":true,\"stopped\":");
                json::push_str(&mut out, &stopped);
                out.push_str(",\"run_id\":1}");
                Ok(out)
            }
            #[cfg(feature = "vision")]
            "board.pipeline.deploy" => self.pipeline_deploy(args),
            #[cfg(feature = "vision")]
            "board.pipeline.patch" => self.pipeline_patch(args),
            #[cfg(feature = "vision")]
            "board.pipeline.rename" => {
                let from = text_arg("from", "");
                let to = text_arg("to", "");
                if to.is_empty() {
                    return Err("board.pipeline.rename: `to` is required".to_string());
                }
                self.pipeline.graph = to.clone();
                let mut out = String::from("{\"ok\":true,\"from\":");
                json::push_str(&mut out, &from);
                out.push_str(",\"to\":");
                json::push_str(&mut out, &to);
                out.push('}');
                Ok(out)
            }
            #[cfg(feature = "vision")]
            "board.pipeline.delete" => {
                let target = text_arg("name", "");
                Err(format!(
                    "board.pipeline.delete: built-in pipeline `{target}` cannot be deleted on this board"
                ))
            }
            #[cfg(feature = "vision")]
            "board.pipeline.heatmap" => Ok(self.pipeline_heatmap_json()),
            #[cfg(feature = "vision")]
            "board.pipeline.detections" => Ok(self.pipeline_detections_json()),
            // No live map runs on this board: its mesh is always empty.
            #[cfg(feature = "vision")]
            "board.pipeline.mesh" => Ok(
                "{\"epoch\":null,\"seq\":0,\"next\":0,\"more\":false,\"pieces\":[],\"submaps\":[],\"dropped\":0}"
                    .to_string(),
            ),
            "board.software.restart" if self.identity.can_restart => Ok("null".to_string()),
            "board.software.restart" => {
                Err("board.software.restart is not on this board".to_string())
            }
            // The board's one camera (hardware or virtual): null until the loop made a preview.
            #[cfg(feature = "vision")]
            "board.camera.frame" => {
                self.camera_frame_asked = true;
                Ok(self
                    .camera_frame
                    .clone()
                    .unwrap_or_else(|| "null".to_string()))
            }
            "board.slots.install" => self.slots_install(args),
            "board.slots.confirm" => self.slots_confirm(),
            "board.slots.rollback" => self.slots_rollback(),
            "board.slots.default" => self.slots_default(&text_arg("slot", "")),
            "board.slots.remove" => self.slots_remove(&text_arg("slot", "")),
            "board.slots.pin" | "board.slots.unpin" | "board.slots.keep" => Err(format!(
                "{name}: an MCU board has two slots, a and b, and an install writes the one not running, so none is pinned or removed to make room"
            )),
            "imu.stream.start" => {
                let Some(facts) = self.imu_facts else {
                    return Err(format!("{name}: this board has no IMU"));
                };
                let lease = self.imu.start(self.now_ms, u64_arg("lease_ms", 3000));
                let hz = self.imu.hz(self.imu_nominal_hz);
                let mut out = format!("{{\"lease_ms\":{lease},\"sensors\":{{");
                for (i, sensor) in imu::SENSORS.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let _ = write!(out, "\"{}\":", imu::name(sensor));
                    if facts.has(sensor) {
                        let _ = write!(
                            out,
                            "{{\"hz\":{hz},\"unit\":\"{}\",\"cal_id\":{}}}",
                            imu::unit(sensor),
                            self.imu_cal.id(sensor)
                        );
                    } else {
                        out.push_str("null");
                    }
                }
                out.push_str("}}");
                Ok(out)
            }
            "imu.stream.stop" => {
                self.imu.stop();
                Ok("null".to_string())
            }
            "imu.calibration.get" => Ok(self.imu_calibration_json()),
            "imu.calibration.set" => {
                let settings = json::member(args, "settings").unwrap_or("null").trim();
                if !settings.starts_with('{') {
                    return Err(format!(
                        "{name}: `settings` is an object of the sensor's twelve <sensor>_cal_* values"
                    ));
                }
                self.imu_calibration_change(name, &text_arg("sensor", ""), |s| {
                    match imu::correction_of(s, settings)? {
                        Some(c) => Ok(Some(c)),
                        None => Err(format!(
                            "`settings` holds none of {}'s keys ({}_cal_offset_x ..); imu.calibration.clear removes a calibration",
                            imu::name(s),
                            imu::name(s)
                        )),
                    }
                })
            }
            "imu.calibration.clear" => {
                self.imu_calibration_change(name, &text_arg("sensor", ""), |_| Ok(None))
            }
            #[cfg(feature = "bench-panic")]
            "support.panic" => Ok("null".to_string()),
            _ => Err(format!("{name} is not on this board")),
        }
    }

    #[cfg(feature = "vision")]
    fn pipeline_family_label(fam: crate::node_proto::TagFamily) -> &'static str {
        match fam {
            crate::node_proto::TagFamily::April16h5 => "apriltag_16h5",
            crate::node_proto::TagFamily::April25h9 => "apriltag_25h9",
            crate::node_proto::TagFamily::April36h11 => "apriltag_36h11",
            crate::node_proto::TagFamily::Aruco4x4 => "aruco_4x4_50",
        }
    }

    #[cfg(feature = "vision")]
    fn pipeline_list_json(&self) -> String {
        let p = &self.pipeline;
        let state = if p.active { "running" } else { "stopped" };
        let mut out = String::with_capacity(512);
        out.push_str("{\"available\":true,\"reason\":null,\"plugins\":[\"styx\",\"eidos\"],\"graphs\":[{\"name\":");
        json::push_str(&mut out, &p.graph);
        out.push_str(",\"camera\":");
        json::push_str(&mut out, p.camera);
        out.push_str(",\"family\":");
        json::push_str(&mut out, p.family);
        out.push_str("}],\"runs\":[{\"run\":1,\"session\":\"default\",\"graph\":");
        json::push_str(&mut out, &p.graph);
        out.push_str(",\"state\":");
        json::push_str(&mut out, state);
        out.push_str("}],\"active\":");
        if p.active {
            out.push_str("{\"ok\":true,\"graph\":");
            json::push_str(&mut out, &p.graph);
            out.push_str(",\"run_id\":1,\"family\":");
            json::push_str(&mut out, p.family);
            let _ = write!(
                out,
                ",\"tracked\":true,\"pyramid_level\":{},\"tag_size_m\":0.1651,\"socket\":",
                p.decimate
            );
            json::push_str(&mut out, p.camera);
            out.push('}');
        } else {
            out.push_str("null");
        }
        out.push_str(",\"camera_socket\":");
        json::push_str(&mut out, p.camera);
        out.push('}');
        out
    }

    #[cfg(feature = "vision")]
    fn pipeline_catalog_json(after: &str) -> String {
        if !after.is_empty() {
            return String::from(
                "{\"available\":true,\"reason\":null,\"count\":7,\"nodes\":[],\"next\":null}",
            );
        }
        String::from(concat!(
            "{\"available\":true,\"reason\":null,\"count\":7,\"nodes\":[",
            "{\"id\":\"styx.source\",\"label\":\"Camera Input\",\"plugin\":\"styx\",\"category\":\"source\"},",
            "{\"id\":\"eidos:detectors.apriltag\",\"label\":\"AprilTag Detector\",\"plugin\":\"eidos\",\"category\":\"detectors\"},",
            "{\"id\":\"styx.blur\",\"label\":\"Box Blur 3x3\",\"plugin\":\"styx\",\"category\":\"filter\"},",
            "{\"id\":\"styx.sobel\",\"label\":\"Sobel Edges\",\"plugin\":\"styx\",\"category\":\"filter\"},",
            "{\"id\":\"styx.otsu\",\"label\":\"Otsu Threshold\",\"plugin\":\"styx\",\"category\":\"mask\"},",
            "{\"id\":\"styx.ccl\",\"label\":\"Connected Components\",\"plugin\":\"styx\",\"category\":\"detectors\"},",
            "{\"id\":\"styx.fast\",\"label\":\"FAST-9 Corners\",\"plugin\":\"styx\",\"category\":\"features\"}",
            "],\"next\":null}"
        ))
    }

    #[cfg(feature = "vision")]
    fn pipeline_activate(&mut self, args: &str) -> Result<String, String> {
        let name = json::member(args, "name")
            .and_then(json::as_str)
            .filter(|s| !s.is_empty());
        let fam_raw = json::member(args, "family")
            .and_then(json::as_str)
            .filter(|s| !s.is_empty());
        let family =
            match fam_raw {
                Some(raw) => Some(crate::node_proto::TagFamily::parse(&raw).ok_or_else(|| {
                    format!("board.pipeline.activate: unknown tag family `{raw}`")
                })?),
                None => None,
            };
        let decimate = json::member(args, "pyramid_level")
            .and_then(json::as_u64)
            .map(|v| (v.clamp(1, 4)) as u8);
        if let Some(n) = &name {
            self.pipeline.graph = n.clone();
        }
        if let Some(f) = family {
            self.pipeline.family = Self::pipeline_family_label(f);
        }
        if let Some(d) = decimate {
            self.pipeline.decimate = d;
        }
        self.pipeline.active = true;
        self.pipeline_cmd = Some(McuPipelineCmd::Activate {
            name,
            family,
            decimate,
            graph_spec: None,
        });
        let p = &self.pipeline;
        let mut out = String::from("{\"ok\":true,\"graph\":");
        json::push_str(&mut out, &p.graph);
        out.push_str(",\"run_id\":1,\"family\":");
        json::push_str(&mut out, p.family);
        let _ = write!(
            out,
            ",\"tracked\":true,\"pyramid_level\":{},\"tag_size_m\":0.1651,\"socket\":",
            p.decimate
        );
        json::push_str(&mut out, p.camera);
        out.push('}');
        Ok(out)
    }

    #[cfg(feature = "vision")]
    fn pipeline_deploy(&mut self, args: &str) -> Result<String, String> {
        let name = json::member(args, "name")
            .and_then(json::as_str)
            .filter(|s| !s.is_empty());
        let activate = json::member(args, "activate")
            .and_then(json::as_bool)
            .unwrap_or(true);
        let graph_spec = json::member(args, "graph_json")
            .and_then(json::as_str)
            .filter(|s| !s.is_empty());
        let fam_raw = json::member(args, "family")
            .and_then(json::as_str)
            .filter(|s| !s.is_empty());
        let family = match fam_raw {
            Some(raw) => Some(
                crate::node_proto::TagFamily::parse(&raw)
                    .ok_or_else(|| format!("board.pipeline.deploy: unknown tag family `{raw}`"))?,
            ),
            None => None,
        };
        let decimate = json::member(args, "pyramid_level")
            .and_then(json::as_u64)
            .map(|v| (v.clamp(1, 4)) as u8);
        if let Some(n) = &name {
            self.pipeline.graph = n.clone();
        }
        if let Some(f) = family {
            self.pipeline.family = Self::pipeline_family_label(f);
        }
        if let Some(d) = decimate {
            self.pipeline.decimate = d;
        }
        self.pipeline.active = activate;
        self.pipeline_cmd = Some(if activate {
            McuPipelineCmd::Activate {
                name,
                family,
                decimate,
                graph_spec,
            }
        } else {
            McuPipelineCmd::Stop
        });
        let p = &self.pipeline;
        let mut out = String::from("{\"ok\":true,\"diagnostics\":null,\"graph\":");
        json::push_str(&mut out, &p.graph);
        out.push_str(",\"run_id\":1,\"family\":");
        json::push_str(&mut out, p.family);
        let _ = write!(
            out,
            ",\"tracked\":true,\"pyramid_level\":{},\"tag_size_m\":0.1651,\"socket\":",
            p.decimate
        );
        json::push_str(&mut out, p.camera);
        out.push('}');
        Ok(out)
    }

    #[cfg(feature = "vision")]
    fn pipeline_patch(&mut self, args: &str) -> Result<String, String> {
        let name = json::member(args, "name")
            .and_then(json::as_str)
            .filter(|s| !s.is_empty());
        let fam_raw = json::member(args, "family")
            .and_then(json::as_str)
            .filter(|s| !s.is_empty());
        let family = match fam_raw {
            Some(raw) => Some(
                crate::node_proto::TagFamily::parse(&raw)
                    .ok_or_else(|| format!("board.pipeline.patch: unknown tag family `{raw}`"))?,
            ),
            None => None,
        };
        let decimate = json::member(args, "pyramid_level")
            .and_then(json::as_u64)
            .map(|v| (v.clamp(1, 4)) as u8);
        if let Some(n) = &name {
            self.pipeline.graph = n.clone();
        }
        if let Some(f) = family {
            self.pipeline.family = Self::pipeline_family_label(f);
        }
        if let Some(d) = decimate {
            self.pipeline.decimate = d;
        }
        if name.is_some() || family.is_some() || decimate.is_some() {
            self.pipeline_cmd = Some(McuPipelineCmd::Activate {
                name,
                family,
                decimate,
                graph_spec: None,
            });
        }
        let p = &self.pipeline;
        let mut out = String::from("{\"ok\":true,\"graph\":");
        json::push_str(&mut out, &p.graph);
        out.push_str(",\"run_id\":1,\"family\":");
        json::push_str(&mut out, p.family);
        let _ = write!(
            out,
            ",\"tracked\":true,\"pyramid_level\":{},\"tag_size_m\":0.1651}}",
            p.decimate
        );
        Ok(out)
    }

    #[cfg(feature = "vision")]
    fn pipeline_heatmap_json(&self) -> String {
        let p = &self.pipeline;
        let mut out = String::with_capacity(512);
        let _ = write!(out, "{{\"active\":{},\"graph\":", p.active);
        json::push_str(&mut out, &p.graph);
        out.push_str(",\"run_id\":1,\"family\":");
        json::push_str(&mut out, p.family);
        out.push_str(",\"heatmap\":[{\"node_id\":\"AprilTag Detector\",\"nodes\":[\"eidos:detectors.apriltag\"],\"step\":0,\"calls\":");
        let _ = write!(
            out,
            "{},\"timed_runs\":{},\"avg_us\":{},\"p50_us\":{},\"p90_us\":{},\"p99_us\":{},\"max_us\":{},\"pct_of_tick\":100,\"runs_per_sec\":",
            p.calls, p.calls, p.avg_us, p.p50_us, p.p90_us, p.p99_us, p.max_us
        );
        crate::push_tenths(&mut out, p.fps_x10 as i32);
        out.push_str("}],\"run\":{\"auto_step\":true,\"faults\":0,\"graph\":");
        json::push_str(&mut out, &p.graph);
        out.push_str(",\"nodes\":[\"styx.source\",\"eidos:detectors.apriltag\"],\"run\":1,\"session\":\"default\",\"state\":");
        json::push_str(&mut out, if p.active { "running" } else { "stopped" });
        let _ = write!(
            out,
            ",\"tick\":{}}},\"telemetry\":null,\"plan_explain\":null}}",
            p.calls
        );
        out
    }

    #[cfg(feature = "vision")]
    fn pipeline_detections_json(&self) -> String {
        let p = &self.pipeline;
        let mut out = String::with_capacity(512);
        let _ = write!(out, "{{\"active\":{},\"graph\":", p.active);
        json::push_str(&mut out, &p.graph);
        out.push_str(",\"run_id\":1,\"camera\":");
        json::push_str(&mut out, p.camera);
        out.push_str(",\"family\":");
        json::push_str(&mut out, p.family);
        let _ = write!(
            out,
            ",\"tracked\":true,\"sequence\":{},\"timestamp_ns\":{},\"frame_width\":{},\"frame_height\":{},\"rate_hz\":",
            p.seq,
            p.ts_ms.saturating_mul(1_000_000),
            p.width,
            p.height
        );
        crate::push_tenths(&mut out, p.fps_x10 as i32);
        let _ = write!(out, ",\"at_ms\":{},\"detections\":[", p.ts_ms);
        for (i, (id, corners)) in p.detections.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"id\":{id},\"corners\":[[{},{}],[{},{}],[{},{}],[{},{}]]}}",
                corners[0][0],
                corners[0][1],
                corners[1][0],
                corners[1][1],
                corners[2][0],
                corners[2][1],
                corners[3][0],
                corners[3][1]
            );
        }
        out.push_str("],\"poses\":[");
        let w = p.width.max(1) as f32;
        let h = p.height.max(1) as f32;
        let focal = 0.85 * if w > h { w } else { h };
        let calib = eidos_aruco::CameraCalibrationF32::pinhole(focal, focal, w * 0.5, h * 0.5);
        let mut pose_first = true;
        for &(id, corners) in &p.detections {
            let pts = [
                eidos_aruco::PointF {
                    x: corners[0][0] as f32,
                    y: corners[0][1] as f32,
                },
                eidos_aruco::PointF {
                    x: corners[1][0] as f32,
                    y: corners[1][1] as f32,
                },
                eidos_aruco::PointF {
                    x: corners[2][0] as f32,
                    y: corners[2][1] as f32,
                },
                eidos_aruco::PointF {
                    x: corners[3][0] as f32,
                    y: corners[3][1] as f32,
                },
            ];
            let Some(pose) = eidos_aruco::estimate_tag_pose_f32(u32::from(id), pts, &calib, 0.1651)
            else {
                continue;
            };
            if !pose_first {
                out.push(',');
            }
            pose_first = false;
            let [tx, ty, tz] = pose.translation;
            // `TagPose.rotation` is `[x, y, z, w]`; JSON `"quat"` is `[w, x, y, z]`.
            let [qx, qy, qz, qw] = pose.rotation;
            let to_milli = |v: f32| -> i32 {
                if v.is_finite() {
                    (v.clamp(-1000.0, 1000.0) * 1000.0) as i32
                } else {
                    0
                }
            };
            let _ = write!(out, "{{\"id\":{id},\"translation\":[");
            crate::push_milli(&mut out, to_milli(tx));
            out.push(',');
            crate::push_milli(&mut out, to_milli(ty));
            out.push(',');
            crate::push_milli(&mut out, to_milli(tz));
            out.push_str("],\"quat\":[");
            crate::push_milli(&mut out, to_milli(qw));
            out.push(',');
            crate::push_milli(&mut out, to_milli(qx));
            out.push(',');
            crate::push_milli(&mut out, to_milli(qy));
            out.push(',');
            crate::push_milli(&mut out, to_milli(qz));
            out.push_str("],\"reprojection_error\":0,\"ambiguity\":0}");
        }
        out.push_str("]}");
        out
    }
}

/// A gap between two link passes past this is a slow pass: the host's frames wait that long.
const SLOW_PASS_MS: u32 = 200;
/// Slow passes are told at most once in this long (with how many there were and the longest).
const SLOW_PASS_NOTE_MS: u32 = 10_000;

/// What the journal is told of the link's health: slow passes and what the pass before each answered, why a
/// session ended, the port's own counts and the board's memory.
#[derive(Default)]
struct LinkHealth {
    last_pass_ms: Option<u32>,
    /// The calls this pass answered (the pass before's, when a pass starts).
    calls: Vec<&'static str>,
    /// Slow passes since the last note: how many, the longest (and when it started, on the journal's clock, so the
    /// note lines up with what the board logged in it), and the calls the pass before it answered.
    slow: u32,
    slowest_ms: u32,
    slowest_from_ms: u32,
    slowest_after: Vec<&'static str>,
    last_note_ms: Option<u32>,
    /// Frames the decoder has taken, and when the newest came.
    frames: u32,
    last_frame_ms: u32,
    memory: Option<fn() -> String>,
}

impl LinkHealth {
    /// A pass starts at `now_ms`.
    fn pass<P: SerialPort>(&mut self, now_ms: u32, port: &P) {
        let calls = core::mem::take(&mut self.calls);
        let Some(last) = self.last_pass_ms.replace(now_ms) else {
            return;
        };
        let gap = now_ms.wrapping_sub(last);
        if gap > SLOW_PASS_MS {
            self.slow += 1;
            if gap > self.slowest_ms {
                self.slowest_ms = gap;
                self.slowest_from_ms = last;
                self.slowest_after = calls;
            }
        }
        let due = self
            .last_note_ms
            .is_none_or(|at| now_ms.wrapping_sub(at) >= SLOW_PASS_NOTE_MS);
        if self.slow > 0 && due {
            let after = if self.slowest_after.is_empty() {
                String::from("no call")
            } else {
                self.slowest_after.join(", ")
            };
            crate::log!(
                "[orion] {} link pass(es) over {SLOW_PASS_MS} ms; the longest {} ms (from {} to {} ms), after a pass that answered {after}{}",
                self.slow,
                self.slowest_ms,
                self.slowest_from_ms,
                self.slowest_from_ms.wrapping_add(self.slowest_ms),
                self.notes(port)
            );
            self.slow = 0;
            self.slowest_ms = 0;
            self.slowest_after.clear();
            self.last_note_ms = Some(now_ms);
        }
    }

    /// The port's counts and the board's memory, for a line of the journal.
    fn notes<P: SerialPort>(&self, port: &P) -> String {
        let mut out = String::new();
        if let Some(stats) = port.stats() {
            out.push_str(&format!(
                "; port: {} bytes read past the FIFO's count, {} lost",
                stats.uncounted, stats.lost
            ));
        }
        if let Some(memory) = self.memory {
            out.push_str("; ");
            out.push_str(&memory());
        }
        out
    }
}

/// The device: its session on the port, its actions and topics, and the calls behind them.
pub struct OrionLink {
    device: Box<StreamDevice<RX, TX>>,
    actions: Actions<MAX_ACTIONS>,
    topics: Topics<TOPIC_COUNT>,
    served: &'static [&'static Call],
    pub calls: Calls,
    answers: VecDeque<Answer>,
    tx: Box<[u8; TX]>,
    tx_len: usize,
    tx_pos: usize,
    fast_dirty: bool,
    restart_sent: bool,
    #[cfg(feature = "bench-panic")]
    panic_sent: bool,
    /// When the restart's (or panic's) answer was written, for [`ENDING_WAIT_MS`].
    ending_since_ms: Option<u32>,
    connected: bool,
    /// Where the user's settings are kept (`None`: the board keeps none).
    settings: Option<Box<dyn SettingsStore>>,
    /// What the journal is told of the link's health: see [`LinkHealth`].
    health: LinkHealth,
    /// The most an answer carries, in place of what the session allows: lets a test hand the link an answer it
    /// cannot send.
    #[cfg(test)]
    answer_max_override: Option<usize>,
}

impl OrionLink {
    /// The device for `identity`; it says hello on the first [`OrionLink::service`]. It keeps the user's settings
    /// in `settings` (`None`: the board keeps none): it takes what was kept now, before the link first speaks,
    /// and keeps each change from then on. Every loop that serves the board serves this link, so none can miss
    /// them.
    pub fn new(identity: Identity, settings: Option<Box<dyn SettingsStore>>) -> Self {
        let calls = Calls::new(identity);
        let name: &'static str = Box::leak(calls.name().to_string().into_boxed_str());
        let served: Vec<&'static Call> = calls.served().collect();
        assert!(served.len() <= MAX_ACTIONS, "more calls than MAX_ACTIONS");
        let served: &'static [&'static Call] = Box::leak(served.into_boxed_slice());
        let specs: Vec<ActionSpec> = served
            .iter()
            .map(|call| ActionSpec::on_resource(call.name, name, call.summary))
            .collect();
        let specs: &'static [ActionSpec] = Box::leak(specs.into_boxed_slice());
        let topic = |suffix: &str, max_payload: u32| TopicSpec {
            name: Box::leak(format!("{name}.{suffix}").into_boxed_str()),
            fields: &TOPIC_FIELDS,
            history: 2,
            expiry_ms: 0,
            max_payload,
        };
        let topics: &'static [TopicSpec; TOPIC_COUNT] = Box::leak(Box::new([
            topic("board_fast", 2048),
            topic("board", 1024),
            topic("settings", 512),
            topic("imu", 2560),
        ]));
        crate::log!(
            "[orion] device {name}: {} actions, {TOPIC_COUNT} topics",
            served.len()
        );
        let mut link = Self {
            device: Box::new(StreamDevice::new(DeviceConfig::new(name))),
            actions: Actions::from_slice(specs),
            topics: Topics::new(topics),
            served,
            calls,
            answers: VecDeque::new(),
            #[cfg(test)]
            answer_max_override: None,
            tx: Box::new([0; TX]),
            tx_len: 0,
            tx_pos: 0,
            fast_dirty: false,
            restart_sent: false,
            ending_since_ms: None,
            #[cfg(feature = "bench-panic")]
            panic_sent: false,
            connected: false,
            settings: None,
            health: LinkHealth::default(),
        };
        link.keep_settings_in(settings);
        #[cfg(feature = "esp-memory")]
        link.note_memory_with(crate::esp::memory::note);
        #[cfg(feature = "esp-panic")]
        if let Some(text) = crate::esp::panic::take() {
            link.previous_boot_panicked(text);
        }
        link
    }

    /// The boot before ended in a panic, whose text is `text`: the journal says so, and the `board` topic serves it
    /// as `last_panic` in every sample of this boot. The record is gone once taken: a clean boot after this one
    /// has none.
    pub fn previous_boot_panicked(&mut self, text: String) {
        crate::log!("[MCU] previous boot panicked: {text}");
        self.calls.last_panic = Some(text);
        self.calls.board_dirty = true;
    }

    /// Keeps the board's firmware slots in `store`: the `board.slots.*` calls and the `board` topic's `slots`.
    pub fn keep_slots_in(&mut self, store: Box<dyn SlotStore>) {
        self.calls.keep_slots_in(store);
    }

    /// Takes what `store` kept as the user's settings, and keeps them there from now on.
    fn keep_settings_in(&mut self, store: Option<Box<dyn SettingsStore>>) {
        let Some(mut store) = store else {
            crate::log!(
                "WARNING: no settings store (no `nvs` partition): settings are not kept across a restart"
            );
            return;
        };
        let mut buf = alloc::vec![0u8; crate::SETTINGS_STORED_MAX];
        let n = store.load(&mut buf);
        if n > 0 {
            let taken = core::str::from_utf8(&buf[..n])
                .map_err(|_| String::from("not UTF-8"))
                .and_then(|text| self.calls.restore_settings(text));
            match taken {
                Ok(()) => crate::log!("[MCU] settings kept across the restart taken ({n} bytes)"),
                Err(error) => crate::log!("WARNING: the kept settings were not taken: {error}"),
            }
        }
        self.settings = Some(store);
    }

    /// Keeps the user's choices, once after each change.
    fn store_settings(&mut self) {
        let Some(chosen) = self.calls.take_settings_to_store() else {
            return;
        };
        // A board without a store said so once, when the link started.
        if let Some(store) = self.settings.as_mut()
            && !store.store(chosen.as_bytes())
        {
            crate::log!("WARNING: settings not kept across a restart: the store's write failed");
        }
    }

    /// The device's name.
    pub fn name(&self) -> &str {
        self.calls.name()
    }

    /// Whether a host has the device's session now.
    pub fn connected(&self) -> bool {
        self.connected
    }

    /// What the board says of its memory (free bytes and the largest free block of each heap), for the
    /// journal's lines on the link's health.
    pub fn note_memory_with(&mut self, note: fn() -> String) {
        self.health.memory = Some(note);
    }

    /// The loop's newest telemetry, published on `board_fast` on the next pass.
    pub fn set_telemetry(&mut self, board_fast: String, readings: Vec<(&'static str, String)>) {
        self.calls.set_telemetry(board_fast, readings);
        self.fast_dirty = true;
    }

    /// Updates the JSON array of physical hardware entries returned by `board.hardware` and `controller.status`.
    pub fn set_hardware_array_json(&mut self, hardware_array_json: String) {
        self.calls.set_hardware_array_json(hardware_array_json);
    }

    /// Updates the live vision pipeline snapshot served by `board.pipeline.*`.
    #[cfg(feature = "vision")]
    pub fn set_pipeline_state(&mut self, state: McuPipelineState) {
        self.calls.set_pipeline_state(state);
    }

    /// One pass: reads what came, answers calls, keeps the session, publishes and writes what fits. Never waits.
    pub fn service<P: SerialPort>(&mut self, port: &mut P, now_ms: u32) -> Requests {
        // A slot on trial runs its loop: its watchdog is fed.
        #[cfg(feature = "esp-flash")]
        crate::esp::feed_trial_watchdog();
        self.calls.now_ms = now_ms;
        self.health.pass(now_ms, port);
        let mut runs: Vec<(usize, u64, Vec<u8>)> = Vec::new();
        let mut rx = [0u8; 256];
        loop {
            let n = port.read(&mut rx);
            if n == 0 {
                break;
            }
            let (actions, topics) = (&mut self.actions, &mut self.topics);
            let (mut fast_open, mut board_open, mut settings_open) = (false, false, false);
            self.device.receive(&rx[..n], |_, frame| {
                match topics.handle(frame) {
                    TopicHeard::Open { topic } | TopicHeard::Demand { topic, .. } => match topic {
                        TOPIC_BOARD_FAST => fast_open = true,
                        TOPIC_BOARD => board_open = true,
                        TOPIC_SETTINGS => settings_open = true,
                        _ => {}
                    },
                    TopicHeard::Refused { topic, code } => {
                        crate::log!("[orion] topic {topic} refused (code {code})");
                    }
                    _ => {}
                }
                match actions.handle(frame) {
                    ActionHeard::Run {
                        action, call, args, ..
                    } => runs.push((action, call, args.to_vec())),
                    ActionHeard::Refused { action, code } => {
                        crate::log!("[orion] action {action} refused (code {code})");
                    }
                    _ => {}
                }
            });
            self.fast_dirty |= fast_open;
            self.calls.board_dirty |= board_open;
            self.calls.settings_dirty |= settings_open;
        }
        let frames = self.device.rx_stats().frames;
        if frames != self.health.frames {
            self.health.frames = frames;
            self.health.last_frame_ms = now_ms;
        }

        let mut requests = Requests::default();
        self.calls.answer_max = self
            .device
            .link
            .max_frame()
            .min(TX)
            .saturating_sub(ANSWER_OVERHEAD);
        #[cfg(test)]
        if let Some(max) = self.answer_max_override {
            self.calls.answer_max = max;
        }
        let answer_max = self.calls.answer_max;
        for (action, call, args) in runs {
            let Some(spec) = self.served.get(action) else {
                continue;
            };
            let args = core::str::from_utf8(&args).unwrap_or("\u{FFFD}");
            self.health.calls.push(spec.name);
            let result = self.calls.answer(spec.name, args);
            let then = match spec.name {
                _ if result.is_err() => Then::Nothing,
                "board.software.restart" => Then::Restart,
                _ if core::mem::take(&mut self.calls.restart_after) => Then::Restart,
                #[cfg(feature = "bench-panic")]
                "support.panic" => Then::Panic,
                _ => Then::Nothing,
            };
            let (outcome, output, detail) = match result {
                Ok(json) if json.len() > answer_max => (
                    Outcome::Failed,
                    Vec::new(),
                    format!(
                        "{}: the answer has {} bytes, more than the {answer_max} an answer of this session carries",
                        spec.name,
                        json.len()
                    ),
                ),
                Ok(json) => (Outcome::Succeeded, json.into_bytes(), String::new()),
                Err(error) => (Outcome::Failed, Vec::new(), error),
            };
            self.answers.push_back(Answer {
                call,
                outcome,
                output,
                detail,
                then,
                stand_in: false,
            });
        }
        requests.locate = core::mem::take(&mut self.calls.locate);
        requests.led_override = core::mem::take(&mut self.calls.led_override);
        #[cfg(feature = "vision")]
        {
            requests.pipeline_cmd = core::mem::take(&mut self.calls.pipeline_cmd);
        }
        self.store_settings();

        self.device.link.poll(now_ms);
        while let Some(event) = self.device.link.next_event() {
            match event {
                Event::Connected { .. } => {
                    self.connected = true;
                    self.calls.board_dirty = true;
                    self.calls.settings_dirty = true;
                    self.fast_dirty = true;
                    crate::log!("[orion] connected as {}", self.calls.name());
                }
                Event::Disconnected => {
                    self.connected = false;
                    self.answers.clear();
                    let rx = self.device.rx_stats();
                    crate::log!(
                        "[orion] disconnected: the last frame from the host came {} ms ago; {} frames in, {} CRC \
                         errors, {} framing errors, {} overflows{}",
                        now_ms.wrapping_sub(self.health.last_frame_ms),
                        rx.frames,
                        rx.crc_errors,
                        rx.framing_errors,
                        rx.overflows,
                        self.health.notes(port)
                    );
                }
                Event::Rejected(reason) => {
                    crate::log!("[orion] rejected: {reason:?}");
                }
            }
        }
        self.flush(port);
        self.topics.poll(&mut self.device.link, now_ms);
        self.flush(port);
        self.actions.poll(&mut self.device.link, now_ms);
        self.flush(port);

        while let Some(answer) = self.answers.front() {
            let sent = self.actions.finish(
                &mut self.device.link,
                answer.call,
                answer.outcome,
                &answer.output,
                &answer.detail,
            );
            match sent {
                Err(SendError::Busy) => break,
                // An answer the link cannot send is never dropped in silence: the caller waits for it, so it gets
                // a short error in its place, which frees its call and says why.
                Err(error) if !answer.stand_in => {
                    crate::log!(
                        "[orion] answer to call {} not sent ({error:?}): an error goes in its place",
                        answer.call
                    );
                    let answer = self.answers.front_mut().expect("front");
                    let bytes = answer.output.len() + answer.detail.len();
                    answer.outcome = Outcome::Failed;
                    answer.output = Vec::new();
                    answer.detail =
                        format!("the answer ({bytes} bytes) could not be sent: {error:?}");
                    answer.stand_in = true;
                    continue;
                }
                Err(error) => crate::log!("[orion] answer to call {} lost: {error:?}", answer.call),
                Ok(_) => {}
            }
            let answer = self.answers.pop_front().expect("front");
            self.restart_sent |= answer.then == Then::Restart;
            #[cfg(feature = "bench-panic")]
            {
                self.panic_sent |= answer.then == Then::Panic;
            }
            self.flush(port);
        }

        // Once a restart's answer is out (or the bench build's panic's), nothing more is published: what waits must
        // leave for the restart to come, and on a port slower than the topics (the S3-3.16's loop at 45 Hz behind
        // `board_fast` at 20 Hz) it never would.
        let ending = self.restart_sent;
        #[cfg(feature = "bench-panic")]
        let ending = ending || self.panic_sent;
        let time_ns = u64::from(now_ms) * 1_000_000;
        if !ending
            && self.calls.board_dirty
            && self.publish(TOPIC_BOARD, time_ns, self.calls.board_json(), port)
        {
            self.calls.board_dirty = false;
        }
        if !ending
            && self.calls.settings_dirty
            && self.publish(TOPIC_SETTINGS, time_ns, self.calls.settings_json(), port)
        {
            self.calls.settings_dirty = false;
        }
        if !ending && self.fast_dirty {
            self.fast_dirty = match self.calls.board_fast_json().map(str::to_string) {
                Some(fast) => !self.publish(TOPIC_BOARD_FAST, time_ns, fast, port),
                None => false,
            };
        }
        // The IMU's batches, oldest first, while the link takes them; with the topic not open nobody reads them.
        while !ending && let Some(batch) = self.calls.imu.front() {
            match self.topics.publish(&mut self.device.link, TOPIC_IMU, 0, time_ns, batch.as_bytes()) {
                Ok(_) => {
                    self.calls.imu.pop();
                    self.flush(port);
                }
                Err(PublishError::Link(SendError::Busy | SendError::NotConnected)) => break,
                Err(PublishError::NotOpen) => self.calls.imu.pop(),
                Err(error) => {
                    crate::log!("[orion] an IMU batch not published: {error:?}");
                    self.calls.imu.pop();
                }
            }
        }

        // The restart waits until its answer has left the board, and so does the bench build's panic, but no longer
        // than ENDING_WAIT_MS.
        if ending && self.ending_since_ms.is_none() {
            self.ending_since_ms = Some(now_ms);
        }
        let waited = self
            .ending_since_ms
            .is_some_and(|since| now_ms.wrapping_sub(since) >= ENDING_WAIT_MS);
        let gone = (self.tx_pos == self.tx_len && port.sent()) || waited;
        if self.restart_sent && gone {
            requests.restart = true;
        }
        #[cfg(feature = "bench-panic")]
        if self.panic_sent && gone {
            panic!("support.panic: a panic asked for on purpose (a bench build)");
        }
        requests
    }

    /// Publishes `data` on `topic`; `true` once it went, or when it never can (not taken, too big).
    fn publish<P: SerialPort>(
        &mut self,
        topic: usize,
        time_ns: u64,
        data: String,
        port: &mut P,
    ) -> bool {
        match self
            .topics
            .publish(&mut self.device.link, topic, 0, time_ns, data.as_bytes())
        {
            Ok(_) => {
                self.flush(port);
                true
            }
            Err(
                PublishError::NotOpen
                | PublishError::Link(SendError::Busy | SendError::NotConnected),
            ) => false,
            Err(error) => {
                crate::log!("[orion] topic {topic}: {error:?} ({} bytes)", data.len());
                true
            }
        }
    }

    /// Drains any pending TX bytes into `port` without blocking. Called from extra points in the
    /// frame loop (e.g. after detection and after draw) so non-blocking 64-byte USB FIFOs stay fed
    /// multiple times per frame without ever spinning.
    pub fn flush_port<P: SerialPort>(&mut self, port: &mut P) {
        self.flush(port);
    }

    /// Writes what the port takes of the frames waiting to go out.
    fn flush<P: SerialPort>(&mut self, port: &mut P) {
        loop {
            if self.tx_pos == self.tx_len {
                self.tx_len = self.device.transmit(&mut self.tx[..]);
                self.tx_pos = 0;
                if self.tx_len == 0 {
                    return;
                }
            }
            let n = port.write(&self.tx[self.tx_pos..self.tx_len]);
            if n == 0 {
                return;
            }
            self.tx_pos += n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: Identity = Identity {
        board: "esp32-c5-147",
        shown: "ESP32-C5 1.47",
        chip: "esp32c5",
        chip_id: 0x0011_2233_4455,
        modules: &[Module::Core, Module::Board],
        can_restart: true,
    };

    const QMI: ImuFacts = ImuFacts {
        part: "QMI8658",
        accel: true,
        gyro: true,
        mag: false,
    };

    fn imu_calls() -> Calls {
        let mut calls = Calls::new(Identity {
            modules: &[Module::Core, Module::Board, Module::Imu],
            ..ID
        });
        calls.set_imu(Some(QMI), 100.0);
        calls
    }

    /// An accelerometer calibration: 0.1 m/s² off z, the matrix 1.01 on x.
    const ACCEL_SET: &str = r#"{"sensor":"accel","settings":{"accel_cal_offset_x":0,"accel_cal_offset_y":0,"accel_cal_offset_z":0.1,"accel_cal_matrix_xx":1.01,"accel_cal_matrix_xy":0,"accel_cal_matrix_xz":0,"accel_cal_matrix_yx":0,"accel_cal_matrix_yy":1,"accel_cal_matrix_yz":0,"accel_cal_matrix_zx":0,"accel_cal_matrix_zy":0,"accel_cal_matrix_zz":1}}"#;

    #[test]
    fn imu_calibration_is_got_set_kept_across_a_restart_and_cleared() {
        let mut calls = imu_calls();
        let got = calls.answer("imu.calibration.get", "").unwrap();
        assert!(
            got.starts_with(r#"{"sensors":{"accel":{"present":true,"part":"QMI8658","cal_id":0,"keys":{}},"gyro":{"present":true"#),
            "{got}"
        );
        assert!(got.contains(r#""mag":{"present":false,"part":null,"cal_id":0,"keys":{}}"#), "{got}");
        assert!(got.ends_with(r#""mode":"6axis","file":null,"health":null}"#), "{got}");
        assert_eq!(calls.take_imu_cal(), None, "nothing changed");

        let set = calls.answer("imu.calibration.set", ACCEL_SET).unwrap();
        let cal = calls.take_imu_cal().expect("the loop takes the change");
        let id = cal.id(Sensor::Accel);
        assert_ne!(id, 0);
        assert!(set.contains(&format!(r#""accel":{{"present":true,"part":"QMI8658","cal_id":{id},"keys":{{"accel_cal_offset_x":0,"#)), "{set}");
        assert!(set.contains(r#""accel_cal_offset_z":0.1,"accel_cal_matrix_xx":1.01,"#), "{set}");

        // Kept with the settings, under its own names, and taken again at the next start.
        let kept = calls.take_settings_to_store().expect("a change is kept");
        assert!(kept.starts_with(r#"{"accel_cal_offset_x":0,"#), "{kept}");
        let mut back = imu_calls();
        back.restore_settings(&kept).unwrap();
        assert_eq!(back.take_imu_cal(), Some(cal));
        assert_eq!(back.answer("imu.calibration.get", "").unwrap(), set);

        let cleared = calls.answer("imu.calibration.clear", r#"{"sensor":"accel"}"#).unwrap();
        assert_eq!(cleared, got, "uncalibrated again");
        assert_eq!(calls.take_imu_cal(), Some(ImuCal::default()));
        assert_eq!(calls.take_settings_to_store().as_deref(), Some("{}"));
    }

    #[test]
    fn a_refused_imu_calibration_changes_nothing() {
        let mut calls = imu_calls();
        let some = r#"{"sensor":"gyro","settings":{"gyro_cal_offset_x":0.01}}"#;
        let e = calls.answer("imu.calibration.set", some).unwrap_err();
        assert!(e.contains("gyro_cal_offset_y"), "{e}: the first missing");
        let flat = ACCEL_SET.replace(r#""accel_cal_matrix_xx":1.01"#, r#""accel_cal_matrix_xx":0.1"#);
        let e = calls.answer("imu.calibration.set", &flat).unwrap_err();
        assert!(e.contains("determinant"), "{e}");
        let e = calls.answer("imu.calibration.set", r#"{"sensor":"mag","settings":{}}"#).unwrap_err();
        assert!(e.contains("no mag sensor"), "{e}");
        let e = calls.answer("imu.calibration.set", r#"{"sensor":"accel","settings":{}}"#).unwrap_err();
        assert!(e.contains("imu.calibration.clear"), "{e}");
        assert_eq!(calls.take_imu_cal(), None);
        assert_eq!(calls.take_settings_to_store(), None);
    }

    #[test]
    fn the_imu_stream_starts_with_a_lease_and_a_board_without_an_imu_refuses_it() {
        let mut calls = imu_calls();
        calls.now_ms = 1000;
        assert!(!calls.imu_streaming());
        let started = calls.answer("imu.stream.start", r#"{"lease_ms":2000}"#).unwrap();
        assert_eq!(
            started,
            r#"{"lease_ms":2000,"sensors":{"accel":{"hz":100,"unit":"m/s2","cal_id":0},"gyro":{"hz":100,"unit":"rad/s","cal_id":0},"mag":null}}"#
        );
        assert!(calls.imu_streaming());
        calls.now_ms = 3000;
        assert!(!calls.imu_streaming(), "the lease ran out");
        calls.answer("imu.stream.start", "").unwrap();
        assert!(calls.imu_streaming());
        calls.answer("imu.stream.stop", "").unwrap();
        assert!(!calls.imu_streaming());

        let mut none = imu_calls();
        none.set_imu(None, 100.0);
        assert!(none.answer("imu.stream.start", "").unwrap_err().contains("no IMU"));
        let got = none.answer("imu.calibration.get", "").unwrap();
        assert!(got.contains(r#""accel":{"present":false,"part":null"#), "{got}");
        assert!(got.contains(r#""mode":null"#), "{got}");
    }

    #[test]
    fn the_name_is_the_board_and_its_chip_id() {
        assert_eq!(ID.device_name(), "helios-esp32-c5-147-001122334455");
        let odd = Identity {
            board: "a b/c",
            chip_id: u64::MAX,
            ..ID
        };
        assert_eq!(odd.device_name(), "helios-a-b-c-ffffffffffff");
    }

    #[test]
    fn the_calls_of_the_stated_modules_are_served_and_others_refused() {
        let mut calls = Calls::new(Identity {
            modules: &[Module::Core],
            ..ID
        });
        assert!(calls.served().all(|call| call.module == Module::Core));
        // The core module's ten calls, and a bench build's `support.panic`.
        assert_eq!(
            calls.served().count(),
            10 + usize::from(cfg!(feature = "bench-panic"))
        );
        assert!(
            calls
                .answer("board.locate", "")
                .unwrap_err()
                .contains("not on this board")
        );
        assert!(calls.answer("nope", "").unwrap_err().contains("no call"));
        assert!(
            calls
                .answer("scan.now", "[1]")
                .unwrap_err()
                .contains("not a JSON object")
        );
        assert_eq!(calls.answer("scan.now", "").as_deref(), Ok("null"));
    }

    #[test]
    fn settings_take_known_members_nulls_reset_and_bad_types_fail() {
        let mut calls = Calls::new(ID);
        calls.settings_dirty = false;
        calls
            .answer(
                "settings.set",
                r#"{"theme":"light","keep_last":7,"other":1}"#,
            )
            .unwrap();
        assert!(calls.settings_dirty);
        assert_eq!(
            calls.settings_json(),
            r#"{"theme":"light","keep_last":7,"security":false,"channel":"stable","brightness":100}"#
        );
        assert_eq!(
            calls.take_settings_to_store().as_deref(),
            Some(r#"{"theme":"light","keep_last":7}"#),
            "the board keeps what a user chose"
        );
        assert_eq!(calls.take_settings_to_store(), None, "once");
        calls.answer("settings.set", r#"{"theme":null}"#).unwrap();
        assert!(calls.settings_json().starts_with(r#"{"theme":"dark""#));
        assert_eq!(
            calls.take_settings_to_store().as_deref(),
            Some(r#"{"keep_last":7}"#),
            "a null drops the choice"
        );

        calls
            .answer("settings.set", r#"{"brightness":20}"#)
            .unwrap();
        assert_eq!(calls.brightness(), 20);
        for bad in [
            r#"{"brightness":101}"#,
            r#"{"brightness":-1}"#,
            r#"{"brightness":"x"}"#,
        ] {
            assert!(calls.answer("settings.set", bad).is_err(), "{bad}");
        }
        assert!(
            calls
                .answer("settings.set", r#"{"theme":"light","brightness":400}"#)
                .is_err()
        );
        assert!(
            calls.settings_json().starts_with(r#"{"theme":"dark""#),
            "a refused set changes nothing"
        );
        let kept = calls.take_settings_to_store().unwrap();
        let mut back = Calls::new(ID);
        back.restore_settings(&kept).unwrap();
        assert_eq!(back.brightness(), 20);
        assert_eq!(
            back.settings_json(),
            calls.settings_json(),
            "what was kept comes back"
        );
        assert_eq!(
            back.take_settings_to_store(),
            None,
            "restoring is not a change to keep"
        );
        assert!(
            calls
                .answer("settings.set", r#"{"keep_last":"x"}"#)
                .is_err()
        );
        assert!(
            calls.settings_json().contains(r#""keep_last":7"#),
            "a failed set changes nothing"
        );
    }

    #[test]
    fn snapshot_status_and_the_board_topic_say_who_the_board_is() {
        let mut calls = Calls::new(ID);
        calls.set_telemetry(r#"{"ts_ms":1}"#.into(), alloc::vec![("fps", "30.0".into())]);
        let snap = calls.answer("snapshot", "").unwrap();
        assert!(snap.contains(r#""mode":"real""#));
        assert!(snap.contains(r#""board_fast:helios-esp32-c5-147-001122334455":{"ts_ms":1}"#));
        assert!(snap.contains(r#""modules":["core","board"]"#));
        let status = calls.answer("controller.status", "{}").unwrap();
        assert!(status.contains(r#""node_name":"helios-esp32-c5-147-001122334455""#));
        assert!(status.contains(r#"{"name":"fps","value":"30.0"}"#));
        assert!(json::for_each_member(&status, |_, _| {}));
    }

    #[test]
    fn the_journal_follows_its_cursor() {
        let _log = crate::log::test_guard();
        let mut calls = Calls::new(ID);
        crate::log!("journal line one");
        let first = calls
            .answer("board.journal", r#"{"lines":100000}"#)
            .unwrap();
        assert!(first.contains("journal line one"));
        let cursor = json::member(&first, "cursor")
            .and_then(json::as_str)
            .unwrap();
        let again = calls
            .answer("board.journal", &format!(r#"{{"after":"{cursor}"}}"#))
            .unwrap();
        assert!(!again.contains("journal line one"));
        assert!(calls.answer("board.journal", r#"{"after":"x"}"#).is_err());
        assert_eq!(
            calls
                .answer("board.journal", r#"{"unit":"other"}"#)
                .as_deref(),
            Ok(NO_LINES)
        );
        assert_eq!(
            calls.answer("board.journal.units", "").as_deref(),
            Ok(r#"{"units":["helios-mcu"]}"#)
        );
    }

    /// The answer's string member `key`, or `None` when it is null.
    fn text_member(answer: &str, key: &str) -> Option<String> {
        json::member(answer, key).and_then(json::as_str)
    }

    #[test]
    fn a_full_log_comes_in_pages_that_fit_an_answer() {
        let _log = crate::log::test_guard();
        let mut calls = Calls::new(ID);
        // Lines of the longest kind fill the whole log: more than one answer holds.
        for i in 0..(crate::log::LOG_BYTES / crate::log::LINE_MAX + 4) {
            crate::log!("page-test {i:04} {}", "x".repeat(crate::log::LINE_MAX));
        }
        for call in ["board.journal", "board.logs.fetch", "support.logs"] {
            let answer = calls.answer(call, "{}").unwrap();
            assert!(
                answer.len() <= calls.answer_max(),
                "{call}: {} bytes",
                answer.len()
            );
            assert!(
                answer.contains(r#""truncated":true"#),
                "{call} says it was cut"
            );
        }

        // Back through the journal with `older`, to the oldest line kept: every page fits and none repeats.
        let mut seen = Vec::new();
        let mut before = String::new();
        loop {
            let page = calls
                .answer("board.journal", &format!(r#"{{"before":"{before}"}}"#))
                .unwrap();
            assert!(page.len() <= calls.answer_max());
            let mut lines = Vec::new();
            json::for_each_member(&page, |key, value| {
                if key == "entries" {
                    json::for_each_element(value, |entry| {
                        lines.push(text_member(entry, "text").unwrap());
                    });
                }
            });
            if lines.is_empty() {
                // Lines other tests wrote meanwhile pushed out the ones before this page: nothing is older.
                assert_eq!(text_member(&page, "older"), None, "{page}");
                break;
            }
            lines.extend(seen);
            seen = lines;
            match text_member(&page, "older") {
                Some(older) => before = older,
                None => break,
            }
        }
        // Other tests write to the log too: these look only at this test's lines.
        let ours = |lines: &[String]| -> Vec<String> {
            lines
                .iter()
                .filter(|line| line.starts_with("page-test"))
                .cloned()
                .collect()
        };
        let seen = ours(&seen);
        assert!(seen.len() > 1);
        let mut ordered = seen.clone();
        ordered.sort();
        ordered.dedup();
        assert_eq!(ordered, seen, "in order, no line twice");

        // Following from the start with `next` gives the same lines.
        let mut followed = Vec::new();
        let mut after = "0".to_string();
        loop {
            let page = calls
                .answer("board.journal", &format!(r#"{{"after":"{after}"}}"#))
                .unwrap();
            let mut got = 0;
            json::for_each_member(&page, |key, value| {
                if key == "entries" {
                    json::for_each_element(value, |entry| {
                        followed.push(text_member(entry, "text").unwrap());
                        got += 1;
                    });
                }
            });
            if got == 0 {
                break;
            }
            after = text_member(&page, "next").unwrap();
        }
        // The same lines as paging back, but for the oldest of them, which lines other tests wrote meanwhile may
        // have pushed out of the log.
        let followed = ours(&followed);
        assert!(!followed.is_empty());
        assert!(
            seen.ends_with(&followed),
            "following reads the lines paging back read: {followed:?}"
        );
        assert!(
            calls
                .answer("board.logs.fetch", r#"{"before":"nope"}"#)
                .is_err()
        );
        assert!(
            calls
                .answer("board.journal", r#"{"after":"1","before":"9"}"#)
                .is_err()
        );
    }

    #[test]
    fn a_board_that_cannot_restart_says_so() {
        let mut calls = Calls::new(Identity {
            can_restart: false,
            ..ID
        });
        assert!(calls.answer("board.software.restart", "").is_err());
        assert_eq!(
            Calls::new(ID)
                .answer("board.software.restart", "")
                .as_deref(),
            Ok("null")
        );
    }

    /// The serial port, its other end played by the test.
    #[derive(Default)]
    struct Wire {
        to_board: VecDeque<u8>,
        from_board: Vec<u8>,
        /// The most bytes the port carries in one pass of the loop (the S3-3.16's USB at its 45 Hz loop), when set.
        per_pass: Option<usize>,
        /// What the port carried in this pass.
        this_pass: usize,
        /// The port says its bytes have not left yet (a UART still shifting them out, or a host that stopped
        /// reading).
        held: bool,
    }

    impl SerialPort for Wire {
        fn read(&mut self, buf: &mut [u8]) -> usize {
            let n = buf.len().min(self.to_board.len());
            for (slot, byte) in buf.iter_mut().zip(self.to_board.drain(..n)) {
                *slot = byte;
            }
            n
        }

        fn write(&mut self, bytes: &[u8]) -> usize {
            // A small port, so a frame goes out over several passes.
            let room = self.per_pass.map_or(64, |most| most.saturating_sub(self.this_pass));
            let n = bytes.len().min(64).min(room);
            self.from_board.extend_from_slice(&bytes[..n]);
            self.this_pass += n;
            n
        }

        fn sent(&self) -> bool {
            !self.held
        }
    }

    /// A host on the other end of the wire: welcomes the board, answers its pings and registrations.
    struct TestHost {
        host: orion_device_host::Host,
        wire: Wire,
        now: u32,
        registered: usize,
    }

    impl TestHost {
        /// Ten milliseconds on: one pass of the board's loop, the host answering what came. Gives the frames
        /// the host does not answer itself.
        fn pass(&mut self, link: &mut OrionLink) -> (Requests, Vec<orion_device_host::Sent>) {
            use orion_wire::kind;
            self.now += 10;
            self.wire.this_pass = 0;
            let requests = link.service(&mut self.wire, self.now);
            let mut rest = Vec::new();
            for sent in self.host.read(&core::mem::take(&mut self.wire.from_board)) {
                match sent.kind() {
                    kind::PING => {
                        let ping: orion_msg_session::Ping = sent.body();
                        let pong = self.host.frame(&orion_msg_session::Pong {
                            now_ms: ping.now_ms,
                        });
                        self.wire.to_board.extend(pong);
                    }
                    kind::ACTION_REGISTER => {
                        self.registered += 1;
                        let done = self.host.frame(&orion_msg_actions::Registered {
                            request_seq: sent.seq(),
                        });
                        self.wire.to_board.extend(done);
                    }
                    kind::TOPIC_DECLARE => {
                        // The host takes every topic, as Atlas's board page does.
                        let opened = self.host.frame(&orion_msg_topics::Opened {
                            request_seq: sent.seq(),
                            handle: u32::from(sent.seq()),
                            shared_memory: false,
                            ring_bytes: 0,
                            boot: 0,
                        });
                        self.wire.to_board.extend(opened);
                    }
                    kind::HELLO | kind::PONG => {}
                    _ => rest.push(sent),
                }
            }
            (requests, rest)
        }

        /// Runs `name` with `args` as call `call`; gives its outcome and output, or its detail.
        fn run(
            &mut self,
            link: &mut OrionLink,
            call: u64,
            name: &str,
            args: &str,
        ) -> Result<String, String> {
            let claim = orion_msg_actions::Claim {
                call,
                name: name.parse().expect("a name"),
                target: orion_msg_actions::Target::Resource(link.name().parse().expect("a name")),
                args: orion_wire::Bytes(args.as_bytes()),
                deadline_ms: 2_000,
                caller: "operator:test",
                session: 1,
                detached: false,
                kept: false,
            };
            let bytes = self.host.frame(&claim);
            self.wire.to_board.extend(bytes);
            for _ in 0..50 {
                for sent in self.pass(link).1 {
                    if sent.kind() == orion_wire::kind::ACTION_RESULT {
                        let result: orion_msg_actions::ActionResult<'_> = sent.body();
                        assert_eq!(result.call, call);
                        return match format!("{:?}", result.outcome).as_str() {
                            "Succeeded" => {
                                Ok(String::from_utf8(result.output.0.to_vec()).expect("UTF-8"))
                            }
                            _ => Err(result.detail.to_string()),
                        };
                    }
                }
            }
            let mut lost = Vec::new();
            crate::log::for_each_after(0, usize::MAX, |line| {
                if line.text.contains("[orion]") {
                    lost.push(line.text.clone());
                }
            });
            panic!("no result for {name}: {lost:?}");
        }
    }

    /// A shipping build has no way to panic on purpose.
    #[cfg(not(feature = "bench-panic"))]
    #[test]
    fn a_shipping_build_has_no_panic_call() {
        let mut calls = Calls::new(ID);
        assert!(calls.served().all(|call| call.name != "support.panic"));
        assert!(calls.answer("support.panic", "").is_err());
    }

    /// A panic that ended the boot before is said in the journal and served as the `board` topic's `last_panic`
    /// for the whole boot: a subscriber there from the start and one that comes late (it opens the board long
    /// after, as Atlas's board page does) both see it, in every sample.
    #[test]
    fn the_panic_before_the_restart_is_in_every_board_sample_of_the_boot() {
        const TEXT: &str = "panicked at src/orion.rs:42:9:\nsupport.panic\nbacktrace: 0x42001234";
        let _log = crate::log::test_guard();
        let mut link = OrionLink::new(ID, None);
        link.previous_boot_panicked(TEXT.into());
        let mut said = false;
        crate::log::for_each_after(0, usize::MAX, |line| {
            said |= line
                .text
                .contains("previous boot panicked: panicked at src/orion.rs:42:9:");
        });
        assert!(said, "the journal says it");

        let mut host = TestHost {
            host: orion_device_host::Host::default(),
            wire: Wire::default(),
            now: 0,
            registered: 0,
        };
        host.pass(&mut link);
        let welcome = host.host.welcome();
        host.wire.to_board.extend(welcome);
        // Each subscriber's board samples: the first takes every one from the start, the late one those after it
        // opens the board.
        let (mut first, mut late) = (Vec::new(), Vec::new());
        for i in 0..800 {
            if i == 400 {
                assert!(
                    !first.is_empty(),
                    "the first subscriber had the board before the late one came"
                );
                link.calls
                    .answer("board.open", "")
                    .expect("board.open answers");
            }
            for sent in host.pass(&mut link).1 {
                if sent.kind() == orion_wire::kind::TOPIC_SAMPLE {
                    let sample: orion_msg_topics::Sample<'_> = sent.body();
                    let data = String::from_utf8(sample.payload.0.to_vec()).expect("UTF-8");
                    if data.contains("\"shown\"") {
                        if i >= 400 {
                            late.push(data.clone());
                        }
                        first.push(data);
                    }
                }
            }
        }
        assert!(
            first.len() >= 2 && !late.is_empty(),
            "first {first:?}, late {late:?}"
        );
        for (who, samples) in [("first", &first), ("late", &late)] {
            for data in samples.iter() {
                let text = json::member(data, "last_panic").and_then(json::as_str);
                assert_eq!(
                    text.as_deref(),
                    Some(TEXT),
                    "the {who} subscriber's sample {data}"
                );
            }
        }
    }

    /// A bench build's `support.panic` is served, answers, and panics once the answer is out.
    #[cfg(feature = "bench-panic")]
    #[test]
    fn support_panic_answers_then_panics_once_its_answer_is_out() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let mut link = OrionLink::new(ID, None);
        assert!(link.served.iter().any(|call| call.name == "support.panic"));
        let mut host = TestHost {
            host: orion_device_host::Host::default(),
            wire: Wire::default(),
            now: 0,
            registered: 0,
        };
        host.pass(&mut link);
        let welcome = host.host.welcome();
        host.wire.to_board.extend(welcome);
        for _ in 0..500 {
            host.pass(&mut link);
            if host.registered == link.served.len() {
                break;
            }
        }
        assert!(link.connected());

        let claim = orion_msg_actions::Claim {
            call: 21,
            name: "support.panic".parse().expect("a name"),
            target: orion_msg_actions::Target::Resource(link.name().parse().expect("a name")),
            args: orion_wire::Bytes(b""),
            deadline_ms: 2_000,
            caller: "operator:test",
            session: 1,
            detached: false,
            kept: false,
        };
        let bytes = host.host.frame(&claim);
        host.wire.to_board.extend(bytes);
        let mut seen = Vec::new();
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            for _ in 0..50 {
                seen.extend(host.pass(&mut link).1.iter().map(|sent| sent.kind()));
            }
        }))
        .expect_err("the board panicked");
        let said = panicked
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| panicked.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(said.starts_with("support.panic"), "{said}");
        // What the board wrote before it panicked holds the answer.
        let left: Vec<u8> = core::mem::take(&mut host.wire.from_board);
        seen.extend(host.host.read(&left).iter().map(|sent| sent.kind()));
        assert!(
            seen.contains(&orion_wire::kind::ACTION_RESULT),
            "the answer left before the panic"
        );
    }

    /// A restart comes on a port slower than the topics: once its answer is out nothing more is published, so what
    /// waits leaves. (On the S3-3.16, 2026-12-09, `board_fast` at 20 Hz kept its USB busy for good and neither
    /// `board.software.restart` nor a slot install's restart ever came.)
    #[test]
    fn a_restart_comes_on_a_port_slower_than_the_topics() {
        let mut link = OrionLink::new(ID, None);
        let mut host = TestHost {
            host: orion_device_host::Host::default(),
            wire: Wire::default(),
            now: 0,
            registered: 0,
        };
        host.pass(&mut link);
        let welcome = host.host.welcome();
        host.wire.to_board.extend(welcome);
        for _ in 0..500 {
            host.pass(&mut link);
            if host.registered == link.served.len() {
                break;
            }
        }
        assert!(link.connected());

        // New telemetry every pass, more than the port carries in one.
        let fast = |link: &mut OrionLink, i: usize| {
            link.set_telemetry(format!("{{\"seq\":{i},\"pad\":\"{}\"}}", "x".repeat(400)), Vec::new());
        };
        host.wire.per_pass = Some(256);
        for i in 0..50 {
            fast(&mut link, i);
            host.pass(&mut link);
        }
        let claim = orion_msg_actions::Claim {
            call: 31,
            name: "board.software.restart".parse().expect("a name"),
            target: orion_msg_actions::Target::Resource(link.name().parse().expect("a name")),
            args: orion_wire::Bytes(b""),
            deadline_ms: 2_000,
            caller: "operator:test",
            session: 1,
            detached: false,
            kept: false,
        };
        let bytes = host.host.frame(&claim);
        host.wire.to_board.extend(bytes);
        let mut restart = false;
        for i in 50..250 {
            fast(&mut link, i);
            if host.pass(&mut link).0.restart {
                restart = true;
                break;
            }
        }
        assert!(restart, "the restart came while board_fast kept coming");
    }

    /// A restart waits while the port still holds its answer's last bytes (the P4's UART shifting them out: a
    /// restart then cut the answer to an install's last chunk), and comes once they are out; a port that never says
    /// so does not hold it past ENDING_WAIT_MS.
    #[test]
    fn a_restart_waits_for_its_answer_to_leave_the_port_but_not_for_ever() {
        for leaves in [true, false] {
            let mut link = OrionLink::new(ID, None);
            let mut host = TestHost {
                host: orion_device_host::Host::default(),
                wire: Wire::default(),
                now: 0,
                registered: 0,
            };
            host.pass(&mut link);
            let welcome = host.host.welcome();
            host.wire.to_board.extend(welcome);
            for _ in 0..500 {
                host.pass(&mut link);
                if host.registered == link.served.len() {
                    break;
                }
            }
            assert!(link.connected());
            let claim = orion_msg_actions::Claim {
                call: 32,
                name: "board.software.restart".parse().expect("a name"),
                target: orion_msg_actions::Target::Resource(link.name().parse().expect("a name")),
                args: orion_wire::Bytes(b""),
                deadline_ms: 2_000,
                caller: "operator:test",
                session: 1,
                detached: false,
                kept: false,
            };
            host.wire.held = true;
            let bytes = host.host.frame(&claim);
            host.wire.to_board.extend(bytes);
            let start = host.now;
            let mut answered = false;
            let mut restart_at = None;
            for pass in 0..200 {
                if leaves && pass == 20 {
                    host.wire.held = false;
                }
                let (requests, rest) = host.pass(&mut link);
                answered |= !rest.is_empty();
                if requests.restart {
                    restart_at = Some(host.now - start);
                    break;
                }
            }
            let after = restart_at.expect("the restart came");
            assert!(answered, "the answer went before the restart");
            if leaves {
                assert!((200..=220).contains(&after), "once the port said its bytes were out: {after} ms");
            } else {
                assert!(
                    (ENDING_WAIT_MS..=ENDING_WAIT_MS + 40).contains(&after),
                    "a port that never says so holds it ENDING_WAIT_MS: {after} ms"
                );
            }
        }
    }

    /// The link keeps the user's settings itself: a loop that serves nothing but the link (the P4's camera loop)
    /// keeps a change, and the next link on the same store starts with it.
    #[test]
    fn the_link_keeps_the_settings_whatever_loop_serves_it() {
        let store = crate::stored::MemoryStore::default();
        let mut link = OrionLink::new(ID, Some(Box::new(store.clone())));
        assert_eq!(link.calls.brightness(), 100);
        assert!(
            link.calls
                .answer("settings.set", r#"{"brightness":20}"#)
                .is_ok()
        );
        link.service(&mut Wire::default(), 10);
        assert_eq!(store.bytes(), br#"{"brightness":20}"#);

        let after_restart = OrionLink::new(ID, Some(Box::new(store.clone())));
        assert_eq!(after_restart.calls.brightness(), 20);
        assert!(
            after_restart
                .calls
                .settings_json()
                .contains(r#""brightness":20"#)
        );
    }

    #[test]
    fn a_host_finds_the_board_registers_its_calls_and_runs_them_over_the_wire() {
        let mut link = OrionLink::new(ID, None);
        let mut host = TestHost {
            host: orion_device_host::Host::default(),
            wire: Wire::default(),
            now: 0,
            registered: 0,
        };
        let (_, _) = host.pass(&mut link);
        assert!(!link.connected());
        // The test host reads frames of at most 1024 bytes, so it takes no longer ones: the board sizes its
        // answers to the session's frames.
        let welcome = host.host.frame(&orion_msg_session::Welcome {
            node: "board".parse().expect("name"),
            session: 1,
            heartbeat_ms: 100,
            max_frame: 1024,
            revision: 1,
            idle_ms: 0,
            level: orion_wire::INTERFACE_LEVEL,
        });
        host.wire.to_board.extend(welcome);
        for _ in 0..500 {
            host.pass(&mut link);
            if host.registered == link.served.len() {
                break;
            }
        }
        assert!(link.connected());
        assert_eq!(link.calls.answer_max(), 1024 - ANSWER_OVERHEAD);
        assert_eq!(
            host.registered,
            link.served.len(),
            "every call is registered"
        );

        let units = host.run(&mut link, 7, "board.journal.units", "").unwrap();
        // A full log over the wire: the answer is a page that fits, never lost.
        {
            let _log = crate::log::test_guard();
            for i in 0..(crate::log::LOG_BYTES / crate::log::LINE_MAX + 4) {
                crate::log!("wire-test {i:04} {}", "y".repeat(crate::log::LINE_MAX));
            }
            for (id, call) in [(11, "board.journal"), (12, "board.logs.fetch")] {
                let page = host.run(&mut link, id, call, "{}").unwrap();
                assert!(page.contains(r#""truncated":true"#), "{call}: {page}");
            }
        }
        assert_eq!(units, r#"{"units":["helios-mcu"]}"#);

        // An answer the link cannot send (here one past the session's frames) comes back as an error, and the
        // next call answers as ever.
        {
            let _log = crate::log::test_guard();
            for i in 0..(crate::log::LOG_BYTES / crate::log::LINE_MAX + 4) {
                crate::log!("wire-test {i:04} {}", "z".repeat(crate::log::LINE_MAX));
            }
            link.answer_max_override = Some(crate::log::LOG_BYTES * 2);
            let lost = host
                .run(&mut link, 13, "board.logs.fetch", "{}")
                .unwrap_err();
            assert!(lost.contains("could not be sent"), "{lost}");
            link.answer_max_override = None;
        }
        assert!(host.run(&mut link, 14, "board.locate", "").is_ok());
        let snapshot = host.run(&mut link, 8, "snapshot", "{}").unwrap();
        assert!(snapshot.contains(r#""mode":"real""#), "{snapshot}");
        let refused = host
            .run(&mut link, 9, "settings.set", r#"{"keep_last":"x"}"#)
            .unwrap_err();
        assert!(!refused.is_empty());

        assert!(
            host.run(&mut link, 10, "board.software.restart", "")
                .is_ok()
        );
        let mut restart = false;
        for _ in 0..10 {
            restart |= host.pass(&mut link).0.restart;
        }
        assert!(restart, "the restart comes once its answer has gone");
    }

    /// A UART as the ESP32-P4's UART0 is, the host at its other end: 128-byte hardware FIFOs each way on a line
    /// of 115200 baud (11.52 bytes a millisecond), and the receive FIFO's oldest byte waiting in an async FIFO its
    /// count leaves out (`boards/P4-UART.md`). With `interrupt`, the board's port as it is now: the port's
    /// interrupt and the loop pump the FIFOs through [`crate::serial::UartRings`]. Without, the port as it was:
    /// the loop reads while the count says a byte is there, and fills the transmit FIFO, when it comes by.
    struct Uart {
        interrupt: bool,
        /// The milliseconds the line has run.
        now: u32,
        /// What the host wrote and the line has not carried yet.
        from_host: VecDeque<u8>,
        hw: UartHw,
        rings: Box<crate::serial::UartRings<8192, 8192>>,
        rx_idle_ms: u32,
        to_host: Vec<u8>,
        /// Bytes from the host that found the receive FIFO full: gone.
        lost: usize,
        /// The line's credit each way, in hundredths of a byte.
        credit_in: u32,
        credit_out: u32,
    }

    /// The UART's hardware: the counted receive FIFO, the one-byte async FIFO after it, the transmit FIFO.
    #[derive(Default)]
    struct UartHw {
        rx_fifo: VecDeque<u8>,
        rx_async: Option<u8>,
        tx_fifo: VecDeque<u8>,
    }

    impl UartHw {
        /// The async FIFO takes the oldest byte when it is empty.
        fn move_up(&mut self) {
            if self.rx_async.is_none() {
                self.rx_async = self.rx_fifo.pop_front();
            }
        }
    }

    impl crate::serial::UartFifos for UartHw {
        fn rx_count(&self) -> usize {
            self.rx_fifo.len()
        }
        fn rx_uncounted(&self) -> bool {
            self.rx_async.is_some()
        }
        fn rx_take(&mut self) -> u8 {
            let byte = self.rx_async.take().expect("a byte to take");
            self.move_up();
            byte
        }
        fn tx_queued(&self) -> usize {
            self.tx_fifo.len()
        }
        fn tx_capacity(&self) -> usize {
            UART_FIFO
        }
        fn tx_put(&mut self, byte: u8) {
            self.tx_fifo.push_back(byte);
        }
    }

    /// The UART's hardware FIFOs; the receive FIFO's interrupt threshold; the transmit FIFO's.
    const UART_FIFO: usize = 128;
    const UART_RX_FULL_AT: usize = 64;
    const UART_TX_EMPTY_AT: usize = 32;
    /// 115200 baud, ten bits a byte, in hundredths of a byte a millisecond.
    const UART_CENTIBYTES_PER_MS: u32 = 1152;

    impl Uart {
        fn new(interrupt: bool) -> Self {
            Self {
                interrupt,
                now: 0,
                from_host: VecDeque::new(),
                hw: UartHw::default(),
                rings: Box::new(crate::serial::UartRings::new()),
                rx_idle_ms: 0,
                to_host: Vec::new(),
                lost: 0,
                credit_in: 0,
                credit_out: 0,
            }
        }

        /// A millisecond of the line, each way, and the interrupt when it is due.
        fn millisecond(&mut self) {
            self.now += 1;
            self.credit_in += UART_CENTIBYTES_PER_MS;
            let mut arrived = false;
            while self.credit_in >= 100 {
                let Some(byte) = self.from_host.pop_front() else {
                    self.credit_in = self.credit_in.min(100);
                    break;
                };
                self.credit_in -= 100;
                arrived = true;
                if self.hw.rx_fifo.len() < UART_FIFO {
                    self.hw.rx_fifo.push_back(byte);
                    self.hw.move_up();
                } else {
                    self.lost += 1;
                }
            }
            self.credit_out += UART_CENTIBYTES_PER_MS;
            while self.credit_out >= 100 {
                let Some(byte) = self.hw.tx_fifo.pop_front() else {
                    self.credit_out = self.credit_out.min(100);
                    break;
                };
                self.credit_out -= 100;
                self.to_host.push(byte);
            }
            if self.interrupt {
                self.rx_idle_ms = if arrived { 0 } else { self.rx_idle_ms + 1 };
                // `rxfifo_full` at the threshold, `rxfifo_tout` once the line has been quiet a while: both by the
                // count, which leaves the async FIFO's byte out. `txfifo_empty` while bytes wait to go.
                let rx_due = self.hw.rx_fifo.len() >= UART_RX_FULL_AT
                    || (self.rx_idle_ms >= 1 && !self.hw.rx_fifo.is_empty());
                let tx_due = self.hw.tx_fifo.len() < UART_TX_EMPTY_AT && !self.rings.sent(&self.hw);
                if rx_due || tx_due {
                    self.rings.pump(&mut self.hw);
                }
            }
        }
    }

    impl SerialPort for Uart {
        fn read(&mut self, buf: &mut [u8]) -> usize {
            if self.interrupt {
                self.rings.pump(&mut self.hw);
                return self.rings.read(buf);
            }
            // The port as it was: while the count says a byte is there.
            let mut n = 0;
            while n < buf.len() && !self.hw.rx_fifo.is_empty() {
                buf[n] = crate::serial::UartFifos::rx_take(&mut self.hw);
                n += 1;
            }
            n
        }

        fn write(&mut self, bytes: &[u8]) -> usize {
            if self.interrupt {
                let n = self.rings.write(bytes);
                self.rings.pump(&mut self.hw);
                return n;
            }
            let n = bytes.len().min(UART_FIFO - self.hw.tx_fifo.len());
            self.hw.tx_fifo.extend(&bytes[..n]);
            n
        }

        fn sent(&self) -> bool {
            !self.interrupt || self.rings.sent(&self.hw)
        }

        fn stats(&self) -> Option<crate::serial::UartStats> {
            self.interrupt.then(|| self.rings.stats())
        }
    }

    /// The P4's camera loop as it serves the link, once a frame: its frames mostly 16 ms and now and then longer,
    /// and a frame the camera does not deliver takes the capture's whole 250 ms wait.
    const CAMERA_FRAMES_MS: [u32; 12] = [16, 16, 17, 16, 24, 16, 16, 33, 250, 250, 250, 16];

    /// The camera loop's telemetry, as the P4 gives it once a second.
    fn camera_telemetry(now_ms: u32) -> String {
        crate::Telemetry {
            seq: now_ms / 1000,
            fps_x10: 637,
            avg_us: 15_720,
            p50_us: 15_770,
            p90_us: 15_770,
            p99_us: 16_100,
            max_us: 33_000,
            tags: 1,
            heap_used_kb: 230,
            heap_free_kb: 12_337,
            sram_free_kb: Some(18),
            psram_free_kb: Some(12_300),
            temp_c_x10: Some(452),
            imu_euler_x10: None,
            uptime_s: now_ms / 1000,
            camera: "ov5647",
            pipeline_info: None,
        }
        .board_fast_json(u64::from(now_ms))
    }

    /// What came of `calls` calls run one after another through the camera loop's dispatch on `uart`: each call's
    /// outcome (an `Err` of "no answer" when none came within 5 s) and how long it took in milliseconds, and
    /// whether the session held throughout.
    type LoopCallOutcomes = (Vec<(Result<String, String>, u32)>, bool);

    fn run_calls_through_the_camera_loop(
        uart: &mut Uart,
        calls: &[(&str, &str)],
    ) -> LoopCallOutcomes {
        use orion_wire::kind;
        let mut link = OrionLink::new(ID, None);
        // The host writes with the test host; it reads with a decoder that holds the board's longest frame, as
        // Orion's does (the test host's reads 1 KiB).
        let mut host = orion_device_host::Host::default();
        let mut decoder = orion_wire::StreamDecoder::<8192>::default();
        let mut next_frame = 0u32;
        let mut frame = 0usize;
        let mut next_ping = 2000u32;
        let mut next_telemetry = 0u32;
        let mut registered = 0usize;
        let mut samples = 0usize;
        let mut results: Vec<(u64, Result<String, String>)> = Vec::new();
        let mut held = true;
        let mut was_connected = false;
        // A millisecond of everything: the line, the loop's frame when it is due, the host.
        let mut step = |uart: &mut Uart,
                        link: &mut OrionLink,
                        host: &mut orion_device_host::Host,
                        registered: &mut usize,
                        samples: &mut usize,
                        results: &mut Vec<(u64, Result<String, String>)>| {
            uart.millisecond();
            let now = uart.now;
            if now >= next_frame {
                link.service(uart, now);
                if now >= next_telemetry {
                    next_telemetry = now + 1000;
                    link.set_telemetry(camera_telemetry(now), Vec::new());
                }
                next_frame = now + CAMERA_FRAMES_MS[frame % CAMERA_FRAMES_MS.len()];
                frame += 1;
                if was_connected && !link.connected() {
                    held = false;
                }
                was_connected |= link.connected();
            }
            if now >= next_ping {
                next_ping = now + 2000;
                let ping = host.frame(&orion_msg_session::Ping {
                    now_ms: u64::from(now),
                });
                uart.from_host.extend(ping);
            }
            let mut heard = Vec::new();
            for byte in core::mem::take(&mut uart.to_host) {
                if let Ok(Some(view)) = decoder.push(byte) {
                    heard.push(orion_device_host::Sent::of(&view));
                }
            }
            for sent in heard {
                match sent.kind() {
                    kind::PING => {
                        let ping: orion_msg_session::Ping = sent.body();
                        let pong = host.frame(&orion_msg_session::Pong {
                            now_ms: ping.now_ms,
                        });
                        uart.from_host.extend(pong);
                    }
                    kind::ACTION_REGISTER => {
                        *registered += 1;
                        let done = host.frame(&orion_msg_actions::Registered {
                            request_seq: sent.seq(),
                        });
                        uart.from_host.extend(done);
                    }
                    kind::TOPIC_SAMPLE => *samples += 1,
                    kind::TOPIC_DECLARE => {
                        // Atlas's board page and the bench take every topic.
                        let opened = host.frame(&orion_msg_topics::Opened {
                            request_seq: sent.seq(),
                            handle: u32::from(sent.seq()),
                            shared_memory: false,
                            ring_bytes: 0,
                            boot: 0,
                        });
                        uart.from_host.extend(opened);
                    }
                    kind::ACTION_RESULT => {
                        let result: orion_msg_actions::ActionResult<'_> = sent.body();
                        let outcome = match format!("{:?}", result.outcome).as_str() {
                            "Succeeded" => {
                                Ok(String::from_utf8(result.output.0.to_vec()).expect("UTF-8"))
                            }
                            _ => Err(result.detail.to_string()),
                        };
                        results.push((result.call, outcome));
                    }
                    _ => {}
                }
            }
        };

        // The host's welcome, as Orion gives it: a heartbeat of 2 s (so the board leaves a session it has not
        // heard from in 6 s), and frames longer than the board's.
        for _ in 0..50 {
            step(
                uart,
                &mut link,
                &mut host,
                &mut registered,
                &mut samples,
                &mut results,
            );
        }
        let welcome = host.frame(&orion_msg_session::Welcome {
            node: "local-server".parse().expect("name"),
            session: 7,
            heartbeat_ms: 2000,
            max_frame: 65_536,
            revision: 1,
            idle_ms: 0,
            level: orion_wire::INTERFACE_LEVEL,
        });
        uart.from_host.extend(welcome);
        for _ in 0..20_000 {
            step(
                uart,
                &mut link,
                &mut host,
                &mut registered,
                &mut samples,
                &mut results,
            );
            if registered == link.served.len() {
                break;
            }
        }
        assert_eq!(registered, link.served.len(), "every call is registered");

        let mut outcomes = Vec::new();
        for (i, (name, args)) in calls.iter().enumerate() {
            let call = 100 + i as u64;
            let claim = host.frame(&orion_msg_actions::Claim {
                call,
                name: name.parse().expect("a name"),
                target: orion_msg_actions::Target::Resource(link.name().parse().expect("a name")),
                args: orion_wire::Bytes(args.as_bytes()),
                deadline_ms: 15_000,
                caller: "helios-api:atlas-board-page",
                session: 1,
                detached: false,
                kept: false,
            });
            uart.from_host.extend(claim);
            let sent_at = uart.now;
            let mut outcome = Err("no answer".to_string());
            for _ in 0..5000 {
                step(
                    uart,
                    &mut link,
                    &mut host,
                    &mut registered,
                    &mut samples,
                    &mut results,
                );
                if let Some(at) = results.iter().position(|(id, _)| *id == call) {
                    outcome = results.remove(at).1;
                    break;
                }
            }
            outcomes.push((outcome, uart.now - sent_at));
        }
        // The telemetry went on all along: a sample at least every other second.
        assert!(
            samples >= (uart.now / 2000) as usize,
            "{samples} samples in {} ms",
            uart.now
        );
        (outcomes, held)
    }

    /// The calls a board page and a bench run make, journal pages among them, over and over.
    fn many_calls() -> Vec<(&'static str, &'static str)> {
        let round = [
            ("board.journal", r#"{"lines":300}"#),
            ("board.locate", ""),
            ("snapshot", "{}"),
            ("board.logs.fetch", "{}"),
            ("board.journal.units", ""),
            ("support.logs", "{}"),
            ("settings.set", r#"{"brightness":50}"#),
            ("board.journal", r#"{"lines":2}"#),
        ];
        round.iter().copied().cycle().take(80).collect()
    }

    /// Through the camera loop's dispatch on the P4's UART, every call answers, journal pages and all, and the
    /// session holds: the port's interrupt keeps up with the line however long the loop's frames are, and takes
    /// the byte the receive FIFO's count leaves out, so no call waits for the host's next frame.
    #[test]
    fn the_camera_loop_answers_every_call_on_the_p4_uart() {
        let _log = crate::log::test_guard();
        for i in 0..(crate::log::LOG_BYTES / crate::log::LINE_MAX + 4) {
            crate::log!("camera-loop {i:04} {}", "c".repeat(crate::log::LINE_MAX));
        }
        let calls = many_calls();
        let mut uart = Uart::new(true);
        let (outcomes, held) = run_calls_through_the_camera_loop(&mut uart, &calls);
        for ((name, _), (outcome, ms)) in calls.iter().zip(&outcomes) {
            if outcome.is_err() {
                let mut said = Vec::new();
                crate::log::for_each_after(0, usize::MAX, |line| {
                    if line.text.contains("[orion]") || line.text.contains("WARN") {
                        said.push(line.text.clone());
                    }
                });
                panic!(
                    "{name}: {outcome:?} after {ms} ms; lost {}; board said {said:?}",
                    uart.lost
                );
            }
            // The longest answers (a journal page of 4 KiB) take a third of a second on the line, and a pass can
            // wait on the camera for a quarter: nothing waits on the host's next frame (2 s).
            assert!(*ms < 1000, "{name} took {ms} ms");
        }
        assert!(held, "the session held");
        assert_eq!(uart.lost, 0, "no byte from the host was lost");
        assert_eq!(uart.rings.stats().lost, 0);
        assert!(
            uart.rings.stats().uncounted > 0,
            "the async FIFO's bytes were taken"
        );
    }

    /// The fault the bench found on the P4 (dev.1141): read by the receive FIFO's count alone, the last byte of each
    /// host frame (its delimiter) waits in the async FIFO until the host sends again, so each call waits for the
    /// host's next frame (its pings and its pongs to the board's, each 2 s apart). Through the interrupt and its
    /// pump, the same calls answer in the loop's next pass: at most one camera frame, 250 ms when the camera
    /// misses one.
    #[test]
    fn a_p4_uart_read_by_its_count_alone_holds_each_call_until_the_host_sends_again() {
        let _log = crate::log::test_guard();
        let calls: Vec<(&str, &str)> = core::iter::repeat_n(("board.locate", ""), 10).collect();
        let took = |interrupt: bool| {
            let mut uart = Uart::new(interrupt);
            let (outcomes, _) = run_calls_through_the_camera_loop(&mut uart, &calls);
            outcomes
                .into_iter()
                .map(|(outcome, ms)| {
                    assert!(outcome.is_ok(), "{outcome:?}");
                    ms
                })
                .collect::<Vec<u32>>()
        };
        let mut by_count = took(false);
        by_count.sort_unstable();
        assert!(
            by_count[by_count.len() / 2] > 500,
            "held back: {by_count:?}"
        );
        let pumped = took(true);
        assert!(
            pumped.iter().all(|&ms| ms < 300),
            "in the next pass: {pumped:?}"
        );
    }

    #[test]
    fn hardware_entries_and_led_set_action_are_served() {
        let mut calls = Calls::new(ID);
        calls.set_hardware_array_json(
            r##"[{"name":"led","shown":"WS2812 RGB LED","kind":"indicator","health":"ok","readings":[{"name":"rgb","value":"#4060ff"}]}]"##.to_string(),
        );
        let hw = calls
            .answer("board.hardware", "{}")
            .expect("board.hardware");
        assert!(hw.contains("WS2812 RGB LED"), "{hw}");
        let st = calls
            .answer("controller.status", "{}")
            .expect("controller.status");
        assert!(st.contains("WS2812 RGB LED"), "{st}");

        let set = calls
            .answer(
                "board.action",
                r#"{"action":"led.set","r":12,"g":34,"b":56}"#,
            )
            .expect("led.set");
        assert!(set.contains("[12,34,56]"), "{set}");
        assert_eq!(calls.led_override, Some(Some([12, 34, 56])));

        let clr = calls
            .answer("board.action", r#"{"action":"led.set","override":false}"#)
            .expect("led clear");
        assert!(clr.contains("\"override\":false"), "{clr}");
        assert_eq!(calls.led_override, Some(None));
    }

    #[cfg(feature = "vision")]
    #[test]
    fn vision_pipeline_calls_list_catalog_activate_patch_heatmap_detections_stop() {
        let mut calls = Calls::new(Identity {
            modules: &[Module::Core, Module::Board, Module::Vision],
            ..ID
        });
        let list = calls.answer("board.pipeline.list", "{}").expect("list");
        assert!(
            list.contains("\"available\":true") && list.contains("apriltag-live"),
            "{list}"
        );

        let cat = calls
            .answer("board.pipeline.catalog", "{}")
            .expect("catalog");
        assert!(
            cat.contains("styx.source") && cat.contains("eidos:detectors.apriltag"),
            "{cat}"
        );

        let act = calls
            .answer(
                "board.pipeline.activate",
                r#"{"name":"custom","family":"36h11","pyramid_level":2}"#,
            )
            .expect("activate");
        assert!(
            act.contains("\"graph\":\"custom\"") && act.contains("apriltag_36h11"),
            "{act}"
        );

        let heat = calls
            .answer("board.pipeline.heatmap", "{}")
            .expect("heatmap");
        assert!(
            heat.contains("\"active\":true") && heat.contains("eidos:detectors.apriltag"),
            "{heat}"
        );

        let dets = calls
            .answer("board.pipeline.detections", "{}")
            .expect("detections");
        assert!(
            dets.contains("\"detections\":[]") && dets.contains("\"poses\":[]"),
            "{dets}"
        );

        let stop = calls.answer("board.pipeline.stop", "{}").expect("stop");
        assert!(
            stop.contains("\"ok\":true") && stop.contains("\"stopped\":\"custom\""),
            "{stop}"
        );
    }
}
