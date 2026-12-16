//! One session with the board: its results in, the keys out, robot code's commands and the page's calls answered.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use orion::actions::{Admits, Outcome, Policy, Registration, Request};
use orion::provider::ResourceState;
use orion::topics::{
    Back, Field, FieldId, FieldType, Next, OnSubscribe, Publisher, SampleTime, Subscriber,
    TopicDecl,
};
use orion::{Address, Orion};
use serde_json::{Value, json};

use crate::Config;
use crate::board::{self, Ask, Why};
use crate::imu::{Heading, Imu};
use crate::inputs::{Inputs, TAKEN};
use crate::keys::{KEYS, Kind, Lens, Out, Setting, values};
use crate::slots::{self, Mark, Pipeline, SLOTS, Table};

pub const RESOURCE: &str = "addon-limelight";
/// The page's calls (`page.toml`).
const CALLS: [&str; 9] = [
    "cameras.list",
    "graphs.list",
    "slots.get",
    "slot.set",
    "slot.mark",
    "slot.json",
    "slot.clear",
    "status.get",
    "gyro.set",
];
/// The most a command or a call of the page waits while no result comes.
const TICK: Duration = Duration::from_millis(20);
/// How long after its last result a camera sees nothing.
const QUIET: Duration = Duration::from_millis(500);
/// How often the mount and the lens are read again, and every key is sent again.
/// Lemnos's topic of the board's IMU.
const IMU_TOPIC: &str = "lemnos.imu.values";
/// Styx's list of the board's cameras, each with its sockets (`styx.list`'s entries, as state).
const STYX_CAMERAS: &str = "styx.cameras";
/// Where `botpose_wpiblue` and `stddevs` are among the keys.
const MT1_KEY: usize = 14;
const STDDEVS_KEY: usize = 29;
const AGAIN: Duration = Duration::from_secs(1);
/// How long the lights hold what was asked, and when it is asked again.
const LIT: Duration = Duration::from_secs(60);
const BLINK: Duration = Duration::from_millis(250);

/// One camera and the table robot code reads it under.
struct Camera {
    name: String,
    table: String,
    outputs: Outputs<Publisher>,
    taken: Subscriber,
    inputs: Inputs,
    /// MegaTag2's heading: the robot's or the board's IMU's (`imumode_set`).
    heading: Heading,
    /// The robot's gyro's deviation, as the page sets it for this table (degrees).
    gyro_error: f64,
    /// The network name the board answers for this camera, when it has one (`<host>.local`).
    host: Option<String>,
    /// Whether anything on the robot's network reads the `json` dump (Orion counts the NT4 server's subscribers as
    /// one of the topic's): it is made only then, or while the running slot's switch says always.
    json_read: bool,
    /// Its name on the board and its newest result's pipeline and size, once one came.
    stream: String,
    graph: String,
    size: [u32; 2],
    seen: Option<Instant>,
    /// Whether robot code has been told that nothing is seen.
    quiet: bool,
    beat: u32,
    setting: Setting,
    /// What was sent last, and when all of it was.
    sent: Vec<Out>,
    sent_all: Option<Instant>,
    /// What robot code asked for that is done.
    slot_done: Option<usize>,
    mount_done: Option<[f64; 6]>,
    /// The mount the board keeps, once it has said (`camera.mount.get`): robot code's waits for it.
    kept: Option<Option<crate::math::Pose>>,
    tags_done: Option<(String, Vec<u32>)>,
    led_done: Option<u8>,
    led_next: Option<Instant>,
    led_on: bool,
    note: Option<String>,
    /// Its sockets, as Styx lists them: what a slot's pipeline is started on, so it runs on this camera.
    sockets: Vec<String>,
}

/// The session, until the configuration changes (`Ok`) or it breaks.
pub fn run(
    config: &Config,
    state: &Path,
    address: &Address,
    changed: impl Fn() -> bool,
) -> Result<(), String> {
    let orion = board::connect(address, "limelight")?;
    let board = find_board(&orion)?;
    let provider = orion.provider();
    let mut offer = provider.resource(RESOURCE, "addon").map_err(said)?;
    let policy = Policy::new(Admits::OPERATOR.and(Admits::LOCAL).and(Admits::PEER));
    for call in CALLS {
        offer
            .action(call, "", policy)
            .map_err(|why| format!("register {RESOURCE}.{call}: {why}"))?;
    }
    let mut cameras = Vec::new();
    for (name, table) in config.tables() {
        let outputs = declare_table(&table, |decl| {
            offer
                .topic_with(decl)
                .map_err(|why| format!("declare {RESOURCE}.{}: {why}", decl.name))
        })?;
        let taken = format!("{RESOURCE}.{table}-in");
        let newest = Back {
            within: Duration::ZERO,
            count: 1,
            after: None,
        };
        let taken = orion
            .subscribe_back(&taken, &newest)
            .or_else(|_| orion.subscribe(&taken))
            .map_err(|why| format!("subscribe {taken}: {why}"))?;
        cameras.push(Camera::new(name, table, outputs, taken));
    }
    let hosts = config.hosts();
    for camera in &mut cameras {
        camera.host = hosts
            .iter()
            .find(|(c, _)| *c == camera.name)
            .map(|(_, h)| h.clone());
    }
    let mut resource = offer
        .publish(ResourceState::Ready)
        .map_err(|why| why.to_string())?;
    let mut results = orion
        .subscribe(&format!("{board}.detections"))
        .map_err(said)?;
    let mut listed = orion
        .subscribe(&format!("{board}.pipelines"))
        .map_err(said)?;
    // The board's IMU (Lemnos's `imu/1`): read while subscribed, so the heading is summed all along.
    let mut moved = orion.subscribe(IMU_TOPIC).ok();
    // Each camera's sockets: a slot's pipeline is started on its own table's camera.
    let newest = Back {
        within: Duration::ZERO,
        count: 1,
        after: None,
    };
    let mut styx = orion
        .subscribe_back(STYX_CAMERAS, &newest)
        .or_else(|_| orion.subscribe(STYX_CAMERAS))
        .ok();
    let mut styx_said = Vec::new();
    let mut imu = Imu::default();

    let (asks, answers) = board::start(address.clone(), board.clone());
    let slots_file = state.join("slots.json");
    let mut tables = slots::load(&slots_file);
    let mut pipelines: Option<Vec<Pipeline>> = None;
    let mut names = json!({"state": "asked"});
    ask(&asks, "addon.nt4.set", rules(&cameras), Why::Names)?;
    aliases(&asks, &cameras, &state.join("aliases.json"))?;
    eprintln!(
        "{board}: {}",
        cameras
            .iter()
            .map(|c| format!("{} as {}", c.name, c.table))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let mut again = Instant::now();
    loop {
        results.wait(TICK).map_err(said)?;
        if let Some(sample) = listed.latest(FieldId(0)) {
            let now = pipelines_of(sample.payload);
            if now.is_some() && now != pipelines {
                pipelines = now;
                let here = pipelines.as_deref().unwrap_or_default();
                let mut moved = false;
                for (at, camera) in cameras.iter().enumerate() {
                    if at == 0 && !tables.contains_key(&camera.name) {
                        tables.insert(camera.name.clone(), Table::first(here));
                        moved = true;
                    }
                    let table = tables.entry(camera.name.clone()).or_default();
                    moved |= table.sync(here, at == 0 && config.autofill());
                }
                if moved {
                    slots::save(&slots_file, &tables)?;
                }
            }
        }
        if let Some(sample) = styx.as_mut().and_then(|s| s.latest(FieldId(2)))
            && sample.payload != &*styx_said
        {
            styx_said = sample.payload.to_vec();
            let listed = sockets_of(&styx_said);
            for camera in &mut cameras {
                camera.sockets = listed
                    .iter()
                    .find(|sockets| sockets.iter().any(|s| is_of(stream_of(s), &camera.name)))
                    .cloned()
                    .unwrap_or_default();
            }
        }
        let here = pipelines.as_deref().unwrap_or_default();
        if let Some(moved) = moved.as_mut() {
            loop {
                match moved.next() {
                    Next::Sample(s) => {
                        imu.take(usize::from(s.field.0), s.time.as_nanos(), s.payload)
                    }
                    Next::Skipped(_) => {}
                    Next::Empty => break,
                }
            }
            imu.settle();
        }
        for camera in &mut cameras {
            camera.gyro_error = tables
                .get(&camera.name)
                .map_or(slots::GYRO_ERROR, Table::gyro_error);
            camera.take(&imu);
        }
        loop {
            match results.next() {
                Next::Sample(sample) => {
                    let Ok(result) = serde_json::from_slice::<Value>(sample.payload) else {
                        continue;
                    };
                    let stream = result["camera"].as_str().unwrap_or_default();
                    let Some(camera) = whose(&mut cameras, stream) else {
                        continue;
                    };
                    let table = tables.get(&camera.name);
                    camera.say(&result, table, here, sample.time, &imu)?;
                }
                Next::Skipped(_) => {}
                Next::Empty => break,
            }
        }
        let several = cameras.len() > 1;
        for (at, camera) in cameras.iter_mut().enumerate() {
            camera.say_nothing()?;
            if pipelines.is_some() {
                camera.switch(at, tables.get(&camera.name), here, several, &asks)?;
            }
            camera.act(&asks)?;
        }
        while let Ok(answer) = answers.try_recv() {
            match (answer.why, answer.result) {
                (Why::Mount(at), Ok(value)) => {
                    let kept = board::mount_of(&value);
                    cameras[at].kept = Some(kept);
                    cameras[at].setting.mount = kept.unwrap_or(Setting::default().mount);
                }
                (Why::Lens(at), value) => {
                    cameras[at].setting.lens = value.ok().and_then(|value| lens_of(&value));
                }
                (Why::Names, value) => {
                    let now = match value {
                        Ok(value) => value["nt4"].clone(),
                        Err(why) => json!({"state": "refused", "reason": why}),
                    };
                    if now != names {
                        eprintln!("the NetworkTables names: {now}");
                    }
                    names = now;
                }
                (Why::Alias(at), Ok(_)) => {
                    let host = cameras[at].host.as_deref().unwrap_or_default();
                    eprintln!("{}: dashboards find it as {host}.local", cameras[at].table);
                }
                (Why::Alias(at), Err(why)) => {
                    eprintln!("{}: no network name: {why}", cameras[at].table);
                    cameras[at].note = Some(format!("no network name: {why}"));
                }
                (Why::Switch(at, slot), Ok(_)) => {
                    cameras[at].note = Some(format!("robot code chose slot {slot}"));
                }
                (Why::Switch(at, slot), Err(why)) => {
                    eprintln!("slot {slot}: {why}");
                    // Asked again at the next command.
                    cameras[at].slot_done = None;
                    cameras[at].inputs.pipeline = None;
                    cameras[at].note = Some(format!("slot {slot} did not start: {why}"));
                }
                (Why::Mount(_), Err(why)) | (Why::Do, Err(why)) => eprintln!("{why}"),
                (Why::Do, Ok(_)) => {}
            }
        }
        if again.elapsed() >= AGAIN {
            again = Instant::now();
            if changed() {
                return Ok(());
            }
            for (at, camera) in cameras.iter().enumerate() {
                if camera.stream.is_empty() {
                    continue;
                }
                let [width, height] = camera.size;
                let args = json!({"camera": camera.stream});
                ask(&asks, "camera.mount.get", args, Why::Mount(at))?;
                let args = json!({"camera": camera.stream, "width": width, "height": height});
                ask(&asks, "calibration.get", args, Why::Lens(at))?;
            }
            if names["state"] != "active" {
                ask(&asks, "addon.nt4.set", rules(&cameras), Why::Names)?;
            }
        }
        if let Some(requests) = resource.requests() {
            while let Some(request) = requests.poll().map_err(said)? {
                if let Request::Run {
                    call, name, args, ..
                } = request
                {
                    let name = name.strip_prefix(RESOURCE).unwrap_or(&name);
                    let args = serde_json::from_slice(&args).unwrap_or(Value::Null);
                    let done = page(
                        name.trim_start_matches('.'),
                        &args,
                        &cameras,
                        here,
                        &mut tables,
                        &names,
                    );
                    let done = done.and_then(|(value, wrote)| {
                        if wrote {
                            slots::save(&slots_file, &tables)?;
                        }
                        Ok(value)
                    });
                    finish(requests, call, done)?;
                }
            }
        }
    }
}

/// Asks HeliOS to publish each camera under its network name, as a Limelight's (`/CameraPublisher/<name>` and its
/// stream at `http://<name>.local:5800/`), and to drop the names this add-on asked for before and holds no longer. The
/// names asked are kept in `file`.
fn aliases(asks: &Sender<Ask>, cameras: &[Camera], file: &Path) -> Result<(), String> {
    let before: Vec<String> = std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let now: Vec<String> = cameras.iter().filter_map(|c| c.host.clone()).collect();
    for gone in before.iter().filter(|name| !now.contains(name)) {
        let args = json!({"name": gone, "camera": ""});
        ask(asks, "camera.publisher.alias", args, Why::Do)?;
    }
    for (at, camera) in cameras.iter().enumerate() {
        if let Some(host) = &camera.host {
            let args = json!({"name": host, "camera": camera.name});
            ask(asks, "camera.publisher.alias", args, Why::Alias(at))?;
        }
    }
    std::fs::write(file, serde_json::to_vec(&now).unwrap_or_default())
        .map_err(|why| format!("{}: {why}", file.display()))
}

fn said(why: impl std::fmt::Display) -> String {
    format!("the board's Orion: {why}")
}

fn ask(asks: &Sender<Ask>, call: &'static str, args: Value, why: Why) -> Result<(), String> {
    asks.send(Ask { call, args, why })
        .map_err(|_| "the calls' thread ended".to_owned())
}

fn finish(to: &mut Registration, call: u64, done: Result<Value, String>) -> Result<(), String> {
    let sent = match done {
        Ok(value) => to.finish(call, Outcome::Succeeded, value.to_string().as_bytes(), ""),
        Err(why) => to.finish(call, Outcome::Failed, &[], &why),
    };
    match sent {
        Err(why) if why.is_lost() => Err(said(why)),
        _ => Ok(()),
    }
}

/// The HeliOS resource of this board.
fn find_board(orion: &Orion) -> Result<String, String> {
    let node = orion.node().map_err(said)?.name;
    let found = orion.resources("helios-").map_err(said)?;
    let name = found
        .into_iter()
        .filter(|r| r.state == ResourceState::Ready && r.node == node)
        .find(|r| {
            r.actions
                .iter()
                .any(|a| a.ends_with(".board.pipeline.activate"))
        })
        .map(|r| r.name);
    name.ok_or_else(|| "HeliOS is not on the board's Orion yet".to_owned())
}

fn field(name: &'static str, ty: FieldType) -> Field<'static> {
    Field {
        name,
        ty,
        unit: "",
        type_name: "",
    }
}

/// Orion reserves the largest sample for every field and every history entry in a
/// topic. Only the per-target arrays and arbitrary labels need 8 KiB each.
#[derive(Clone, Copy)]
enum Output {
    Fixed,
    Variable,
    Json,
}

impl Output {
    fn of(key: &str, kind: Kind) -> Self {
        match (key, kind) {
            ("json", _) => Self::Json,
            (_, Kind::Number)
            | (
                "getpipetype"
                | "t2d"
                | "targetpose_cameraspace"
                | "targetpose_robotspace"
                | "camerapose_targetspace"
                | "botpose_targetspace"
                | "camerapose_robotspace"
                | "stddevs"
                | "imu",
                _,
            ) => Self::Fixed,
            _ => Self::Variable,
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Fixed => "",
            // Table claims cannot contain a dot, so this cannot be another camera's table.
            Self::Variable => ".data",
            Self::Json => "-json",
        }
    }
}

/// The field number is local to its topic. The result vector stays in KEYS order.
struct Outputs<P> {
    fixed: P,
    variable: P,
    dump: P,
    routes: [(Output, FieldId); KEYS.len()],
}

impl<P> Outputs<P> {
    fn publisher(&mut self, at: usize) -> (&mut P, FieldId) {
        let (output, id) = self.routes[at];
        let publisher = match output {
            Output::Fixed => &mut self.fixed,
            Output::Variable => &mut self.variable,
            Output::Json => &mut self.dump,
        };
        (publisher, id)
    }
}

fn declare_table<P, E>(
    table: &str,
    mut declare: impl FnMut(&TopicDecl<'_>) -> Result<P, E>,
) -> Result<Outputs<P>, E> {
    let (mut fixed, mut variable, mut dump) = (Vec::new(), Vec::new(), Vec::new());
    let routes = KEYS.map(|(name, kind)| {
        let output = Output::of(name, kind);
        let fields = match output {
            Output::Fixed => &mut fixed,
            Output::Variable => &mut variable,
            Output::Json => &mut dump,
        };
        let id = FieldId(fields.len() as u16);
        let ty = match kind {
            Kind::Number => FieldType::Float,
            Kind::Numbers => FieldType::FloatArray,
            Kind::Text => FieldType::Text,
        };
        fields.push(field(name, ty));
        (output, id)
    });
    let mut offer = |output: Output, fields: &[Field<'_>], payload, history| {
        let name = format!("{table}{}", output.suffix());
        declare(&topic(&name, fields, payload, history))
    };
    Ok(Outputs {
        // t2d is the largest fixed value, 17 doubles.
        fixed: offer(Output::Fixed, &fixed, 256, 4)?,
        variable: offer(Output::Variable, &variable, 8192, 4)?,
        dump: offer(Output::Json, &dump, 64 * 1024, 2)?,
        routes,
    })
}

fn topic<'a>(
    name: &'a str,
    fields: &'a [Field<'a>],
    max_payload: u32,
    history: u32,
) -> TopicDecl<'a> {
    TopicDecl {
        name,
        fields,
        history,
        expiry_ms: 0,
        max_payload,
        on_subscribe: OnSubscribe::Latest,
    }
}

/// The NetworkTables names of every table: each key goes out as it changes, and what robot code writes comes in.
fn rules(cameras: &[Camera]) -> Value {
    nt4_rules(cameras.iter().map(|c| c.table.as_str()))
}

/// The NetworkTables names of these tables: each key published from its topic, each command taken in.
pub fn nt4_rules<'a>(tables: impl Iterator<Item = &'a str>) -> Value {
    let (mut publish, mut accept) = (Vec::new(), Vec::new());
    for table in tables {
        for (key, kind) in KEYS {
            let topic = Output::of(key, kind).suffix();
            let ty = match kind {
                Kind::Number => "double",
                Kind::Numbers => "double[]",
                Kind::Text => "string",
            };
            publish.push(format!(
                "*{RESOURCE}.{table}{topic}:{key}={ty}@/{table}/{key}"
            ));
        }
        for (key, ty) in TAKEN {
            accept.push(format!("{RESOURCE}.{table}-in:{key}={ty}@/{table}/{key}"));
        }
    }
    json!({"name": "limelight", "publish": publish, "accept": accept})
}

/// The board's pipelines, as its topic lists them.
fn pipelines_of(payload: &[u8]) -> Option<Vec<Pipeline>> {
    let list: Value = serde_json::from_slice(payload).ok()?;
    let one = |p: &Value| {
        let name = p["name"].as_str()?.to_owned();
        Some(Pipeline {
            id: u32::try_from(p["id"].as_u64()?).ok()?,
            own: p["preset"].as_str() != Some(&*name),
            name,
        })
    };
    Some(
        list["pipelines"]
            .as_array()?
            .iter()
            .filter_map(one)
            .collect(),
    )
}

/// A calibration's lens.
fn lens_of(answer: &Value) -> Option<Lens> {
    let is = |k: &str| answer["calibration"][k].as_f64();
    Some(Lens {
        f: [is("fx")?, is("fy")?],
        c: [is("cx")?, is("cy")?],
        size: [answer["width"].as_f64()?, answer["height"].as_f64()?],
    })
}

/// A socket's stream, as results name it: `/run/styx/cameras/<stream>.sock`.
fn stream_of(socket: &str) -> &str {
    let name = socket.rsplit('/').next().unwrap_or(socket);
    name.strip_suffix(".sock").unwrap_or(name)
}

/// Of a camera's sockets, the one its results last came from (`stream`), else its processed stream, else its first.
fn socket_for<'a>(sockets: &'a [String], stream: &str) -> Option<&'a str> {
    let ends = |end: &'static str| move |s: &&String| s.ends_with(end);
    let all = || sockets.iter();
    all()
        .find(|s| !stream.is_empty() && stream_of(s) == stream)
        .or_else(|| all().find(ends(".isp1.sock")))
        .or_else(|| all().find(ends(".isp0.sock")))
        .or_else(|| all().next())
        .map(String::as_str)
}

/// Each camera's sockets in Styx's list (`styx.cameras`' `cameras_json`), its processed ones first.
fn sockets_of(cameras_json: &[u8]) -> Vec<Vec<String>> {
    let Ok(Value::Array(cameras)) = serde_json::from_slice::<Value>(cameras_json) else {
        return Vec::new();
    };
    let sockets = |camera: &Value| {
        ["isp1_socket", "isp0_socket", "socket"]
            .iter()
            .filter_map(|key| camera[key].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    cameras
        .iter()
        .map(sockets)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Whether the board's stream `stream` (`lemnos_cam0-sensor-b466….isp1`) is the camera `name`'s (`cam0`).
fn is_of(stream: &str, name: &str) -> bool {
    let device = stream.split_once('_').map_or(stream, |(_, device)| device);
    device
        .strip_prefix(name)
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
}

fn whose<'a>(cameras: &'a mut [Camera], stream: &str) -> Option<&'a mut Camera> {
    cameras
        .iter_mut()
        .filter(|c| is_of(stream, &c.name))
        .max_by_key(|c| c.name.len())
}

impl Camera {
    fn new(name: String, table: String, outputs: Outputs<Publisher>, taken: Subscriber) -> Self {
        Camera {
            name,
            table,
            outputs,
            taken,
            inputs: Inputs::default(),
            heading: Heading::default(),
            gyro_error: slots::GYRO_ERROR,
            json_read: false,
            host: None,
            stream: String::new(),
            graph: String::new(),
            size: [0; 2],
            seen: None,
            quiet: false,
            beat: 0,
            setting: Setting::default(),
            sent: vec![Out::None; KEYS.len()],
            sent_all: None,
            slot_done: None,
            mount_done: None,
            kept: None,
            tags_done: None,
            led_done: None,
            led_next: None,
            led_on: false,
            note: None,
            sockets: Vec::new(),
        }
    }

    /// Takes in what robot code wrote.
    fn take(&mut self, imu: &Imu) {
        loop {
            match self.taken.next() {
                Next::Sample(s) => {
                    let (at, time) = (usize::from(s.field.0), s.time.as_nanos());
                    self.inputs.take(at, time, s.payload);
                    if TAKEN[at.min(TAKEN.len() - 1)].0 == "robot_orientation_set"
                        && let Some((said, yaw)) = self.inputs.newest()
                        && said == time
                    {
                        self.heading.mode = self.inputs.imu_mode.unwrap_or_default();
                        self.heading.robot_said(imu.at(time), yaw, self.gyro_error);
                    }
                }
                Next::Skipped(_) => {}
                Next::Empty => break,
            }
        }
        self.heading.mode = self.inputs.imu_mode.unwrap_or_default();
        self.heading.alpha = self.inputs.alpha.unwrap_or(Heading::default().alpha);
        self.setting.priority = self.inputs.priority;
        self.setting.offset = self.inputs.offset;
        self.setting.only = self.inputs.only.clone().unwrap_or_default();
    }

    /// Says a result of this camera's.
    fn say(
        &mut self,
        result: &Value,
        table: Option<&Table>,
        pipelines: &[Pipeline],
        heard: SampleTime,
        imu: &Imu,
    ) -> Result<(), String> {
        let text = |k: &str| result[k].as_str().unwrap_or_default().to_owned();
        let size = |k: &str| result[k].as_u64().unwrap_or(0) as u32;
        self.stream = text("camera");
        self.graph = text("graph");
        self.size = [size("frame_width"), size("frame_height")];
        self.seen = Some(Instant::now());
        self.quiet = false;
        self.beat = (self.beat + 1) % 2_000_000_000;

        let id = pipelines
            .iter()
            .find(|p| p.name == self.graph)
            .map(|p| p.id);
        let slot = id.zip(table).and_then(|(id, table)| table.slot_of(id));
        self.setting.slot = slot.map_or(-1, |slot| slot as i32);
        self.setting.json = self.json_read()
            || slot
                .zip(table)
                .is_some_and(|(slot, table)| table.rows()[slot].json);
        let taken = result["timestamp_ns"].as_u64().unwrap_or(0);
        let robot = self.inputs.turn(taken);
        let mark = imu.at(taken);
        let summed = imu.heading_at(taken);
        let yaw = self.heading.for_mt2(robot.map(|r| r[0]), summed);
        let [_, pitch, roll] = robot.unwrap_or_default();
        self.setting.robot = yaw.map(|yaw| [yaw, pitch, roll]);
        self.setting.heading_sigma = self.heading.sigma_for_mt2(self.gyro_error, mark);
        self.setting.imu = imu.now().map(|(yaw_rate, rate, accel)| {
            let [tilt_roll, tilt_pitch] = imu.tilt().unwrap_or_default();
            let internal = self.heading.internal(summed).unwrap_or(0.0);
            vec![
                yaw.unwrap_or(0.0),
                tilt_roll,
                tilt_pitch,
                internal,
                rate[0],
                rate[1],
                yaw_rate,
                accel[0],
                accel[1],
                accel[2],
            ]
        });
        let at = result["ready_ns"]
            .as_u64()
            .map_or(heard, SampleTime::from_nanos);
        let out = values(result, &self.setting, self.beat);
        // MegaTag1's heading, from two tags or more, for imumode_set 3, with its deviation (1° when the board says
        // none).
        if let Some(Out::Numbers(mt1)) = out.get(MT1_KEY)
            && mt1.get(7).is_some_and(|tags| *tags >= 2.0)
        {
            let sigma = match out.get(STDDEVS_KEY) {
                Some(Out::Numbers(d)) if d.len() == 12 => d[5],
                _ => slots::GYRO_ERROR,
            };
            self.heading.mt1_found(mark, mt1[5], sigma);
        }
        self.publish(out, at)
    }

    /// Whether anything reads the `json` dump now; a change is logged, with the time, to the millisecond.
    fn json_read(&mut self) -> bool {
        let read = self.outputs.dump.subscribers() > 0;
        if read != self.json_read {
            self.json_read = read;
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            let how = if read {
                "read: sent"
            } else {
                "not read: not made"
            };
            eprintln!("{}: json {how} (at {ms} ms)", self.table);
        }
        read
    }

    /// Says once that nothing is seen, when no result comes any more (or none ever did).
    fn say_nothing(&mut self) -> Result<(), String> {
        if self.quiet || self.seen.is_some_and(|at| at.elapsed() < QUIET) {
            return Ok(());
        }
        self.quiet = true;
        self.setting.slot = -1;
        self.setting.json = false;
        self.setting.robot = None;
        let time = SampleTime::now();
        self.publish(values(&Value::Null, &self.setting, self.beat), time)
    }

    /// Sends what changed, and all of it now and then.
    fn publish(&mut self, out: Vec<Out>, time: SampleTime) -> Result<(), String> {
        let all = self.sent_all.is_none_or(|at| at.elapsed() >= AGAIN);
        if all {
            self.sent_all = Some(Instant::now());
        }
        for (at, out) in out.iter().enumerate() {
            if !all && self.sent[at] == *out {
                continue;
            }
            let (publisher, field) = self.outputs.publisher(at);
            let sent = match out {
                Out::Number(v) => publisher.publish(field, time, &v.to_le_bytes()),
                Out::Numbers(v) => {
                    let bytes: Vec<u8> = v.iter().flat_map(|v| v.to_le_bytes()).collect();
                    publisher.publish(field, time, &bytes)
                }
                Out::Text(text) => publisher.publish(field, time, text.as_bytes()),
                Out::None => continue,
            };
            sent.map_err(|why| format!("{}: {why}", KEYS[at].0))?;
        }
        self.sent = out;
        Ok(())
    }

    /// The socket a slot's pipeline runs on: the one this camera's results last came from, else the one the board
    /// starts a pipeline on when it is given none (the processed stream first, as helios-api's `discover_styx_socket`).
    fn socket(&self) -> Option<&str> {
        socket_for(&self.sockets, &self.stream)
    }

    /// Runs the pipeline of the slot robot code chose.
    fn switch(
        &mut self,
        at: usize,
        table: Option<&Table>,
        pipelines: &[Pipeline],
        several: bool,
        asks: &Sender<Ask>,
    ) -> Result<(), String> {
        if let Some(slot) = self.inputs.pipeline
            && self.slot_done != Some(slot)
        {
            let id = table.and_then(|t| t.rows().get(slot)?.pipeline);
            match id.and_then(|id| pipelines.iter().find(|p| p.id == id)) {
                None => {
                    self.slot_done = Some(slot);
                    self.note = Some(format!("robot code chose slot {slot}, which is empty"));
                }
                Some(p) if p.name == self.graph && !self.quiet => self.slot_done = Some(slot),
                Some(p) => {
                    // On this table's camera, as a Limelight's slot is: a pipeline last saved on another camera would
                    // start there otherwise. Until Styx has listed this camera, the switch waits.
                    let Some(socket) = self.socket().map(str::to_owned) else {
                        self.note = Some(format!(
                            "robot code chose slot {slot}: waiting for the camera"
                        ));
                        return Ok(());
                    };
                    self.slot_done = Some(slot);
                    let old = std::mem::take(&mut self.graph);
                    let args = json!({"name": p.name, "additive": several, "cameras": [socket]});
                    ask(asks, "board.pipeline.activate", args, Why::Switch(at, slot))?;
                    // The other cameras' pipelines run on; this camera's old one ends.
                    if several && !old.is_empty() {
                        ask(asks, "board.pipeline.stop", json!({"name": old}), Why::Do)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Does the rest of what robot code asked for.
    fn act(&mut self, asks: &Sender<Ask>) -> Result<(), String> {
        self.lights(asks)?;
        if self.stream.is_empty() {
            return Ok(());
        }
        // Kept on the board, as Atlas's calibration mount is: the later of the two counts, and one the board keeps
        // already is not written again.
        if let Some(six) = self.inputs.mount
            && self.mount_done != Some(six)
            && let Some(kept) = self.kept
        {
            self.mount_done = Some(six);
            if let Some(mount) = board::to_keep(six, kept.as_ref()) {
                self.setting.mount = mount;
                self.kept = Some(Some(mount));
                let args = board::mount_args(&self.stream, &mount);
                ask(asks, "camera.mount.set", args, Why::Do)?;
            }
        }
        if let Some(only) = &self.inputs.only
            && !self.graph.is_empty()
            && self
                .tags_done
                .as_ref()
                .is_none_or(|(g, o)| (g, o) != (&self.graph, only))
        {
            self.tags_done = Some((self.graph.clone(), only.clone()));
            let args = json!({"name": self.graph, "tags": only});
            ask(asks, "board.pipeline.tags", args, Why::Do)?;
        }
        Ok(())
    }

    /// The lights, as `ledMode` has them: the pipeline's own, off, blinking, or on (half of them is all of them).
    fn lights(&mut self, asks: &Sender<Ask>) -> Result<(), String> {
        let mode = self.inputs.led.unwrap_or(0);
        if self.led_done.unwrap_or(0) == mode && self.led_next.is_none_or(|at| Instant::now() < at)
        {
            return Ok(());
        }
        self.led_done = Some(mode);
        let (state, next) = match mode {
            0 => {
                self.led_next = None;
                return ask(asks, "led.release", json!({}), Why::Do);
            }
            1 => ("off", LIT / 2),
            2 | 6..=8 => {
                self.led_on = !self.led_on;
                (if self.led_on { "illuminate" } else { "off" }, BLINK)
            }
            _ => ("illuminate", LIT / 2),
        };
        self.led_next = Some(Instant::now() + next);
        let args = json!({"state": state, "hold_s": LIT.as_secs()});
        ask(asks, "led.request", args, Why::Do)
    }
}

/// A call of the page's: its answer, and whether the slots changed.
fn page(
    call: &str,
    args: &Value,
    cameras: &[Camera],
    pipelines: &[Pipeline],
    tables: &mut BTreeMap<String, Table>,
    names: &Value,
) -> Result<(Value, bool), String> {
    if call == "cameras.list" {
        let list = cameras
            .iter()
            .map(|c| json!({"value": c.name, "label": format!("{} ({})", c.name, c.table)}));
        return Ok((list.collect(), false));
    }
    let name = args["camera"].as_str().unwrap_or_default();
    let camera = cameras
        .iter()
        .find(|c| c.name == name)
        .ok_or_else(|| format!("this board has no camera `{name}` with a table"))?;
    let table = tables.entry(camera.name.clone()).or_default();
    if call == "graphs.list" {
        let one = |p: &Pipeline| json!({"value": p.id.to_string(), "label": p.name});
        return Ok((pipelines.iter().map(one).collect(), false));
    }
    if call == "slots.get" {
        return Ok((rows(table), false));
    }
    if call == "status.get" {
        let gyro = table.gyro_error();
        return Ok((status(camera, names, gyro), false));
    }
    if call == "gyro.set" {
        let deg = args["deg"].as_f64().ok_or("`deg` is a number")?;
        table.set_gyro_error(deg)?;
        let gyro = table.gyro_error();
        return Ok((status(camera, names, gyro), true));
    }
    let slot = args["slot"].as_u64().and_then(|n| usize::try_from(n).ok());
    let slot = slot.filter(|n| *n < SLOTS).ok_or("a slot is 0 to 9")?;
    match call {
        "slot.set" => {
            let id = match &args["graph"] {
                Value::Null => None,
                id => {
                    let id = id.as_str().and_then(|id| id.parse().ok());
                    let known = id.filter(|id| pipelines.iter().any(|p| p.id == *id));
                    Some(known.ok_or("the board has no such pipeline")?)
                }
            };
            table.set(slot, id);
        }
        "slot.mark" => {
            let mark = serde_json::from_value::<Mark>(args["mark"].clone());
            table.mark(
                slot,
                mark.map_err(|_| "a mark is auto, manual or kept_empty")?,
            );
        }
        "slot.json" => table.json(slot, args["on"].as_bool().ok_or("`on` is true or false")?),
        "slot.clear" => table.set(slot, None),
        _ => return Err(format!("`{call}` is not a call of this add-on's")),
    }
    Ok((rows(table), true))
}

fn rows(table: &Table) -> Value {
    let one = |(slot, row): (usize, &slots::Row)| {
        json!({
            "slot": slot,
            "graph": row.pipeline.map(|id| id.to_string()),
            "mark": row.mark,
            "json": row.json,
        })
    };
    table.rows().iter().enumerate().map(one).collect()
}

fn status(camera: &Camera, names: &Value, gyro: f64) -> Value {
    let state = names["state"].as_str().unwrap_or("asked");
    let (tone, text) = match (state, camera.quiet) {
        ("active", false) => ("ok", format!("Robot code reads it as {}", camera.table)),
        ("active", true) => ("warn", "No pipeline runs on this camera".to_owned()),
        _ => ("err", "Not on the robot's network tables".to_owned()),
    };
    let slot = match camera.setting.slot {
        n @ 0.. => n.to_string(),
        _ => "none".to_owned(),
    };
    json!({
        "tone": tone,
        "text": text,
        "detail": names["reason"].as_str().or(camera.note.as_deref()),
        "slot": slot,
        "nt": state,
        "last": camera.inputs.last.as_deref().unwrap_or("none"),
        // MegaTag2's heading: imumode_set, and whether the board's has been set to the field's.
        "imu_mode": camera.heading.mode.number(),
        "imu_set": camera.heading.offset.is_some(),
        "json_read": camera.json_read,
        "host": camera.host.as_deref().map_or("none".to_owned(), |h| format!("{h}.local")),
        "gyro_error": gyro,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn megatag1_is_where_its_heading_is_read() {
        assert_eq!(KEYS[MT1_KEY].0, "botpose_wpiblue");
        assert_eq!(KEYS[STDDEVS_KEY].0, "stddevs");
    }

    #[test]
    fn a_stream_is_its_cameras() {
        let stream = "lemnos_cam0-sensor-b46698758b984a67.isp1";
        assert!(is_of(stream, "cam0"));
        assert!(!is_of(stream, "cam"));
        assert!(!is_of(stream, "cam1"));
        assert!(!is_of("lemnos_cam01-sensor-1.isp1", "cam0"));
        assert!(is_of("v4l2_usb-046d_0825-video0", "usb-046d_0825-video0"));
    }

    #[test]
    fn the_users_pipelines_are_told_from_the_boards() {
        let list = json!({"pipelines": [
            {"id": 1, "name": "apriltag-live", "preset": "apriltag-live", "running": true},
            {"id": 8, "name": "near", "preset": "apriltag-live", "running": false},
            {"id": 9, "name": "mine", "preset": null, "running": false},
        ]});
        let list = pipelines_of(list.to_string().as_bytes()).unwrap();
        assert_eq!(
            list.iter().map(|p| (p.id, p.own)).collect::<Vec<_>>(),
            [(1, false), (8, true), (9, true)]
        );
        assert!(pipelines_of(b"null").is_none());
    }

    #[test]
    fn a_slot_runs_on_its_own_cameras_socket() {
        let listed = br#"[
            {"id":"lemnos:cam0-sensor","socket":"/run/styx/cameras/lemnos_cam0-sensor-1.sock","isp0_socket":null,
             "isp1_socket":"/run/styx/cameras/lemnos_cam0-sensor-1.isp1.sock"},
            {"id":"usb:cam1","state":"stopped"},
            {"id":"replay-field","socket":"/run/styx/cameras/replay-field-2.sock"}
        ]"#;
        let cameras = sockets_of(listed);
        assert_eq!(cameras.len(), 2, "a camera with no socket is left out");
        let cam0 = &cameras[0];
        assert_eq!(cam0[0], "/run/styx/cameras/lemnos_cam0-sensor-1.isp1.sock");
        assert!(
            is_of(stream_of(&cam0[1]), "cam0") && is_of(stream_of(&cameras[1][0]), "replay-field")
        );
        // The one its results come from; with none yet, the processed stream, as the board's own choice.
        assert_eq!(socket_for(cam0, "lemnos_cam0-sensor-1"), Some(&*cam0[1]));
        assert_eq!(socket_for(cam0, ""), Some(&*cam0[0]));
        assert_eq!(
            socket_for(&cameras[1], ""),
            Some("/run/styx/cameras/replay-field-2.sock")
        );
        assert_eq!(socket_for(&[], "lemnos_cam0-sensor-1.isp1"), None);
        assert!(sockets_of(b"null").is_empty());
    }

    const HELIOS: &str = "helios-raze-T1";
    const CAM0: &str = "/run/styx/cameras/lemnos_cam0-sensor-1.isp1.sock";
    const REPLAY: &str = "/run/styx/cameras/replay-field-2.sock";
    const DETECTIONS: &str = r#"{"camera": "lemnos_cam0-sensor-1.isp1", "graph": "near", "frame_width": 640,
        "frame_height": 400, "detections": [{"id": 4, "corners": [[1, 1], [9, 1], [9, 9], [1, 9]]}], "poses": []}"#;

    /// A stand-in for HeliOS on the board `address`: it sends `name` every call made to it, and publishes a result
    /// of the pipeline `near` over and over. As helios-api, a pipeline runs on the camera it is given, else on the
    /// one it was last saved with: `far` was last saved on the replay camera. Styx lists cam0 and that one.
    fn helios(address: Address, made: Sender<(String, Value)>) {
        let styx = orion::Orion::connect(&address, "styx").unwrap();
        let mut styx_offer = styx.provider().resource("styx", "device").unwrap();
        let listed = ["generation", "count", "cameras_json"].map(|n| field(n, FieldType::Text));
        let mut styx_list = styx_offer
            .topic_with(&topic("cameras", &listed, 4096, 2))
            .unwrap();
        let _styx_kept = styx_offer.publish(ResourceState::Ready).unwrap();
        let cameras = json!([
            {"id": "lemnos:cam0-sensor", "socket": CAM0.replace(".isp1", ""), "isp1_socket": CAM0},
            {"id": "replay-field", "socket": REPLAY},
        ]);
        let saved = |name: &str| if name == "far" { REPLAY } else { CAM0 };
        let mut on = CAM0.to_owned();
        let orion = orion::Orion::connect(&address, "helios-api").unwrap();
        let mut offer = orion.provider().resource(HELIOS, "device").unwrap();
        let policy = Policy::new(Admits::LOCAL);
        offer.action("board.pipeline.activate", "", policy).unwrap();
        let text = [field("json", FieldType::Text)];
        let mut results = offer
            .topic_with(&topic("detections", &text, 4096, 8))
            .unwrap();
        let mut list = offer
            .topic_with(&topic("pipelines", &text, 4096, 2))
            .unwrap();
        let mut asked = None;
        // As helios-api has them: a call is an action of its own name, its target the board.
        for name in [
            "addon.nt4.set",
            "board.pipeline.activate",
            "camera.mount.get",
            "camera.mount.set",
            "calibration.get",
            "led.request",
            "led.release",
            "board.pipeline.tags",
        ] {
            let target = orion::actions::Target::Resource(HELIOS.parse().unwrap());
            let decl = orion::actions::ActionDecl {
                name,
                target,
                description: "",
            };
            asked = Some(orion.register_action(&decl, policy).unwrap());
        }
        let _kept = offer.publish(ResourceState::Ready).unwrap();
        let mut asked = asked.unwrap();
        let pipelines = json!({"pipelines": [
            {"id": 1, "name": "apriltag-live", "preset": "apriltag-live", "running": false},
            {"id": 8, "name": "near", "preset": null, "running": true},
            {"id": 9, "name": "far", "preset": null, "running": false},
        ]});
        let mut graph = "near".to_owned();
        loop {
            let now = SampleTime::now();
            let result = DETECTIONS
                .replace("near", &graph)
                .replace("lemnos_cam0-sensor-1.isp1", stream_of(&on));
            list.publish(FieldId(0), now, pipelines.to_string().as_bytes())
                .unwrap();
            styx_list
                .publish(FieldId(2), now, cameras.to_string().as_bytes())
                .unwrap();
            results.publish(FieldId(0), now, result.as_bytes()).unwrap();
            let Some(request) = asked.wait(Duration::from_millis(10)).unwrap() else {
                continue;
            };
            let Request::Run {
                call, name, args, ..
            } = request
            else {
                continue;
            };
            let args: Value = serde_json::from_slice(&args).unwrap();
            if name == "board.pipeline.activate" {
                graph = args["name"].as_str().unwrap().to_owned();
                on = args["cameras"][0]
                    .as_str()
                    .unwrap_or(saved(&graph))
                    .to_owned();
            }
            let answer = json!({"nt4": {"state": "active"}});
            asked
                .finish(call, Outcome::Succeeded, answer.to_string().as_bytes(), "")
                .unwrap();
            if made.send((name, args)).is_err() {
                return;
            }
        }
    }

    /// A sensor, two replays and USB. Leave 12 MiB of the default 16 MiB for the board's
    /// other publishers (helios-api alone reserves over 9 MiB). A failed declaration
    /// here prevents the add-on from publishing its resource and answering slot calls.
    #[test]
    fn four_tables_fit_beside_the_boards_other_topics() {
        use orion_broker::{Broker, LocalPublisher};
        use orion_nt4::Value as Nt;
        use orion_nt4_gateway::{Entry, Mapped};

        let topics = Broker::new("board".parse().unwrap(), Default::default()).topics();
        let _occupied = LocalPublisher::declare(
            &topics,
            "other.data",
            &[("data", FieldType::Text, "")],
            8,
            1536 * 1024,
        )
        .unwrap();
        let tables = [
            "limelight",
            "limelight-replay-field",
            "limelight-replay-room",
            "limelight-xhci-hcd_0-1",
        ];
        let before = topics.borrow().bytes();
        let mut outputs = tables.map(|table| {
            declare_table(table, |decl| {
                let name = format!("{RESOURCE}.{}", decl.name);
                let fields: Vec<_> = decl.fields.iter().map(|f| (f.name, f.ty, f.unit)).collect();
                LocalPublisher::declare(&topics, &name, &fields, decl.history, decl.max_payload)
                    .map_err(|why| format!("declare {name}: {why:?}"))
            })
            .unwrap()
        });
        let used = topics.borrow().bytes() - before;
        eprintln!("Four tables reserve {used} bytes before the command topics");
        let rules = nt4_rules(tables.into_iter());
        let entries = |key: &str| -> Vec<Entry> {
            rules[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|rule| rule.as_str().unwrap().parse().unwrap())
                .collect()
        };
        let mut gateway =
            Mapped::new(&topics, entries("publish"), &entries("accept"), 1024).unwrap();
        assert_eq!(gateway.accepted().count(), tables.len() * TAKEN.len());
        for table in tables {
            gateway.take(
                &format!("/{table}/pipeline"),
                &Nt::Double(1.0),
                SampleTime::now(),
            );
        }
        assert_eq!(gateway.counters().taken, tables.len() as u64);

        // Exercise the declaration, field numbers and NT4 mapping together. Every
        // key gets a distinct value. Use full-sized arrays, labels and JSON.
        #[derive(Default)]
        struct Robot(BTreeMap<String, Nt>);
        impl orion_nt4_gateway::Far for Robot {
            fn set(&mut self, _: usize, entry: &Entry, value: Nt, _: u64, _: bool) -> bool {
                self.0.insert(entry.nt_name.clone(), value);
                true
            }
            fn withdraw(&mut self, _: usize, _: &Entry) {}
        }
        let mut expected = BTreeMap::new();
        for (camera, (table, output)) in tables.iter().zip(&mut outputs).enumerate() {
            for (at, (key, kind)) in KEYS.into_iter().enumerate() {
                let (publisher, id) = output.publisher(at);
                let number = (camera * KEYS.len() + at) as f64;
                let (bytes, value) = match kind {
                    Kind::Number => (number.to_le_bytes().to_vec(), Nt::Double(number)),
                    Kind::Numbers => {
                        let n = match key {
                            "botpose_targetspace" => 6,
                            "rawfiducials" | "rawdetections" => 1024,
                            k if k.starts_with("botpose") => 1024,
                            _ => 17,
                        };
                        (
                            number.to_le_bytes().repeat(n),
                            Nt::DoubleArray(vec![number; n]),
                        )
                    }
                    Kind::Text => {
                        let len = match key {
                            "json" => 64 * 1024,
                            "getpipetype" => 32,
                            _ => 8192,
                        };
                        let text = format!("{key}{}", " ".repeat(len - key.len()));
                        (text.as_bytes().to_vec(), Nt::String(text))
                    }
                };
                publisher
                    .publish(SampleTime::now(), &[(id, &bytes)])
                    .unwrap();
                expected.insert(format!("/{table}/{key}"), value);
            }
        }
        let mut robot = Robot::default();
        gateway.turn(&mut robot);
        assert_eq!(robot.0.len(), expected.len());
        for (key, value) in expected {
            assert!(robot.0.get(&key) == Some(&value), "wrong value on {key}");
        }
    }

    /// On a whole board's Orion: results become keys, what robot code writes becomes the board's calls, and the
    /// page sets the slots.
    #[test]
    fn a_board_answers_robot_code() {
        let board = orion_test_board::TestBoard::start("limelight");
        let (made, calls) = std::sync::mpsc::channel();
        let address = board.address();
        std::thread::spawn(move || helios(address, made));
        let state = std::env::temp_dir().join(format!("limelight-{}", std::process::id()));
        std::fs::create_dir_all(&state).unwrap();
        let config: Config = toml::from_str(
            "[claims]\ndefault-table = \"limelight\"\n[board]\ncameras = [\"cam0\"]\n",
        )
        .unwrap();
        let (address, dir) = (board.address(), state.clone());
        std::thread::spawn(move || {
            loop {
                let ended = run(&config, &dir, &address, || false);
                eprintln!("{ended:?}");
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let next = |name: &str| loop {
            let (call, args) = calls.recv_timeout(Duration::from_secs(20)).expect(name);
            if call == name {
                return args;
            }
        };
        let rules = next("addon.nt4.set");
        assert!(
            rules["publish"]
                .to_string()
                .contains("*addon-limelight.limelight:tx=double@/limelight/tx")
        );
        assert!(
            rules["publish"]
                .to_string()
                .contains("limelight-json:json=string@/limelight/json")
        );
        assert_eq!(rules["accept"].as_array().unwrap().len(), TAKEN.len());

        // The robot's side, as the NetworkTables gateway has it.
        let robot = orion::Orion::connect(&board.address(), "gateway").unwrap();
        let mut keys = robot.subscribe("addon-limelight.limelight").unwrap();
        let at = |key: &str| {
            let mut fixed = KEYS
                .into_iter()
                .filter(|&(name, kind)| matches!(Output::of(name, kind), Output::Fixed));
            FieldId(fixed.position(|(name, _)| name == key).unwrap() as u16)
        };
        let mut until = |key: &str, want: f64| {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                let got = keys
                    .latest(at(key))
                    .and_then(|s| s.payload.try_into().ok().map(f64::from_le_bytes));
                if got == Some(want) {
                    return;
                }
                assert!(Instant::now() < end, "{key} is {got:?}, not {want}");
                keys.wait(Duration::from_millis(20)).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        until("tid", 4.0);
        // The preset is slot 0; the user's two took the next ones.
        until("getpipe", 1.0);

        let taken: Vec<Field<'static>> = TAKEN
            .iter()
            .map(|(name, ty)| {
                let ty = if *ty == "double" {
                    FieldType::Float
                } else {
                    FieldType::FloatArray
                };
                field(name, ty)
            })
            .collect();
        let mut write = robot
            .declare(&topic("addon-limelight.limelight-in", &taken, 256, 8))
            .unwrap();
        let mut put = |key: &str, values: &[f64]| {
            let at = TAKEN.iter().position(|t| t.0 == key).unwrap();
            let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
            write
                .publish(FieldId(at as u16), SampleTime::now(), &bytes)
                .unwrap();
        };
        put("pipeline", &[2.0]);
        // `far` was last saved on the replay camera: the switch names cam0's socket, and it runs there.
        let switched = next("board.pipeline.activate");
        assert_eq!(
            (&switched["name"], &switched["cameras"]),
            (&json!("far"), &json!([CAM0]))
        );
        until("getpipe", 2.0);
        // An empty slot: nothing switches.
        put("pipeline", &[7.0]);
        put("ledMode", &[3.0]);
        assert_eq!(next("led.request")["state"], "illuminate");
        put("camerapose_robotspace_set", &[0.5, 0.0, 0.0, 0.0, 0.0, 0.0]);
        let mount = next("camera.mount.set");
        assert_eq!(
            (&mount["keep"], &mount["transform"]["translation"]["x"]),
            (&json!(true), &json!(0.5))
        );
        put("fiducial_id_filters_set", &[4.0, 5.0]);
        let tags = next("board.pipeline.tags");
        assert_eq!(tags, json!({"name": "far", "tags": [4, 5]}));
        until("getpipe", 2.0);

        let page = |call: &str, args: Value| {
            let run = robot.run(&orion::actions::ActionCall {
                name: &format!("{RESOURCE}.{call}"),
                target: orion::actions::Target::Resource(RESOURCE.parse().unwrap()),
                args: args.to_string().as_bytes(),
                deadline_ms: 5000,
                detached: false,
            });
            let done = run.unwrap().finish(Duration::from_secs(5)).unwrap();
            assert_eq!(done.outcome, Outcome::Succeeded, "{call}: {}", done.detail);
            serde_json::from_slice::<Value>(&done.output).unwrap()
        };
        assert_eq!(page("cameras.list", json!({}))[0]["value"], "cam0");
        let rows = page(
            "slot.set",
            json!({"camera": "cam0", "slot": 6, "graph": "8"}),
        );
        assert_eq!(
            (&rows[6]["graph"], &rows[1]["graph"]),
            (&json!("8"), &Value::Null)
        );
        assert_eq!(page("slots.get", json!({"camera": "cam0"})), rows);
        assert_eq!(
            slots::load(&state.join("slots.json"))["cam0"].slot_of(8),
            Some(6)
        );
        assert_eq!(page("status.get", json!({"camera": "cam0"}))["tone"], "ok");
        let _ = std::fs::remove_dir_all(&state);
    }
}
