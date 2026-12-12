//! Several cameras into one pose: the tag graph over two to four cameras, and the one result its outputs make.
//!
//! Every camera has its own detector and field solve, so its tags and the place it alone gives the robot stay
//! apart; one fused pose comes of them all. The result carries them as `cameras`, beside the fused `robot_pose`.

use daedalus_graph::{
    EdgeDoc, EdgePolicyDoc, GraphBody, GraphDoc, Lit, NodeDoc, NodeKindDoc, PortRefDoc,
};
use serde_json::{Value, json};

use crate::pipeline_bridge::{RateMeter, RunCamera, default_known_tags_lit, lemnos_sensor_nodes};

/// The most cameras one pose is made of.
pub(crate) const MOST: usize = 4;
/// A camera that gave no frame for this long is silent: its tags and its place are no longer told as seen now.
const SILENT_NS: u64 = 500_000_000;

/// What a tag graph over several cameras is built from.
pub(crate) struct Look<'a> {
    pub family: &'a str,
    pub tracked: bool,
    pub pyramid_level: u8,
    pub tag_size_m: f64,
    /// Each camera's socket, its calibration and where it sits on the robot.
    pub cameras: Vec<(&'a str, Lit, Lit)>,
    pub fuse_sensors: bool,
}

/// The tag graph over `look`'s cameras. Camera `n` gives its own tags and place on the port `camera_<n>_json`, and
/// the robot's place as all of them have it on `robot_<n>_json`, both with each of its frames: a camera that stops
/// takes no other's results with it.
pub(crate) fn graph_json(look: &Look) -> Result<String, String> {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let add = |nodes: &mut Vec<NodeDoc>, node: NodeDoc| {
        nodes.push(node);
        u32::try_from(nodes.len() - 1).expect("a few dozen nodes")
    };
    let mut edge = |from: (u32, &str), to: (u32, &str)| {
        let end = |(node, port): (u32, &str)| PortRefDoc {
            node,
            port: port.to_owned(),
        };
        edges.push(EdgeDoc {
            from: end(from),
            to: end(to),
            policy: EdgePolicyDoc::LatestOnly,
        });
    };
    let konst = |node: &mut NodeDoc, name: &str, value: Lit| {
        node.consts.insert(name.to_owned(), value);
    };

    let mut host = NodeDoc::new("host");
    host.kind = NodeKindDoc::HostBridge;
    for n in 0..look.cameras.len() {
        for port in [own_port(n), robot_port(n)] {
            host.port_types.insert(port, "string".to_owned());
        }
    }
    let host = add(&mut nodes, host);
    let mut fuse = NodeDoc::new("eidos:localization.multi_pose_fuse");
    fuse.label = Some("Pose From All Cameras".to_owned());
    let fuse = add(&mut nodes, fuse);
    if look.fuse_sensors {
        let (imu, orientation, _) = lemnos_sensor_nodes();
        let (imu, orientation) = (add(&mut nodes, imu), add(&mut nodes, orientation));
        edge((imu, "sample"), (fuse, "imu"));
        edge((orientation, "sample"), (fuse, "orientation"));
    }

    for (n, (socket, camera, extrinsics)) in look.cameras.iter().enumerate() {
        let label = |what: &str| Some(format!("{what} {}", n + 1));
        let mut source = NodeDoc::new("styx.source");
        source.label = label("Camera");
        konst(&mut source, "socket", Lit::Str((*socket).to_owned()));
        konst(&mut source, "latest", Lit::Bool(true));
        // The sources wait one after the other: the first camera sets the pace, and the others look for a frame
        // without holding it up.
        konst(
            &mut source,
            "wait_ms",
            Lit::Int(if n == 0 { 16 } else { 1 }),
        );
        let source = add(&mut nodes, source);

        let mut detector = NodeDoc::new("eidos:detectors.apriltag_pose");
        detector.label = label("AprilTag Pose");
        konst(&mut detector, "family", Lit::Str(look.family.to_owned()));
        konst(&mut detector, "tracked", Lit::Bool(look.tracked));
        let level = Lit::Int(i64::from(look.pyramid_level));
        konst(&mut detector, "pyramid_level", level);
        konst(&mut detector, "threads", Lit::Int(2));
        konst(&mut detector, "tag_size_m", Lit::Float(look.tag_size_m));
        konst(&mut detector, "draw_overlay", Lit::Bool(false));
        konst(&mut detector, "camera", camera.clone());
        konst(&mut detector, "extrinsics", extrinsics.clone());
        let detector = add(&mut nodes, detector);
        edge((source, "frame"), (detector, "frame"));

        let mut place = NodeDoc::new("eidos:aruco.multi_tag_pose");
        place.label = label("Multi-Tag Localization");
        konst(
            &mut place,
            "known_tags",
            default_known_tags_lit(look.tag_size_m),
        );
        konst(&mut place, "camera", camera.clone());
        konst(&mut place, "extrinsics", extrinsics.clone());
        let place = add(&mut nodes, place);
        edge((detector, "detections"), (place, "detections"));
        edge((detector, "refined_corners"), (place, "refined_corners"));
        edge((place, "camera_pose"), (fuse, &format!("pose_{n}")));

        for (what, pose, port) in [
            ("Own Tags JSON", (place, "camera_pose"), own_port(n)),
            ("Robot JSON", (fuse, "fused_pose"), robot_port(n)),
        ] {
            let mut export = NodeDoc::new("eidos:export.apriltag_json");
            export.label = label(what);
            let export = add(&mut nodes, export);
            edge((detector, "detections"), (export, "detections"));
            edge((detector, "poses"), (export, "poses"));
            edge(pose, (export, "camera_pose"));
            edge((export, "json"), (host, &port));
        }
    }

    GraphDoc::new(GraphBody {
        nodes,
        edges,
        groups: Vec::new(),
    })
    .to_json()
    .map_err(|e| format!("failed to serialize the tag graph of several cameras: {e}"))
}

fn own_port(n: usize) -> String {
    format!("camera_{n}_json")
}

fn robot_port(n: usize) -> String {
    format!("robot_{n}_json")
}

/// What came out of a graph over several cameras.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Port {
    /// Camera `n`'s own tags and place.
    Own(usize),
    /// The robot's place from all the cameras, with camera `n`'s frame.
    Robot(usize),
}

impl Port {
    pub(crate) fn camera(self) -> usize {
        match self {
            Port::Own(n) | Port::Robot(n) => n,
        }
    }

    pub(crate) fn named(port: &str) -> Option<Self> {
        let n = |text: &str| text.parse().ok().filter(|n| *n < MOST);
        let rest = port.strip_suffix("_json")?;
        if let Some(text) = rest.strip_prefix("camera_") {
            return n(text).map(Port::Own);
        }
        rest.strip_prefix("robot_").and_then(n).map(Port::Robot)
    }
}

/// One camera's newest, and when it came.
#[derive(Default)]
struct Seen {
    own: Value,
    own_ns: u64,
    robot_time: Option<u64>,
    rate: RateMeter,
    rate_hz: Option<f64>,
}

/// A run's newest from each of its cameras, and the result they make.
#[derive(Default)]
pub(crate) struct Together {
    cameras: Vec<Seen>,
    robot: Value,
    robot_ns: u64,
    last_camera: usize,
}

fn time_of(payload: &Value) -> Option<u64> {
    payload["timestamp_ns"].as_u64()
}

/// A pose that says where the robot is; null for one that does not.
fn placed(pose: &Value) -> Value {
    let pose = crate::pipeline_bridge::refuse_ambiguous(pose.clone());
    match pose["valid"].as_bool() {
        Some(true) => pose,
        _ => Value::Null,
    }
}

impl Together {
    /// Takes what came out of `port` at `now_ns`. Whether that makes a whole new result: a camera's own tags and the
    /// robot's place are two outputs of one frame, so the first of them waits for the other.
    pub(crate) fn came(&mut self, port: Port, payload: Value, run: u64, now_ns: u64) -> bool {
        let n = port.camera();
        if self.cameras.len() <= n {
            self.cameras.resize_with(n + 1, Seen::default);
        }
        let camera = &mut self.cameras[n];
        match port {
            Port::Own(_) => {
                if let Some(hz) = camera.rate.sample(run, time_of(&payload).unwrap_or(now_ns)) {
                    camera.rate_hz = Some(hz);
                }
                camera.own = payload;
                camera.own_ns = now_ns;
            }
            Port::Robot(_) => {
                camera.robot_time = time_of(&payload);
                self.robot = placed(&payload["robot_pose"]);
                self.robot_ns = now_ns;
            }
        }
        let whole = !camera.own.is_null() && time_of(&camera.own) == camera.robot_time;
        if whole {
            self.last_camera = n;
        }
        whole
    }

    /// The result now: the first camera's tags as a one-camera pipeline gives its own, the place all of them give the
    /// robot, and `cameras`, every camera by itself, in the order the pipeline names them.
    pub(crate) fn result(&self, cameras: &[RunCamera], now_ns: u64) -> Value {
        let now =
            |seen: &Seen| !seen.own.is_null() && now_ns.saturating_sub(seen.own_ns) < SILENT_NS;
        let robot = match now_ns.saturating_sub(self.robot_ns) < SILENT_NS {
            true => &self.robot,
            false => &Value::Null,
        };
        let none = Seen::default();
        let seen = |n: usize| self.cameras.get(n).unwrap_or(&none);
        let each: Vec<Value> = cameras
            .iter()
            .enumerate()
            .map(|(n, camera)| {
                let (seen, own) = (seen(n), &seen(n).own);
                let live = now(seen);
                let list = |name: &str| match live {
                    true => own[name].as_array().cloned().unwrap_or_default(),
                    false => Vec::new(),
                };
                let (tags, place) = (
                    list("detections"),
                    if live {
                        placed(&own["robot_pose"])
                    } else {
                        Value::Null
                    },
                );
                let why_not = if !live {
                    Some("no frames from it")
                } else if tags.is_empty() {
                    Some("it sees no tag")
                } else if place.is_null() {
                    Some("its tags give no place on the field")
                } else if robot.is_null() {
                    Some("the cameras do not agree on a place")
                } else {
                    None
                };
                json!({
                    "camera": crate::calibration::stream_of(&camera.socket),
                    "timestamp_ns": time_of(own),
                    "frame_width": own["frame_width"],
                    "frame_height": own["frame_height"],
                    "rate_hz": if live { seen.rate_hz } else { None },
                    "detections": tags,
                    "poses": list("poses"),
                    "robot_pose": place,
                    "mount": camera.mount,
                    "used": why_not.is_none(),
                    "why_not": why_not,
                    "weight": Value::Null,
                    "moved_ms": Value::Null,
                })
            })
            .collect();
        let first = seen(0);
        let mut result = match now(first) {
            true => first.own.clone(),
            // Its frame's size stays; what it saw does not. The time is the frame's that brought this result.
            false => {
                let newest = &seen(self.last_camera).own;
                json!({
                    "timestamp_ns": newest["timestamp_ns"],
                    "sequence": newest["sequence"],
                    "frame_width": first.own["frame_width"],
                    "frame_height": first.own["frame_height"],
                })
            }
        };
        result["robot_pose"] = robot.clone();
        result["cameras"] = Value::Array(each);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_cameras() -> Vec<RunCamera> {
        ["cam0.isp0", "usb_1"]
            .map(|stream| RunCamera {
                socket: format!("/run/styx/cameras/{stream}.sock"),
                mount: Some(json!({ "translation": { "x": 0.1, "y": 0.0, "z": 0.2 } })),
            })
            .into()
    }

    /// A frame's two outputs: camera `n`'s tags `ids` at `at_ms`, its own place at `x`, and the robot's at `robot`.
    fn frame(
        together: &mut Together,
        n: usize,
        at_ms: u64,
        ids: &[u32],
        x: Option<f64>,
        robot: Option<f64>,
    ) -> [bool; 2] {
        let at = at_ms * 1_000_000;
        let payload = |pose: Option<f64>| {
            json!({
                "timestamp_ns": at, "sequence": at_ms, "frame_width": 640, "frame_height": 400,
                "detections": ids.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>(),
                "poses": ids.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>(),
                "robot_pose": match pose {
                    Some(x) => json!({ "valid": true, "translation": [x, 0.0, 0.0] }),
                    None => json!({ "valid": false, "source": "standby" }),
                },
            })
        };
        // The robot's place may come before the tags of the same frame.
        [
            together.came(Port::Robot(n), payload(robot), 1, at),
            together.came(Port::Own(n), payload(x), 1, at),
        ]
    }

    #[test]
    fn two_cameras_make_one_result() {
        let cameras = run_cameras();
        let mut together = Together::default();
        assert_eq!(
            frame(&mut together, 0, 10, &[1, 3], Some(1.0), Some(1.0)),
            [false, true],
            "once a frame, when both its outputs are in"
        );
        frame(&mut together, 1, 12, &[3], Some(1.2), Some(1.1));
        let got = together.result(&cameras, 13_000_000);
        assert_eq!(got["robot_pose"]["translation"][0], 1.1, "both cameras'");
        assert_eq!(
            got["detections"].as_array().unwrap().len(),
            2,
            "the first's"
        );
        assert_eq!(got["timestamp_ns"], 10_000_000);
        let each = got["cameras"].as_array().unwrap();
        assert_eq!(each[0]["camera"], "cam0.isp0");
        assert_eq!(each[0]["robot_pose"]["translation"][0], 1.0, "its own");
        assert_eq!(each[1]["camera"], "usb_1");
        assert_eq!(each[1]["timestamp_ns"], 12_000_000, "its own frame's");
        assert_eq!(each[1]["detections"][0]["id"], 3);
        assert_eq!(each[1]["used"], true);
        assert_eq!(each[1]["mount"]["translation"]["z"], 0.2);
    }

    #[test]
    fn a_covered_camera_stays_listed_and_the_pose_holds() {
        let cameras = run_cameras();
        let mut together = Together::default();
        frame(&mut together, 0, 10, &[], None, Some(1.2));
        frame(&mut together, 1, 12, &[3], Some(1.2), Some(1.2));
        let got = together.result(&cameras, 13_000_000);
        assert_eq!(got["robot_pose"]["translation"][0], 1.2);
        assert_eq!(got["detections"], json!([]));
        assert_eq!(got["cameras"][0]["used"], false);
        assert_eq!(got["cameras"][0]["why_not"], "it sees no tag");
        assert_eq!(got["cameras"][0]["robot_pose"], Value::Null);
        assert_eq!(got["cameras"][1]["used"], true);
        assert_eq!(got["cameras"][1]["why_not"], Value::Null);

        // Neither sees a tag: no place, rather than the last one held.
        frame(&mut together, 1, 30, &[], None, None);
        assert_eq!(
            together.result(&cameras, 31_000_000)["robot_pose"],
            Value::Null
        );
    }

    #[test]
    fn a_camera_that_stops_takes_nothing_with_it() {
        let cameras = run_cameras();
        let mut together = Together::default();
        frame(&mut together, 0, 10, &[1], Some(1.0), Some(1.0));
        frame(&mut together, 1, 900, &[3], Some(1.2), Some(1.2));
        let got = together.result(&cameras, 901_000_000);
        assert_eq!(got["robot_pose"]["translation"][0], 1.2);
        assert_eq!(got["detections"], Value::Null, "the first's are old");
        assert_eq!(got["timestamp_ns"], 900_000_000);
        assert_eq!(got["frame_width"], 640);
        assert_eq!(got["cameras"][0]["why_not"], "no frames from it");
        assert_eq!(got["cameras"][0]["detections"], json!([]));
        // A camera that never gave a frame is listed all the same.
        let mut together = Together::default();
        frame(&mut together, 0, 10, &[1], Some(1.0), Some(1.0));
        let got = together.result(&cameras, 11_000_000);
        assert_eq!(got["cameras"][1]["why_not"], "no frames from it");
    }

    #[test]
    fn the_graph_has_each_camera_by_itself_and_one_pose() {
        let look = Look {
            family: "apriltag_16h5",
            tracked: true,
            pyramid_level: 1,
            tag_size_m: 0.165,
            cameras: ["/a.sock", "/b.sock"]
                .map(|socket| (socket, Lit::Int(0), Lit::Int(0)))
                .into(),
            fuse_sensors: true,
        };
        let doc = GraphDoc::parse(&graph_json(&look).unwrap()).unwrap().graph;
        let count = |id: &str| doc.nodes.iter().filter(|n| n.id == id).count();
        assert_eq!(count("styx.source"), 2);
        assert_eq!(count("eidos:detectors.apriltag_pose"), 2);
        assert_eq!(count("eidos:aruco.multi_tag_pose"), 2);
        assert_eq!(count("eidos:export.apriltag_json"), 4);
        assert_eq!(count("eidos:localization.multi_pose_fuse"), 1);
        let out: Vec<&str> = doc
            .edges
            .iter()
            .filter(|e| e.to.node == 0)
            .map(|e| &*e.to.port)
            .collect();
        assert_eq!(
            out,
            [
                "camera_0_json",
                "robot_0_json",
                "camera_1_json",
                "robot_1_json"
            ]
        );
        for port in out {
            assert!(Port::named(port).is_some());
        }
        assert_eq!(Port::named("robot_1_json"), Some(Port::Robot(1)));
        for other in [
            "apriltag_json",
            "camera_json",
            "camera_9_json",
            "robot_x_json",
        ] {
            assert_eq!(Port::named(other), None, "{other}");
        }
    }
}
