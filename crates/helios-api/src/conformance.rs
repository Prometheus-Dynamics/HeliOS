//! Every call's real answer, held to `api/board.toml`: the bridge runs as on a board, against a test
//! board's Orion (with the board's serial published as lemnos-orion publishes it) and a Daedalus host
//! listening on a socket of its own, and each answer it gives is checked against the call's `ok` type
//! with [`crate::api_check::conforms`]. An answer that drifts from the description fails here, in the
//! `api` lane, not on a board. The answers' paths with daedalusd down are checked too.
//!
//! The Daedalus host is built as daedalusd builds one: its values in their byte forms
//! (`WireCodecs::byte_form`), and the plugins a board loads, opened from their cdylibs through a
//! loader as daedalusd's (`daedalus_loader::PluginSet`): Eidos's and Styx's `styx.source`. A camera
//! stand-in serves rendered chessboard views on a Styx frame socket, so a calibration session runs
//! as on a board: `styx.source` reads the socket and gives `eidos:calibration.camera` each frame as
//! a `styx:frame`, across the two plugins' boundaries.

use std::collections::BTreeMap;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_backend::Backend;
use daedalus_client::protocol::PluginInfo;
use daedalus_cpu::CpuBackend;
use daedalus_graph::{
    EdgeDoc, EdgePolicyDoc, GraphBody, GraphDoc, NodeDoc, NodeKindDoc, PortRefDoc,
};
use daedalus_host::listen::{Listener, PluginLoader, ServiceHost, WireCodecs};
use daedalus_loader::{Loader, PluginSet};
use daedalus_registry::{OwnedBody, OwnedDecl, OwnedPort, TypeRef};
use daedalus_types::Scalar;
use orion::topics::{Field, FieldId, FieldType, OnSubscribe, SampleTime, TopicDecl};
use orion_test_board::{Options, TestBoard};
use serde_json::{Value, json};
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_socket::{Limits, Producer, ProducerConfig};

use crate::api;
use crate::api_check::conforms;
use crate::calibration::CalibrationBridge;
use crate::orion_bridge::{Bridge, Places};
use crate::pipeline_bridge::PipelineBridge;

/// Nodes in the test host's catalog besides the one that runs: enough for several catalog pages.
const CATALOG_NODES: usize = 120;
/// The calls the generic pass leaves out: they change files on this machine, or ask it to restart.
const NOT_HERE: [&str; 5] = [
    "board.software.restart",
    "board.files.write",
    "board.files.mkdir",
    "board.files.remove",
    "board.files.rename",
];

/// Doubles what it is given. Its title and its input's range show in the catalog.
#[node(
    id = "test.conformance.double",
    label = "Double",
    inputs(port(name = "n", min = 0, max = 1000, step = 1)),
    outputs(out)
)]
fn double(n: &u64) -> u64 {
    n * 2
}

fn ok_type(name: &str) -> &'static str {
    api::CALLS
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("{name} is not in api/board.toml"))
        .ok
}

/// The most bytes of a run's output Orion carries to a caller (`Registration::max_output` on a board's 64 KiB
/// frames, as a Raze's session gives it): an answer that is not paged stays under it.
const ORION_OUTPUT_MAX: usize = 65_408;

/// Checks an answer against its call's type; an error is not an answer, and passes.
fn check(name: &str, answer: &Result<Value, String>) {
    if let Ok(value) = answer
        && let Err(drift) = conforms(value, ok_type(name))
    {
        panic!(
            "{name} answered off its description ({}): {drift}\n{value:#}",
            ok_type(name)
        );
    }
}

/// Checks the answer and gives it, which must be one.
fn answer(bridge: &Bridge, name: &str, args: Value) -> Value {
    let got = bridge.call(name, args);
    check(name, &got);
    got.unwrap_or_else(|err| panic!("{name} failed: {err}"))
}

/// Pages back through a log call (`board.logs.fetch` or `board.journal`, whose page size is `size`): the
/// newest 3 lines, then `before` each page's `older` until `older` is null, each answer conforming and
/// uncut, then `after` the newest page's `next` (nothing new, `next` unchanged). Both cursors are refused.
fn page_back(bridge: &Bridge, name: &str, size: &str) {
    let first = answer(bridge, name, json!({ size: 3 }));
    let next = first["next"].clone();
    assert_eq!(first["truncated"], false, "{name}: {first}");
    let mut page = first;
    let mut pages = 1;
    while let Some(older) = page["older"].as_str().map(str::to_owned) {
        assert!(
            !page["entries"].as_array().unwrap().is_empty(),
            "{name}: {page}"
        );
        page = answer(bridge, name, json!({ size: 3, "before": older }));
        assert_eq!(page["truncated"], false, "{name}: {page}");
        pages += 1;
        if pages > 4 {
            break;
        }
    }
    assert!(pages > 1, "{name}: a page back was asked for");
    if let Some(next) = next.as_str() {
        let idle = answer(bridge, name, json!({ size: 3, "after": next }));
        assert!(
            idle["next"].is_string(),
            "{name}: a page after the newest says where it is: {idle}"
        );
    }
    assert!(
        bridge
            .call(name, json!({ "after": "1", "before": "2" }))
            .is_err(),
        "{name}: after and before together"
    );
}

/// A directory of the test's own, empty.
fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("helios-conformance-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Loads plugins into the host as daedalusd's loader does: the set joins each plugin's nodes and
/// conversions, and adds its backends.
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

    // As daedalusd's: the catalog names each node's plugin by its backends.
    fn plugin_backends(&self, name: &str) -> Option<Vec<String>> {
        self.set.backends_of(name).map(<[String]>::to_vec)
    }
}

/// Where cargo put the plugin library `lib<name>.so` it built with this test: beside the test, in
/// `deps`, or in a build unit's `out`, the newest of them.
fn cdylib(name: &str) -> PathBuf {
    let file = format!(
        "{}{name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let exe = std::env::current_exe().unwrap();
    let mut found = Vec::new();
    for dir in exe.ancestors().skip(1).take(6) {
        found.push(dir.join(&file));
        found.push(dir.join("deps").join(&file));
        if let Ok(packages) = std::fs::read_dir(dir.join("build")) {
            for unit in packages
                .flatten()
                .flat_map(|p| std::fs::read_dir(p.path()).into_iter().flatten().flatten())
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

// Linked only so cargo builds its cdylib with the test; the host loads that.
use styx_daedalus_source as _;

/// Optional Eidos plugin path from `HELIOS_EIDOS_PLUGIN` (or beside the test binary when built locally).
fn optional_eidos_plugin() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HELIOS_EIDOS_PLUGIN") {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }
    let file = format!(
        "{}eidos_daedalus_plugin{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let exe = std::env::current_exe().ok()?;
    for dir in exe.ancestors().skip(1).take(6) {
        for cand in [dir.join(&file), dir.join("deps").join(&file)] {
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// A Daedalus host on a socket in `dir`, as daedalusd: the board's plugins loaded, and for the
/// test the doubling node on the CPU backend and catalog nodes.
fn daedalus_host(dir: &Path) -> (Arc<ServiceHost>, Listener, PathBuf, bool) {
    let mut registry = Registry::new();
    registry.register_all(&[&DOUBLE_NODE]).unwrap();
    for i in 0..CATALOG_NODES {
        let mut decl = OwnedDecl::new(
            format!("test.catalog.n{i:03}"),
            "the conformance test",
            vec![OwnedPort::new("in", TypeRef::Key(Scalar::U32.key()))],
            vec![OwnedPort::new("out", TypeRef::Key(Scalar::U32.key()))],
            OwnedBody {
                backend: "test.catalog".to_owned(),
                text: format!("n{i}"),
                code: None,
            },
        );
        decl.summary = format!("catalog node {i}");
        decl.description = "a node that is listed and never run; ".repeat(12);
        registry.register_owned(decl).unwrap();
    }
    let host = ServiceHost::builder(registry)
        .backend(Arc::new(CpuBackend))
        .plugins(Box::new(Plugins {
            loader: Loader::new(),
            set: PluginSet::new(),
        }))
        .codecs(WireCodecs::byte_form())
        .with_builtins()
        .with_topic_nodes("orion.publish", "orion.subscribe")
        .build();
    let styx_path = cdylib("styx_daedalus_source");
    if let Err(err) = host.load_plugin(&styx_path.to_string_lossy()) {
        panic!("{}: {}", styx_path.display(), err.message);
    }
    let has_eidos = if let Some(eidos_path) = optional_eidos_plugin() {
        if let Err(err) = host.load_plugin(&eidos_path.to_string_lossy()) {
            panic!("{}: {}", eidos_path.display(), err.message);
        }
        true
    } else {
        false
    };
    let sock = dir.join("daedalusd.sock");
    let listener = host.listen_unix(&sock).unwrap();
    (host, listener, sock, has_eidos)
}

/// A graph document the host plans: the host feeds `n`, the node doubles it, the host takes `out`.
fn doubling_graph() -> String {
    let port = |node: u32, port: &str| PortRefDoc {
        node,
        port: port.to_owned(),
    };
    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    host.port_types.insert("n".to_owned(), "u64".to_owned());
    host.port_types.insert("out".to_owned(), "u64".to_owned());
    GraphDoc::new(GraphBody {
        nodes: vec![host, NodeDoc::new("test.conformance.double")],
        edges: vec![
            EdgeDoc {
                from: port(0, "n"),
                to: port(1, "n"),
                policy: EdgePolicyDoc::Fifo,
            },
            EdgeDoc {
                from: port(1, "out"),
                to: port(0, "out"),
                policy: EdgePolicyDoc::Fifo,
            },
        ],
        groups: Vec::new(),
    })
    .to_json()
    .unwrap()
}

/// The camera stand-in's frame size: the Raze's `isp1` stream's.
const CAMERA: (u32, u32) = (640, 400);
/// The rendered board: 9 x 6 inner corners, 25 mm squares.
const BOARD_COLS: u32 = 9;
const BOARD_ROWS: u32 = 6;
const SQUARE_M: f64 = 0.025;
/// The stand-in camera's intrinsics: focal length and principal point, in pixels.
const FOCAL: f64 = 520.0;
/// Each view's pose: rotations about x, y and z in degrees, then the board's centre in metres. The
/// views cover the image, as a calibration's must for its lens to be found.
const VIEWS: [[f64; 6]; 14] = [
    [15.0, 15.0, 0.0, -0.12, -0.06, 0.47],
    [-15.0, 0.0, 5.0, 0.0, -0.06, 0.47],
    [15.0, -15.0, -5.0, 0.12, -0.06, 0.47],
    [0.0, 20.0, 0.0, -0.12, 0.0, 0.47],
    [0.0, 0.0, 0.0, 0.0, 0.0, 0.45],
    [0.0, -20.0, 10.0, 0.12, 0.0, 0.47],
    [-15.0, 15.0, 5.0, -0.12, 0.06, 0.47],
    [20.0, 0.0, -5.0, 0.0, 0.06, 0.47],
    [-15.0, -15.0, 0.0, 0.12, 0.06, 0.47],
    [30.0, 0.0, 0.0, 0.0, 0.0, 0.5],
    [-30.0, 0.0, 0.0, 0.04, 0.03, 0.42],
    [0.0, 30.0, -10.0, 0.05, 0.0, 0.5],
    [0.0, -30.0, 10.0, -0.06, -0.03, 0.42],
    [10.0, -10.0, 20.0, 0.0, 0.0, 0.42],
];
/// The camera's view with no board in it.
const NO_BOARD: usize = usize::MAX;

/// The view `pose` gives of the chessboard, grey, as a pinhole camera of focal length [`FOCAL`] sees
/// it: each pixel the board point it looks at (the homography's inverse), 2 x 2 samples a pixel.
fn chessboard_view(pose: [f64; 6]) -> Vec<u8> {
    let (w, h) = CAMERA;
    let [ax, ay, az, tx, ty, tz] = pose;
    let (sx, cx) = ax.to_radians().sin_cos();
    let (sy, cy) = ay.to_radians().sin_cos();
    let (sz, cz) = az.to_radians().sin_cos();
    // R = Rx * Ry * Rz; its first two columns and t make the board plane's homography.
    let r = [
        [cy * cz, -cy * sz, sy],
        [sx * sy * cz + cx * sz, -sx * sy * sz + cx * cz, -sx * cy],
        [-cx * sy * cz + sx * sz, cx * sy * sz + sx * cz, cx * cy],
    ];
    let (px, py) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
    let k = |row: [f64; 3]| {
        [
            FOCAL * row[0] + px * row[2],
            FOCAL * row[1] + py * row[2],
            row[2],
        ]
    };
    let col = |c: usize| k([r[0][c], r[1][c], r[2][c]]);
    let (c0, c1, c2) = (col(0), col(1), k([tx, ty, tz]));
    let m = [
        [c0[0], c1[0], c2[0]],
        [c0[1], c1[1], c2[1]],
        [c0[2], c1[2], c2[2]],
    ];
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    let inv = [
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) / det,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) / det,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) / det,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) / det,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) / det,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) / det,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) / det,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) / det,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) / det,
        ],
    ];
    let (squares_x, squares_y) = (f64::from(BOARD_COLS + 1), f64::from(BOARD_ROWS + 1));
    let shade = |u: f64, v: f64| -> f64 {
        let z = inv[2][0] * u + inv[2][1] * v + inv[2][2];
        let bx = (inv[0][0] * u + inv[0][1] * v + inv[0][2]) / z / SQUARE_M + squares_x / 2.0;
        let by = (inv[1][0] * u + inv[1][1] * v + inv[1][2]) / z / SQUARE_M + squares_y / 2.0;
        if z <= 0.0 || bx < 0.0 || by < 0.0 || bx >= squares_x || by >= squares_y {
            200.0
        } else if (bx.floor() as i64 + by.floor() as i64) % 2 == 0 {
            35.0
        } else {
            225.0
        }
    };
    let mut pixels = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = (f64::from(x), f64::from(y));
            let sum: f64 = [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)]
                .iter()
                .map(|(du, dv)| shade(u + du, v + dv))
                .sum();
            pixels.push((sum / 4.0).round() as u8);
        }
    }
    pixels
}

/// A camera on a Styx frame socket at `socket`, as Styx's service serves one: grey frames of the
/// view `showing` names (a blank page past the last, [`NO_BOARD`]), about 30 a second, until
/// `stop`.
fn camera(
    socket: PathBuf,
    showing: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    let views: Vec<Vec<u8>> = VIEWS.iter().map(|pose| chessboard_view(*pose)).collect();
    camera_of(socket, views, showing, stop)
}

/// [`camera`] serving `views` (grey, [`CAMERA`] sized) instead of the chessboard's.
fn camera_of(
    socket: PathBuf,
    views: Vec<Vec<u8>>,
    showing: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    let blank = vec![200_u8; (CAMERA.0 * CAMERA.1) as usize];
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        let (w, h) = CAMERA;
        let mut producer = Producer::new(ProducerConfig {
            payload: (w * h) as usize,
            buffers: 8,
            history: 16,
        })
        .unwrap();
        let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(w, h).unwrap());
        let mut id = 0_u64;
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
            id += 1;
            let layouts = packed_layouts(FourCc::GREY, w, h, None, None).unwrap();
            // Frame numbers are local to each camera. Like Styx, timestamp each capture on the
            // board clock so a late start or a delayed producer cannot skew every subsequent pair.
            let entry = FrameEntry::new(id, crate::monotonic_ns(), format, layouts);
            if let Ok(mut lease) = producer.begin(entry) {
                let view = views.get(showing.load(Ordering::Relaxed)).unwrap_or(&blank);
                lease.write().unwrap().bytes().copy_from_slice(view);
                let _ = producer.publish(lease);
            }
            thread::sleep(Duration::from_millis(33));
        }
    })
}

/// What daedalusd says of the session's run, for a failure's message.
fn run_state(sock: &Path, session: &str) -> String {
    use daedalus_client::protocol::InspectTarget;
    let Some(run) = session
        .strip_prefix("cal-")
        .and_then(|n| n.parse::<u64>().ok())
    else {
        return format!("no run in {session}");
    };
    let Ok(client) = daedalus_client::Client::connect(
        daedalus_client::Endpoint::Unix(sock.to_owned()),
        daedalus_client::Options::default(),
    ) else {
        return "daedalusd did not take a connection".to_owned();
    };
    [InspectTarget::Run(run), InspectTarget::Telemetry(run)]
        .into_iter()
        .map(|target| match client.inspect(target) {
            Ok(found) => daedalus_client::json::inspection(&found).to_string(),
            Err(err) => format!("inspect: {err}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A calibration session, as Atlas runs one: started on the camera, views captured as the board
/// moves, two dropped, solved, saved and read back, reset and stopped. Every answer is checked.
fn calibrate(bridge: &Bridge, showing: &AtomicUsize, sock: &Path, camera_socket: &Path) {
    // The camera serves frames, as a reader of its socket sees them.
    let stream = std::os::unix::net::UnixStream::connect(camera_socket).unwrap();
    let mut reader = styx_socket::Reader::connect(stream).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if reader.latest().unwrap().is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the camera stand-in served no frame"
        );
        thread::sleep(Duration::from_millis(20));
    }
    drop(reader);
    let target = json!({
        "kind": "chessboard",
        "cols": BOARD_COLS,
        "rows": BOARD_ROWS,
        "square_m": SQUARE_M,
    });

    // No board in view: a capture says so in words, and the session still stops at once (on a
    // board a capture once held every later call up, stop too).
    showing.store(NO_BOARD, Ordering::Relaxed);
    let started = answer(
        bridge,
        "calibration.start",
        json!({ "camera": "cam0", "target": target }),
    );
    let session = started["session"].as_str().unwrap().to_owned();
    let refused = bridge.call("calibration.capture", json!({ "session": session }));
    let why = refused.expect_err("a capture with no board in view keeps nothing");
    assert!(why.contains("no calibration target in view"), "{why}");
    let stopping = Instant::now();
    answer(bridge, "calibration.stop", json!({ "session": session }));
    assert!(
        stopping.elapsed() < Duration::from_secs(5),
        "the stop took {:?}",
        stopping.elapsed()
    );
    let gone = bridge.call("calibration.frames", json!({ "session": session }));
    assert!(gone.is_err(), "a stopped session is gone: {gone:?}");

    showing.store(0, Ordering::Relaxed);
    thread::sleep(Duration::from_millis(200));
    let (mut seen, _) = crate::orion_api::Served::current(bridge);
    let started = answer(
        bridge,
        "calibration.start",
        json!({ "camera": "cam0", "target": target }),
    );
    let session = started["session"].as_str().unwrap().to_owned();
    // The graph's first frame: styx.source connects to the camera, then the node says each frame.
    let deadline = Instant::now() + Duration::from_secs(10);
    let frames = loop {
        let frames = answer(bridge, "calibration.frames", json!({ "session": session }));
        if !frames["frame"].is_null() {
            break frames;
        }
        if Instant::now() >= deadline {
            panic!(
                "no frame from the calibration graph: {frames}\n{}",
                run_state(sock, &session)
            );
        }
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(frames["frame"]["width"], CAMERA.0, "{frames}");
    // Each frame's message goes out on the calibration topic too, stamped with its frame's time.
    let updates = calibration_updates(bridge, &mut seen, &session, |u| u["frame"].is_object());
    let frame = updates.iter().find(|u| u["frame"].is_object()).unwrap();
    assert_eq!(frame["camera"], "cam0.isp1", "{frame}");
    assert_eq!(
        frame["timestamp_ns"], frame["frame"]["timestamp_ns"],
        "{frame}"
    );
    assert!(frame["timestamp_ns"].is_u64(), "{frame}");

    let mut kept = Vec::new();
    for view in 0..VIEWS.len() {
        showing.store(view, Ordering::Relaxed);
        // Captured until it is accepted, not after a fixed time: the newest frame can still be the last view's,
        // which is refused as a duplicate.
        let deadline = Instant::now() + Duration::from_secs(20);
        let captured = loop {
            let captured = answer(bridge, "calibration.capture", json!({ "session": session }));
            if captured["accepted"] == true {
                break captured;
            }
            assert!(Instant::now() < deadline, "view {view}: {captured}");
            thread::sleep(Duration::from_millis(50));
        };
        kept.push(captured["view_id"].as_i64().unwrap());
    }
    for id in [kept[1], kept[4]] {
        let dropped = answer(
            bridge,
            "calibration.drop_views",
            json!({ "session": session, "views": [id] }),
        );
        assert!(!dropped.to_string().contains("error"), "{dropped}");
    }
    // A solve needs 12 kept views: the two drops leave as many, once the graph has had them.
    let left = VIEWS.len() - 2;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let frames = answer(bridge, "calibration.frames", json!({ "session": session }));
        if frames["frame"]["views"] == left {
            break;
        }
        assert!(Instant::now() < deadline, "both drops are kept: {frames}");
        thread::sleep(Duration::from_millis(100));
    }
    // A kept view's corners, before a solve: as kept, none reprojected. A dropped one is gone.
    let view = answer(
        bridge,
        "calibration.view",
        json!({ "session": session, "view_id": kept[0] }),
    );
    assert_eq!(view["view_id"], kept[0], "{view}");
    assert!(view["timestamp_ns"].is_u64(), "{view}");
    let detected = view["detected"].as_array().unwrap().len();
    assert_eq!(detected, (BOARD_COLS * BOARD_ROWS) as usize, "{view}");
    assert!(view["reprojected"].as_array().unwrap().is_empty(), "{view}");
    let dropped = bridge.call(
        "calibration.view",
        json!({ "session": session, "view_id": kept[1] }),
    );
    check("calibration.view", &dropped);
    let why = dropped.expect_err("a dropped view is not kept");
    assert!(why.contains("no kept view"), "{why}");

    let (before_solve, _) = crate::orion_api::Served::current(bridge);
    seen = before_solve;
    let solved = answer(bridge, "calibration.solve", json!({ "session": session }));
    assert!(
        solved["calibration"].is_object(),
        "the views fit a camera: {solved:#}"
    );
    // The solve's result goes out on the topic, and the view is now reprojected through it.
    let updates = calibration_updates(bridge, &mut seen, &session, |u| u["result"].is_object());
    let result = updates.iter().find(|u| u["result"].is_object()).unwrap();
    assert!(result["timestamp_ns"].is_null(), "{result}");
    let view = answer(
        bridge,
        "calibration.view",
        json!({ "session": session, "view_id": kept[0] }),
    );
    assert_eq!(
        view["reprojected"].as_array().unwrap().len(),
        detected,
        "{view}"
    );
    assert!(view["rms_px"].is_f64(), "{view}");
    let saved = answer(bridge, "calibration.save", json!({ "session": session }));
    let camera = saved["camera"].as_str().unwrap().to_owned();
    let got = answer(
        bridge,
        "calibration.get",
        json!({ "camera": camera, "width": CAMERA.0, "height": CAMERA.1 }),
    );
    assert!(
        !got.is_null(),
        "the saved calibration is read back: {got}; solved {solved}"
    );
    // It keeps the solve's own uncertainty (its sigmas from its views), which the tag graph then takes.
    assert_eq!(got["uncertainty_from"], "solved", "{got}");
    assert!(
        got["calibration"]["uncertainty"]["sigma"]["fx"].as_f64() > Some(0.0),
        "{got}"
    );
    // One imported with none is given the stated default of a target-solved calibration, and says so.
    let mut bare = got["calibration"].clone();
    bare.as_object_mut().unwrap().remove("uncertainty");
    answer(
        bridge,
        "calibration.put",
        json!({ "camera": camera, "width": CAMERA.0, "height": CAMERA.1, "calibration": bare }),
    );
    let imported = answer(
        bridge,
        "calibration.get",
        json!({ "camera": camera, "width": CAMERA.0, "height": CAMERA.1 }),
    );
    assert_eq!(imported["uncertainty_from"], "default", "{imported}");
    // An imported calibration is stored as a saved one is, and read back the same.
    let put = answer(
        bridge,
        "calibration.put",
        json!({ "camera": camera, "width": CAMERA.0, "height": CAMERA.1, "calibration": got["calibration"] }),
    );
    assert!(put["path"].is_string(), "{put}");
    let again = answer(
        bridge,
        "calibration.get",
        json!({ "camera": camera, "width": CAMERA.0, "height": CAMERA.1 }),
    );
    assert_eq!(
        again["calibration"]["fx"], got["calibration"]["fx"],
        "{again}"
    );
    // A mount is kept and read back, the quaternion made unit length.
    let unset = answer(bridge, "camera.mount.get", json!({ "camera": camera }));
    assert!(unset["transform"].is_null(), "{unset}");
    // With the tag graph running on that camera, a set runs it again with the mount as its extrinsics.
    answer(
        bridge,
        "board.pipeline.activate",
        json!({ "socket": camera_socket.to_string_lossy(), "family": "16h5" }),
    );
    let set = answer(
        bridge,
        "camera.mount.set",
        json!({ "camera": camera, "transform": {
            "translation": { "x": 0.25, "y": 0.0, "z": 0.4 },
            "rotation": { "w": 0.0, "x": 0.0, "y": 0.0, "z": 2.0 } } }),
    );
    assert_eq!(set["transform"]["rotation"]["z"], 1.0, "{set}");
    assert_eq!(
        set["tag_graph"], "reloaded with it",
        "the tag graph takes the mount as its extrinsics: {set}"
    );
    // For now alone: the graph takes it, nothing is kept, and none gives the kept one back.
    let turned = json!({ "translation": { "x": 0.0, "y": 0.1, "z": 0.4 },
        "rotation": { "w": 1.0, "x": 0.0, "y": 0.0, "z": 0.0 } });
    let now = |transform: Value| {
        let args = json!({ "camera": camera, "transform": transform, "keep": false });
        answer(bridge, "camera.mount.set", args)["tag_graph"].clone()
    };
    assert_eq!(now(turned.clone()), "reloaded with it");
    assert_eq!(now(turned.clone()), "as it was");
    let read = answer(bridge, "camera.mount.get", json!({ "camera": camera }));
    assert_eq!(read["transform"], set["transform"], "{read}");
    assert_eq!(read["for_now"], turned, "{read}");
    assert_eq!(now(json!({})), "reloaded with it");
    // The localization graph takes a tag filter, and the next results are the same run's.
    answer(
        bridge,
        "board.pipeline.activate",
        json!({ "name": "localization-live", "additive": true }),
    );
    let run = answer(bridge, "board.pipeline.list", json!({}))["active"]["run_id"].clone();
    let held = answer(bridge, "board.pipeline.tags", json!({ "tags": [7, 3, 7] }));
    assert_eq!(held["tags"], json!([3, 7]), "{held}");
    answer(bridge, "board.pipeline.tags", json!({ "tags": [] }));
    let tag_map_default = answer(bridge, "board.pipeline.tag_map", json!({}));
    assert_eq!(
        tag_map_default["id"], "2026-rebuilt-welded",
        "{tag_map_default}"
    );
    assert_eq!(tag_map_default["tag_count"], 32, "{tag_map_default}");
    let tag_map_am = answer(
        bridge,
        "board.pipeline.tag_map",
        json!({ "preset": "2026-rebuilt-andymark" }),
    );
    assert_eq!(tag_map_am["id"], "2026-rebuilt-andymark", "{tag_map_am}");
    let tag_map_custom = answer(
        bridge,
        "board.pipeline.tag_map",
        json!({
            "name": "Lab Wall Map",
            "tags": [
                { "id": 1, "x": 1.0, "y": 2.0, "z": 0.5, "yaw_deg": 180.0, "side_m": 0.1651 }
            ]
        }),
    );
    assert_eq!(tag_map_custom["tag_count"], 1, "{tag_map_custom}");
    answer(
        bridge,
        "board.pipeline.tag_map",
        json!({ "preset": "2026-rebuilt-welded" }),
    );
    let after = answer(bridge, "board.pipeline.list", json!({}));
    assert_eq!(after["active"]["run_id"], run, "{after}");
    answer(bridge, "board.pipeline.stop", json!({}));
    let read = answer(bridge, "camera.mount.get", json!({ "camera": camera }));
    assert_eq!(read["transform"], set["transform"], "{read}");
    assert!(read["for_now"].is_null(), "{read}");
    answer(bridge, "calibration.reset", json!({ "session": session }));
    answer(bridge, "calibration.frames", json!({ "session": session }));
    answer(bridge, "calibration.stop", json!({ "session": session }));
}

/// The updates of the calibration topic after `seen` for `session`, each conforming, gathered until
/// one is `wanted` (within 10 s).
fn calibration_updates(
    bridge: &Bridge,
    seen: &mut u64,
    session: &str,
    wanted: impl Fn(&Value) -> bool,
) -> Vec<Value> {
    use crate::orion_api::Served;
    let topic = format!("calibration:{}", Served::board_id(bridge).unwrap());
    let data = api::TOPICS
        .iter()
        .find(|t| t.name == "calibration:*")
        .unwrap()
        .data;
    let mut got = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (last, updates) = Served::updates_since(bridge, *seen);
        *seen = last;
        for update in updates.into_iter().filter(|u| u.topic == topic) {
            if let Err(drift) = conforms(&update.data, data) {
                panic!(
                    "{topic} carried off its description ({data}): {drift}\n{:#}",
                    update.data
                );
            }
            assert_eq!(update.data["session"], session, "{:#}", update.data);
            got.push(update.data);
        }
        if got.iter().any(&wanted) {
            return got;
        }
        assert!(
            Instant::now() < deadline,
            "{topic}: not the update looked for in 10 s: {got:#?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Every call, against a board: its answers are what the description says.
#[test]
fn every_answer_is_what_board_toml_says() {
    let dir = scratch("up");
    let (_daedalus, _listener, sock, has_eidos) = daedalus_host(&dir);
    let board = TestBoard::start_with(
        "helios-conformance",
        Options {
            heartbeat_ms: Some(60_000),
            ..Options::default()
        },
    );

    // The board's serial, as lemnos-orion publishes it: the bridge names the board from it.
    let lemnos = board.connect("lemnos-orion").unwrap();
    let fields = [Field {
        name: "value",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    }];
    let mut serial = lemnos
        .declare(&TopicDecl {
            name: "hello.serial",
            fields: &fields,
            history: 1,
            expiry_ms: 0,
            max_payload: 1024,
            on_subscribe: OnSubscribe::Latest,
        })
        .unwrap();
    serial
        .publish(FieldId(0), SampleTime::from_nanos(1), b"c0ffee01")
        .unwrap();

    let shutdown = Arc::new(AtomicBool::new(false));
    let styx_dir = dir.join("styx");
    std::fs::create_dir_all(&styx_dir).unwrap();
    let showing = Arc::new(AtomicUsize::new(0));
    let camera_socket = styx_dir.join("cam0.isp1.sock");
    let camera_thread = camera(
        camera_socket.clone(),
        Arc::clone(&showing),
        Arc::clone(&shutdown),
    );
    let bridge = Bridge::start_at(
        Places {
            orion: board.address(),
            daedalus_sock: sock.clone(),
            styx_dir,
            settings: dir.join("settings.json"),
            calibrations: dir.join("calibrations"),
            peers: Vec::new(),
        },
        "0.0.0-test",
        Arc::clone(&shutdown),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while crate::orion_api::Served::board_id(bridge.as_ref()).is_none() {
        assert!(
            Instant::now() < deadline,
            "the bridge never named the board"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        crate::orion_api::Served::board_id(bridge.as_ref()).as_deref(),
        Some("raze:c0ffee01")
    );

    // A real-sized board beside it: a Raze's entry as its bridge published it (21 hardware entries, their
    // readings' history included; 72 KB), as a peer this bridge watches would be.
    let raze: Value = serde_json::from_str(include_str!("testdata/raze-board.json")).unwrap();
    let raze_id = raze["id"].as_str().unwrap().to_owned();
    bridge.publish_for_test(&format!("board:{raze_id}"), raze.clone());

    // Each call as it comes, its arguments left to their defaults: it conforms, and an answer that is not
    // paged fits what Orion carries of a run's output, with that board in the snapshot.
    for call in api::CALLS {
        if !NOT_HERE.contains(&call.name) {
            let got = bridge.call(call.name, json!({}));
            check(call.name, &got);
            if let Ok(value) = &got {
                let len = serde_json::to_vec(value).unwrap().len();
                assert!(
                    len <= ORION_OUTPUT_MAX,
                    "{}: {len} bytes, over the {ORION_OUTPUT_MAX} Orion carries: page it",
                    call.name
                );
            }
        }
    }
    // The real board's hardware, a page at a time, each fitting: every entry once.
    let mut paged: Vec<Value> = Vec::new();
    let mut after = String::new();
    loop {
        let page = answer(
            &bridge,
            "board.hardware",
            json!({ "id": raze_id, "after": after }),
        );
        assert!(serde_json::to_vec(&page).unwrap().len() <= ORION_OUTPUT_MAX);
        paged.extend(page["hardware"].as_array().unwrap().iter().cloned());
        match page["next"].as_str() {
            Some(next) => after = next.to_owned(),
            None => break,
        }
    }
    assert_eq!(
        Value::Array(paged),
        raze["hardware"],
        "the hardware, whole and in order"
    );

    // A camera alias: set, kept beside the settings, and dropped.
    let set = answer(
        &bridge,
        "camera.publisher.alias",
        json!({ "name": "limelight", "camera": "cam0" }),
    );
    assert_eq!(set, json!([{ "name": "limelight", "camera": "cam0" }]));
    let kept = std::fs::read_to_string(dir.join("camera-aliases.json")).unwrap();
    assert!(kept.contains("\"limelight\": \"cam0\""), "{kept}");
    assert!(
        bridge
            .call(
                "camera.publisher.alias",
                json!({ "name": "lime light", "camera": "cam0" })
            )
            .is_err()
    );
    let dropped = answer(
        &bridge,
        "camera.publisher.alias",
        json!({ "name": "limelight" }),
    );
    assert_eq!(dropped, json!([]));

    // The board's Orion: its NT4 client and host name, read, set and put back.
    answer(&bridge, "board.nt4.get", json!({}));
    answer(
        &bridge,
        "board.nt4.set",
        json!({ "server": "10.0.0.2", "name": "helios-test" }),
    );
    answer(&bridge, "board.nt4.reset", json!({}));
    answer(&bridge, "board.hostname.get", json!({}));
    answer(
        &bridge,
        "board.hostname.set",
        json!({ "name": "conformance" }),
    );
    answer(&bridge, "board.hostname.set", json!({}));
    for name in [
        "snapshot",
        "support.logs",
        "controller.status",
        "board.files.roots",
    ] {
        answer(&bridge, name, json!({}));
    }

    // daedalusd: the catalog page by page, then a graph stored, run, looked at, renamed and removed.
    let mut listed: Vec<String> = Vec::new();
    let mut nodes: Vec<Value> = Vec::new();
    let mut after = String::new();
    let mut pages = 0;
    loop {
        let page = answer(&bridge, "board.pipeline.catalog", json!({ "after": after }));
        assert!(serde_json::to_vec(&page).unwrap().len() < 48 * 1024);
        for node in page["nodes"].as_array().unwrap() {
            listed.push(node["id"].as_str().unwrap().to_owned());
            nodes.push(node.clone());
        }
        pages += 1;
        match page["next"].as_str() {
            Some(next) => after = next.to_owned(),
            None => break,
        }
    }
    let distinct: std::collections::BTreeSet<&String> = listed.iter().collect();
    assert_eq!(distinct.len(), listed.len(), "every node once");
    let catalog = listed
        .iter()
        .filter(|id| id.starts_with("test.catalog."))
        .count();
    assert_eq!(catalog, CATALOG_NODES, "every catalog node listed");
    for id in ["test.conformance.double", "styx.source"] {
        assert!(listed.iter().any(|n| n == id), "{id} is listed");
    }
    // A node's title and a setting's range are the node's own declaration, as the catalog gives them.
    let node = |id: &str| -> &Value {
        nodes
            .iter()
            .find(|n| n["id"] == id)
            .unwrap_or_else(|| panic!("{id} is listed"))
    };
    let input = |id: &str, name: &str| -> Value {
        node(id)["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("{id} has input {name}"))
            .clone()
    };
    let double = node("test.conformance.double");
    assert_eq!(double["label"], "Double", "{double}");
    let n = input("test.conformance.double", "n");
    assert_eq!(
        (&n["min"], &n["max"], &n["step"]),
        (&json!(0), &json!(1000), &json!(1)),
        "{n}"
    );
    assert_eq!(n["odd"], false, "{n}");
    let out = &double["outputs"][0];
    assert!(
        out["min"].is_null() && out["max"].is_null(),
        "no range declared: {out}"
    );
    // A constant past its port's declared range is refused at deploy, in words that name the node, the port and the
    // limit; nothing is stored. A graph kept from before a limit was declared meets the same words as its fault.
    let mut over: Value = serde_json::from_str(&doubling_graph()).unwrap();
    over["graph"]["edges"].as_array_mut().unwrap().remove(0);
    over["graph"]["nodes"][1]["consts"] = json!({ "n": { "type": "int", "value": 5000 } });
    let refused = answer(
        &bridge,
        "board.pipeline.deploy",
        json!({ "name": "doubling (over its range)", "graph_json": over.to_string() }),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["stored"], false, "{refused}");
    assert!(
        refused["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["severity"] == "error"
                && d["code"] == "const_rule_broken"
                && d["port"] == "n"),
        "{refused}"
    );
    let why = refused["reason"].as_str().unwrap();
    assert!(
        why.starts_with("graph `doubling (over its range)` was not stored: ")
            && why.contains("test.conformance.double")
            && why.contains("`n`")
            && why.contains("max 1000"),
        "{why}"
    );
    let list = answer(&bridge, "board.pipeline.list", json!({}));
    assert!(
        !list.to_string().contains("over its range"),
        "neither the board nor daedalusd keeps a refused graph: {list}"
    );
    eprintln!("a constant past its range, as deploy gives it: {why}");
    if has_eidos {
        assert!(
            listed.iter().any(|n| n == "eidos:calibration.camera"),
            "eidos:calibration.camera is listed"
        );
        // Eidos declares its parameters' ranges; a u8 parameter's is 0 to 255.
        for name in ["low", "high"] {
            let p = input("eidos:filter.contrast_stretch", name);
            assert_eq!((&p["min"], &p["max"]), (&json!(0), &json!(255)), "{p}");
        }
    }
    assert!(
        pages > 1,
        "the catalog fit in one page: make CATALOG_NODES larger"
    );

    let deployed = answer(
        &bridge,
        "board.pipeline.deploy",
        json!({ "name": "doubling", "graph_json": doubling_graph() }),
    );
    assert_eq!(deployed["ok"], true, "{deployed}");
    let list = answer(&bridge, "board.pipeline.list", json!({}));
    assert!(
        list["graphs"].to_string().contains("doubling"),
        "the stored graph is listed: {list}"
    );
    assert!(!list["runs"].as_array().unwrap().is_empty(), "{list}");
    // A plugin can arrive later. The missing node prevents activation but the
    // document can be read back, even when it has no requirements to serialize.
    let waiting = GraphDoc::new(GraphBody {
        nodes: vec![NodeDoc::new("test.conformance.absent")],
        edges: Vec::new(),
        groups: Vec::new(),
    })
    .to_json()
    .unwrap();
    let saved = answer(
        &bridge,
        "board.pipeline.deploy",
        json!({"name": "waiting", "graph_json": waiting}),
    );
    assert_eq!(saved["ok"], false, "{saved}");
    assert_eq!(saved["stored"], true, "{saved}");
    assert_eq!(saved["diagnostics"][0]["code"], "node_missing", "{saved}");
    let document = answer(&bridge, "board.pipeline.graph", json!({"name": "waiting"}));
    assert_eq!(
        document["document"]["graph"]["nodes"][0]["id"], "test.conformance.absent",
        "{document}"
    );
    let still = answer(&bridge, "board.pipeline.heatmap", json!({}));
    assert_eq!(still["run_id"], deployed["run_id"], "{still}");
    answer(&bridge, "board.pipeline.delete", json!({"name": "waiting"}));
    check(
        "board.pipeline.detections",
        &bridge.call("board.pipeline.detections", json!({})),
    );
    if has_eidos {
        tag_results_go_out_one_by_one(&bridge, &camera_socket);
    }
    answer(&bridge, "board.pipeline.stop", json!({}));
    answer(
        &bridge,
        "board.pipeline.rename",
        json!({ "from": "doubling", "to": "doubled" }),
    );
    answer(
        &bridge,
        "board.pipeline.delete",
        json!({ "name": "doubled" }),
    );

    // The board's logs, a page at a time: the newest, then back with `before` to the oldest line kept.
    for i in 0..12 {
        bridge.push_orion_log(&format!("conformance log line {i:02}"));
    }
    page_back(&bridge, "board.logs.fetch", "limit");
    // The board's journal (this machine's, here), the same way when this machine keeps one.
    check(
        "board.journal",
        &bridge.call("board.journal", json!({ "lines": 5 })),
    );
    if bridge.call("board.journal", json!({ "lines": 2 })).is_ok() {
        page_back(&bridge, "board.journal", "lines");
    }
    check(
        "board.journal.units",
        &bridge.call("board.journal.units", json!({})),
    );

    // A camera calibration on the camera stand-in, through Eidos's node (when the private Eidos
    // cdylib is available via HELIOS_EIDOS_PLUGIN or beside the test binary).
    if has_eidos {
        calibrate(&bridge, &showing, &sock, &camera_socket);
    }

    shutdown.store(true, Ordering::Relaxed);
    camera_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The tag graph on the camera stand-in: each result goes out once, as it is taken, on `detections:<id>`, in the
/// shape the description gives the topic; the results are of one run and come in order. The newest is what
/// `board.pipeline.detections` answers. (The stand-in's views hold no tags: each result finds none.)
fn tag_results_go_out_one_by_one(bridge: &Bridge, camera_socket: &Path) {
    use crate::orion_api::Served;
    let id = Served::board_id(bridge).unwrap();
    let topic = format!("detections:{id}");
    let (mut seen, _) = Served::current(bridge);
    let started = answer(
        bridge,
        "board.pipeline.activate",
        json!({ "socket": camera_socket.to_string_lossy(), "family": "16h5" }),
    );
    let run = started["run_id"].clone();
    let data = api::TOPICS
        .iter()
        .find(|t| t.name == "detections:*")
        .unwrap()
        .data;
    let mut results: Vec<Value> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while results.len() < 5 {
        assert!(
            Instant::now() < deadline,
            "{} results on {topic} in 30 s (the camera sends 30 a second): {results:#?}",
            results.len()
        );
        let (last, updates) = Served::updates_since(bridge, seen);
        seen = last;
        for update in updates.into_iter().filter(|u| u.topic == topic) {
            if let Err(drift) = conforms(&update.data, data) {
                panic!(
                    "{topic} carried off its description ({data}): {drift}\n{:#}",
                    update.data
                );
            }
            results.push(update.data);
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        results
            .iter()
            .all(|r| r["run_id"] == run && r["active"] == true),
        "{results:#?}"
    );
    assert!(
        results.iter().all(|r| r["camera"] == "cam0.isp1"),
        "each result names its camera: {results:#?}"
    );
    // One result a frame, once each, stamped with its frame's time and the camera's sequence: the
    // times only go forward.
    let times: Vec<u64> = results
        .iter()
        .filter_map(|r| r["timestamp_ns"].as_u64())
        .collect();
    assert_eq!(
        times.len(),
        results.len(),
        "each result carries timestamp_ns: {results:#?}"
    );
    assert!(
        results.iter().all(|r| r["sequence"].is_u64()),
        "each result carries sequence: {results:#?}"
    );
    assert!(
        times.windows(2).all(|w| w[0] < w[1]),
        "a result given twice, or out of order: {times:?}"
    );
    let newest = answer(bridge, "board.pipeline.detections", json!({}));
    assert_eq!(newest["run_id"], run, "{newest}");
}

/// With daedalusd down, the pipeline and calibration calls answer as the description says.
#[test]
fn answers_with_daedalusd_down_are_what_board_toml_says() {
    let dir = scratch("down");
    let gone = dir.join("no-daedalusd.sock");
    let pipelines = PipelineBridge::at(
        gone.clone(),
        dir.join("calibrations"),
        &dir.join("pipelines.json"),
    );
    let calibration = CalibrationBridge::new(gone, dir.join("styx"), dir.join("calibrations"));
    for call in api::CALLS {
        let args = json!({});
        if call.name.starts_with("board.pipeline.") {
            check(call.name, &pipelines.handle_call(call.name, &args));
        } else if call.name.starts_with("calibration.")
            && !["calibration.save", "calibration.put"].contains(&call.name)
        {
            check(call.name, &calibration.handle_call(call.name, &args));
        }
    }
    let list = pipelines
        .handle_call("board.pipeline.list", &json!({}))
        .unwrap();
    assert_eq!(list["available"], false);
    conforms(&list, "pipeline_list").unwrap();
    let catalog = pipelines
        .handle_call("board.pipeline.catalog", &json!({}))
        .unwrap();
    conforms(&catalog, "pipeline_catalog").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pipeline runs on through a daedalusd that restarts, as after a crash, and through a helios-api that does: the
/// board's own graphs included, which daedalusd keeps in memory alone.
#[test]
fn pipelines_run_again_after_a_restart() {
    let dir = scratch("restart");
    let kept = dir.join("pipelines.json");
    let runs = |bridge: &PipelineBridge, what: &str| -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let list = bridge.handle_call("board.pipeline.list", &json!({}));
            if let Ok(list) = &list
                && list["active_runs"].as_array().is_some_and(|a| a.len() == 1)
                && list["runs"].as_array().is_some_and(|r| r.len() == 1)
            {
                conforms(list, "pipeline_list").unwrap();
                return list.clone();
            }
            assert!(Instant::now() < deadline, "{what}: {list:#?}");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let start = |sock: &Path| {
        let shutdown = Arc::new(AtomicBool::new(false));
        let bridge = PipelineBridge::start(
            sock.to_owned(),
            dir.join("calibrations"),
            &kept,
            Arc::clone(&shutdown),
        );
        // The board said its start was a clean one: what it ran starts again at once.
        assert!(bridge.start.take("go\nunclean 0\nspread_ms 0"));
        (bridge, shutdown)
    };

    let (host, listener, sock, _) = daedalus_host(&dir);
    let (bridge, shutdown) = start(&sock);
    let call = |name: &str, args: Value| bridge.handle_call(name, &args).unwrap();
    call(
        "board.pipeline.deploy",
        json!({ "name": "doubling", "graph_json": doubling_graph() }),
    );
    call(
        "board.pipeline.rename",
        json!({ "from": "doubling", "to": "doubled" }),
    );
    // Run by its name alone, it is the user's graph still, not one HeliOS builds in its place.
    call("board.pipeline.activate", json!({ "name": "doubled" }));
    let before = runs(&bridge, "deployed");
    let mine = |list: &Value| {
        list["pipelines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "doubled")
            .cloned()
            .unwrap()
    };
    assert_eq!(mine(&before)["running"], true);
    assert!(mine(&before)["preset"].is_null());
    assert_eq!(before["active"]["graph"], "doubled");

    host.shutdown();
    drop(listener);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let list = bridge.handle_call("board.pipeline.list", &json!({}));
        if list.as_ref().is_ok_and(|l| l["available"] == false) {
            break;
        }
        assert!(Instant::now() < deadline, "{list:?}");
        thread::sleep(Duration::from_millis(20));
    }
    let (_host, _listener, sock, _) = daedalus_host(&dir);
    let after = runs(&bridge, "after daedalusd restarted");
    assert_eq!(after["active"]["graph"], "doubled");
    assert_eq!(mine(&after), mine(&before));

    // A helios-api that starts again takes over from the one before it, whose run does not stay beside its own.
    shutdown.store(true, Ordering::Relaxed);
    drop(bridge);
    let (bridge, shutdown) = start(&sock);
    let again = runs(&bridge, "after helios-api restarted");
    assert_eq!(again["active"]["graph"], "doubled");
    assert_eq!(mine(&again), mine(&before));

    // And what was stopped stays stopped.
    bridge
        .handle_call("board.pipeline.stop", &json!({}))
        .unwrap();
    shutdown.store(true, Ordering::Relaxed);
    let bridge = PipelineBridge::at(sock, dir.join("calibrations"), &kept);
    let list = bridge
        .handle_call("board.pipeline.list", &json!({}))
        .unwrap();
    assert_eq!(list["active_runs"], json!([]), "{list}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Optional inputs of nodes HeliOS deploys that it leaves unset on purpose: node, input, and why. Every other
/// optional input is wired or given a constant (`every_optional_input_of_a_deployed_graph_is_given_or_named`).
const UNWIRED: &[(&str, &str, &str)] = &[
    (
        "eidos:aruco.mask_prep_runs",
        "level",
        "eidos:pyramid.build provides the half-resolution pyramid on CPU when no hardware-scaled second stream is wired",
    ),
    (
        "eidos:detectors.apriltag_pose",
        "up_prior",
        "the camera graphs have no gravity estimate transformed from the IMU into the rig frame",
    ),
    (
        "eidos:aruco.multi_tag_pose",
        "up_prior",
        "the field solve uses vision alone until the board and IMU mounts give a calibrated up direction",
    ),
    (
        "eidos:localization.imu_fuse",
        "imu_batch",
        "the sensor variant wires individual samples from lemnos.imu to imu. A batch would replace those samples",
    ),
    (
        "eidos:localization.imu_fuse",
        "heading",
        "imu_fuse estimates heading from the single sample input. There is no separate imu_attitude node",
    ),
    (
        "eidos:localization.imu_fuse",
        "up",
        "the internal estimator supplies up from the IMU samples. External up accompanies an external heading",
    ),
    (
        "eidos:detectors.apriltag_pose",
        "known_tags",
        "the field solve is its own node, eidos:aruco.multi_tag_pose (node-groups over mega nodes), which gets them; the detector's own camera_pose output is not used",
    ),
    (
        "eidos:detectors.apriltag_pose",
        "extrinsics",
        "given when the camera has a mount (camera.mount.set); without one the per-tag poses stay in the camera's frame and the field solve takes the default FLU mount",
    ),
    (
        "eidos:export.apriltag_json",
        "fusion_status",
        "only a board with the IMU nodes fuses; that variant of the graph wires it",
    ),
    (
        "eidos:mapping.live_map",
        "rejected",
        "eidos:detectors.apriltag_pose has no rejected output",
    ),
    (
        "eidos:mapping.live_map",
        "map",
        "no map is stored on a board yet: the live map is in memory only",
    ),
    (
        "eidos:mapping.live_map",
        "save",
        "no map is stored on a board yet: the live map is in memory only",
    ),
    (
        "eidos:mapping.live_map",
        "detections",
        "the feature-only mapping presets (mono-depth, stereo-mapping-3d) have no tag detector, and so no field layout either: their map is in the camera's starting frame. mapping-3d is the field-frame map; a user who wants tags adds the detector",
    ),
    (
        "eidos:mapping.live_map",
        "refined_corners",
        "as detections: the presets that detect tags wire it, the feature-only presets have no detector",
    ),
    (
        "eidos:mapping.live_map",
        "layout",
        "the feature-only mapping presets have no tag detector to anchor a field layout; mapping-3d gives it",
    ),
    (
        "eidos:export.depth_json",
        "pose",
        "the depth-only presets have no pose source: their points are in the camera's frame",
    ),
    (
        "eidos:export.detections_2d_json",
        "classes",
        "the ML preset runs a detector and no classifier",
    ),
    (
        "orion.publish",
        "channel",
        "legacy alias for `topic`; preset graphs set canonical Orion `topic` instead",
    ),
    (
        "orion.subscribe",
        "channel",
        "legacy alias for `topic`; preset graphs set canonical Orion `topic` instead",
    ),
    (
        "orion.subscribe",
        "source_pipeline",
        "legacy alias for `topic`; preset graphs set canonical Orion `topic` instead",
    ),
    (
        "orion.subscribe",
        "fallback",
        "optional fallback value when no Orion sample has arrived yet",
    ),
    (
        "eidos:aruco.tag_map",
        "map_name",
        "derived dynamically from the Orion field.tag_map JSON payload when present",
    ),
    (
        "eidos:localization.multi_pose_fuse",
        "map_pose",
        "wired in localization-live from vision.mapping-3d-live.pose; optional in pure multi-camera tag graphs",
    ),
    (
        "eidos:localization.multi_pose_fuse",
        "depth",
        "wired in localization-live from vision.depth-live.depth; optional in pure multi-camera tag graphs",
    ),
    (
        "daedalus:data.to_json",
        "pretty",
        "compact JSON is the default for live pipelines; pretty-printing is only for manual inspection",
    ),
    (
        "eidos:ml.infer",
        "npu_device",
        "empty default picks the first Lemnos npu/1 device automatically",
    ),
    (
        "eidos:ml.infer",
        "lemnos_socket",
        "default /run/lemnos/lemnosd.sock is used on-device",
    ),
    (
        "daedalus:logic.coalesce",
        "primary",
        "in single-camera adaptive depth mode, primary stereo branch is left open for a second camera",
    ),
    (
        "eidos:features.track",
        "mask",
        "optional ROI mask; full-frame tracking runs with no mask",
    ),
    (
        "orion.subscribe",
        "wait_ms",
        "0 (non-blocking) is the default for camera-paced graphs; Orion-driven graphs like localization-live set wait_ms explicitly",
    ),
    (
        "eidos:localization.multi_pose_fuse",
        "pose_2",
        "optional 3rd camera / peer pose slot; users wire extra Orion Subscribe inputs as needed",
    ),
    (
        "eidos:localization.multi_pose_fuse",
        "pose_3",
        "optional 4th camera / peer pose slot; users wire extra Orion Subscribe inputs as needed",
    ),
    (
        "eidos:localization.multi_pose_fuse",
        "imu",
        "optional IMU input; wired when sensor fusion is active",
    ),
    (
        "eidos:localization.multi_pose_fuse",
        "orientation",
        "optional IMU orientation input; wired when sensor fusion is active",
    ),
    (
        "eidos:localization.multi_pose_fuse",
        "imu_batch",
        "optional high-rate IMU batch; preset uses imu + orientation when fused",
    ),
    (
        "eidos:localization.multi_pose_fuse",
        "heading",
        "optional external heading input",
    ),
    (
        "eidos:localization.multi_pose_fuse",
        "up",
        "optional gravity up-vector prior",
    ),
    (
        "eidos:led.play",
        "when",
        "optional trigger predicate; graph decides whether animation triggers on count, detections, or ml",
    ),
    (
        "eidos:led.play",
        "detections",
        "optional detection array input when driving LED state from AprilTags or detectors",
    ),
    (
        "eidos:led.play",
        "ml",
        "optional ML inference input when driving LED state from an ML pipeline",
    ),
    (
        "eidos:led.play",
        "count",
        "optional detection count input when not wiring raw detections or ml outputs",
    ),
    (
        "eidos:depth.mono_sweep",
        "reset",
        "optional user/runtime trigger to reset the accumulated sweep map on demand",
    ),
    (
        "eidos:depth.mono_sweep",
        "paused",
        "optional pause control input for sweeping depth accumulation",
    ),
    (
        "eidos:depth.to_points",
        "pose",
        "optional camera pose input when transforming depth points in sensor-fused graphs",
    ),
];

/// Every optional input of a node in a graph HeliOS deploys is given (an edge or a constant), or named in
/// [`UNWIRED`] with the reason it is left out. An accuracy input left unset cannot sit unnoticed:
/// `multi_tag_pose`'s `refined_corners` was, and every board's field pose fit pyramid-level corners for it.
/// Needs Eidos's plugin (`HELIOS_EIDOS_PLUGIN`), whose catalog says which inputs are optional.
#[test]
fn every_optional_input_of_a_deployed_graph_is_given_or_named() {
    use daedalus_client::protocol::InspectTarget;
    use std::collections::BTreeMap;
    let dir = scratch("optional-inputs");
    let (_daedalus, _listener, sock, has_eidos) = daedalus_host(&dir);
    if !has_eidos {
        eprintln!(
            "every_optional_input_of_a_deployed_graph_is_given_or_named: no Eidos plugin (HELIOS_EIDOS_PLUGIN): not run"
        );
        return;
    }
    let client = daedalus_client::Client::connect(
        daedalus_client::Endpoint::Unix(sock),
        daedalus_client::Options::default(),
    )
    .unwrap();
    let mut optional: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut after = None;
    loop {
        let found = client
            .inspect(InspectTarget::Nodes {
                plugin: None,
                prefix: None,
                after: after.clone(),
                limit: 64,
            })
            .unwrap();
        let listed = daedalus_client::json::inspection(&found);
        for n in listed["nodes"].as_array().into_iter().flatten() {
            let ports = n["inputs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["optional"] == true)
                .filter_map(|p| p["name"].as_str().map(str::to_owned))
                .collect();
            optional.insert(n["id"].as_str().unwrap_or_default().to_owned(), ports);
        }
        match listed["next"].as_str().filter(|s| !s.is_empty()) {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    assert!(
        optional
            .get("eidos:aruco.multi_tag_pose")
            .is_some_and(|p| p.iter().any(|n| n == "refined_corners")),
        "the catalog does not say multi_tag_pose's refined_corners is optional: {:?}",
        optional.get("eidos:aruco.multi_tag_pose")
    );
    use crate::pipeline_bridge as pb;
    let (cam0, cam1) = (
        "/run/styx/cameras/cam0.isp1.sock",
        "/run/styx/cameras/cam1.isp1.sock",
    );
    let camera = pb::default_camera_lit(cam0);
    let graphs = [
        (
            "apriltag-live",
            pb::build_apriltag_graph_json_with_sensors(
                cam0,
                "apriltag_36h11",
                true,
                1,
                0.1651,
                camera.clone(),
                None,
                false,
            ),
        ),
        (
            "apriltag-live with sensors",
            pb::build_apriltag_graph_json_with_sensors(
                cam0,
                "apriltag_36h11",
                true,
                1,
                0.1651,
                camera.clone(),
                None,
                true,
            ),
        ),
        (
            "mapping-3d",
            pb::build_mapping_3d_graph_json_with_sensors(
                cam0,
                "apriltag_36h11",
                true,
                1,
                0.1651,
                camera.clone(),
                None,
                false,
            ),
        ),
        (
            "mapping-3d with sensors",
            pb::build_mapping_3d_graph_json_with_sensors(
                cam0,
                "apriltag_36h11",
                true,
                1,
                0.1651,
                camera.clone(),
                None,
                true,
            ),
        ),
        (
            "mono-depth",
            pb::build_mono_depth_graph_json(cam0, camera.clone(), None),
        ),
        (
            "stereo-depth",
            pb::build_stereo_depth_graph_json(cam0, cam1, camera.clone()),
        ),
        (
            "stereo-depth sbs",
            pb::build_stereo_depth_sbs_graph_json(cam0, camera.clone(), 2, true),
        ),
        (
            "stereo-mapping-3d sbs",
            pb::build_stereo_mapping_3d_sbs_graph_json(cam0, camera.clone(), None, 2, true),
        ),
        (
            "stereo-mapping-3d dual",
            pb::build_stereo_mapping_3d_dual_graph_json(cam0, cam1, camera.clone(), None),
        ),
        (
            "localization-live",
            pb::build_localization_graph_json_with_sensors(
                "apriltag-live",
                0.1651,
                camera.clone(),
                None,
                false,
            ),
        ),
        (
            "localization-live with sensors",
            pb::build_localization_graph_json_with_sensors(
                "apriltag-live",
                0.1651,
                camera.clone(),
                None,
                true,
            ),
        ),
        (
            "ml-live",
            pb::build_ml_infer_graph_json(cam0, "/x/m.tflite", "/x/l.txt", "auto", 0.25, 5, "auto"),
        ),
        ("features-live", pb::build_features_graph_json(cam0)),
        (
            "depth-live adaptive",
            pb::build_unified_depth_adaptive_graph_json(
                cam0,
                Some(cam1),
                "mapping-3d-live",
                camera.clone(),
                None,
                "sgbm",
            ),
        ),
        (
            "ml-detect",
            pb::build_ml_detect_graph_json(cam0, "/x/m.tflite", "/x/l.txt", 0.25, "auto"),
        ),
    ];
    let mut faults = Vec::new();
    for (name, graph) in graphs {
        let doc: Value = serde_json::from_str(&graph.unwrap()).unwrap();
        let edges = doc["graph"]["edges"].as_array().unwrap();
        let nodes = doc["graph"]["nodes"].as_array().unwrap();
        let detects = nodes
            .iter()
            .any(|n| n["id"] == "eidos:detectors.apriltag_pose" || n["id"] == "eidos:aruco.decode");
        if !detects && nodes.iter().any(|n| n["consts"].get("layout").is_some()) {
            faults.push(format!(
                "{name}: a field layout with no tag detector to use it"
            ));
        }
        for (i, node) in doc["graph"]["nodes"].as_array().unwrap().iter().enumerate() {
            let id = node["id"].as_str().unwrap_or_default();
            for port in optional.get(id).into_iter().flatten() {
                let wired = edges
                    .iter()
                    .any(|e| e["to"]["node"] == i && e["to"]["port"] == port.as_str());
                let given = node["consts"].get(port).is_some();
                let named = UNWIRED.iter().any(|(n, p, _)| *n == id && p == port);
                if !wired && !given && !named {
                    faults.push(format!(
                        "{name}: {id}.{port} is optional and neither wired nor given, nor named in UNWIRED with a reason"
                    ));
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(faults.is_empty(), "\n{}", faults.join("\n"));
}

/// tag36h11 as the AprilTag library defines it (v3.4.5 `tag36h11.c`): the codes of ids 9 and 10, and where each of
/// the 36 bits sits in the 10 x 10 tag image (`bit_x`, `bit_y`; bit 0 is the code's highest).
const TAG36H11_9: u64 = 0x0000_0002_1f51_213c;
const TAG36H11_10: u64 = 0x0000_0003_3eb1_9ca6;
const TAG36H11_BIT_X: [u32; 36] = [
    1, 2, 3, 4, 5, 2, 3, 4, 3, 6, 6, 6, 6, 6, 5, 5, 5, 4, 6, 5, 4, 3, 2, 5, 4, 3, 4, 1, 1, 1, 1, 1,
    2, 2, 2, 3,
];
const TAG36H11_BIT_Y: [u32; 36] = [
    1, 1, 1, 1, 1, 2, 2, 2, 3, 1, 2, 3, 4, 5, 2, 3, 4, 3, 6, 6, 6, 6, 6, 5, 5, 5, 4, 6, 5, 4, 3, 2,
    5, 4, 3, 4,
];

/// The tag's image as the AprilTag library's `apriltag_to_image` draws it: 10 x 10 cells, row 0 at the top as
/// printed, a white outer ring, a black border, the data bits white where set.
fn tag36h11_image(code: u64) -> [[bool; 10]; 10] {
    let mut white = [[false; 10]; 10];
    for i in 0..10 {
        white[0][i] = true;
        white[9][i] = true;
        white[i][0] = true;
        white[i][9] = true;
    }
    for i in 0..36 {
        if code & (1_u64 << (35 - i)) != 0 {
            white[(TAG36H11_BIT_Y[i] + 1) as usize][(TAG36H11_BIT_X[i] + 1) as usize] = true;
        }
    }
    white
}

/// A rotation's matrix from WPILib's roll, pitch, yaw (radians): `Rz(yaw) Ry(pitch) Rx(roll)`.
fn rpy(roll: f64, pitch: f64, yaw: f64) -> [[f64; 3]; 3] {
    let (sr, cr) = roll.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    let (sy, cy) = yaw.sin_cos();
    [
        [cy * cp, cy * sp * sr - sy * cr, cy * sp * cr + sy * sr],
        [sy * cp, sy * sp * sr + cy * cr, sy * sp * cr - cy * sr],
        [-sp, cp * sr, cp * cr],
    ]
}

fn mul(a: [[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [0, 1, 2].map(|r| a[r][0] * v[0] + a[r][1] * v[1] + a[r][2] * v[2])
}

fn mat_mul(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    [0, 1, 2].map(|r| [0, 1, 2].map(|c| (0..3).map(|k| a[r][k] * b[k][c]).sum()))
}

fn transpose(a: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    [0, 1, 2].map(|r| [0, 1, 2].map(|c| a[c][r]))
}

fn quat_matrix([w, x, y, z]: [f64; 4]) -> [[f64; 3]; 3] {
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - w * z),
            2.0 * (x * z + w * y),
        ],
        [
            2.0 * (x * y + w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - w * x),
        ],
        [
            2.0 * (x * z - w * y),
            2.0 * (y * z + w * x),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

/// The angle between two rotations, in degrees.
fn angle_deg(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> f64 {
    let d = mat_mul(transpose(a), b);
    (((d[0][0] + d[1][1] + d[2][2] - 1.0) / 2.0).clamp(-1.0, 1.0))
        .acos()
        .to_degrees()
}

/// Camera optical (x right, y down, z forward) in robot FLU (x forward, y left, z up): HeliOS's default mount.
const FLU_FROM_OPTICAL: [[f64; 3]; 3] = [[0.0, 0.0, 1.0], [-1.0, 0.0, 0.0], [0.0, -1.0, 0.0]];

/// Eidos's tag frame (`square_object_corners`: x right and y down the marker as a camera facing it sees it, z
/// into it) in WPILib's tag frame (x out of the face, y to the left of a viewer behind the tag, z up).
const WPI_TAG_FROM_EIDOS_TAG: [[f64; 3]; 3] = [[0.0, 0.0, -1.0], [1.0, 0.0, 0.0], [0.0, -1.0, 0.0]];

/// The truth scene: tags 9 and 10 of the 2026 field (both facing +x), and the camera's field pose (FLU).
const TRUTH_TAGS: [(u32, u64, [f64; 3]); 2] = [
    (9, TAG36H11_9, [12.519177, 3.679038, 1.12395]),
    (10, TAG36H11_10, [12.519177, 4.034638, 1.12395]),
];
const TRUTH_CAMERA: [f64; 3] = [14.10, 3.95, 0.92];
/// Roll, pitch, yaw of the camera (degrees): facing the tags (yaw near 180), tilted up 6, rolled 4.
const TRUTH_CAMERA_RPY: [f64; 3] = [4.0, -6.0, 172.0];
const TAG_SIDE_M: f64 = 0.1651;
/// The focal length the tag graph assumes for an uncalibrated `isp1` stream (pipeline_bridge's
/// `default_camera_lit`: 580 px, the principal point at the centre), so the truth scene needs no calibration.
const TRUTH_FOCAL: f64 = 580.0;

/// The view of the truth scene, grey, ray-cast: each pixel's ray (2 x 2 samples) meets the tags' plane, and the
/// tag image's cell there gives its shade. `turned` draws each tag turned 180 degrees about its normal, the fault
/// the test must catch.
fn tag_view(turned: bool) -> Vec<u8> {
    let (w, h) = CAMERA;
    let (cx, cy) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
    let [r, p, y] = TRUTH_CAMERA_RPY.map(f64::to_radians);
    let field_from_optical = mat_mul(rpy(r, p, y), FLU_FROM_OPTICAL);
    let images: Vec<_> = TRUTH_TAGS.iter().map(|t| tag36h11_image(t.1)).collect();
    let cell = TAG_SIDE_M / 8.0;
    let shade = |u: f64, v: f64| -> f64 {
        let ray = mul(
            field_from_optical,
            [(u - cx) / TRUTH_FOCAL, (v - cy) / TRUTH_FOCAL, 1.0],
        );
        // Every tag faces +x: the plane x = tag x.
        for (i, (_, _, at)) in TRUTH_TAGS.iter().enumerate() {
            let t = (at[0] - TRUTH_CAMERA[0]) / ray[0];
            if t <= 0.0 {
                continue;
            }
            let ly = TRUTH_CAMERA[1] + t * ray[1] - at[1];
            let lz = TRUTH_CAMERA[2] + t * ray[2] - at[2];
            // Seen from the front (looking along -x), the image's left is the tag's -y, its top +z.
            let (mut col, mut row) = (ly / cell + 5.0, 5.0 - lz / cell);
            if !(0.0..10.0).contains(&col) || !(0.0..10.0).contains(&row) {
                continue;
            }
            if turned {
                (col, row) = (10.0 - col, 10.0 - row);
            }
            let white = images[i][(row.floor() as usize).min(9)][(col.floor() as usize).min(9)];
            return if white { 230.0 } else { 25.0 };
        }
        120.0
    };
    let mut pixels = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = (f64::from(x), f64::from(y));
            // Pixel centres at whole coordinates, as the detector and the pinhole model take them.
            let sum: f64 = [(-0.25, -0.25), (0.25, -0.25), (-0.25, 0.25), (0.25, 0.25)]
                .iter()
                .map(|(du, dv)| shade(u + du, v + dv))
                .sum();
            pixels.push((sum / 4.0).round() as u8);
        }
    }
    pixels
}

/// What the tag graph published of the truth scene, against the truth: the largest position error (m) and
/// rotation error (degrees) of the per-tag poses and of `robot_pose`.
fn tag_truth_errors(result: &Value) -> (f64, f64, f64, f64) {
    let [r, p, y] = TRUTH_CAMERA_RPY.map(f64::to_radians);
    let field_from_flu = rpy(r, p, y);
    let field_from_optical = mat_mul(field_from_flu, FLU_FROM_OPTICAL);
    let optical_from_field = transpose(field_from_optical);
    let f64s = |v: &Value| -> Vec<f64> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_f64().unwrap())
            .collect()
    };
    let (mut tag_m, mut tag_deg) = (0.0_f64, 0.0_f64);
    let poses = result["poses"].as_array().unwrap();
    assert_eq!(poses.len(), 2, "both tags have a pose: {result}");
    for pose in poses {
        let id = pose["id"].as_u64().unwrap() as u32;
        let (_, _, at) = TRUTH_TAGS.iter().find(|t| t.0 == id).unwrap();
        let rel = [0, 1, 2].map(|k| at[k] - TRUTH_CAMERA[k]);
        let want_t = mul(optical_from_field, rel);
        let got_t = f64s(&pose["translation"]);
        let err = (0..3)
            .map(|k| (got_t[k] - want_t[k]).powi(2))
            .sum::<f64>()
            .sqrt();
        tag_m = tag_m.max(err);
        // camera_from_tag (Eidos's tag frame) taken to the field must be the tag's own field rotation (yaw 0).
        let q = f64s(&pose["quat"]);
        let optical_from_eidos_tag = quat_matrix([q[0], q[1], q[2], q[3]]);
        let field_from_wpi_tag = mat_mul(
            mat_mul(field_from_optical, optical_from_eidos_tag),
            transpose(WPI_TAG_FROM_EIDOS_TAG),
        );
        tag_deg = tag_deg.max(angle_deg(field_from_wpi_tag, rpy(0.0, 0.0, 0.0)));
    }
    let robot = &result["robot_pose"];
    if robot["valid"] != true {
        return (tag_m, tag_deg, f64::INFINITY, f64::INFINITY);
    }
    let got_t = f64s(&robot["translation"]);
    let robot_m = (0..3)
        .map(|k| (got_t[k] - TRUTH_CAMERA[k]).powi(2))
        .sum::<f64>()
        .sqrt();
    let q = f64s(&robot["quat"]);
    let robot_deg = angle_deg(quat_matrix([q[0], q[1], q[2], q[3]]), field_from_flu);
    (tag_m, tag_deg, robot_m, robot_deg)
}

/// The tag graph against truth: tags 9 and 10 of the 2026 field, drawn as the AprilTag library draws them
/// (`apriltag_to_image`) and placed as WPILib places a tag, seen from a known field pose by a known pinhole, run
/// through `board.pipeline.activate` as a board runs it, with the board's own field layout and default mount.
/// Each per-tag pose (`poses`, camera from tag in the AprilTag library's tag frame: x right, y down, z into the
/// tag, as printed and seen from the front) and the field pose (`robot_pose`) must be within 2 cm and 1 degree
/// of truth; the same tags drawn turned 180 degrees about their normal must not be. Needs Eidos's plugin
/// (`HELIOS_EIDOS_PLUGIN`).
#[test]
fn tag_poses_match_truth() {
    let dir = scratch("tag-truth");
    let (_daedalus, _listener, sock, has_eidos) = daedalus_host(&dir);
    if !has_eidos {
        eprintln!("tag_poses_match_truth: no Eidos plugin (HELIOS_EIDOS_PLUGIN): not run");
        return;
    }
    let board = TestBoard::start_with(
        "helios-tag-truth",
        Options {
            heartbeat_ms: Some(60_000),
            ..Options::default()
        },
    );
    let lemnos = board.connect("lemnos-orion").unwrap();
    let fields = [Field {
        name: "value",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    }];
    let mut serial = lemnos
        .declare(&TopicDecl {
            name: "hello.serial",
            fields: &fields,
            history: 1,
            expiry_ms: 0,
            max_payload: 1024,
            on_subscribe: OnSubscribe::Latest,
        })
        .unwrap();
    serial
        .publish(FieldId(0), SampleTime::from_nanos(1), b"7a6d0001")
        .unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let styx_dir = dir.join("styx");
    std::fs::create_dir_all(&styx_dir).unwrap();
    let showing = Arc::new(AtomicUsize::new(0));
    let camera_socket = styx_dir.join("cam0.isp1.sock");
    let camera_thread = camera_of(
        camera_socket.clone(),
        vec![tag_view(false), tag_view(true)],
        Arc::clone(&showing),
        Arc::clone(&shutdown),
    );
    // A second camera at the same place on the robot, which sees the same.
    let (second_socket, second_showing) = (
        styx_dir.join("cam1.isp1.sock"),
        Arc::new(AtomicUsize::new(0)),
    );
    let second_thread = camera_of(
        second_socket.clone(),
        vec![tag_view(false)],
        Arc::clone(&second_showing),
        Arc::clone(&shutdown),
    );
    let bridge = Bridge::start_at(
        Places {
            orion: board.address(),
            daedalus_sock: sock,
            styx_dir,
            settings: dir.join("settings.json"),
            calibrations: dir.join("calibrations"),
            peers: Vec::new(),
        },
        "0.0.0-test",
        Arc::clone(&shutdown),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while crate::orion_api::Served::board_id(bridge.as_ref()).is_none() {
        assert!(
            Instant::now() < deadline,
            "the bridge never named the board"
        );
        thread::sleep(Duration::from_millis(50));
    }
    answer(
        &bridge,
        "board.pipeline.activate",
        json!({ "socket": camera_socket.to_string_lossy() }),
    );
    answer(
        &bridge,
        "board.pipeline.activate",
        json!({ "name": "localization-live", "socket": camera_socket.to_string_lossy(), "additive": true }),
    );
    // The newest result with both tags posed and a field pose, taken after `since`.
    let posed = |since: Instant, field: bool| -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let got = answer(&bridge, "board.pipeline.detections", json!({}));
            if Instant::now() > since + Duration::from_secs(2)
                && got["poses"].as_array().is_some_and(|p| p.len() == 2)
                && (!field || got["robot_pose"]["valid"] == true)
            {
                return got;
            }
            assert!(
                Instant::now() < deadline,
                "no result with both tags posed{}: {got}",
                if field { " and a field pose" } else { "" }
            );
            thread::sleep(Duration::from_millis(100));
        }
    };
    let upright_result = posed(Instant::now(), true);
    showing.store(1, Ordering::Relaxed);
    let turned_result = posed(Instant::now(), false);
    let upright = tag_truth_errors(&upright_result);
    let turned = tag_truth_errors(&turned_result);
    // HELIOS_TAG_TRUTH_DUMP=<dir>: the scene for a reproduction elsewhere: both frames as raw GREY8 (640x400, stride
    // 640), the graph document the board deploys for it, each frame's whole result, and the truth.
    if let Some(out) = std::env::var_os("HELIOS_TAG_TRUTH_DUMP").map(PathBuf::from) {
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("upright.gray"), tag_view(false)).unwrap();
        std::fs::write(out.join("turned.gray"), tag_view(true)).unwrap();
        let socket = camera_socket.to_string_lossy().into_owned();
        let graph = crate::pipeline_bridge::build_apriltag_graph_json(
            &socket,
            "apriltag_36h11",
            true,
            1,
            TAG_SIDE_M,
            crate::pipeline_bridge::default_camera_lit(&socket),
            None,
        )
        .unwrap();
        std::fs::write(out.join("graph.json"), graph).unwrap();
        for (name, result) in [("upright", &upright_result), ("turned", &turned_result)] {
            std::fs::write(
                out.join(format!("{name}.result.json")),
                serde_json::to_vec_pretty(result).unwrap(),
            )
            .unwrap();
        }
        let truth = json!({
            "frame": "WPILib field (blue origin), metres; rotations as roll, pitch, yaw in degrees, R = Rz(yaw) Ry(pitch) Rx(roll)",
            "camera_position": TRUTH_CAMERA,
            "camera_rpy_deg": TRUTH_CAMERA_RPY,
            "rig": "the robot (FLU) is the camera's position with the camera's rpy; rig_from_camera is FLU from optical, no translation",
            "intrinsics": {"fx": TRUTH_FOCAL, "fy": TRUTH_FOCAL, "cx": 320.0, "cy": 200.0, "distortion": "none", "pixel_centres": "whole coordinates"},
            "tags": TRUTH_TAGS.iter().map(|(id, code, at)| json!({"id": id, "family": "tag36h11", "code": format!("{code:#x}"), "position": at, "rpy_deg": [0.0, 0.0, 0.0], "side_m": TAG_SIDE_M})).collect::<Vec<_>>(),
            "render": "each tag is the AprilTag library's apriltag_to_image bitmap (10x10, rows top-down), upright and unmirrored seen from the front; turned.gray draws it turned 180 degrees about its normal",
            "errors": {"upright": [upright.0, upright.1, upright.2, upright.3], "turned": [turned.0, turned.1, turned.2, turned.3], "order": "per-tag m, per-tag deg, field m, field deg"},
        });
        std::fs::write(
            out.join("truth.json"),
            serde_json::to_vec_pretty(&truth).unwrap(),
        )
        .unwrap();
    }
    showing.store(0, Ordering::Relaxed);
    let edited = an_edited_graph_runs_as_the_board_reports_it(&bridge, &camera_socket, &posed);
    let together = two_cameras_place_the_robot(
        &bridge,
        [&camera_socket, &second_socket],
        [&showing, &second_showing],
    );
    answer(&bridge, "board.pipeline.stop", json!({}));
    shutdown.store(true, Ordering::Relaxed);
    camera_thread.join().unwrap();
    second_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    for (what, (m, deg)) in &together {
        eprintln!("one pose of two cameras, {what}: {m:.4} m {deg:.3} deg");
        assert!(*m <= 0.02 && *deg <= 1.0, "{what}: {m:.4} m {deg:.3} deg");
    }
    eprintln!(
        "tag truth, upright: per-tag {:.4} m {:.3} deg, field {:.4} m {:.3} deg; turned: per-tag {:.4} m {:.3} deg, field {:.4} m {:.3} deg",
        upright.0, upright.1, upright.2, upright.3, turned.0, turned.1, turned.2, turned.3
    );
    let within = |e: (f64, f64, f64, f64)| e.0 <= 0.02 && e.1 <= 1.0 && e.2 <= 0.02 && e.3 <= 1.0;
    assert!(
        within(edited),
        "with a filter before the detector, the tags are not posed as without it (per-tag {:.4} m {:.3} deg, field {:.4} m {:.3} deg)",
        edited.0,
        edited.1,
        edited.2,
        edited.3
    );
    assert!(
        within(upright),
        "the tags as printed are not posed as WPILib places them (per-tag {:.4} m {:.3} deg, field {:.4} m {:.3} deg)",
        upright.0,
        upright.1,
        upright.2,
        upright.3
    );
    assert!(
        !within(turned),
        "tags drawn turned 180 degrees are posed as truth: the test cannot see a turned tag frame"
    );
}

/// The drive set's frames (drive2: simulated drives of the user's robot with truth), played in lockstep on one
/// camera stand-in per camera, through `board.pipeline.activate` as a board runs it: each camera with the drive's
/// fisheye lens (`calibration.put`) and its own mount (`camera.mount.set`, rotation included: the corner cameras sit
/// upside down). Each result's robot pose, the fused one and each camera's own, is scored against the drive's truth
/// at its frame. `HELIOS_DRIVE2_PREP`: a folder `prep.py` made (`/mnt/nvme-wd/t/helios/drive2/prep.py`);
/// `HELIOS_DRIVE2_STEP_MS`: the time between frames (default 120); `HELIOS_DRIVE2_OUT`: where the scores go as JSON.
/// Needs Eidos's plugin. A figure, not a gate: it asserts only that results came.
#[test]
#[ignore = "plays the drive set: run on demand with HELIOS_DRIVE2_PREP"]
fn drive2_cameras_place_the_robot() {
    let Some(prep) = std::env::var_os("HELIOS_DRIVE2_PREP").map(PathBuf::from) else {
        eprintln!("drive2_cameras_place_the_robot: no HELIOS_DRIVE2_PREP: not run");
        return;
    };
    let step = Duration::from_millis(
        std::env::var("HELIOS_DRIVE2_STEP_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120),
    );
    let drive: Value =
        serde_json::from_slice(&std::fs::read(prep.join("drive.json")).unwrap()).unwrap();
    let frames = drive["frames"].as_u64().unwrap() as usize;
    let (w, h) = (
        drive["width"].as_u64().unwrap() as u32,
        drive["height"].as_u64().unwrap() as u32,
    );
    let cameras = drive["cameras"].as_array().unwrap().clone();
    let names: Vec<String> = cameras
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_owned())
        .collect();

    let dir = scratch("drive2");
    let (_daedalus, _listener, sock, has_eidos) = daedalus_host(&dir);
    assert!(has_eidos, "no Eidos plugin (HELIOS_EIDOS_PLUGIN)");
    let board = TestBoard::start_with(
        "helios-drive2",
        Options {
            heartbeat_ms: Some(60_000),
            ..Options::default()
        },
    );
    let lemnos = board.connect("lemnos-orion").unwrap();
    let fields = [Field {
        name: "value",
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    }];
    let mut serial = lemnos
        .declare(&TopicDecl {
            name: "hello.serial",
            fields: &fields,
            history: 1,
            expiry_ms: 0,
            max_payload: 1024,
            on_subscribe: OnSubscribe::Latest,
        })
        .unwrap();
    serial
        .publish(FieldId(0), SampleTime::from_nanos(1), b"d21e0001")
        .unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let styx_dir = dir.join("styx");
    std::fs::create_dir_all(&styx_dir).unwrap();
    let sockets: Vec<PathBuf> = (0..cameras.len())
        .map(|i| styx_dir.join(format!("cam{i}.isp1.sock")))
        .collect();

    // One player for every camera: frame k of each is published together, stamped at the drive's true time.
    const PERIOD_NS: u64 = 16_666_667;
    let next = Arc::new(AtomicUsize::new(0));
    let player = {
        let (sockets, files, stop, next) = (
            sockets.clone(),
            cameras
                .iter()
                .map(|c| prep.join(c["file"].as_str().unwrap()))
                .collect::<Vec<_>>(),
            Arc::clone(&shutdown),
            Arc::clone(&next),
        );
        thread::spawn(move || {
            use std::io::{Read, Seek, SeekFrom};
            let size = (w * h) as usize;
            let mut sides: Vec<_> = sockets
                .iter()
                .zip(&files)
                .map(|(socket, file)| {
                    let listener = UnixListener::bind(socket).unwrap();
                    listener.set_nonblocking(true).unwrap();
                    let producer = Producer::new(ProducerConfig {
                        payload: size,
                        buffers: 8,
                        history: 16,
                    })
                    .unwrap();
                    (listener, producer, std::fs::File::open(file).unwrap())
                })
                .collect();
            let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(w, h).unwrap());
            let mut pixels = vec![0_u8; size];
            while !stop.load(Ordering::Relaxed) {
                let k = next.load(Ordering::Relaxed);
                for (listener, producer, file) in &mut sides {
                    while let Ok((stream, _)) = listener.accept() {
                        let _ = producer.accept(
                            stream,
                            Limits {
                                max_held: 4,
                                max_hold: None,
                            },
                        );
                    }
                    if k >= frames {
                        continue;
                    }
                    file.seek(SeekFrom::Start((k * size) as u64)).unwrap();
                    file.read_exact(&mut pixels).unwrap();
                    let layouts = packed_layouts(FourCc::GREY, w, h, None, None).unwrap();
                    let entry =
                        FrameEntry::new(k as u64 + 1, k as u64 * PERIOD_NS, format, layouts);
                    if let Ok(mut lease) = producer.begin(entry) {
                        lease.write().unwrap().bytes().copy_from_slice(&pixels);
                        let _ = producer.publish(lease);
                    }
                }
                thread::sleep(step);
            }
        })
    };

    let bridge = Bridge::start_at(
        Places {
            orion: board.address(),
            daedalus_sock: sock,
            styx_dir,
            settings: dir.join("settings.json"),
            calibrations: dir.join("calibrations"),
            peers: Vec::new(),
        },
        "0.0.0-test",
        Arc::clone(&shutdown),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while crate::orion_api::Served::board_id(bridge.as_ref()).is_none() {
        assert!(
            Instant::now() < deadline,
            "the bridge never named the board"
        );
        thread::sleep(Duration::from_millis(50));
    }
    for (i, camera) in cameras.iter().enumerate() {
        let stream = format!("cam{i}.isp1");
        answer(
            &bridge,
            "calibration.put",
            json!({ "camera": stream, "width": w, "height": h, "calibration": drive["lens"] }),
        );
        let (t, q) = (&camera["translation"], &camera["quaternion_wxyz"]);
        answer(
            &bridge,
            "camera.mount.set",
            json!({ "camera": stream, "transform": {
                "translation": { "x": t[0], "y": t[1], "z": t[2] },
                "rotation": { "w": q[0], "x": q[1], "y": q[2], "z": q[3] },
            } }),
        );
    }
    let paths: Vec<String> = sockets
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let activate = if paths.len() == 1 {
        json!({ "socket": paths[0] })
    } else {
        json!({ "name": "drive2", "cameras": paths })
    };
    // Frame 0 is held until the graph runs, then the drive plays.
    answer(&bridge, "board.pipeline.activate", activate);
    let deadline = Instant::now() + Duration::from_secs(60);
    while answer(&bridge, "board.pipeline.detections", json!({}))["timestamp_ns"].is_null() {
        assert!(
            Instant::now() < deadline,
            "no result from the drive's first frame"
        );
        thread::sleep(Duration::from_millis(100));
    }
    let started = Instant::now();
    let mut results: BTreeMap<u64, Value> = BTreeMap::new();
    while next.load(Ordering::Relaxed) < frames {
        let k = ((started.elapsed().as_nanos() / step.as_nanos()) as usize).min(frames);
        next.store(k, Ordering::Relaxed);
        let got = answer(&bridge, "board.pipeline.detections", json!({}));
        if let Some(ns) = got["timestamp_ns"].as_u64() {
            results.entry(ns).or_insert(got);
        }
        thread::sleep(Duration::from_millis(10));
    }
    thread::sleep(step * 3);
    let got = answer(&bridge, "board.pipeline.detections", json!({}));
    if let Some(ns) = got["timestamp_ns"].as_u64() {
        results.entry(ns).or_insert(got);
    }
    answer(&bridge, "board.pipeline.stop", json!({}));
    shutdown.store(true, Ordering::Relaxed);
    player.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    // Scores: position (m, in the floor plane) and heading (deg) against the truth at each result's frame.
    let truth = drive["truth"].as_array().unwrap();
    let error = |pose: &Value, k: usize| -> Option<(f64, f64)> {
        if pose["valid"] != true {
            return None;
        }
        let t = pose["translation"].as_array()?;
        let q = pose["quat"].as_array()?;
        let [qw, qx, qy, qz] = [0, 1, 2, 3].map(|i| q[i].as_f64().unwrap_or(0.0));
        let yaw = (2.0 * (qw * qz + qx * qy)).atan2(1.0 - 2.0 * (qy * qy + qz * qz));
        let want = &truth[k];
        let m = (t[0].as_f64()? - want["x"].as_f64()?).hypot(t[1].as_f64()? - want["y"].as_f64()?);
        let d = (yaw - want["yaw"].as_f64()?)
            .sin()
            .atan2((yaw - want["yaw"].as_f64()?).cos());
        Some((m, d.to_degrees().abs()))
    };
    let mut scored: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
    for (ns, result) in &results {
        let k = ((*ns + PERIOD_NS / 2) / PERIOD_NS) as usize;
        if k >= truth.len() {
            continue;
        }
        scored.entry("fused".into()).or_default();
        if let Some(e) = error(&result["robot_pose"], k) {
            scored.get_mut("fused").unwrap().push(e);
        }
        for (i, camera) in result["cameras"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let entry = scored.entry(names[i].clone()).or_default();
            if let Some(e) = error(&camera["robot_pose"], k) {
                entry.push(e);
            }
        }
    }
    let stats = |v: &[f64]| -> Value {
        let mut v = v.to_vec();
        v.sort_by(f64::total_cmp);
        let at = |p: f64| {
            v.get(((v.len() as f64 - 1.0) * p).round() as usize)
                .copied()
        };
        json!({ "median": at(0.5), "p95": at(0.95), "max": v.last() })
    };
    let report: Value = scored
        .iter()
        .map(|(name, errs)| {
            let m: Vec<f64> = errs.iter().map(|e| e.0).collect();
            let d: Vec<f64> = errs.iter().map(|e| e.1).collect();
            (
                name.clone(),
                json!({ "posed": errs.len(), "of": results.len(), "m": stats(&m), "deg": stats(&d) }),
            )
        })
        .collect::<serde_json::Map<_, _>>()
        .into();
    let report = json!({ "frames": frames, "results": results.len(), "cameras": names, "step_ms": step.as_millis() as u64, "scores": report });
    eprintln!("drive2: {}", serde_json::to_string_pretty(&report).unwrap());
    if let Some(out) = std::env::var_os("HELIOS_DRIVE2_OUT").map(PathBuf::from) {
        std::fs::write(&out, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        // Every result as it came, one per line, for a breakdown by frame (`HELIOS_DRIVE2_OUT` with `.results.jsonl`).
        let lines: String = results
            .values()
            .map(|result| format!("{result}\n"))
            .collect();
        std::fs::write(out.with_extension("results.jsonl"), lines).unwrap();
    }
    assert!(results.len() > frames / 4, "few results: {}", results.len());
}

/// What Atlas's Graph view sends when a user adds a node to a running pipeline: the board's own tag graph with a
/// filter (`eidos:filter.contrast_stretch`, linear, so the tag corners stay where they are) between the camera and
/// the detector, as a graph document through `board.pipeline.deploy`. It must run, and `run.plan_explain` must show
/// the filter with nothing converted or moved between memory spaces on any edge. Gives the truth errors of its
/// result, and prints the filter's time per frame from the run's heatmap (a figure of the machine the test runs on).
/// A filter that remaps levels unevenly moves the corners: `eidos:filter.equalize_histogram` here gave 1.1 degrees
/// per tag and 1.8 cm on the field.
fn an_edited_graph_runs_as_the_board_reports_it(
    bridge: &Bridge,
    socket: &Path,
    posed: &dyn Fn(Instant, bool) -> Value,
) -> (f64, f64, f64, f64) {
    const FILTER: &str = "eidos:filter.contrast_stretch";
    const LABEL: &str = "Contrast Stretch";
    const NAME: &str = "apriltag-live (edited)";
    let socket = socket.to_string_lossy().into_owned();
    let text = crate::pipeline_bridge::build_apriltag_graph_json(
        &socket,
        "apriltag_36h11",
        true,
        1,
        TAG_SIDE_M,
        crate::pipeline_bridge::default_camera_lit(&socket),
        None,
    )
    .unwrap();
    let mut doc: Value = serde_json::from_str(&text).unwrap();
    let graph = &mut doc["graph"];
    let nodes = graph["nodes"].as_array_mut().unwrap();
    let source = nodes.iter().position(|n| n["id"] == "styx.source").unwrap();
    nodes.push(json!({ "id": FILTER, "label": LABEL, "consts": {
        "low": { "type": "int", "value": 32 },
        "high": { "type": "int", "value": 223 },
    } }));
    let filter = nodes.len() - 1;
    let edges = graph["edges"].as_array_mut().unwrap();
    let mut policy = json!("latest_only");
    for edge in edges.iter_mut() {
        if edge["from"]["node"] == source && edge["from"]["port"] == "frame" {
            policy = edge["policy"].clone();
            edge["from"]["node"] = json!(filter);
        }
    }
    edges.push(json!({
        "from": { "node": source, "port": "frame" },
        "to": { "node": filter, "port": "frame" },
        "policy": policy,
    }));
    // Sent as an editor sends it: no `requires`, the editor's own `metadata`.
    doc.as_object_mut().unwrap().remove("requires");
    doc["metadata"] = json!({ "editor": { "edited": true } });
    let since = Instant::now();
    let deployed = answer(
        bridge,
        "board.pipeline.deploy",
        json!({ "graph_json": doc.to_string(), "name": NAME }),
    );
    assert_eq!(deployed["ok"], true, "{deployed}");
    answer(
        bridge,
        "board.pipeline.activate",
        json!({ "name": "localization-live", "socket": socket, "additive": true }),
    );
    let result = posed(since, true);
    // The board keeps it with what it needs filled in, the editor's metadata as sent; listed with its node count.
    let kept = answer(bridge, "board.pipeline.graph", json!({ "name": NAME }));
    assert_eq!(kept["preset"], Value::Null, "{kept}");
    let has_eidos = |document: &Value| {
        document["requires"]
            .as_array()
            .is_some_and(|r| r.iter().any(|q| q["id"] == "eidos"))
    };
    assert!(has_eidos(&kept["document"]), "{kept}");
    assert_eq!(kept["document"]["metadata"], doc["metadata"], "{kept}");
    // HELIOS_TAG_TRUTH_DUMP=<dir>: the document as sent and as the board keeps it.
    if let Some(out) = std::env::var_os("HELIOS_TAG_TRUTH_DUMP").map(PathBuf::from) {
        std::fs::create_dir_all(&out).unwrap();
        for (file, document) in [
            ("edited.sent.json", &doc),
            ("edited.kept.json", &kept["document"]),
        ] {
            std::fs::write(out.join(file), serde_json::to_vec_pretty(document).unwrap()).unwrap();
        }
    }
    let listed = answer(bridge, "board.pipeline.list", json!({}));
    let entry = listed["pipelines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == NAME)
        .unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(
        entry["nodes"],
        doc["graph"]["nodes"].as_array().unwrap().len(),
        "{entry}"
    );
    // A preset read back is the document it runs as, with what it needs.
    let preset = answer(
        bridge,
        "board.pipeline.graph",
        json!({ "name": "apriltag-live" }),
    );
    assert_eq!(preset["preset"], "apriltag-live", "{preset}");
    assert_eq!(preset["document"]["format"], "daedalus.graph", "{preset}");
    assert!(has_eidos(&preset["document"]), "{preset}");
    // The same document needing a plugin the board has not is refused with the reason, and the run and the stored
    // graph stay as they were.
    let mut unmet = doc.clone();
    unmet["requires"] = json!([{ "id": "eidos" }, { "id": "helios-test-absent" }]);
    let refused = answer(
        bridge,
        "board.pipeline.deploy",
        json!({ "graph_json": unmet.to_string(), "name": NAME }),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["stored"], false, "{refused}");
    assert_eq!(
        refused["diagnostics"][0]["code"], "requires_unmet",
        "{refused}"
    );
    let why = refused["reason"].as_str().unwrap();
    assert!(
        why.contains("helios-test-absent") && why.contains("was not stored: it requires"),
        "{why}"
    );
    eprintln!("deploy, requires not met: {why}");
    let still = answer(bridge, "board.pipeline.heatmap", json!({ "name": NAME }));
    assert_eq!(still["run_id"], deployed["run_id"], "{still}");
    // Frames enough for the timing.
    thread::sleep(Duration::from_secs(3));
    let heat = answer(bridge, "board.pipeline.heatmap", json!({ "name": NAME }));
    assert_eq!(heat["graph"], NAME, "{heat}");
    let explain = &heat["run"]["plan_explain"];
    let at = explain["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == FILTER)
        .unwrap_or_else(|| panic!("the run's plan has no {FILTER}: {explain}"))["node"]
        .clone();
    let edges = explain["edges"].as_array().unwrap();
    assert!(
        edges.iter().filter(|e| e["to_node"] == at).count() == 1
            && edges.iter().filter(|e| e["from_node"] == at).count() >= 1,
        "{explain}"
    );
    for edge in edges {
        assert!(
            edge["conversion"] == json!([]) && edge["transfer"] == json!([]),
            "the edited graph's plan converts or moves a value: {edge}"
        );
    }
    let row = heat["heatmap"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["node_id"] == LABEL)
        .unwrap_or_else(|| panic!("no heatmap row for {LABEL}: {heat}"));
    // A constant the filter's plugin refuses names that node and that constant, nothing else of the graph.
    let mut bad = doc.clone();
    bad["requires"] = json!([]);
    bad["graph"]["nodes"][filter] = json!({ "id": "eidos:filter.unsharp_mask", "consts": {
        "radius": { "type": "int", "value": 2 },
        "amount": { "type": "float", "value": 0.6 },
        "border": { "type": "str", "value": "no-such-border" },
    } });
    let refused = answer(
        bridge,
        "board.pipeline.deploy",
        json!({ "graph_json": bad.to_string(), "name": "apriltag-live (bad constant)" }),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    let why = refused["reason"].as_str().unwrap();
    assert!(
        why.contains("eidos:filter.unsharp_mask")
            && why.contains("border")
            && why.contains("no-such-border")
            && !why.contains("apriltag_pose")
            && !why.contains("multi_tag_pose"),
        "{why}"
    );
    eprintln!("a bad constant, as deploy gives it: {why}");
    let errors = tag_truth_errors(&result);
    eprintln!(
        "edited graph ({FILTER}), 640x400 GREY on this machine: {:.0} us a frame on average, p50 {:.0} us, p90 {:.0} us, over {} frames; per-tag {:.4} m {:.3} deg, field {:.4} m {:.3} deg",
        row["avg_us"].as_f64().unwrap(),
        row["p50_us"].as_f64().unwrap(),
        row["p90_us"].as_f64().unwrap(),
        row["calls"],
        errors.0,
        errors.1,
        errors.2,
        errors.3
    );
    errors
}

/// The pipeline that makes one pose of two cameras, at `sockets`, over the truth scene: refused until both have a
/// mount; then with both seeing, with one covered, and with the other. Answers how far each pose was from truth (m,
/// degrees).
fn two_cameras_place_the_robot(
    bridge: &Bridge,
    sockets: [&Path; 2],
    showing: [&AtomicUsize; 2],
) -> Vec<(&'static str, (f64, f64))> {
    let started_ns = crate::monotonic_ns();
    let both = json!({
        "name": "both",
        "cameras": sockets.map(|s| s.to_string_lossy().into_owned()),
    });
    let streams = ["cam0.isp1", "cam1.isp1"];
    for stream in streams {
        let why = bridge
            .call("board.pipeline.activate", both.clone())
            .expect_err("a camera has no mount yet");
        assert!(
            why.contains(stream) && why.contains("camera.mount.set"),
            "{why}"
        );
        answer(
            bridge,
            "camera.mount.set",
            json!({ "camera": stream, "transform": {
                "translation": { "x": 0.0, "y": 0.0, "z": 0.0 },
                "rotation": { "w": 0.5, "x": -0.5, "y": 0.5, "z": -0.5 },
            } }),
        );
    }
    let started = answer(bridge, "board.pipeline.activate", both);
    assert_eq!(
        started["cameras"].as_array().map(Vec::len),
        Some(2),
        "{started}"
    );
    let mut errors = Vec::new();
    for (what, used) in [
        ("both see", [true, true]),
        ("the first covered", [false, true]),
        ("the second covered", [true, false]),
    ] {
        for (seen, sees) in showing.iter().zip(used) {
            // A view the camera has not is a blank one.
            seen.store(if sees { 0 } else { 99 }, Ordering::Relaxed);
        }
        let (since, deadline) = (Instant::now(), Instant::now() + Duration::from_secs(30));
        loop {
            let got = answer(bridge, "board.pipeline.detections", json!({}));
            let cameras = got["cameras"].as_array().cloned().unwrap_or_default();
            let as_wanted = cameras.len() == 2
                && cameras
                    .iter()
                    .zip(used)
                    .all(|(camera, used)| camera["used"] == used);
            if as_wanted && since.elapsed() > Duration::from_secs(1) {
                for (camera, stream) in cameras.iter().zip(streams) {
                    assert_eq!(camera["camera"], stream);
                    let stamp = camera["timestamp_ns"].as_u64().unwrap();
                    assert!(
                        (started_ns..=crate::monotonic_ns()).contains(&stamp),
                        "{what}: {stream} capture time {stamp} outside this run (start {started_ns})"
                    );
                    let tags = camera["detections"].as_array().unwrap().len();
                    assert_eq!(tags, if camera["used"] == true { 2 } else { 0 }, "{what}");
                }
                let mut as_one = got.clone();
                // The per-tag truth check is the one-camera test's; here only the robot's place is.
                as_one["poses"] = cameras[usize::from(!used[0])]["poses"].clone();
                let (_, _, m, deg) = tag_truth_errors(&as_one);
                errors.push((what, (m, deg)));
                break;
            }
            assert!(Instant::now() < deadline, "{what}: {got}");
            thread::sleep(Duration::from_millis(50));
        }
    }
    errors
}

/// HeliOS's field-layout conversion (`wpilib_tag_to_eidos_quat`) puts Eidos's tag corners where the reference
/// rendering prints them, for any tag pose: corner 0 at the printed top-left, then top-right, bottom-right,
/// bottom-left (Eidos docs/pose.md, "Tag (object) frame and corner order"). The rendering is `tag_view`'s, the
/// AprilTag library's `apriltag_to_image` placed as WPILib places a tag: seen from the front, the image's left is
/// the tag's -y and its top +z, so its corners are (0, -h, +h), (0, +h, +h), (0, +h, -h), (0, -h, -h) in the tag's
/// WPILib frame. Reference tag images come from the AprilTag library or apriltag-imgs, never from `cv2.aruco`: OpenCV's
/// `DICT_APRILTAG_36h11` images are the official tags turned 180 degrees.
#[test]
fn the_layout_conversion_puts_eidos_corners_where_the_tag_is_printed() {
    let h = TAG_SIDE_M / 2.0;
    let eidos = [[-h, -h, 0.0], [h, -h, 0.0], [h, h, 0.0], [-h, h, 0.0]];
    let printed = [[0.0, -h, h], [0.0, h, h], [0.0, h, -h], [0.0, -h, -h]];
    let poses = [
        [0.0, 0.0, 0.0],
        [0.0, 0.0, 180.0],
        [0.0, 0.0, 90.0],
        [0.0, 0.0, -60.0],
        [0.0, 30.0, 0.0],
        [10.0, -20.0, 135.0],
    ];
    for [roll, pitch, yaw] in poses {
        let field_from_eidos = quat_matrix(crate::pipeline_bridge::wpilib_tag_to_eidos_quat(
            roll, pitch, yaw,
        ));
        let field_from_wpi = rpy(roll.to_radians(), pitch.to_radians(), yaw.to_radians());
        for (i, (e, p)) in eidos.iter().zip(printed).enumerate() {
            let got = mul(field_from_eidos, *e);
            let want = mul(field_from_wpi, p);
            let off = (0..3).map(|k| (got[k] - want[k]).abs()).fold(0.0, f64::max);
            assert!(
                off < 1e-9,
                "tag at roll {roll} pitch {pitch} yaw {yaw}: Eidos corner {i} is {got:?}, printed at {want:?}"
            );
        }
    }
    // The printed image is the reference's: row 0 at the top, column 0 at the left, the black border's top-left
    // cell at (1, 1) inside the white ring.
    let image = tag36h11_image(TAG36H11_10);
    assert!(image[0][0] && !image[1][1] && !image[1][8] && !image[8][8] && !image[8][1]);
}

/// The data a simulated board serves, from a host built as daedalusd builds one with the plugins an image loads, and
/// nothing else: every page of `board.pipeline.catalog`, `board.pipeline.list`, and each preset's
/// `board.pipeline.graph` and `board.pipeline.heatmap` after it was started on a stand-in camera
/// (`board.pipeline.activate`'s error kept when it would not start). Run on demand: `HELIOS_SIM_FIXTURE=<file>` the file to write, `HELIOS_SIM_PLUGINS` the plugin
/// libraries besides Styx's `styx.source` (`:`-separated: Eidos's, Lemnos's, helios-fusion-source's),
/// `HELIOS_SIM_FROM` a JSON object of where they came from, written into the file. The camera's socket path is
/// written as a board's, under `/run/styx/cameras`.
#[test]
#[ignore = "writes the simulator's fixture: run on demand with HELIOS_SIM_FIXTURE"]
fn simulator_fixture() {
    let Some(out) = std::env::var_os("HELIOS_SIM_FIXTURE").map(PathBuf::from) else {
        eprintln!("simulator_fixture: no HELIOS_SIM_FIXTURE: not run");
        return;
    };
    let dir = scratch("sim-fixture");
    let host = ServiceHost::builder(Registry::new())
        .backend(Arc::new(CpuBackend))
        .plugins(Box::new(Plugins {
            loader: Loader::new(),
            set: PluginSet::new(),
        }))
        .codecs(WireCodecs::byte_form())
        .with_builtins()
        .with_topic_nodes("orion.publish", "orion.subscribe")
        .build();
    let mut plugins = vec![cdylib("styx_daedalus_source")];
    plugins.extend(
        std::env::var("HELIOS_SIM_PLUGINS")
            .unwrap_or_default()
            .split(':')
            .filter(|p| !p.is_empty())
            .map(PathBuf::from),
    );
    for path in &plugins {
        if let Err(err) = host.load_plugin(&path.to_string_lossy()) {
            panic!("{}: {}", path.display(), err.message);
        }
    }
    let sock = dir.join("daedalusd.sock");
    let _listener = host.listen_unix(&sock).unwrap();
    let board = TestBoard::start_with(
        "helios-sim-fixture",
        Options {
            heartbeat_ms: Some(60_000),
            ..Options::default()
        },
    );
    let shutdown = Arc::new(AtomicBool::new(false));
    let styx_dir = dir.join("styx");
    std::fs::create_dir_all(&styx_dir).unwrap();
    let camera_socket = styx_dir.join("cam0.isp1.sock");
    let camera_thread = camera_of(
        camera_socket.clone(),
        vec![tag_view(false)],
        Arc::new(AtomicUsize::new(0)),
        Arc::clone(&shutdown),
    );
    let bridge = Bridge::start_at(
        Places {
            orion: board.address(),
            daedalus_sock: sock,
            styx_dir: styx_dir.clone(),
            settings: dir.join("settings.json"),
            calibrations: dir.join("calibrations"),
            peers: Vec::new(),
        },
        "0.0.0-test",
        Arc::clone(&shutdown),
    );
    let (mut pages, mut after, mut nodes) = (Vec::new(), Value::Null, 0);
    loop {
        let page = answer(&bridge, "board.pipeline.catalog", json!({ "after": after }));
        nodes += page["nodes"].as_array().map_or(0, Vec::len);
        after = page["next"].clone();
        pages.push(page);
        if after.is_null() {
            break;
        }
    }
    let socket = camera_socket.to_string_lossy().into_owned();
    let mut presets = serde_json::Map::new();
    for name in crate::pipeline_bridge::PRESETS {
        let mut entry = json!({});
        if let Err(why) = bridge.call(
            "board.pipeline.activate",
            json!({ "name": name, "socket": socket }),
        ) {
            entry["activate_error"] = json!(why);
        } else {
            // The run as the board reports it: its plan explained (inserted conversions and transfers included),
            // and timings of this PC, after a second of frames.
            thread::sleep(Duration::from_secs(1));
            entry["heatmap"] = answer(&bridge, "board.pipeline.heatmap", json!({ "name": name }));
        }
        match bridge.call("board.pipeline.graph", json!({ "name": name })) {
            Ok(got) => {
                check("board.pipeline.graph", &Ok(got.clone()));
                entry["graph"] = got;
            }
            Err(why) => entry["graph_error"] = json!(why),
        }
        let _ = bridge.call("board.pipeline.stop", json!({}));
        presets.insert(name.to_owned(), entry);
    }
    let list = answer(&bridge, "board.pipeline.list", json!({}));
    shutdown.store(true, Ordering::Relaxed);
    camera_thread.join().unwrap();
    let from: Value = std::env::var("HELIOS_SIM_FROM")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let fixture = json!({
        "about": "board.pipeline answers of a host built as daedalusd builds one, with the plugins an image loads; written by helios-api's conformance::simulator_fixture. The stand-in camera is a 640x400 GREY socket, written as a board's path.",
        "from": from,
        "plugins": plugins.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "catalog_nodes": nodes,
        "catalog_pages": pages,
        "pipeline_list": list,
        "presets": presets,
    });
    let text = serde_json::to_string_pretty(&fixture)
        .unwrap()
        .replace(&*styx_dir.to_string_lossy(), "/run/styx/cameras");
    std::fs::write(&out, text).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!(
        "simulator_fixture: {nodes} catalog nodes, written to {}",
        out.display()
    );
}

#[test]
fn channels_stage_taps_and_composable_atomic_pipelines_work_live() {
    let dir = scratch("composable");
    let (_host, _listener, sock, has_eidos) = daedalus_host(&dir);
    if !has_eidos {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let board = TestBoard::start_with(
        "helios-composable",
        Options {
            heartbeat_ms: Some(60_000),
            ..Options::default()
        },
    );
    let styx_dir = dir.join("styx");
    std::fs::create_dir_all(&styx_dir).unwrap();
    let cam_sock = styx_dir.join("cam0.isp1.sock");
    let shutdown = Arc::new(AtomicBool::new(false));
    let camera_thread = camera_of(
        cam_sock.clone(),
        vec![tag_view(false)],
        Arc::new(AtomicUsize::new(0)),
        Arc::clone(&shutdown),
    );
    let bridge = Bridge::start_at(
        Places {
            orion: board.address(),
            daedalus_sock: sock,
            styx_dir: styx_dir.clone(),
            settings: dir.join("settings.json"),
            calibrations: dir.join("calibrations"),
            peers: Vec::new(),
        },
        "0.0.0-test",
        Arc::clone(&shutdown),
    );
    let sock_str = cam_sock.to_string_lossy().into_owned();

    // 1. Activate apriltag-live and verify ChannelBus publishes its channels live.
    answer(
        &bridge,
        "board.pipeline.activate",
        json!({ "name": "apriltag-live", "socket": sock_str }),
    );
    let mut channels = Vec::new();
    for _ in 0..40 {
        let ch = answer(&bridge, "board.pipeline.channels", json!({}));
        check("board.pipeline.channels", &Ok(ch.clone()));
        channels = ch["channels"].as_array().cloned().unwrap_or_default();
        if channels
            .iter()
            .any(|c| c["topic"] == "vision.apriltag-live.detections")
        {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        channels
            .iter()
            .any(|c| c["topic"] == "vision.apriltag-live.detections"),
        "expected vision.apriltag-live.detections on Orion topic bus, got {channels:?}"
    );

    // 2. Attach a stage tap to an intermediate atomic stage (`eidos:aruco.validate`, node 5, port "detections"),
    //    read a live sample, and untap cleanly.
    let tap = answer(
        &bridge,
        "board.pipeline.tap",
        json!({ "name": "apriltag-live", "node": 5, "port": "detections" }),
    );
    check("board.pipeline.tap", &Ok(tap));
    let mut got_sample = Value::Null;
    for _ in 0..40 {
        let rd = answer(
            &bridge,
            "board.pipeline.tap_read",
            json!({ "name": "apriltag-live", "node": 5, "port": "detections" }),
        );
        check("board.pipeline.tap_read", &Ok(rd.clone()));
        if !rd["sample"].is_null() {
            got_sample = rd["sample"].clone();
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !got_sample.is_null(),
        "expected live tap_read sample from apriltag-live node 5 detections"
    );
    assert_eq!(
        got_sample["kind"], "json",
        "expected decoded JSON tap sample from plugin.host inner edge, got {got_sample}"
    );
    assert!(
        got_sample["value"]
            .get("detections")
            .and_then(Value::as_array)
            .is_some(),
        "expected decoded eidos:detections struct from node 5 tap, got {got_sample}"
    );
    let untap = answer(
        &bridge,
        "board.pipeline.untap",
        json!({ "name": "apriltag-live", "node": 5, "port": "detections" }),
    );
    check("board.pipeline.untap", &Ok(untap));

    // 3. Concurrently activate composable `localization-live` (subscribing over Orion to apriltag-live),
    //    `mapping-3d-live`, `features-live`, and unified `depth-live` (zero HostBridge, zero To JSON).
    answer(
        &bridge,
        "board.pipeline.activate",
        json!({ "name": "localization-live", "socket": sock_str, "additive": true }),
    );
    answer(
        &bridge,
        "board.pipeline.activate",
        json!({ "name": "mapping-3d-live", "socket": sock_str, "additive": true }),
    );
    answer(
        &bridge,
        "board.pipeline.activate",
        json!({ "name": "features-live", "socket": sock_str, "additive": true }),
    );
    answer(
        &bridge,
        "board.pipeline.activate",
        json!({ "name": "depth-live", "socket": sock_str, "additive": true }),
    );
    thread::sleep(Duration::from_millis(300));
    let all_ch = answer(&bridge, "board.pipeline.channels", json!({}));
    let names: Vec<String> = all_ch["channels"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| c["full_name"].as_str().map(str::to_owned))
        .collect();
    assert!(
        names
            .iter()
            .any(|n| n == "vision.localization-live.robot_pose"),
        "expected vision.localization-live.robot_pose on Orion topic bus, got {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "vision.features-live.tracks"),
        "expected vision.features-live.tracks on Orion topic bus, got {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "vision.mapping-3d-live.pose"),
        "expected vision.mapping-3d-live.pose on Orion topic bus, got {names:?}"
    );

    let _ = bridge.call("board.pipeline.stop", json!({}));
    shutdown.store(true, Ordering::Relaxed);
    camera_thread.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
