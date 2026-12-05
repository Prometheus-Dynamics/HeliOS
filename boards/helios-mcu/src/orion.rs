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
use crate::json;
use crate::log::{self, LogLine};

/// The longest frame the board takes, and the longest it sends.
pub const RX: usize = 4608;
pub const TX: usize = 4608;
/// How many actions the board can register: at least every call of the modules it serves.
const MAX_ACTIONS: usize = 48;
/// The topics, in their declaration order.
const TOPIC_BOARD_FAST: usize = 0;
const TOPIC_BOARD: usize = 1;
const TOPIC_SETTINGS: usize = 2;
const TOPIC_COUNT: usize = 3;
static TOPIC_FIELDS: [Field; 1] = [Field::new("json", FieldType::Text, "")];
/// The modules whose calls this core answers.
const ANSWERED: &[Module] = &[Module::Core, Module::Board];
/// The journal's one unit.
const UNIT: &str = "helios-mcu";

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

/// What a board's serial port does for the link: read what came, write what fits, neither waiting.
pub trait SerialPort {
    /// Reads what the host sent, up to `buf.len()` bytes; gives the number read.
    fn read(&mut self, buf: &mut [u8]) -> usize;
    /// Writes what the port takes now of `bytes`; gives the number taken.
    fn write(&mut self, bytes: &[u8]) -> usize;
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

/// The UI settings, as `settings.set` takes them and the `settings` topic carries them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub theme: String,
    pub keep_last: u32,
    pub security: bool,
    pub channel: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "dark".to_string(),
            keep_last: 50,
            security: false,
            channel: "stable".to_string(),
        }
    }
}

impl Settings {
    fn to_json(&self) -> String {
        let mut out = String::from("{\"theme\":");
        json::push_str(&mut out, &self.theme);
        let _ = write!(
            out,
            ",\"keep_last\":{},\"security\":{},\"channel\":",
            self.keep_last, self.security
        );
        json::push_str(&mut out, &self.channel);
        out.push('}');
        out
    }

    /// Takes the members of `args` it knows, a `null` going back to the default.
    fn apply(&mut self, args: &str) -> Result<(), String> {
        let default = Settings::default();
        let mut error = None;
        let ok = json::for_each_member(args, |key, value| {
            let null = json::is_null(value);
            let bad = || Some(format!("settings.set: `{key}` has the wrong type"));
            match key {
                "theme" if null => self.theme = default.theme.clone(),
                "theme" => match json::as_str(value) {
                    Some(v) => self.theme = v,
                    None => error = bad(),
                },
                "keep_last" if null => self.keep_last = default.keep_last,
                "keep_last" => match json::as_u64(value).and_then(|v| u32::try_from(v).ok()) {
                    Some(v) => self.keep_last = v,
                    None => error = bad(),
                },
                "security" if null => self.security = default.security,
                "security" => match json::as_bool(value) {
                    Some(v) => self.security = v,
                    None => error = bad(),
                },
                "channel" if null => self.channel = default.channel.clone(),
                "channel" => match json::as_str(value) {
                    Some(v) => self.channel = v,
                    None => error = bad(),
                },
                _ => {}
            }
        });
        match error {
            Some(error) => Err(error),
            None if ok => Ok(()),
            None => Err("settings.set takes an object".to_string()),
        }
    }
}

/// What the link asks of the loop after a pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Requests {
    /// `board.locate`: flash the lights.
    pub locate: bool,
    /// `board.software.restart`, answered and sent: restart now.
    pub restart: bool,
}

/// A finished call the link has not taken yet.
struct Answer {
    call: u64,
    outcome: Outcome,
    output: Vec<u8>,
    detail: String,
    then: Then,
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
    pub(crate) settings_dirty: bool,
    pub(crate) board_dirty: bool,
    locate: bool,
}

impl Calls {
    pub fn new(identity: Identity) -> Self {
        Self {
            name: identity.device_name(),
            identity,
            settings: Settings::default(),
            board_fast: None,
            readings: Vec::new(),
            settings_dirty: true,
            board_dirty: true,
            locate: false,
        }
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
        out.push_str("]}");
        out
    }

    /// The `settings` topic's data.
    pub fn settings_json(&self) -> String {
        self.settings.to_json()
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
                let mut lines = String::from("[");
                let mut text = String::new();
                log::for_each_after(0, usize::MAX, |line| {
                    if lines.len() > 1 {
                        lines.push(',');
                    }
                    json::push_str(&mut lines, &line.text);
                    text.push_str(&line.text);
                    text.push('\n');
                });
                lines.push(']');
                let mut out = String::from("{\"path\":\"memory\",\"lines\":");
                out.push_str(&lines);
                out.push_str(",\"text\":");
                json::push_str(&mut out, &text);
                out.push('}');
                Ok(out)
            }
            "settings.set" => {
                let mut next = self.settings.clone();
                next.apply(args)?;
                if next != self.settings {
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
                out.push_str(",\"resources\":[],\"boards_behind\":[],\"hardware\":[{\"name\":");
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
                out.push_str("]}],\"packages\":[{\"name\":\"helios-mcu\",\"version\":");
                json::push_str(&mut out, crate::FW_VERSION);
                out.push_str("}]}");
                Ok(out)
            }
            "board.action" => Err(format!(
                "board.action: {} has no resources to run `{}` on",
                self.name,
                text_arg("action", "")
            )),
            "board.locate" => {
                self.locate = true;
                Ok("\"flashing the lights\"".to_string())
            }
            "board.logs.fetch" => {
                let limit = usize::try_from(u64_arg("limit", 300)).unwrap_or(usize::MAX);
                let mut out = String::from("{\"entries\":[");
                let mut first = true;
                log::for_each_after(0, limit, |line| {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    out.push_str("{\"source\":\"memory\",\"unit\":\"helios-mcu\",\"level\":\"info\",\"text\":");
                    json::push_str(&mut out, &line.text);
                    out.push('}');
                });
                out.push_str("],\"roots_checked\":[],\"files_read\":[]}");
                Ok(out)
            }
            "board.journal" => {
                let unit = text_arg("unit", "");
                if !unit.is_empty() && unit != UNIT {
                    return Ok("{\"entries\":[],\"cursor\":null}".to_string());
                }
                let lines = usize::try_from(u64_arg("lines", 300)).unwrap_or(usize::MAX);
                let after = text_arg("after", "");
                let after = if after.is_empty() {
                    0
                } else {
                    after.parse::<u64>().map_err(|_| {
                        format!("board.journal: `after` {after:?} is not a cursor of this board")
                    })?
                };
                let mut out = String::from("{\"entries\":[");
                let mut last = after;
                let mut first = true;
                log::for_each_after(after, lines, |line: &LogLine| {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    last = line.seq;
                    let _ = write!(
                        out,
                        "{{\"source\":\"memory\",\"ts_ms\":{},\"unit\":\"{UNIT}\",\"ident\":null,\"level\":\"info\",\"text\":",
                        line.ts_ms
                    );
                    json::push_str(&mut out, &line.text);
                    out.push('}');
                });
                let _ = write!(out, "],\"cursor\":\"{last}\"}}");
                Ok(out)
            }
            "board.journal.units" => Ok(format!("{{\"units\":[\"{UNIT}\"]}}")),
            "board.software.restart" if self.identity.can_restart => Ok("null".to_string()),
            "board.software.restart" => {
                Err("board.software.restart is not on this board".to_string())
            }
            #[cfg(feature = "bench-panic")]
            "support.panic" => Ok("null".to_string()),
            _ => Err(format!("{name} is not on this board")),
        }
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
    connected: bool,
}

impl OrionLink {
    /// The device for `identity`; it says hello on the first [`OrionLink::service`].
    pub fn new(identity: Identity) -> Self {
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
        ]));
        crate::log!(
            "[orion] device {name}: {} actions, {TOPIC_COUNT} topics",
            served.len()
        );
        Self {
            device: Box::new(StreamDevice::new(DeviceConfig::new(name))),
            actions: Actions::from_slice(specs),
            topics: Topics::new(topics),
            served,
            calls,
            answers: VecDeque::new(),
            tx: Box::new([0; TX]),
            tx_len: 0,
            tx_pos: 0,
            fast_dirty: false,
            restart_sent: false,
            #[cfg(feature = "bench-panic")]
            panic_sent: false,
            connected: false,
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

    /// The loop's newest telemetry, published on `board_fast` on the next pass.
    pub fn set_telemetry(&mut self, board_fast: String, readings: Vec<(&'static str, String)>) {
        self.calls.set_telemetry(board_fast, readings);
        self.fast_dirty = true;
    }

    /// One pass: reads what came, answers calls, keeps the session, publishes and writes what fits. Never waits.
    pub fn service<P: SerialPort>(&mut self, port: &mut P, now_ms: u32) -> Requests {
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

        let mut requests = Requests::default();
        for (action, call, args) in runs {
            let Some(spec) = self.served.get(action) else {
                continue;
            };
            let args = core::str::from_utf8(&args).unwrap_or("\u{FFFD}");
            let result = self.calls.answer(spec.name, args);
            let then = match spec.name {
                _ if result.is_err() => Then::Nothing,
                "board.software.restart" => Then::Restart,
                #[cfg(feature = "bench-panic")]
                "support.panic" => Then::Panic,
                _ => Then::Nothing,
            };
            let (outcome, output, detail) = match result {
                Ok(json) => (Outcome::Succeeded, json.into_bytes(), String::new()),
                Err(error) => (Outcome::Failed, Vec::new(), error),
            };
            self.answers.push_back(Answer {
                call,
                outcome,
                output,
                detail,
                then,
            });
        }
        requests.locate = core::mem::take(&mut self.calls.locate);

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
                    crate::log!("[orion] disconnected");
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

        let time_ns = u64::from(now_ms) * 1_000_000;
        if self.calls.board_dirty
            && self.publish(TOPIC_BOARD, time_ns, self.calls.board_json(), port)
        {
            self.calls.board_dirty = false;
        }
        if self.calls.settings_dirty
            && self.publish(TOPIC_SETTINGS, time_ns, self.calls.settings_json(), port)
        {
            self.calls.settings_dirty = false;
        }
        if self.fast_dirty {
            self.fast_dirty = match self.calls.board_fast_json().map(str::to_string) {
                Some(fast) => !self.publish(TOPIC_BOARD_FAST, time_ns, fast, port),
                None => false,
            };
        }

        // The restart waits until its answer has left the port, and so does the bench build's panic.
        if self.restart_sent && self.tx_pos == self.tx_len {
            requests.restart = true;
        }
        #[cfg(feature = "bench-panic")]
        if self.panic_sent && self.tx_pos == self.tx_len {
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
            r#"{"theme":"light","keep_last":7,"security":false,"channel":"stable"}"#
        );
        calls.answer("settings.set", r#"{"theme":null}"#).unwrap();
        assert!(calls.settings_json().starts_with(r#"{"theme":"dark""#));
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
            Ok(r#"{"entries":[],"cursor":null}"#)
        );
        assert_eq!(
            calls.answer("board.journal.units", "").as_deref(),
            Ok(r#"{"units":["helios-mcu"]}"#)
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
            let n = bytes.len().min(64);
            self.from_board.extend_from_slice(&bytes[..n]);
            n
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
                    kind::HELLO | kind::PONG | kind::TOPIC_DECLARE => {}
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
            panic!("no result for {name}");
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

    /// A bench build's `support.panic` is served, answers, and panics once the answer is out.
    #[cfg(feature = "bench-panic")]
    #[test]
    fn support_panic_answers_then_panics_once_its_answer_is_out() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let mut link = OrionLink::new(ID);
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

    #[test]
    fn a_host_finds_the_board_registers_its_calls_and_runs_them_over_the_wire() {
        let mut link = OrionLink::new(ID);
        let mut host = TestHost {
            host: orion_device_host::Host::default(),
            wire: Wire::default(),
            now: 0,
            registered: 0,
        };
        let (_, _) = host.pass(&mut link);
        assert!(!link.connected());
        let welcome = host.host.welcome();
        host.wire.to_board.extend(welcome);
        for _ in 0..500 {
            host.pass(&mut link);
            if host.registered == link.served.len() {
                break;
            }
        }
        assert!(link.connected());
        assert_eq!(
            host.registered,
            link.served.len(),
            "every call is registered"
        );

        let units = host.run(&mut link, 7, "board.journal.units", "").unwrap();
        assert_eq!(units, r#"{"units":["helios-mcu"]}"#);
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
}
