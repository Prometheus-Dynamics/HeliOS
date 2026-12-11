//! The board API over Orion, in the shape a HeliOS MCU board gives it, so one Atlas code path serves both.
//!
//! - The board is the resource `helios-<family>-<serial>`: its board id (`raze:<serial>`), with every
//!   character a resource name may not hold, and the `:`, made a `-`, after `helios-`; at most
//!   [`NAME_MAX`] bytes. Its record has the kind `device` and lists its actions and topics by full name
//!   (`<resource>.<name>`), as Orion's device gateway writes an MCU board's.
//! - Each call of the board API (`api::CALLS`) is an action of the same name with the resource as its
//!   target. Its arguments are a JSON object (none is no arguments) and its output the call's result as
//!   JSON; a failed call fails, with its error as the detail.
//! - The live data is on topics `<resource>.board_fast`, `.board`, `.settings`, `.jobs`, `.detections`,
//!   `.calibration`, and `.outputs`, each with one text field `json`: the data the update topic of the
//!   same name carries (`GET /updates`). `.detections` is one sample per tag result, `.calibration` one
//!   per calibration frame message or solve result, and `.outputs` one per custom Daedalus host output
//!   port event, each as it comes, keeping the last few for a late subscriber.
//!
//! - The name is made once the board's id is known (the bridge waits for the board's serial fact), and
//!   if the id changes, the session ends: the old resource's record is removed, so no Lost record is
//!   left under a name the board no longer has, and the next session offers the new name. A session
//!   also removes the records of names an earlier version or boot gave this board (`device`
//!   resources on this node under its family's prefix), which nothing else would.
//! - An output larger than a frame of the session fails that run (Orion finishes it as failed, with its
//!   size and the limit, `Registration::max_output`), and the session goes on: a call whose answer can
//!   be large pages it.
//!
//! `POST /call` stays, for the board's own web UI.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use orion::actions::{ActionDecl, Admits, Outcome, Policy, Registration, Request, Target};
use orion::provider::ResourceState;
use orion::records::{RecordClass, RecordEntry};
use orion::topics::{Field, FieldId, FieldType, OnSubscribe, Publisher, SampleTime, TopicDecl};
use orion::types::{HlcTimestamp, ResourceName};
use orion::{Address, Options, Orion, Patience};
use orion_msg_records::{Offered, ResourceDescription, ResourceRecord};
use orion_wire::body::encode_fields;
use orion_wire::{Bytes, Decode, List};
use serde_json::Value;

use crate::api;
use crate::orion_bridge::Update;

/// The longest resource name, as an MCU board's.
pub const NAME_MAX: usize = 48;
/// The record's kind: the device gateway's word for an MCU board.
const KIND: &str = "device";
/// The topics: their names after the resource's, their largest sample, and the samples each keeps.
const TOPICS: [(&str, u32, u32); 10] = [
    ("board_fast", 64 * 1024, 2),
    ("board", 512 * 1024, 2),
    ("settings", 64 * 1024, 2),
    ("jobs", 256 * 1024, 2),
    ("detections", 512 * 1024, 8),
    ("calibration", 256 * 1024, 8),
    ("outputs", 64 * 1024, 16),
    ("addons", 256 * 1024, 2),
    ("led", 16 * 1024, 2),
    ("pipelines", 64 * 1024, 2),
];
const FIELDS: [Field<'static>; 1] = [Field {
    name: "json",
    ty: FieldType::Text,
    unit: "",
    type_name: "",
}];
/// How long a loop waits before it looks at its session and its calls again. A result does not wait for it: the
/// topics' loop sleeps on the updates themselves.
const TICK: Duration = Duration::from_millis(5);
/// How long the actions' loop waits with no call running.
const IDLE: Duration = Duration::from_millis(100);

/// What the Orion side serves: the bridge, or a test's stand-in.
pub trait Served: Send + Sync + 'static {
    /// The board's id (`<family>:<serial>`), once it is known.
    fn board_id(&self) -> Option<String>;
    /// Runs a call of the board API.
    fn call(&self, name: &str, args: Value) -> Result<Value, String>;
    /// Runs a call of the board API for `caller`, Orion's name for who asked (`operator:<key>`, `local:<uid>`,
    /// ...): the calls that depend on who asks (board.diagnostics.*) look at it.
    fn call_as(&self, name: &str, args: Value, caller: &str) -> Result<Value, String> {
        let _ = caller;
        self.call(name, args)
    }
    /// The newest update's number and the updates after `after`, oldest first, without waiting; after a
    /// gap, the last data of every topic.
    fn updates_since(&self, after: u64) -> (u64, Vec<Update>);
    /// As [`Served::updates_since`], waiting up to `wait` for one.
    fn updates_wait(&self, after: u64, wait: Duration) -> (u64, Vec<Update>) {
        thread::sleep(wait);
        self.updates_since(after)
    }
    /// The newest update's number and every topic's last data: what a session publishes when it starts, so
    /// each topic has a sample from the first (the settings before anyone changes them, say), and a subscriber
    /// that opens it later gets that one.
    fn current(&self) -> (u64, Vec<Update>);
    /// Notes a line in the board's log.
    fn log_line(&self, line: &str);
}

/// The board's resource name, from its board id.
pub fn resource_name(board_id: &str) -> String {
    let mut name = String::from("helios-");
    name.extend(board_id.chars().map(|c| {
        if c.is_ascii_alphanumeric() || "._-".contains(c) {
            c
        } else {
            '-'
        }
    }));
    name.truncate(NAME_MAX);
    name
}

/// The topic, after the resource's name, that update topic `topic` goes out on, if one does.
fn topic_for(topic: &str, board_id: &str) -> Option<usize> {
    let name = match topic.split_once(':') {
        // Another board's, from a peer this bridge watches: that board serves its own.
        Some((kind, id))
            if id == board_id
                && matches!(
                    kind,
                    "board" | "board_fast" | "detections" | "calibration" | "outputs"
                ) =>
        {
            kind
        }
        Some(_) => return None,
        None if matches!(topic, "settings" | "jobs" | "addons" | "led" | "pipelines") => topic,
        None => return None,
    };
    TOPICS.iter().position(|(t, _, _)| *t == name)
}

/// Serves `served` over Orion at `address` until `shutdown`: its calls on a thread and a session, its live data on
/// another, so that a result goes out the moment it is there. A lost session is started again.
pub fn spawn(served: Arc<dyn Served>, address: Address, shutdown: Arc<AtomicBool>) {
    type Session = fn(&Arc<dyn Served>, &Address, &AtomicBool) -> Result<(), String>;
    let sessions: [(&str, Session); 2] = [
        ("helios-orion-api", serve),
        ("helios-orion-topics", publish),
    ];
    for (name, session) in sessions {
        let (served, address, shutdown) =
            (Arc::clone(&served), address.clone(), Arc::clone(&shutdown));
        let _ = thread::Builder::new().name(name.into()).spawn(move || {
            while !shutdown.load(Ordering::Relaxed) {
                if let Err(err) = session(&served, &address, &shutdown) {
                    served.log_line(&format!("orion api: {err}"));
                    thread::sleep(Duration::from_secs(1));
                }
            }
        });
    }
}

/// The board's id, once it is known; `None` at `shutdown`.
fn wait_for_id(served: &Arc<dyn Served>, shutdown: &AtomicBool) -> Option<String> {
    while !shutdown.load(Ordering::Relaxed) {
        if let Some(id) = served.board_id() {
            return Some(id);
        }
        thread::sleep(Duration::from_millis(200));
    }
    None
}

fn connect(address: &Address, name: &str) -> Result<Orion, String> {
    let options = Options {
        patience: Patience::Within(Duration::from_secs(3)),
        ..Options::default()
    };
    Orion::connect_with(address, name, options).map_err(|err| format!("connect ({address}): {err}"))
}

/// The calls' session: waits for the board id, offers the actions, then answers runs until the session breaks (an
/// error) or `shutdown` (`Ok`).
fn serve(served: &Arc<dyn Served>, address: &Address, shutdown: &AtomicBool) -> Result<(), String> {
    let Some(board_id) = wait_for_id(served, shutdown) else {
        return Ok(());
    };
    let orion = connect(address, "helios-api")?;
    let name = resource_name(&board_id);
    let resource: ResourceName = name
        .parse()
        .map_err(|err| format!("{name:?} is not a resource name: {err}"))?;

    let trusted = Admits::OPERATOR.and(Admits::LOCAL).and(Admits::PEER);
    let mut registration: Option<Registration> = None;
    // An add-on is none of those while the board's security switch is on.
    let policy = |call: &str| {
        Policy::new(if crate::addons::may_ask(call) {
            trusted.and(Admits::APP)
        } else {
            trusted
        })
    };
    for call in api::CALLS {
        let decl = ActionDecl {
            name: call.name,
            target: Target::Resource(resource.clone()),
            description: call.summary,
        };
        registration = Some(
            orion
                .register_action(&decl, policy(call.name))
                .map_err(|err| format!("register {}: {err}", call.name))?,
        );
    }
    let mut registration = registration.ok_or("the board API has no calls")?;

    write_record(&orion, &resource, ResourceState::Ready, false)?;
    for old in remove_old_names(&orion, &board_id, &resource) {
        served.log_line(&format!(
            "orion api: {old}, an old name of this board, is removed"
        ));
    }
    served.log_line(&format!(
        "orion api: {name}, {} actions, {} topics",
        api::CALLS.len(),
        TOPICS.len()
    ));

    let (done_tx, done_rx) = mpsc::channel::<(u64, Result<Value, String>)>();
    let mut running = 0_usize;
    loop {
        if shutdown.load(Ordering::Relaxed) {
            let _ = write_record(&orion, &resource, ResourceState::Lost, false);
            return Ok(());
        }
        if let Some(now) = served.board_id().filter(|now| *now != board_id) {
            // The board is someone else now: its old name goes, record and all, and the next session
            // offers the new one. Ending the session takes the old actions with it, and the topics' session ends its own.
            served.log_line(&format!(
                "orion api: the board id changed from {board_id} to {now}: {name} is removed"
            ));
            write_record(&orion, &resource, ResourceState::Lost, true)?;
            return Ok(());
        }
        // A call cannot be stopped, so a cancel is not looked at: the run ends as the call does.
        if let Some(Request::Run {
            call,
            name,
            args,
            caller,
            ..
        }) = registration
            .wait(if running == 0 { IDLE } else { TICK })
            .map_err(|err| format!("session: {err}"))?
        {
            match arguments(&args) {
                Ok(args) => {
                    let done = done_tx.clone();
                    // A call may take a while: it runs on its own thread, and the loop goes on.
                    let calling = Arc::clone(served);
                    let spawned = thread::Builder::new()
                        .name("helios-orion-call".into())
                        .spawn(move || {
                            let _ = done.send((call, calling.call_as(&name, args, &caller)));
                        });
                    if spawned.is_ok() {
                        running += 1;
                    }
                    if let Err(err) = spawned {
                        finish(
                            &mut registration,
                            call,
                            Err(format!("no thread for it: {err}")),
                            served.as_ref(),
                        )?;
                    }
                }
                Err(err) => finish(&mut registration, call, Err(err), served.as_ref())?,
            }
        }
        while let Ok((call, result)) = done_rx.try_recv() {
            running -= 1;
            finish(&mut registration, call, result, served.as_ref())?;
        }
    }
}

/// The live data's session: publishes every update as it comes until the session breaks (an error), the board's id
/// changes or `shutdown` (`Ok`).
fn publish(
    served: &Arc<dyn Served>,
    address: &Address,
    shutdown: &AtomicBool,
) -> Result<(), String> {
    let Some(board_id) = wait_for_id(served, shutdown) else {
        return Ok(());
    };
    let orion = connect(address, "helios-api-topics")?;
    let name = resource_name(&board_id);
    let mut publishers: Vec<Publisher> = Vec::with_capacity(TOPICS.len());
    for (topic, max_payload, history) in TOPICS {
        let full = format!("{name}.{topic}");
        publishers.push(
            orion
                .declare(&TopicDecl {
                    name: &full,
                    fields: &FIELDS,
                    history,
                    expiry_ms: 0,
                    max_payload,
                    on_subscribe: OnSubscribe::Latest,
                })
                .map_err(|err| format!("declare {full}: {err}"))?,
        );
    }
    let mut too_large = [false; TOPICS.len()];
    let mut ordered: Vec<(usize, Update)> = Vec::with_capacity(16);
    let mut encode_buf: Vec<u8> = Vec::with_capacity(8 * 1024);
    // Every topic's data now, then what changes after it.
    let (mut seen, mut pending) = served.current();
    loop {
        if shutdown.load(Ordering::Relaxed) || served.board_id().is_some_and(|now| now != board_id)
        {
            return Ok(());
        }
        // The session is kept, and a new subscriber let in.
        while orion
            .pump(Duration::ZERO)
            .map_err(|err| format!("session: {err}"))?
        {}
        if pending.is_empty() {
            (seen, pending) = served.updates_wait(seen, TICK);
        }
        if pending.is_empty() {
            continue;
        }
        // Coalesce latest-only snapshot topics (indices 0..4: board_fast, board, settings, jobs)
        // when multiple updates arrive in one tick, while keeping every per-frame detection,
        // calibration, and custom pipeline output update (indices 4..7) in order.
        let mut latest_snapshot: [Option<Update>; 4] = [None, None, None, None];
        ordered.clear();
        for update in pending.drain(..) {
            let Some(index) = topic_for(&update.topic, &board_id) else {
                continue;
            };
            if index < latest_snapshot.len() {
                latest_snapshot[index] = Some(update);
            } else {
                ordered.push((index, update));
            }
        }
        for (index, slot) in latest_snapshot.into_iter().enumerate() {
            if let Some(update) = slot {
                ordered.push((index, update));
            }
        }
        for (index, update) in ordered.drain(..) {
            encode_buf.clear();
            let _ = serde_json::to_writer(&mut encode_buf, &update.data);
            if encode_buf.len() > TOPICS[index].1 as usize {
                if !too_large[index] {
                    too_large[index] = true;
                    served.log_line(&format!(
                        "orion api: {name}.{} skipped a value of {} bytes (at most {})",
                        TOPICS[index].0,
                        encode_buf.len(),
                        TOPICS[index].1
                    ));
                }
                continue;
            }
            publishers[index]
                .publish(
                    FieldId(0),
                    SampleTime::from_nanos(crate::monotonic_ns()),
                    &encode_buf,
                )
                .map_err(|err| format!("publish {name}.{}: {err}", TOPICS[index].0))?;
        }
    }
}

/// A run's arguments: none, or a JSON object.
fn arguments(raw: &[u8]) -> Result<Value, String> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    match serde_json::from_slice::<Value>(raw) {
        Ok(value @ (Value::Object(_) | Value::Null)) => Ok(value),
        Ok(_) => Err("the arguments are not a JSON object".to_owned()),
        Err(err) => Err(format!("the arguments are not JSON: {err}")),
    }
}

/// Ends a run with its call's result. Only a lost connection ends the session: anything else Orion
/// says no to (an output larger than a run's may be, which Orion finished as failed in its place,
/// saying so to the caller) goes in the log, and the session goes on.
fn finish(
    registration: &mut Registration,
    call: u64,
    result: Result<Value, String>,
    served: &dyn Served,
) -> Result<(), String> {
    let sent = match result {
        Ok(value) => registration.finish(
            call,
            Outcome::Succeeded,
            &serde_json::to_vec(&value).unwrap_or_default(),
            "",
        ),
        Err(err) => registration.finish(call, Outcome::Failed, &[], &err),
    };
    match sent {
        Ok(()) => Ok(()),
        Err(err) if err.is_lost() => Err(format!("session: {err}")),
        Err(err) => {
            served.log_line(&format!("orion api: run {call}: {err}"));
            Ok(())
        }
    }
}

/// Writes the resource's record: its actions and topics, by full name; or, `deleted`, removes it.
fn write_record(
    orion: &Orion,
    resource: &ResourceName,
    state: ResourceState,
    deleted: bool,
) -> Result<(), String> {
    let name = resource.as_str();
    let actions: Vec<String> = api::CALLS
        .iter()
        .map(|call| format!("{name}.{}", call.name))
        .collect();
    let topics: Vec<String> = TOPICS
        .iter()
        .map(|(topic, _, _)| format!("{name}.{topic}"))
        .collect();
    let actions: Vec<Offered<'_>> = actions.iter().map(|name| Offered { name }).collect();
    let topics: Vec<Offered<'_>> = topics.iter().map(|name| Offered { name }).collect();
    let description = ResourceDescription {
        topics: List::new(&topics),
        actions: List::new(&actions),
        labels: List::default(),
    };
    let too_long = |_| format!("{name}: too much for a record");
    let mut attributes = vec![0_u8; 32 * 1024];
    let len = encode_fields(&description, &mut attributes).map_err(too_long)?;
    let record = ResourceRecord {
        name: resource.clone(),
        kind: KIND,
        node: orion.welcomed().node,
        state,
        attributes: Bytes(&attributes[..len]),
    };
    let mut value = vec![0_u8; len + 512];
    let len = encode_fields(&record, &mut value).map_err(too_long)?;
    orion
        .records()
        .put(&[RecordEntry {
            class: RecordClass::Resource,
            key: name,
            stamp: HlcTimestamp::ZERO,
            deleted,
            value: Bytes(&value[..len]),
        }])
        .map(|_| ())
        .map_err(|err| format!("record {name}: {err}"))
}

/// Takes `resource`'s record away when this board's provider of it is gone: `false` while there still is one, `true`
/// when nothing of it is left.
pub fn forget(orion: &Orion, resource: &str) -> Result<bool, String> {
    let node = orion.welcomed().node;
    for record in orion
        .records()
        .get(RecordClass::Resource, resource)
        .map_err(|err| format!("{resource}: {err}"))?
    {
        if record.deleted || record.key != resource {
            continue;
        }
        let Ok(found) = ResourceRecord::decode(&record.value) else {
            continue;
        };
        if found.node != node {
            continue;
        }
        if found.state != ResourceState::Lost {
            return Ok(false);
        }
        orion
            .records()
            .put(&[RecordEntry {
                class: RecordClass::Resource,
                key: &record.key,
                stamp: HlcTimestamp::ZERO,
                deleted: true,
                value: Bytes(&record.value),
            }])
            .map_err(|err| format!("{resource}: {err}"))?;
    }
    Ok(true)
}

/// Removes the records of this board's old names: a `device` resource on this node under the
/// board's family (`helios-raze-`) other than `current`, as an earlier version or boot named it,
/// is left Lost by nothing else. Another family's names (an MCU board on this node's gateway)
/// are not this board's and stay. The names removed; a store that cannot be read removes none.
fn remove_old_names(orion: &Orion, board_id: &str, current: &ResourceName) -> Vec<String> {
    let family = board_id
        .split_once(':')
        .map_or(board_id, |(family, _)| family);
    let prefix = resource_name(&format!("{family}:"));
    let node = orion.welcomed().node;
    let Ok(records) = orion.records().get(RecordClass::Resource, &prefix) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for record in records {
        if record.deleted || record.key == current.as_str() || !record.key.starts_with(&prefix) {
            continue;
        }
        let Ok(found) = ResourceRecord::decode(&record.value) else {
            continue;
        };
        if found.kind != KIND || found.node != node {
            continue;
        }
        let gone = orion.records().put(&[RecordEntry {
            class: RecordClass::Resource,
            key: &record.key,
            stamp: HlcTimestamp::ZERO,
            deleted: true,
            value: Bytes(&record.value),
        }]);
        if gone.is_ok() {
            removed.push(record.key);
        }
    }
    removed
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::sync::Mutex;
    use std::time::Instant;

    use orion::actions::{ActionCall, Finished};
    use orion_test_board::TestBoard;
    use serde_json::json;

    use super::*;

    const BOARD: &str = "raze:T1";
    const RESOURCE: &str = "helios-raze-T1";

    /// A board API with three calls, a board id a test sets, and updates a test pushes.
    struct Fake {
        board_id: Mutex<Option<String>>,
        updates: Mutex<Vec<Update>>,
        /// Data a topic had before any update (the settings a board starts with).
        known: Mutex<Vec<Update>>,
    }

    impl Fake {
        fn new(board_id: Option<&str>) -> Self {
            Self {
                board_id: Mutex::new(board_id.map(str::to_owned)),
                updates: Mutex::default(),
                known: Mutex::default(),
            }
        }

        fn set_board_id(&self, board_id: &str) {
            *self.board_id.lock().unwrap() = Some(board_id.to_owned());
        }

        fn push(&self, topic: &str, data: Value) {
            self.updates.lock().unwrap().push(Update {
                topic: topic.to_owned(),
                data,
            });
        }
    }

    impl Served for Fake {
        fn board_id(&self) -> Option<String> {
            self.board_id.lock().unwrap().clone()
        }

        fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            match name {
                "snapshot" => Ok(json!({ "args": args })),
                // More than a frame: what `board.pipeline.catalog` once answered in one go.
                "board.pipeline.catalog" => Ok(json!({ "nodes": "x".repeat(100 * 1024) })),
                _ => Err(format!("{name} failed here")),
            }
        }

        fn updates_since(&self, after: u64) -> (u64, Vec<Update>) {
            let updates = self.updates.lock().unwrap();
            let after = usize::try_from(after).unwrap();
            (
                updates.len() as u64,
                updates[after.min(updates.len())..].to_vec(),
            )
        }

        fn current(&self) -> (u64, Vec<Update>) {
            let updates = self.updates.lock().unwrap();
            let mut last: Vec<Update> = self.known.lock().unwrap().clone();
            for update in updates.iter() {
                last.retain(|u| u.topic != update.topic);
                last.push(update.clone());
            }
            (updates.len() as u64, last)
        }

        fn log_line(&self, _line: &str) {}
    }

    fn run(orion: &Orion, name: &str, args: &[u8]) -> Finished {
        run_on(orion, RESOURCE, name, args)
    }

    fn run_on(orion: &Orion, resource: &str, name: &str, args: &[u8]) -> Finished {
        orion
            .run(&ActionCall {
                name,
                target: Target::Resource(resource.parse().unwrap()),
                args,
                deadline_ms: 10_000,
                detached: false,
            })
            .unwrap()
            .finish(Duration::from_secs(10))
            .unwrap()
    }

    #[test]
    fn resource_names_follow_the_mcu_form() {
        assert_eq!(resource_name("raze:0123abcd"), "helios-raze-0123abcd");
        assert_eq!(resource_name("a b/c"), "helios-a-b-c");
        assert_eq!(resource_name(&"x".repeat(80)).len(), NAME_MAX);
        assert_eq!(topic_for("board_fast:raze:T1", BOARD), Some(0));
        assert_eq!(topic_for("board:raze:T1", BOARD), Some(1));
        assert_eq!(topic_for("board:raze:T2", BOARD), None);
        assert_eq!(topic_for("detections:raze:T1", BOARD), Some(4));
        assert_eq!(topic_for("detections:raze:T2", BOARD), None);
        assert_eq!(topic_for("calibration:raze:T1", BOARD), Some(5));
        assert_eq!(topic_for("settings", BOARD), Some(2));
        assert_eq!(topic_for("addons", BOARD), Some(7));
        assert_eq!(topic_for("inventory", BOARD), None);
    }

    /// A program on the board finds the resource, runs calls as its actions and reads its live data,
    /// all through the board's own Orion.
    #[test]
    fn calls_are_actions_and_updates_are_topics_of_the_board_resource() {
        let board = TestBoard::start("helios-api-orion");
        let fake = Arc::new(Fake::new(Some(BOARD)));
        fake.push("board_fast:raze:T1", json!({ "ts_ms": 1 }));
        fake.push("board_fast:raze:T9", json!({ "ts_ms": 9 }));
        // The settings the board starts with, never changed: no update says them.
        fake.known.lock().unwrap().push(Update {
            topic: "settings".to_owned(),
            data: json!({ "theme": "system" }),
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        spawn(
            Arc::clone(&fake) as Arc<dyn Served>,
            board.address(),
            Arc::clone(&shutdown),
        );

        let atlas = board.connect("atlas").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let found = loop {
            if let Some(found) = atlas
                .resources(RESOURCE)
                .unwrap()
                .into_iter()
                .find(|found| found.name == RESOURCE)
            {
                break found;
            }
            assert!(Instant::now() < deadline, "the resource never showed");
            thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(found.kind, "device");
        assert_eq!(found.state, ResourceState::Ready);
        assert_eq!(found.actions.len(), api::CALLS.len());
        assert!(found.actions.contains(&format!("{RESOURCE}.board.journal")));
        assert!(found.topics.contains(&format!("{RESOURCE}.board_fast")));

        let ok = run(&atlas, "snapshot", br#"{"x":1}"#);
        assert_eq!(ok.outcome, Outcome::Succeeded, "{}", ok.detail);
        let out: Value = serde_json::from_slice(&ok.output).unwrap();
        assert_eq!(out, json!({ "args": { "x": 1 } }));
        let none = run(&atlas, "snapshot", b"");
        assert_eq!(none.outcome, Outcome::Succeeded, "{}", none.detail);
        assert_eq!(
            serde_json::from_slice::<Value>(&none.output).unwrap(),
            json!({ "args": null })
        );

        let failed = run(&atlas, "board.journal", b"{}");
        assert_eq!(failed.outcome, Outcome::Failed);
        assert_eq!(failed.detail, "board.journal failed here");
        let bad = run(&atlas, "snapshot", b"[1]");
        assert_eq!(bad.outcome, Outcome::Failed);
        assert!(bad.detail.contains("JSON object"), "{}", bad.detail);

        // An answer larger than a frame fails that run, and the session goes on.
        let big = run(&atlas, "board.pipeline.catalog", b"{}");
        assert_eq!(big.outcome, Outcome::Failed);
        assert!(
            big.detail.contains("bytes, over the") && big.detail.contains("-byte limit"),
            "{}",
            big.detail
        );
        let after = run(&atlas, "snapshot", b"{}");
        assert_eq!(after.outcome, Outcome::Succeeded, "{}", after.detail);

        // The settings are on their topic from the start, though nobody changed them.
        let mut settings = atlas.subscribe(&format!("{RESOURCE}.settings")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let latest = settings
                .latest(FieldId(0))
                .map(|sample| serde_json::from_slice::<Value>(sample.payload).unwrap());
            if latest == Some(json!({ "theme": "system" })) {
                break;
            }
            assert!(Instant::now() < deadline, "settings says {latest:?}");
            let _ = settings.wait(Duration::from_millis(100));
        }

        let mut fast = atlas.subscribe(&format!("{RESOURCE}.board_fast")).unwrap();
        fake.push("board_fast:raze:T1", json!({ "ts_ms": 2 }));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let latest = fast
                .latest(FieldId(0))
                .map(|sample| serde_json::from_slice::<Value>(sample.payload).unwrap());
            if latest == Some(json!({ "ts_ms": 2 })) {
                break;
            }
            assert!(Instant::now() < deadline, "board_fast says {latest:?}");
            let _ = fast.wait(Duration::from_millis(100));
        }
        shutdown.store(true, Ordering::Relaxed);
    }

    /// The names of the `helios-` resources the board lists, and their states.
    fn helios_resources(atlas: &Orion) -> Vec<(String, ResourceState)> {
        let mut found: Vec<_> = atlas
            .resources("helios-")
            .unwrap()
            .into_iter()
            .filter(|found| found.name.starts_with("helios-"))
            .map(|found| (found.name, found.state))
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    fn wait_for(atlas: &Orion, want: &[(&str, ResourceState)]) {
        let want: Vec<(String, ResourceState)> =
            want.iter().map(|(n, s)| ((*n).to_owned(), *s)).collect();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let found = helios_resources(atlas);
            if found == want {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the board lists {found:?}, not {want:?}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Names an earlier version or boot gave this board are removed when it starts; another family's
    /// name on the same node (an MCU board's) stays.
    #[test]
    fn old_names_of_this_board_are_removed_at_start() {
        let board = TestBoard::start("helios-api-old-names");
        {
            let earlier = board.connect("helios-api").unwrap();
            for old in ["helios-raze-raze-T1", "helios-esp32-c5-147-T9"] {
                write_record(&earlier, &old.parse().unwrap(), ResourceState::Lost, false).unwrap();
            }
        }
        let atlas = board.connect("atlas").unwrap();
        wait_for(
            &atlas,
            &[
                ("helios-esp32-c5-147-T9", ResourceState::Lost),
                ("helios-raze-raze-T1", ResourceState::Lost),
            ],
        );
        let fake = Arc::new(Fake::new(Some(BOARD)));
        let shutdown = Arc::new(AtomicBool::new(false));
        spawn(
            Arc::clone(&fake) as Arc<dyn Served>,
            board.address(),
            Arc::clone(&shutdown),
        );
        wait_for(
            &atlas,
            &[
                ("helios-esp32-c5-147-T9", ResourceState::Lost),
                (RESOURCE, ResourceState::Ready),
            ],
        );
        shutdown.store(true, Ordering::Relaxed);
    }

    /// A resource is taken away once its provider is gone, and not before: a removed add-on's name is free again.
    #[test]
    fn a_gone_provider_s_resource_is_forgotten() {
        let board = TestBoard::start("helios-api-forget");
        let ours = board.connect("helios-api").unwrap();
        let addon = board.connect("addon").unwrap();
        let name = "helios-addon-test";
        write_record(&addon, &name.parse().unwrap(), ResourceState::Ready, false).unwrap();
        wait_for(&ours, &[(name, ResourceState::Ready)]);
        assert_eq!(forget(&ours, name), Ok(false), "still offered");
        drop(addon);
        wait_for(&ours, &[(name, ResourceState::Lost)]);
        assert_eq!(forget(&ours, name), Ok(true));
        wait_for(&ours, &[]);
        assert_eq!(forget(&ours, name), Ok(true), "nothing is left");
    }

    /// The board's id comes late and then changes: nothing is offered before it, and the old name is
    /// removed, record and actions, when the new one comes.
    #[test]
    fn a_late_board_id_is_waited_for_and_a_changed_one_replaces_the_old_name() {
        let board = TestBoard::start("helios-api-late-id");
        let fake = Arc::new(Fake::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        spawn(
            Arc::clone(&fake) as Arc<dyn Served>,
            board.address(),
            Arc::clone(&shutdown),
        );
        let atlas = board.connect("atlas").unwrap();

        thread::sleep(Duration::from_millis(500));
        assert_eq!(
            helios_resources(&atlas),
            [],
            "offered before the id was known"
        );

        fake.set_board_id("raze:A");
        wait_for(&atlas, &[("helios-raze-A", ResourceState::Ready)]);
        let first = run_on(&atlas, "helios-raze-A", "snapshot", b"{}");
        assert_eq!(first.outcome, Outcome::Succeeded, "{}", first.detail);

        fake.set_board_id("raze:B");
        wait_for(&atlas, &[("helios-raze-B", ResourceState::Ready)]);
        let second = run_on(&atlas, "helios-raze-B", "snapshot", b"{}");
        assert_eq!(second.outcome, Outcome::Succeeded, "{}", second.detail);
        let old = atlas.run(&ActionCall {
            name: "snapshot",
            target: Target::Resource("helios-raze-A".parse().unwrap()),
            args: b"{}",
            deadline_ms: 2_000,
            detached: false,
        });
        let answered = old.is_ok_and(|mut run| {
            matches!(run.finish(Duration::from_secs(5)), Ok(done) if done.outcome == Outcome::Succeeded)
        });
        assert!(!answered, "the old name still answers");
        shutdown.store(true, Ordering::Relaxed);
    }
}
