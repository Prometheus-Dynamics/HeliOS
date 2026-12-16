//! Daedalus `cdylib` plugin (`libhelios_fusion_source.so`) exposing remote NT4 (Limelight &
//! PhotonVision) and Orion (peer HeliOS/Raze/SystemCore) poses and IMU streams for multi-camera
//! & sensor-fused localization graphs.
//!
//! Exported nodes:
//! - `helios.nt4_limelight_source` -> `(camera_pose: eidos:multi_tag_pose, connected: bool, tag_count: u32)`
//! - `helios.nt4_photonvision_source` -> `(camera_pose: eidos:multi_tag_pose, connected: bool, tag_count: u32)`
//! - `helios.orion_pose_source` -> `(camera_pose: eidos:multi_tag_pose, connected: bool, tag_count: u32)`
//! - `helios.orion_imu_source` -> `(imu: lemnos:imu_sample, orientation: lemnos:orientation, connected: bool)`

pub mod feeds;
pub mod types;

use daedalus_derive::{NodeConfig, Type};
use daedalus_macros::node;
use daedalus_registry::NodeRecord;

use crate::feeds::{Nt4PoseFeed, Nt4VisionKind, OrionImuFeed, OrionPoseFeed};
pub use crate::types::{ExternalPose, ImuSample, OrientationSample, Se3};

/// What the pose nodes put out: Eidos's own `eidos:multi_tag_pose`, so its shape is always the Eidos plugin's.
pub type CameraPose = eidos_daedalus::types::MultiTagPose;

/// Configuration for [`NT4_LIMELIGHT_NODE`] (`helios.nt4_limelight_source`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("helios:nt4_limelight_config")]
pub struct Nt4LimelightConfig {
    #[port(
        default = "10.0.0.2:5810",
        description = "NT4 server host:port or FRC team number (e.g. 6390 or 10.63.90.2:5810)"
    )]
    pub server: String,
    #[port(
        default = "limelight",
        description = "Limelight NetworkTables table name (e.g. limelight, limelight-front)"
    )]
    pub table: String,
    #[port(
        default = "botpose_wpiblue",
        description = "Limelight botpose topic (botpose_wpiblue or botpose_orb_wpiblue)"
    )]
    pub pose_key: String,
}

impl Default for Nt4LimelightConfig {
    fn default() -> Self {
        Self {
            server: "10.0.0.2:5810".to_owned(),
            table: "limelight".to_owned(),
            pose_key: "botpose_wpiblue".to_owned(),
        }
    }
}

#[derive(Default)]
pub struct Nt4PoseState {
    feed: Option<Nt4PoseFeed>,
}

impl std::fmt::Debug for Nt4PoseState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Nt4PoseState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

#[node(
    id = "helios.nt4_limelight_source",
    label = "Limelight Robot Pose",
    summary = "Reads the robot pose a Limelight publishes over NetworkTables, for fusion with this board's tags and IMU",
    inputs(config = Nt4LimelightConfig),
    outputs(camera_pose, connected, tag_count),
    state(Nt4PoseState)
)]
fn nt4_limelight_source(
    config: &Nt4LimelightConfig,
    state: &mut Nt4PoseState,
) -> (CameraPose, bool, u32) {
    if config.server.trim().is_empty() || config.table.trim().is_empty() {
        state.feed = None;
        return (CameraPose::default(), false, 0);
    }
    let needs_spawn = !state.feed.as_ref().is_some_and(|f| {
        f.matches(
            &config.server,
            &config.table,
            &config.pose_key,
            Nt4VisionKind::Limelight,
        )
    });
    if needs_spawn {
        state.feed = Some(Nt4PoseFeed::spawn(
            config.server.clone(),
            config.table.clone(),
            config.pose_key.clone(),
            Nt4VisionKind::Limelight,
        ));
    }
    let snap = state
        .feed
        .as_ref()
        .map(Nt4PoseFeed::snapshot)
        .unwrap_or_default();
    let tags = if snap.pose.valid {
        snap.pose.inlier_tags
    } else {
        0
    };
    (snap.pose.to_eidos(), snap.connected, tags)
}

/// Configuration for [`NT4_PHOTONVISION_NODE`] (`helios.nt4_photonvision_source`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("helios:nt4_photonvision_config")]
pub struct Nt4PhotonVisionConfig {
    #[port(
        default = "10.0.0.2:5810",
        description = "NT4 server host:port or FRC team number"
    )]
    pub server: String,
    #[port(
        default = "front",
        description = "PhotonVision camera name under /photonvision/<camera>/"
    )]
    pub camera: String,
    #[port(
        default = "robotPose",
        description = "NT4 pose key (WPILib struct:Pose3d or double[] pose)"
    )]
    pub pose_key: String,
}

impl Default for Nt4PhotonVisionConfig {
    fn default() -> Self {
        Self {
            server: "10.0.0.2:5810".to_owned(),
            camera: "front".to_owned(),
            pose_key: "robotPose".to_owned(),
        }
    }
}

#[node(
    id = "helios.nt4_photonvision_source",
    label = "PhotonVision Robot Pose",
    summary = "Reads the robot pose a PhotonVision camera publishes over NetworkTables, for fusion with this board's tags and IMU",
    inputs(config = Nt4PhotonVisionConfig),
    outputs(camera_pose, connected, tag_count),
    state(Nt4PoseState)
)]
fn nt4_photonvision_source(
    config: &Nt4PhotonVisionConfig,
    state: &mut Nt4PoseState,
) -> (CameraPose, bool, u32) {
    if config.server.trim().is_empty() || config.camera.trim().is_empty() {
        state.feed = None;
        return (CameraPose::default(), false, 0);
    }
    let needs_spawn = !state.feed.as_ref().is_some_and(|f| {
        f.matches(
            &config.server,
            &config.camera,
            &config.pose_key,
            Nt4VisionKind::PhotonVision,
        )
    });
    if needs_spawn {
        state.feed = Some(Nt4PoseFeed::spawn(
            config.server.clone(),
            config.camera.clone(),
            config.pose_key.clone(),
            Nt4VisionKind::PhotonVision,
        ));
    }
    let snap = state
        .feed
        .as_ref()
        .map(Nt4PoseFeed::snapshot)
        .unwrap_or_default();
    let tags = if snap.pose.valid {
        snap.pose.inlier_tags
    } else {
        0
    };
    (snap.pose.to_eidos(), snap.connected, tags)
}

/// Configuration for [`ORION_POSE_NODE`] (`helios.orion_pose_source`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("helios:orion_pose_config")]
pub struct OrionPoseConfig {
    #[port(
        default = "/run/orion/orion.sock",
        description = "Orion endpoint (/run/orion/orion.sock or orion+tcp://<ip>:9200)"
    )]
    pub address: String,
    #[port(
        default = "",
        description = "Peer detection topic (e.g. helios-raze-a317bcbee5226d57.detections)"
    )]
    pub topic: String,
}

impl Default for OrionPoseConfig {
    fn default() -> Self {
        Self {
            address: "/run/orion/orion.sock".to_owned(),
            topic: String::new(),
        }
    }
}

#[derive(Default)]
pub struct OrionPoseState {
    feed: Option<OrionPoseFeed>,
}

impl std::fmt::Debug for OrionPoseState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrionPoseState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

#[node(
    id = "helios.orion_pose_source",
    label = "Peer Board Tag Poses",
    summary = "Reads the tag poses another board publishes over Orion, for fusion across boards",
    inputs(config = OrionPoseConfig),
    outputs(camera_pose, connected, tag_count),
    state(OrionPoseState)
)]
fn orion_pose_source(
    config: &OrionPoseConfig,
    state: &mut OrionPoseState,
) -> (CameraPose, bool, u32) {
    if config.topic.trim().is_empty() {
        state.feed = None;
        return (CameraPose::default(), false, 0);
    }
    let needs_spawn = !state
        .feed
        .as_ref()
        .is_some_and(|f| f.matches(&config.address, &config.topic));
    if needs_spawn {
        state.feed = Some(OrionPoseFeed::spawn(
            config.address.clone(),
            config.topic.clone(),
        ));
    }
    let snap = state
        .feed
        .as_ref()
        .map(OrionPoseFeed::snapshot)
        .unwrap_or_default();
    let tags = if snap.pose.valid {
        snap.pose.inlier_tags
    } else {
        0
    };
    (snap.pose.to_eidos(), snap.connected, tags)
}

/// Configuration for [`ORION_IMU_NODE`] (`helios.orion_imu_source`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("helios:orion_imu_config")]
pub struct OrionImuConfig {
    #[port(
        default = "/run/orion/orion.sock",
        description = "Orion endpoint (/run/orion/orion.sock or orion+tcp://<ip>:9200)"
    )]
    pub address: String,
    #[port(
        default = "lemnos.imu.values",
        description = "Orion topic carrying IMU acceleration & gyro fields"
    )]
    pub imu_topic: String,
    #[port(
        default = "lemnos.orientation.values",
        description = "Orion topic carrying fused orientation quaternion/Euler fields"
    )]
    pub orientation_topic: String,
}

impl Default for OrionImuConfig {
    fn default() -> Self {
        Self {
            address: "/run/orion/orion.sock".to_owned(),
            imu_topic: "lemnos.imu.values".to_owned(),
            orientation_topic: "lemnos.orientation.values".to_owned(),
        }
    }
}

#[derive(Default)]
pub struct OrionImuState {
    feed: Option<OrionImuFeed>,
}

impl std::fmt::Debug for OrionImuState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrionImuState")
            .field("active", &self.feed.is_some())
            .finish()
    }
}

#[node(
    id = "helios.orion_imu_source",
    label = "Board IMU over Orion",
    summary = "Reads IMU and orientation from this board or another over Orion, for sensor fusion across boards",
    inputs(config = OrionImuConfig),
    outputs(imu, orientation, connected),
    state(OrionImuState)
)]
fn orion_imu_source(
    config: &OrionImuConfig,
    state: &mut OrionImuState,
) -> (ImuSample, OrientationSample, bool) {
    if config.imu_topic.trim().is_empty() && config.orientation_topic.trim().is_empty() {
        state.feed = None;
        return (ImuSample::default(), OrientationSample::default(), false);
    }
    let needs_spawn = !state.feed.as_ref().is_some_and(|f| {
        f.matches(
            &config.address,
            &config.imu_topic,
            &config.orientation_topic,
        )
    });
    if needs_spawn {
        state.feed = Some(OrionImuFeed::spawn(
            config.address.clone(),
            config.imu_topic.clone(),
            config.orientation_topic.clone(),
        ));
    }
    let snap = state
        .feed
        .as_ref()
        .map(OrionImuFeed::snapshot)
        .unwrap_or_default();
    (snap.imu, snap.orientation, snap.connected)
}

/// All nodes exported by `libhelios_fusion_source.so`.
pub const NODES: [&NodeRecord; 4] = [
    &NT4_LIMELIGHT_SOURCE_NODE,
    &NT4_PHOTONVISION_SOURCE_NODE,
    &ORION_POSE_SOURCE_NODE,
    &ORION_IMU_SOURCE_NODE,
];

daedalus_cpu_plugin::export_nodes!("helios-fusion-source", NODES);

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::feeds::{
        Nt4PoseFeed, Nt4VisionKind, OrionImuFeed, OrionPoseFeed, parse_nt4_endpoint,
    };
    use crate::types::{
        parse_limelight_botpose, parse_orion_detections_pose, parse_photonvision_double_pose,
        parse_wpilib_struct_pose3d,
    };

    /// An outside pose goes out as Eidos's own `eidos:multi_tag_pose` (key, type expression and wire form are
    /// Eidos's, so they are the Eidos plugin's at the same rev) and keeps its numbers through that wire form.
    #[test]
    fn an_outside_pose_goes_out_as_eidos_multi_tag_pose() {
        use daedalus_types::{Typed, WireForm};
        assert_eq!(CameraPose::KEY.as_str(), "eidos:multi_tag_pose");
        let rig = Se3::from_euler_rad_translation(0.05, -0.1, 1.2, [3.5, 2.25, 0.4]);
        let pose = ExternalPose {
            timestamp_ns: 987_654_321,
            sequence: 42,
            valid: true,
            reference_from_rig: rig,
            rms_px: 0.35,
            inlier_tags: 3,
            ambiguity: 0.02,
        }
        .to_eidos();
        let mut buf = vec![0_u8; pose.wire_len()];
        let n = pose.write_wire(&mut buf);
        let (back, used) = CameraPose::read_wire(&buf[..n]).expect("Eidos reads its own wire form");
        assert_eq!(used, n);
        assert_eq!(back, pose);
        assert_eq!(
            (back.stamp.timestamp_ns, back.stamp.sequence),
            (987_654_321, 42)
        );
        assert!(back.pose.valid);
        assert_eq!(
            back.pose.reference_from_rig.map(|r| r.rotation.m),
            Some(rig.rotation)
        );
        assert_eq!(back.pose.reference_from_camera.translation.x, 3.5);
        assert_eq!(
            (back.pose.inlier_tags, back.pose.rms_px, back.pose.ambiguity),
            (3, 0.35, 0.02)
        );
        assert!(!ExternalPose::default().to_eidos().pose.valid);
    }

    #[test]
    fn nt4_fusion_keeps_a_team_selector_distinct_from_an_address() {
        for team in ["6390", "team/6390", " 6390:5810 "] {
            assert_eq!(parse_nt4_endpoint(team), Some(("team/6390".into(), 5810)));
        }
        assert_eq!(
            parse_nt4_endpoint("team/6390:5900"),
            Some(("team/6390".into(), 5900))
        );
        for host in ["10.63.90.2", "controller.local"] {
            assert_eq!(parse_nt4_endpoint(host), Some((host.into(), 5810)));
        }
        assert_eq!(
            parse_nt4_endpoint("127.0.0.1:5900"),
            Some(("127.0.0.1".into(), 5900))
        );
        assert_eq!(parse_nt4_endpoint("[::1]:5900"), Some(("::1".into(), 5900)));
        assert_eq!(parse_nt4_endpoint("::1"), Some(("::1".into(), 5810)));
        for invalid in [
            "",
            "0",
            "25600",
            "team/0",
            "team/25600",
            "team/not-a-number",
            "team/1:no",
        ] {
            assert_eq!(parse_nt4_endpoint(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn parsers_decode_limelight_photonvision_and_orion_poses() {
        let ll = parse_limelight_botpose(
            &[4.2, 2.1, 0.3, 0.0, 0.0, 90.0, 18.0, 2.0, 1.5, 2.0, 0.4],
            100_000_000,
            7,
        )
        .expect("limelight");
        assert!(ll.valid);
        assert_eq!(ll.inlier_tags, 2);
        assert_eq!(ll.timestamp_ns, 82_000_000);
        assert!((ll.reference_from_rig.translation[0] - 4.2).abs() < 1e-9);

        let mut struct_bytes = Vec::with_capacity(56);
        for v in [1.5_f64, 2.5, 0.5, 1.0, 0.0, 0.0, 0.0] {
            struct_bytes.extend_from_slice(&v.to_le_bytes());
        }
        let pv = parse_wpilib_struct_pose3d(&struct_bytes, 555, 9, 2, 0.03).expect("pv struct");
        assert!(pv.valid);
        assert_eq!(pv.inlier_tags, 2);
        assert!((pv.reference_from_rig.translation[1] - 2.5).abs() < 1e-9);

        let pv_arr =
            parse_photonvision_double_pose(&[2.0, 3.0, 0.5], 666, 10, 1, 0.04).expect("pv array");
        assert!(pv_arr.valid);
        assert!((pv_arr.reference_from_rig.translation[0] - 2.0).abs() < 1e-9);

        let orion_json = r#"{"timestamp_ns":123456,"robot_pose":{"valid":true,"x":5.0,"y":1.2,"z":0.0,"quat":[1,0,0,0],"inlier_tags":3,"ambiguity":0.015}}"#;
        let op = parse_orion_detections_pose(orion_json, 999, 11).expect("orion pose");
        assert!(op.valid);
        assert_eq!(op.timestamp_ns, 123456);
        assert_eq!(op.inlier_tags, 3);
        assert!((op.reference_from_rig.translation[0] - 5.0).abs() < 1e-9);
    }

    #[test]
    fn live_nt4_server_feeds_limelight_and_photonvision_sources() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio rt");
        let (addr, server_handle, _server) = rt.block_on(async {
            let server = orion_nt4::Server::start(orion_nt4::ServerConfig {
                bind: "127.0.0.1:0".parse().expect("addr"),
                ..orion_nt4::ServerConfig::default()
            })
            .await
            .expect("start nt4 server");
            let addr = server.local_addr();
            let handle = server.handle();
            (addr, handle, server)
        });

        server_handle
            .publish(
                "/limelight-front/botpose_wpiblue",
                "double[]",
                orion_nt4::Properties::new(),
            )
            .expect("publish ll");
        server_handle
            .set_value(
                "/limelight-front/botpose_wpiblue",
                orion_nt4::Value::DoubleArray(vec![
                    6.25, 3.5, 0.2, 0.0, 0.0, 45.0, 12.0, 2.0, 1.2, 1.8, 0.5,
                ]),
            )
            .expect("set ll");

        let mut pv_bytes = Vec::with_capacity(56);
        for v in [7.75_f64, 4.25, 0.1, 1.0, 0.0, 0.0, 0.0] {
            pv_bytes.extend_from_slice(&v.to_le_bytes());
        }
        server_handle
            .publish(
                "/photonvision/cam_rear/robotPose",
                "struct:Pose3d",
                orion_nt4::Properties::new(),
            )
            .expect("publish pv");
        server_handle
            .set_value(
                "/photonvision/cam_rear/robotPose",
                orion_nt4::Value::Raw(pv_bytes),
            )
            .expect("set pv");

        let ll_feed = Nt4PoseFeed::spawn(
            addr.to_string(),
            "limelight-front".into(),
            "botpose_wpiblue".into(),
            Nt4VisionKind::Limelight,
        );
        let pv_feed = Nt4PoseFeed::spawn(
            addr.to_string(),
            "cam_rear".into(),
            "robotPose".into(),
            Nt4VisionKind::PhotonVision,
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let ll = ll_feed.snapshot();
            let pv = pv_feed.snapshot();
            if ll.pose.valid && pv.pose.valid {
                assert!((ll.pose.reference_from_rig.translation[0] - 6.25).abs() < 1e-6);
                assert_eq!(ll.pose.inlier_tags, 2);
                assert!((pv.pose.reference_from_rig.translation[0] - 7.75).abs() < 1e-6);
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!(
            "timed out waiting for NT4 Limelight/PhotonVision feeds (ll={:?}, pv={:?})",
            ll_feed.snapshot(),
            pv_feed.snapshot()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_orion_test_board_feeds_peer_pose_and_imu_sources() {
        use orion::topics::{Field, FieldId, FieldType, OnSubscribe, SampleTime, TopicDecl};
        use orion_test_board::TestBoard;

        let board = TestBoard::start("helios-fusion-orion");
        let publisher_conn = board.connect("peer-raze").expect("connect publisher");

        let det_fields = [Field {
            name: "json",
            ty: FieldType::Text,
            unit: "",
            type_name: "",
        }];
        let mut det_pub = publisher_conn
            .declare(&TopicDecl {
                name: "helios-raze-peer.detections",
                fields: &det_fields,
                history: 4,
                expiry_ms: 0,
                max_payload: 8192,
                on_subscribe: OnSubscribe::Latest,
            })
            .expect("declare detections");
        let det_json = br#"{"timestamp_ns":555000,"robot_pose":{"valid":true,"x":8.4,"y":2.6,"z":0.0,"quat":[1,0,0,0],"inlier_tags":3,"ambiguity":0.02}}"#;
        det_pub
            .publish(FieldId(0), SampleTime::from_nanos(555_000), det_json)
            .expect("publish det");

        let imu_fields = [
            Field {
                name: "acceleration.z",
                ty: FieldType::Float,
                unit: "m/s^2",
                type_name: "",
            },
            Field {
                name: "angular_rate.z",
                ty: FieldType::Float,
                unit: "rad/s",
                type_name: "",
            },
        ];
        let mut imu_pub = publisher_conn
            .declare(&TopicDecl {
                name: "lemnos.imu.values",
                fields: &imu_fields,
                history: 4,
                expiry_ms: 0,
                max_payload: 64,
                on_subscribe: OnSubscribe::Latest,
            })
            .expect("declare imu");
        imu_pub
            .publish(
                FieldId(0),
                SampleTime::from_nanos(777_000),
                &9.81_f64.to_le_bytes(),
            )
            .expect("pub az");
        imu_pub
            .publish(
                FieldId(1),
                SampleTime::from_nanos(777_000),
                &0.45_f64.to_le_bytes(),
            )
            .expect("pub gz");

        let pose_feed = OrionPoseFeed::spawn(
            board.address().to_string(),
            "helios-raze-peer.detections".into(),
        );
        let imu_feed = OrionImuFeed::spawn(
            board.address().to_string(),
            "lemnos.imu.values".into(),
            String::new(),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let p = pose_feed.snapshot();
            let i = imu_feed.snapshot();
            if p.pose.valid && i.imu.valid {
                assert!((p.pose.reference_from_rig.translation[0] - 8.4).abs() < 1e-6);
                assert_eq!(p.pose.inlier_tags, 3);
                assert!((i.imu.az - 9.81).abs() < 1e-6);
                assert!((i.imu.gz - 0.45).abs() < 1e-6);
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!(
            "timed out waiting for Orion feeds (pose={:?}, imu={:?})",
            pose_feed.snapshot(),
            imu_feed.snapshot()
        );
    }
}
