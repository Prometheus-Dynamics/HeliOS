//! Every call's real answer, held to `api/board.toml`: the bridge runs as on a board, against a test
//! board's Orion (with the board's serial published as lemnos-orion publishes it) and a Daedalus host
//! listening on a socket of its own, and each answer it gives is checked against the call's `ok` type
//! with [`crate::api_check::conforms`]. An answer that drifts from the description fails here, in the
//! `api` lane, not on a board. The answers' paths with daedalusd down are checked too.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_cpu::CpuBackend;
use daedalus_graph::{
    EdgeDoc, EdgePolicyDoc, GraphBody, GraphDoc, NodeDoc, NodeKindDoc, PortRefDoc,
};
use daedalus_host::listen::{Listener, ServiceHost};
use daedalus_registry::{OwnedBody, OwnedDecl, OwnedPort, TypeRef};
use daedalus_types::Scalar;
use orion::topics::{Field, FieldId, FieldType, OnSubscribe, SampleTime, TopicDecl};
use orion_test_board::{Options, TestBoard};
use serde_json::{Value, json};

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

/// Doubles what it is given.
#[node(id = "test.conformance.double", inputs(n), outputs(out))]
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

/// A directory of the test's own, empty.
fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("helios-conformance-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A Daedalus host on a socket in `dir`: the doubling node on the CPU backend, and catalog nodes.
fn daedalus_host(dir: &Path) -> (Arc<ServiceHost>, Listener, PathBuf) {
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
        .build();
    let sock = dir.join("daedalusd.sock");
    let listener = host.listen_unix(&sock).unwrap();
    (host, listener, sock)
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

/// Every call, against a board: its answers are what the description says.
#[test]
fn every_answer_is_what_board_toml_says() {
    let dir = scratch("up");
    let (_daedalus, _listener, sock) = daedalus_host(&dir);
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
    let bridge = Bridge::start_at(
        Places {
            orion: board.address(),
            daedalus_sock: sock,
            styx_dir: dir.join("styx"),
            settings: dir.join("settings.json"),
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

    // Each call as it comes, its arguments left to their defaults.
    for call in api::CALLS {
        if !NOT_HERE.contains(&call.name) {
            check(call.name, &bridge.call(call.name, json!({})));
        }
    }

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
    let mut listed = 0;
    let mut after = String::new();
    let mut pages = 0;
    loop {
        let page = answer(&bridge, "board.pipeline.catalog", json!({ "after": after }));
        assert!(serde_json::to_vec(&page).unwrap().len() < 48 * 1024);
        listed += page["nodes"].as_array().unwrap().len();
        pages += 1;
        match page["next"].as_str() {
            Some(next) => after = next.to_owned(),
            None => break,
        }
    }
    assert_eq!(listed, CATALOG_NODES + 1, "every node once");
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
    answer(&bridge, "board.pipeline.heatmap", json!({}));
    check(
        "board.pipeline.detections",
        &bridge.call("board.pipeline.detections", json!({})),
    );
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

    // The board's journal (this machine's, here).
    check(
        "board.journal",
        &bridge.call("board.journal", json!({ "lines": 5 })),
    );
    check(
        "board.journal.units",
        &bridge.call("board.journal.units", json!({})),
    );

    shutdown.store(true, Ordering::Relaxed);
    let _ = std::fs::remove_dir_all(&dir);
}

/// With daedalusd down, the pipeline and calibration calls answer as the description says.
#[test]
fn answers_with_daedalusd_down_are_what_board_toml_says() {
    let dir = scratch("down");
    let gone = dir.join("no-daedalusd.sock");
    let pipelines = PipelineBridge::at(gone.clone());
    let calibration = CalibrationBridge::new(gone, dir.join("styx"));
    for call in api::CALLS {
        let args = json!({});
        if call.name.starts_with("board.pipeline.") {
            check(call.name, &pipelines.handle_call(call.name, &args));
        } else if call.name.starts_with("calibration.") && call.name != "calibration.save" {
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
