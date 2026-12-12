//! The Limelight add-on against truth, on this PC, as on a board: rendered frames of the field go through a Styx
//! camera socket into the board's own tag pipeline (helios-api with a Daedalus host carrying Eidos's plugin), the
//! add-on turns its results into Limelight's keys, the board's Orion carries them to a NetworkTables server over its
//! own gateway, and robot code with Limelight's library reads them there.
//!
//! ```text
//! limelight-replay --frames DIR --out DIR --nt-port PORT --helios-api BIN --addon BIN --eidos SO -- ROBOT...
//! ```
//!
//! `DIR` holds `frames.gray` and `truth.json` (tests/replay/render_field.py). ROBOT is the robot's side, run last
//! (tests/replay/LLReplay.java): it starts the NetworkTables server on PORT and picks the frame shown by writing its
//! number to the file `LL_SHOW` names (none, or anything not a frame: a blank picture). Its exit is this one's.
//!
//! Follows helios-api's conformance test (`tag_poses_match_truth`): a test board's Orion with the board's serial, a
//! Daedalus host on a socket of its own loading what daedalusd loads, a camera stand-in; here helios-api runs as its
//! own program, as on a board.

use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_backend::Backend;
use daedalus_client::protocol::PluginInfo;
use daedalus_cpu::CpuBackend;
use daedalus_host::listen::{PluginLoader, ServiceHost, WireCodecs};
use daedalus_loader::{Loader, PluginSet};
use orion::actions::{ActionCall, Outcome, Target};
use orion::provider::ResourceState;
use orion::topics::{Field, FieldId, FieldType, OnSubscribe, SampleTime, TopicDecl};
use orion_test_board::{Options, TestBoard};
use serde_json::{Value, json};
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_socket::{Limits, Producer, ProducerConfig};

// Linked only so cargo builds its cdylib beside this program; the host loads that.
use styx_daedalus_source as _;

/// The camera's name on the board, and its socket's: as a Raze's `isp1` stream.
const CAMERA: &str = "cam0";
const SOCKET: &str = "cam0.isp1.sock";

struct Args {
    frames: PathBuf,
    out: PathBuf,
    nt_port: u16,
    helios_api: PathBuf,
    addon: PathBuf,
    eidos: PathBuf,
    /// `--cost SECONDS`: what the `json` dump costs, measured (see [`cost`]).
    cost: Option<u64>,
    /// `--imu CSV`: the board's IMU readings for a drive (drive2's `imu/<board>_200hz_noisy.csv`, its `_bias.csv`
    /// beside it), published as Lemnos publishes the board's (see [`imu`]).
    imu: Option<PathBuf>,
    robot: Vec<String>,
}

fn args() -> Args {
    let mut a = std::env::args().skip(1);
    let (mut frames, mut out, mut port, mut api, mut addon, mut eidos) =
        (None, None, None, None, None, None);
    let mut cost = None;
    let mut imu = None;
    let mut robot = Vec::new();
    while let Some(arg) = a.next() {
        match arg.as_str() {
            "--frames" => frames = a.next(),
            "--out" => out = a.next(),
            "--nt-port" => port = a.next(),
            "--helios-api" => api = a.next(),
            "--addon" => addon = a.next(),
            "--eidos" => eidos = a.next(),
            "--cost" => cost = a.next().and_then(|s| s.parse().ok()),
            "--imu" => imu = a.next().map(PathBuf::from),
            "--" => {
                robot = a.by_ref().collect();
            }
            _ => usage(),
        }
    }
    let need = |v: Option<String>| v.unwrap_or_else(|| usage());
    Args {
        frames: need(frames).into(),
        out: need(out).into(),
        nt_port: need(port).parse().unwrap_or_else(|_| usage()),
        helios_api: need(api).into(),
        addon: need(addon).into(),
        eidos: need(eidos).into(),
        cost,
        imu,
        robot: if robot.is_empty() { usage() } else { robot },
    }
}

fn usage() -> ! {
    eprintln!(
        "limelight-replay --frames DIR --out DIR --nt-port PORT --helios-api BIN --addon BIN --eidos SO [--cost S] [--imu CSV] -- ROBOT..."
    );
    std::process::exit(2)
}

/// The board's clock, as Styx stamps a frame: CLOCK_MONOTONIC in nanoseconds.
fn monotonic_ns() -> u64 {
    #[repr(C)]
    struct TimeSpec {
        seconds: i64,
        nanos: i64,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: i32, now: *mut TimeSpec) -> i32;
    }
    let mut now = TimeSpec {
        seconds: 0,
        nanos: 0,
    };
    // SAFETY: `now` is a valid timespec for the call; CLOCK_MONOTONIC is 1 on Linux.
    unsafe { clock_gettime(1, &raw mut now) };
    now.seconds as u64 * 1_000_000_000 + now.nanos as u64
}

/// Loads plugins as daedalusd's loader does (helios-api conformance.rs `Plugins`).
struct Plugins {
    loader: Loader,
    set: PluginSet,
}

impl PluginLoader for Plugins {
    fn load(
        &mut self,
        path: &str,
        registry: &mut Registry,
        backends: &mut Vec<Arc<dyn Backend>>,
    ) -> Result<PluginInfo, String> {
        let plugin = self.loader.open(path).map_err(|e| e.to_string())?;
        let plugin = self.set.add(plugin, registry, backends)?;
        Ok(PluginInfo {
            name: plugin.name().to_owned(),
            generation: u32::try_from(plugin.generation().number()).unwrap_or(u32::MAX),
            nodes: plugin.nodes().iter().map(|node| node.id.clone()).collect(),
            backends: plugin
                .backends()
                .iter()
                .map(|backend| backend.id().to_owned())
                .collect(),
        })
    }

    fn plugin_backends(&self, name: &str) -> Option<Vec<String>> {
        self.set.backends_of(name).map(<[String]>::to_vec)
    }
}

/// Where cargo put `lib<name>.so` beside this program: the newest of them.
fn cdylib(name: &str) -> PathBuf {
    let file = format!("lib{name}.so");
    let exe = std::env::current_exe().unwrap();
    let mut found = Vec::new();
    for dir in exe.ancestors().skip(1).take(4) {
        found.push(dir.join(&file));
        found.push(dir.join("deps").join(&file));
        // Or a build unit's `out`, where a build script made it.
        if let Ok(packages) = fs::read_dir(dir.join("build")) {
            for unit in packages
                .flatten()
                .flat_map(|p| fs::read_dir(p.path()).into_iter().flatten().flatten())
            {
                found.push(unit.path().join("out").join(&file));
            }
        }
    }
    found
        .into_iter()
        .filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path)))
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
        .unwrap_or_else(|| panic!("cargo built no {file} beside {}", exe.display()))
}

/// A Daedalus host on `sock`, as daedalusd: Styx's source and Eidos's plugin.
fn daedalus_host(sock: &Path, eidos: &Path) -> (Arc<ServiceHost>, daedalus_host::listen::Listener) {
    let host = ServiceHost::builder(Registry::new())
        .backend(Arc::new(CpuBackend))
        .plugins(Box::new(Plugins {
            loader: Loader::new(),
            set: PluginSet::new(),
        }))
        .codecs(WireCodecs::byte_form())
        .build();
    for path in [cdylib("styx_daedalus_source"), eidos.to_owned()] {
        if let Err(err) = host.load_plugin(&path.to_string_lossy()) {
            panic!("{}: {}", path.display(), err.message);
        }
    }
    let listener = host.listen_unix(sock).unwrap();
    (host, listener)
}

/// The camera stand-in: serves the frame `show` names (its number in a file), else a blank one, every 30 ms,
/// stamped with the board's clock. When `show` says `drive`, it plays the frames once at their own times instead
/// (the truth's `t_board` of each, from a start it writes to `drive_t0` in ns and shares in `start`), as a camera on
/// a moving robot gives them, then writes `drive_done`.
#[allow(clippy::too_many_arguments)]
fn camera(
    socket: PathBuf,
    size: (u32, u32),
    frames: Vec<Vec<u8>>,
    times: Vec<f64>,
    show: PathBuf,
    stop: Arc<AtomicBool>,
    served: Arc<Mutex<Vec<(u64, i64)>>>,
    start: Arc<AtomicU64>,
) -> thread::JoinHandle<()> {
    let (w, h) = size;
    let blank = vec![110_u8; (w * h) as usize];
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let mut producer = Producer::new(ProducerConfig {
            payload: (w * h) as usize,
            buffers: 8,
            history: 16,
        })
        .unwrap();
        let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(w, h).unwrap());
        let mut id = 0_u64;
        let mut driven = false;
        while !stop.load(Ordering::Relaxed) {
            while let Ok((stream, _)) = listener.accept() {
                let _ = producer.accept(
                    stream,
                    Limits {
                        max_held: 4,
                        max_hold: None,
                    },
                );
            }
            let said = fs::read_to_string(&show).unwrap_or_default();
            if said.trim() == "drive" && !driven && times.len() == frames.len() {
                driven = true;
                let t0 = monotonic_ns() + 200_000_000;
                let dir = show.parent().unwrap();
                fs::write(dir.join("drive_t0"), t0.to_string()).unwrap();
                start.store(t0, Ordering::SeqCst);
                for (k, (view, t)) in frames.iter().zip(&times).enumerate() {
                    let taken = t0 + (t * 1e9).round() as u64;
                    let now = monotonic_ns();
                    if taken > now {
                        thread::sleep(Duration::from_nanos(taken - now));
                    }
                    while let Ok((stream, _)) = listener.accept() {
                        let _ = producer.accept(
                            stream,
                            Limits {
                                max_held: 4,
                                max_hold: None,
                            },
                        );
                    }
                    id += 1;
                    let layouts = packed_layouts(FourCc::GREY, w, h, None, None).unwrap();
                    let entry = FrameEntry::new(id, taken, format, layouts);
                    if let Ok(mut lease) = producer.begin(entry) {
                        lease.write().unwrap().bytes().copy_from_slice(view);
                        if producer.publish(lease).is_ok() {
                            served.lock().unwrap().push((taken, k as i64));
                        }
                    }
                }
                fs::write(dir.join("drive_done"), "").unwrap();
                continue;
            }
            let at: i64 = if driven {
                -1
            } else {
                said.trim().parse().unwrap_or(-1)
            };
            let view = usize::try_from(at)
                .ok()
                .and_then(|i| frames.get(i))
                .unwrap_or(&blank);
            id += 1;
            let taken = monotonic_ns();
            let layouts = packed_layouts(FourCc::GREY, w, h, None, None).unwrap();
            let entry = FrameEntry::new(id, taken, format, layouts);
            if let Ok(mut lease) = producer.begin(entry) {
                lease.write().unwrap().bytes().copy_from_slice(view);
                if producer.publish(lease).is_ok() {
                    served.lock().unwrap().push((taken, at));
                }
            }
            thread::sleep(Duration::from_millis(30));
        }
    })
}

/// The board's IMU as Lemnos publishes it (`lemnos.imu.values`: acceleration x, y, z in m/s², angular rate x, y, z
/// in rad/s, `live`), at 200 Hz: still until the drive starts (the drive's first force, its turn-on bias and the
/// BMI088's white noise, 0.014 °/s/√Hz), then the drive's own readings at their times from that start.
fn imu(
    board: orion::Address,
    csv: PathBuf,
    stop: Arc<AtomicBool>,
    start: Arc<AtomicU64>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let rows = |path: &Path| -> Vec<Vec<f64>> {
            fs::read_to_string(path)
                .unwrap()
                .lines()
                .skip(1)
                .map(|l| {
                    l.split(',')
                        .map(|v| v.parse().unwrap_or(f64::NAN))
                        .collect()
                })
                .collect()
        };
        let readings = rows(&csv);
        let bias_path = csv.to_string_lossy().replace("_noisy.csv", "_bias.csv");
        let bias = rows(Path::new(&bias_path))[0].clone();
        let lemnos = orion::Orion::connect(&board, "lemnos-imu").unwrap();
        let names = [
            "acceleration.x",
            "acceleration.y",
            "acceleration.z",
            "angular_rate.x",
            "angular_rate.y",
            "angular_rate.z",
        ];
        let mut fields: Vec<Field> = names
            .iter()
            .map(|name| Field {
                name,
                ty: FieldType::Float,
                unit: "",
                type_name: "",
            })
            .collect();
        fields.push(Field {
            name: "live",
            ty: FieldType::Bool,
            unit: "",
            type_name: "",
        });
        let mut topic = lemnos
            .declare(&TopicDecl {
                name: "lemnos.imu.values",
                fields: &fields,
                history: 64,
                expiry_ms: 0,
                max_payload: 256,
                on_subscribe: OnSubscribe::Latest,
            })
            .unwrap();
        let mut send = |at: u64, row: [f64; 6]| {
            let at = SampleTime::from_nanos(at);
            for (k, v) in row.iter().enumerate() {
                let _ = topic.publish(FieldId(k as u16), at, &v.to_le_bytes());
            }
            let _ = topic.publish(FieldId(6), at, &[1]);
        };
        let sigma = 0.014_f64.to_radians() * 200_f64.sqrt();
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut gauss = move || {
            let mut u = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 11) as f64 / (1_u64 << 53) as f64
            };
            let (a, b) = (u().max(1e-12), u());
            (-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos()
        };
        let first = &readings[0];
        while !stop.load(Ordering::Relaxed) {
            let t0 = start.load(Ordering::SeqCst);
            let now = monotonic_ns();
            if t0 != 0 && now + 5_000_000 >= t0 {
                break;
            }
            send(
                now,
                [
                    first[4],
                    first[5],
                    first[6],
                    bias[1] + sigma * gauss(),
                    bias[2] + sigma * gauss(),
                    bias[3] + sigma * gauss(),
                ],
            );
            thread::sleep(Duration::from_millis(5));
        }
        let t0 = start.load(Ordering::SeqCst);
        for r in &readings {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let at = t0 + (r[0] * 1e9).round() as u64;
            let now = monotonic_ns();
            if at > now {
                thread::sleep(Duration::from_nanos(at - now));
            }
            send(at, [r[4], r[5], r[6], r[1], r[2], r[3]]);
        }
    })
}

/// A call to a resource's action (HeliOS's, as the add-on makes one, or the add-on's own page's).
fn call(orion: &orion::Orion, board: &str, name: &str, args: &Value) -> Result<Value, String> {
    let target = Target::Resource(board.parse().map_err(|e| format!("{board}: {e}"))?);
    let mut run = orion
        .run(&ActionCall {
            name,
            target,
            args: args.to_string().as_bytes(),
            deadline_ms: 20_000,
            detached: false,
        })
        .map_err(|e| format!("{name}: {e}"))?;
    let done = run
        .finish(Duration::from_secs(20))
        .map_err(|e| format!("{name}: {e}"))?;
    if done.outcome != Outcome::Succeeded {
        return Err(format!("{name}: {:?}: {}", done.outcome, done.detail));
    }
    Ok(serde_json::from_slice(&done.output).unwrap_or(Value::Null))
}

/// HeliOS's resource on the board, once it is up.
fn board_of(orion: &orion::Orion, within: Duration) -> String {
    let end = Instant::now() + within;
    loop {
        if let Ok(found) = orion.resources("helios-")
            && let Some(r) = found.into_iter().find(|r| {
                r.state == ResourceState::Ready
                    && r.actions
                        .iter()
                        .any(|a| a.ends_with(".board.pipeline.activate"))
            })
        {
            return r.name;
        }
        assert!(
            Instant::now() < end,
            "helios-api never came up on the board's Orion"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// A process's CPU time so far, in seconds (`/proc/PID/stat`'s utime and stime, at 100 ticks a second).
fn cpu_s(pid: u32) -> f64 {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let after = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
    let f: Vec<&str> = after.split_whitespace().collect();
    let tick = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    // After the name: state is field 3, so utime (14) and stime (15) are at 11 and 12 here.
    (tick(11) + tick(12)) / 100.0
}

/// The `json` dump's cost: once the robot's side has shown a frame, `secs` with the dump off, then `secs` with it on
/// for the slot that runs (the page's `slot.json`). Each process's CPU over each, and the frames served, go to
/// `cost.json`; then the file `done` tells the robot's side to stop.
#[allow(clippy::too_many_arguments)]
fn cost(
    secs: u64,
    out: PathBuf,
    show: PathBuf,
    served: Arc<Mutex<Vec<(u64, i64)>>>,
    board: orion::Address,
    pids: Vec<(&'static str, u32)>,
    robot: Arc<Mutex<Option<u32>>>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while !show.exists() {
            thread::sleep(Duration::from_millis(100));
        }
        thread::sleep(Duration::from_secs(3));
        let own = std::process::id();
        let sample = || {
            let mut all: Vec<(String, f64)> = pids
                .iter()
                .map(|(n, p)| ((*n).to_owned(), cpu_s(*p)))
                .collect();
            all.push((
                "harness (pipeline, Orion and its gateway)".into(),
                cpu_s(own),
            ));
            if let Some(p) = *robot.lock().unwrap() {
                all.push(("robot (ntcore server, LimelightHelpers)".into(), cpu_s(p)));
            }
            (monotonic_ns(), all)
        };
        let phase = |name: &str| {
            let (t0, a) = sample();
            thread::sleep(Duration::from_secs(secs));
            let (t1, b) = sample();
            let frames = served
                .lock()
                .unwrap()
                .iter()
                .filter(|(t, _)| *t >= t0 && *t < t1)
                .count();
            let seconds = (t1 - t0) as f64 / 1e9;
            let cpu: serde_json::Map<String, Value> = a
                .iter()
                .zip(&b)
                .map(|((n, x), (_, y))| (n.clone(), json!({"cores": (y - x) / seconds, "us_per_frame": 1e6 * (y - x) / frames.max(1) as f64})))
                .collect();
            json!({"phase": name, "seconds": seconds, "frames": frames, "cpu": cpu})
        };
        let off = phase("json off");
        let me = orion::Orion::connect(&board, "ll-replay-cost").unwrap();
        let set = call(
            &me,
            "addon-limelight",
            "addon-limelight.slot.json",
            &json!({"camera": CAMERA, "slot": 0, "on": true}),
        );
        thread::sleep(Duration::from_secs(2));
        let on = phase("json on");
        let report = json!({"slot_json": format!("{set:?}"), "phases": [off, on]});
        let _ = fs::write(
            out.join("cost.json"),
            serde_json::to_vec_pretty(&report).unwrap(),
        );
        let _ = fs::write(out.join("done"), "");
    })
}

fn log(out: &Path, name: &str) -> Stdio {
    Stdio::from(fs::File::create(out.join(format!("{name}.log"))).unwrap())
}

fn main() {
    let a = args();
    let truth: Value =
        serde_json::from_slice(&fs::read(a.frames.join("truth.json")).expect("truth.json"))
            .unwrap();
    let (w, h) = (
        truth["width"].as_u64().unwrap() as u32,
        truth["height"].as_u64().unwrap() as u32,
    );
    let raw = fs::read(a.frames.join("frames.gray")).expect("frames.gray");
    let frames: Vec<Vec<u8>> = raw.chunks((w * h) as usize).map(<[u8]>::to_vec).collect();
    eprintln!("{} frames of {w}x{h}", frames.len());

    let _ = fs::create_dir_all(&a.out);
    let out = fs::canonicalize(&a.out).unwrap();
    let styx = out.join("styx");
    let _ = fs::remove_dir_all(&styx);
    fs::create_dir_all(&styx).unwrap();
    let show = out.join("show");
    let _ = fs::remove_file(&show);

    let daedalus_sock = out.join("daedalusd.sock");
    let _ = fs::remove_file(&daedalus_sock);
    let (_host, _listener) = daedalus_host(&daedalus_sock, &a.eidos);

    let board = TestBoard::start_with(
        "ll-replay",
        Options {
            heartbeat_ms: Some(60_000),
            conf: format!(
                "nt4.server = 127.0.0.1:{}\nnt4.name = ll-replay\nnt4.period_ms = 10\n",
                a.nt_port
            ),
            ..Options::default()
        },
    );
    // The board's serial, as lemnos-orion publishes it: helios-api names the board by it.
    let lemnos = board.connect("lemnos-orion").unwrap();
    let text = [Field {
        name: "value",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    }];
    let mut serial = lemnos
        .declare(&TopicDecl {
            name: "hello.serial",
            fields: &text,
            history: 1,
            expiry_ms: 0,
            max_payload: 1024,
            on_subscribe: OnSubscribe::Latest,
        })
        .unwrap();
    serial
        .publish(FieldId(0), SampleTime::from_nanos(1), b"11ec0001")
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let served = Arc::new(Mutex::new(Vec::new()));
    let socket = styx.join(SOCKET);
    // Each frame's time on the board's clock, for a drive (drive2_truth.py's `t_board`).
    let times: Vec<f64> = truth["views"]
        .as_array()
        .map(|v| v.iter().filter_map(|v| v["t_board"].as_f64()).collect())
        .unwrap_or_default();
    let start = Arc::new(AtomicU64::new(0));
    let camera_thread = camera(
        socket.clone(),
        (w, h),
        frames,
        times,
        show.clone(),
        Arc::clone(&stop),
        Arc::clone(&served),
        Arc::clone(&start),
    );
    let imu_thread = a
        .imu
        .clone()
        .map(|csv| imu(board.address(), csv, Arc::clone(&stop), Arc::clone(&start)));

    let mut children: Vec<(&str, Child)> = Vec::new();
    let api = Command::new(&a.helios_api)
        .env("HELIOS_ORION_ADDR", board.address().to_string())
        .env("DAEDALUS_SOCK", &daedalus_sock)
        .env("HELIOS_SETTINGS", out.join("settings.json"))
        .env("HELIOS_CALIBRATIONS", out.join("calibrations"))
        .env("HELIOS_STYX_DIR", &styx)
        .env("HELIOS_BIND", "127.0.0.1:0")
        .stdout(log(&out, "helios-api"))
        .stderr(log(&out, "helios-api.err"))
        .spawn()
        .expect("helios-api");
    children.push(("helios-api", api));

    let me = board.connect("ll-replay").unwrap();
    let helios = board_of(&me, Duration::from_secs(60));
    eprintln!("HeliOS is {helios}");
    // The calibration the board is told: the true lens, or one off from it as a real calibration is.
    let lens = if truth["lens_given"].is_object() {
        &truth["lens_given"]
    } else {
        &truth["lens"]
    };
    let d = |i: usize| lens["distortion"][i].as_f64().unwrap_or(0.0);
    // An equal-angle fisheye (the drive agent's 150-degree lens) is Kannala-Brandt's k1 to k4; otherwise OpenCV's
    // pinhole with k1, k2, p1, p2, k3.
    let calibration = if lens["model"] == "fisheye" {
        json!({
            "lens": "fisheye", "fx": lens["fx"], "fy": lens["fy"], "cx": lens["cx"], "cy": lens["cy"], "skew": 0.0,
            "k1": d(0), "k2": d(1), "k3": d(2), "k4": d(3),
        })
    } else {
        json!({
            "lens": "pinhole", "fx": lens["fx"], "fy": lens["fy"], "cx": lens["cx"], "cy": lens["cy"], "skew": 0.0,
            "k1": d(0), "k2": d(1), "p1": d(2), "p2": d(3), "k3": d(4),
        })
    };
    // How well the calibration is known, as a solve says it (`lens_sigma`, pixels): without it Eidos assumes a
    // self-calibration's spread (2% of the focal length, 40 px of the centre) and the deviations say so.
    let mut calibration = calibration;
    if let Some(sigma) = truth["lens_sigma"].as_object() {
        let distortion = vec![0.0; if lens["model"] == "fisheye" { 4 } else { 5 }];
        calibration["uncertainty"] = json!({
            "kind": "solved", "rms_px": 0.3, "views": 40,
            "sigma": {"fx": sigma["fx"], "fy": sigma["fy"], "cx": sigma["cx"], "cy": sigma["cy"], "distortion": distortion},
        });
    }
    let stream = SOCKET.trim_end_matches(".sock");
    let put = call(
        &me,
        &helios,
        "calibration.put",
        &json!({"camera": stream, "width": w, "height": h, "calibration": calibration}),
    );
    eprintln!("calibration.put: {put:?}");
    let on = call(
        &me,
        &helios,
        "board.pipeline.activate",
        &json!({"socket": socket.to_string_lossy()}),
    );
    eprintln!("board.pipeline.activate: {on:?}");

    let state = out.join("addon-state");
    fs::create_dir_all(&state).unwrap();
    let config = out.join("addon.toml");
    fs::write(
        &config,
        format!("[claims]\ndefault-table = \"limelight\"\n[board]\ncameras = [\"{CAMERA}\"]\n"),
    )
    .unwrap();
    // What helios-addond would pass on to the board's NetworkTables gateway (`addon.nt4.set`): there is none here.
    let rules = Command::new(&a.addon)
        .arg("--config")
        .arg(&config)
        .arg("--nt4-rules")
        .output()
        .expect("the add-on's rules");
    let rules: Value = serde_json::from_slice(&rules.stdout).expect("the add-on's rules");
    let list = |k: &str| -> Vec<String> {
        rules[k]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    let (publish, accept) = (list("publish"), list("accept"));
    let publish: Vec<&str> = publish.iter().map(String::as_str).collect();
    let accept: Vec<&str> = accept.iter().map(String::as_str).collect();
    let gateway = me
        .set_nt4_fragment("limelight", &publish, &accept)
        .expect("the NetworkTables fragment");
    eprintln!("NetworkTables fragment: {gateway:?}");
    let addon = Command::new(&a.addon)
        .arg("--config")
        .arg(&config)
        .arg("--state")
        .arg(&state)
        .arg("--socket")
        .arg(board.socket())
        .stdout(log(&out, "addon"))
        .stderr(log(&out, "addon.err"))
        .spawn()
        .expect("the add-on");
    children.push(("addon", addon));

    // What the gateway holds, and the add-on's resource, a while after it starts: for a run that fails.
    {
        let addr = board.address();
        let out = out.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(15));
            let Ok(o) = orion::Orion::connect(&addr, "ll-replay-look") else {
                return;
            };
            let gateway = format!("{:#?}", o.nt4_config());
            let found = format!("{:#?}", o.resources("addon-"));
            let _ = fs::write(out.join("look.txt"), format!("{gateway}\n{found}\n"));
        });
    }
    let mut robot = Command::new(&a.robot[0]);
    robot
        .args(&a.robot[1..])
        .env("LL_SHOW", &show)
        .env("LL_TRUTH", a.frames.join("truth.json"))
        .env("LL_OUT", &out)
        .env("LL_NT_PORT", a.nt_port.to_string());
    let robot_pid = Arc::new(Mutex::new(None));
    let costing = a.cost.map(|secs| {
        let pids = children.iter().map(|(n, c)| (*n, c.id())).collect();
        let me = board.address();
        cost(
            secs,
            out.clone(),
            show.clone(),
            Arc::clone(&served),
            me,
            pids,
            Arc::clone(&robot_pid),
        )
    });
    let mut robot = robot.spawn().expect("the robot's side");
    *robot_pid.lock().unwrap() = Some(robot.id());
    let status = robot.wait().expect("the robot's side");
    if let Some(costing) = costing {
        let _ = costing.join();
    }

    stop.store(true, Ordering::Relaxed);
    for (name, mut child) in children {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("{name} stopped");
    }
    let _ = camera_thread.join();
    if let Some(imu_thread) = imu_thread {
        let _ = imu_thread.join();
    }
    let served = served.lock().unwrap();
    let lines: Vec<String> = served.iter().map(|(t, at)| format!("{t} {at}")).collect();
    fs::write(out.join("served.txt"), lines.join("\n")).unwrap();
    drop(board);
    std::process::exit(status.code().unwrap_or(1));
}
