//! Non-blocking background feeds for NT4 (Limelight / PhotonVision) and Orion (peer HeliOS/Raze/SystemCore).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use orion::topics::{Back, FieldId, FieldType, SampleTime, Subscriber};
use orion::{Address, Options, Orion, Patience};
use orion_msg_topics::Declare;
use orion_nt4::{
    Client as Nt4Client, ClientConfig, ClientEvent, DEFAULT_PORT, SubscribeOptions, TopicEvent,
    Value as Nt4Value,
};
use orion_wire::Decode;

use crate::types::{
    ExternalPose, ImuSample, OrientationSample, euler_to_quat, parse_limelight_botpose,
    parse_orion_detections_pose, parse_photonvision_double_pose, parse_wpilib_struct_pose3d,
};

/// Now on the clock frames and samples are stamped with (`CLOCK_MONOTONIC`).
fn now_ns() -> u64 {
    SampleTime::now().as_nanos()
}

/// Bare team numbers use Orion discovery just like explicit `team/6390` selectors.
/// A literal address stays literal, even if it is the conventional team address.
pub fn parse_nt4_endpoint(raw: &str) -> Option<(String, u16)> {
    let text = raw.trim();
    let (host, port) = match text.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') || host.ends_with(']') => {
            (host, port.parse().ok()?)
        }
        _ => (text, DEFAULT_PORT),
    };
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty() {
        return None;
    }
    let host = if host.bytes().all(|b| b.is_ascii_digit()) {
        format!("team/{host}")
    } else {
        host.to_owned()
    };
    orion_nt4::team_number(&host).ok()?;
    Some((host, port))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nt4VisionKind {
    Limelight,
    PhotonVision,
}

#[derive(Clone, Debug, Default)]
pub struct PoseSnapshot {
    pub pose: ExternalPose,
    pub connected: bool,
}

pub struct Nt4PoseFeed {
    key: (String, String, String, Nt4VisionKind),
    shared: Arc<Mutex<PoseSnapshot>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Nt4PoseFeed {
    pub fn spawn(server: String, table: String, pose_key: String, kind: Nt4VisionKind) -> Self {
        let shared = Arc::new(Mutex::new(PoseSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let key = (server.clone(), table.clone(), pose_key.clone(), kind);

        let worker_shared = Arc::clone(&shared);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("helios-nt4-pose".into())
            .spawn(move || {
                run_nt4_pose_worker(server, table, pose_key, kind, worker_shared, worker_stop);
            })
            .ok();

        Self {
            key,
            shared,
            stop,
            worker,
        }
    }

    pub fn matches(&self, server: &str, table: &str, pose_key: &str, kind: Nt4VisionKind) -> bool {
        self.key.0 == server && self.key.1 == table && self.key.2 == pose_key && self.key.3 == kind
    }

    pub fn snapshot(&self) -> PoseSnapshot {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for Nt4PoseFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn run_nt4_pose_worker(
    server: String,
    table: String,
    pose_key: String,
    kind: Nt4VisionKind,
    shared: Arc<Mutex<PoseSnapshot>>,
    stop: Arc<AtomicBool>,
) {
    let Some((host, port)) = parse_nt4_endpoint(&server) else {
        return;
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    else {
        return;
    };

    rt.block_on(async move {
        let mut cfg = ClientConfig::new(host, format!("helios-fusion-{}", table.trim_matches('/')));
        cfg.port = port;
        let mut client = Nt4Client::start(cfg);
        let handle = client.handle();

        let clean_table = table.trim_matches('/');
        let clean_key = pose_key.trim_matches('/');
        let prefix = match kind {
            Nt4VisionKind::Limelight => format!("/{clean_table}/"),
            Nt4VisionKind::PhotonVision => {
                if clean_table.starts_with("photonvision/") || clean_table == "photonvision" {
                    format!("/{clean_table}/")
                } else {
                    format!("/photonvision/{clean_table}/")
                }
            }
        };
        let target_topic = format!("{prefix}{clean_key}");
        let Ok(mut sub) = handle.subscribe(
            &[prefix.as_str()],
            SubscribeOptions {
                prefix: true,
                ..Default::default()
            },
        ) else {
            return;
        };

        let mut seq = 0_u64;
        let mut pv_has_target = true;
        let mut pv_tag_count = 1_u32;
        let mut pv_ambiguity = 0.05_f64;
        let mut pv_latency_ms = 0.0_f64;

        let mut tick = tokio::time::interval(Duration::from_millis(25));
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            tokio::select! {
                _ = tick.tick() => {}
                ev = client.next_event() => {
                    match ev {
                        Some(ClientEvent::Connected) => {
                            shared.lock().unwrap_or_else(|e| e.into_inner()).connected = true;
                        }
                        Some(ClientEvent::Disconnected { .. }) | None => {
                            shared.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
                            if ev.is_none() {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                ev = sub.next() => {
                    let Some(ev) = ev else { break };
                    if let TopicEvent::Value { name, value, .. } = ev {
                        match kind {
                            Nt4VisionKind::Limelight => {
                                if name == target_topic
                                    && let Nt4Value::DoubleArray(arr) = value
                                {
                                    seq = seq.wrapping_add(1);
                                    if let Some(pose) = parse_limelight_botpose(&arr, now_ns(), seq) {
                                        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                                        guard.connected = true;
                                        guard.pose = pose;
                                    }
                                }
                            }
                            Nt4VisionKind::PhotonVision => {
                                let suffix = name.strip_prefix(&prefix).unwrap_or(&name);
                                match suffix {
                                    "hasTarget" => {
                                        if let Nt4Value::Boolean(b) = value {
                                            pv_has_target = b;
                                            if !b {
                                                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                                                guard.pose.valid = false;
                                                guard.pose.inlier_tags = 0;
                                            }
                                        }
                                    }
                                    "latencyMillis" => {
                                        if let Nt4Value::Double(ms) = value && ms.is_finite() && ms >= 0.0 {
                                            pv_latency_ms = ms;
                                        }
                                    }
                                    "targetPoseAmbiguity" | "ambiguity" => {
                                        if let Nt4Value::Double(a) = value && a.is_finite() {
                                            pv_ambiguity = a;
                                        }
                                    }
                                    "tagCount" | "numTags" => {
                                        if let Nt4Value::Int(n) = value && n >= 0 {
                                            pv_tag_count = n as u32;
                                        }
                                    }
                                    other if other == clean_key => {
                                        seq = seq.wrapping_add(1);
                                        let ts_ns = now_ns().saturating_sub((pv_latency_ms * 1_000_000.0) as u64);
                                        let tags = if pv_has_target { pv_tag_count.max(1) } else { 0 };
                                        let parsed = match value {
                                            Nt4Value::Raw(bytes) => {
                                                parse_wpilib_struct_pose3d(&bytes, ts_ns, seq, tags, pv_ambiguity)
                                            }
                                            Nt4Value::DoubleArray(arr) => {
                                                parse_photonvision_double_pose(&arr, ts_ns, seq, tags, pv_ambiguity)
                                            }
                                            _ => None,
                                        };
                                        if let Some(pose) = parsed {
                                            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                                            guard.connected = true;
                                            guard.pose = pose;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
        drop(sub);
        drop(handle);
        drop(client);
    });
}

pub struct OrionPoseFeed {
    key: (String, String),
    shared: Arc<Mutex<PoseSnapshot>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl OrionPoseFeed {
    pub fn spawn(address: String, topic: String) -> Self {
        let shared = Arc::new(Mutex::new(PoseSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let key = (address.clone(), topic.clone());

        let worker_shared = Arc::clone(&shared);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("helios-orion-pose".into())
            .spawn(move || {
                run_orion_pose_worker(address, topic, worker_shared, worker_stop);
            })
            .ok();

        Self {
            key,
            shared,
            stop,
            worker,
        }
    }

    pub fn matches(&self, address: &str, topic: &str) -> bool {
        self.key.0 == address && self.key.1 == topic
    }

    pub fn snapshot(&self) -> PoseSnapshot {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for OrionPoseFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn parse_orion_address(raw: &str) -> Address {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Address::default();
    }
    trimmed.parse::<Address>().unwrap_or_else(|_| {
        format!("orion+tcp://{trimmed}")
            .parse::<Address>()
            .unwrap_or_default()
    })
}

fn drain_orion(orion: &Orion, max: usize) -> Result<(), orion::Error> {
    for _ in 0..max {
        if !orion.pump(Duration::ZERO)? {
            break;
        }
    }
    Ok(())
}

fn run_orion_pose_worker(
    address: String,
    topic: String,
    shared: Arc<Mutex<PoseSnapshot>>,
    stop: Arc<AtomicBool>,
) {
    let addr = parse_orion_address(&address);
    let mut seq = 0_u64;
    let mut backoff_ms = 200_u64;

    while !stop.load(Ordering::Relaxed) {
        let opts = Options {
            patience: Patience::Within(Duration::from_secs(2)),
            ..Options::default()
        };
        let Ok(orion) = Orion::connect_with(&addr, "helios-fusion-pose", opts) else {
            shared.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
            sleep_interruptible(Duration::from_millis(backoff_ms), &stop);
            backoff_ms = (backoff_ms * 2).min(4_000);
            continue;
        };
        backoff_ms = 200;
        let back = Back {
            within: Duration::ZERO,
            count: 1,
            after: None,
        };
        let Ok(mut sub) = orion
            .subscribe_back(&topic, &back)
            .or_else(|_| orion.subscribe(&topic))
        else {
            shared.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
            sleep_interruptible(Duration::from_millis(500), &stop);
            continue;
        };
        shared.lock().unwrap_or_else(|e| e.into_inner()).connected = true;

        let mut last_sample_seq: Option<u64> = None;
        let mut first_pass = true;
        while !stop.load(Ordering::Relaxed) {
            match orion.pump(Duration::from_millis(20)) {
                Ok(true) => {
                    if drain_orion(&orion, 128).is_err() {
                        shared.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
                        break;
                    }
                }
                Ok(false) if !first_pass => continue,
                Ok(false) => {}
                Err(_) => {
                    shared.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
                    break;
                }
            }
            first_pass = false;
            if let Some(sample) = sub.latest(FieldId(0))
                && last_sample_seq != Some(sample.seq)
            {
                last_sample_seq = Some(sample.seq);
                if let Ok(text) = std::str::from_utf8(sample.payload) {
                    seq = seq.wrapping_add(1);
                    let fallback = sample.time.as_nanos();
                    let ts = if fallback > 0 { fallback } else { now_ns() };
                    if let Some(pose) = parse_orion_detections_pose(text, ts, seq) {
                        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                        guard.connected = true;
                        guard.pose = pose;
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ImuOrientSnapshot {
    pub imu: ImuSample,
    pub orientation: OrientationSample,
    pub connected: bool,
}

pub struct OrionImuFeed {
    key: (String, String, String),
    shared: Arc<Mutex<ImuOrientSnapshot>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl OrionImuFeed {
    pub fn spawn(address: String, imu_topic: String, orientation_topic: String) -> Self {
        let shared = Arc::new(Mutex::new(ImuOrientSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let key = (
            address.clone(),
            imu_topic.clone(),
            orientation_topic.clone(),
        );

        let worker_shared = Arc::clone(&shared);
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("helios-orion-imu".into())
            .spawn(move || {
                run_orion_imu_worker(
                    address,
                    imu_topic,
                    orientation_topic,
                    worker_shared,
                    worker_stop,
                );
            })
            .ok();

        Self {
            key,
            shared,
            stop,
            worker,
        }
    }

    pub fn matches(&self, address: &str, imu_topic: &str, orientation_topic: &str) -> bool {
        self.key.0 == address && self.key.1 == imu_topic && self.key.2 == orientation_topic
    }

    pub fn snapshot(&self) -> ImuOrientSnapshot {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for OrionImuFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy)]
struct NumericSlot {
    id: FieldId,
    ty: FieldType,
}

impl NumericSlot {
    #[inline]
    fn read(self, sub: &mut Subscriber, newest_ns: &mut u64, any: &mut bool) -> Option<f64> {
        let sample = sub.latest(self.id)?;
        *newest_ns = (*newest_ns).max(sample.time.as_nanos());
        let num = match self.ty {
            FieldType::Float => sample.payload.try_into().ok().map(f64::from_le_bytes),
            FieldType::Int => sample
                .payload
                .try_into()
                .ok()
                .map(|b| i64::from_le_bytes(b) as f64),
            _ => None,
        }?;
        if num.is_finite() {
            *any = true;
            Some(num)
        } else {
            None
        }
    }
}

#[derive(Default)]
struct ImuFieldMap {
    resolved: bool,
    ax: Option<NumericSlot>,
    ay: Option<NumericSlot>,
    az: Option<NumericSlot>,
    gx: Option<NumericSlot>,
    gy: Option<NumericSlot>,
    gz: Option<NumericSlot>,
    temp_c: Option<NumericSlot>,
}

impl ImuFieldMap {
    fn resolve(&mut self, sub: &mut Subscriber) {
        if self.resolved {
            return;
        }
        let ok = sub.with_declaration(|decl| {
            let Some(parsed) = decl.and_then(|bytes| Declare::decode(bytes).ok()) else {
                return false;
            };
            let matches_any =
                |name: &str, keys: &[&str]| keys.iter().any(|k| name.eq_ignore_ascii_case(k));
            for (idx, field) in parsed.fields.iter().flatten().enumerate() {
                if !matches!(field.ty, FieldType::Float | FieldType::Int) {
                    continue;
                }
                let slot = NumericSlot {
                    id: FieldId(idx as u16),
                    ty: field.ty,
                };
                if self.ax.is_none()
                    && matches_any(field.name, &["acceleration.x", "accel_x", "accel.x", "ax"])
                {
                    self.ax = Some(slot);
                } else if self.ay.is_none()
                    && matches_any(field.name, &["acceleration.y", "accel_y", "accel.y", "ay"])
                {
                    self.ay = Some(slot);
                } else if self.az.is_none()
                    && matches_any(field.name, &["acceleration.z", "accel_z", "accel.z", "az"])
                {
                    self.az = Some(slot);
                } else if self.gx.is_none()
                    && matches_any(field.name, &["angular_rate.x", "gyro_x", "gyro.x", "gx"])
                {
                    self.gx = Some(slot);
                } else if self.gy.is_none()
                    && matches_any(field.name, &["angular_rate.y", "gyro_y", "gyro.y", "gy"])
                {
                    self.gy = Some(slot);
                } else if self.gz.is_none()
                    && matches_any(field.name, &["angular_rate.z", "gyro_z", "gyro.z", "gz"])
                {
                    self.gz = Some(slot);
                } else if self.temp_c.is_none()
                    && matches_any(field.name, &["temperature", "temp_c", "die_temp"])
                {
                    self.temp_c = Some(slot);
                }
            }
            true
        });
        if ok {
            self.resolved = true;
        }
    }

    fn read(&mut self, sub: &mut Subscriber) -> Option<(u64, ImuSample)> {
        self.resolve(sub);
        if !self.resolved {
            return None;
        }
        let mut ts = 0_u64;
        let mut any = false;
        let ax = self
            .ax
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        let ay = self
            .ay
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        let az = self
            .az
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        let gx = self
            .gx
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        let gy = self
            .gy
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        let gz = self
            .gz
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        let temp_c = self
            .temp_c
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        if !any {
            return None;
        }
        Some((
            ts,
            ImuSample {
                timestamp_ns: if ts > 0 { ts } else { now_ns() },
                ax,
                ay,
                az,
                gx,
                gy,
                gz,
                temp_c,
                valid: true,
            },
        ))
    }
}

#[derive(Default)]
struct OriFieldMap {
    resolved: bool,
    roll: Option<NumericSlot>,
    pitch: Option<NumericSlot>,
    yaw: Option<NumericSlot>,
    qw: Option<NumericSlot>,
    qx: Option<NumericSlot>,
    qy: Option<NumericSlot>,
    qz: Option<NumericSlot>,
}

impl OriFieldMap {
    fn resolve(&mut self, sub: &mut Subscriber) {
        if self.resolved {
            return;
        }
        let ok = sub.with_declaration(|decl| {
            let Some(parsed) = decl.and_then(|bytes| Declare::decode(bytes).ok()) else {
                return false;
            };
            let matches_any =
                |name: &str, keys: &[&str]| keys.iter().any(|k| name.eq_ignore_ascii_case(k));
            for (idx, field) in parsed.fields.iter().flatten().enumerate() {
                if !matches!(field.ty, FieldType::Float | FieldType::Int) {
                    continue;
                }
                let slot = NumericSlot {
                    id: FieldId(idx as u16),
                    ty: field.ty,
                };
                if self.roll.is_none() && matches_any(field.name, &["roll", "roll_rad"]) {
                    self.roll = Some(slot);
                } else if self.pitch.is_none() && matches_any(field.name, &["pitch", "pitch_rad"]) {
                    self.pitch = Some(slot);
                } else if self.yaw.is_none() && matches_any(field.name, &["yaw", "yaw_rad"]) {
                    self.yaw = Some(slot);
                } else if self.qw.is_none()
                    && matches_any(field.name, &["quaternion.w", "qw", "orientation.w"])
                {
                    self.qw = Some(slot);
                } else if self.qx.is_none()
                    && matches_any(field.name, &["quaternion.x", "qx", "orientation.x"])
                {
                    self.qx = Some(slot);
                } else if self.qy.is_none()
                    && matches_any(field.name, &["quaternion.y", "qy", "orientation.y"])
                {
                    self.qy = Some(slot);
                } else if self.qz.is_none()
                    && matches_any(field.name, &["quaternion.z", "qz", "orientation.z"])
                {
                    self.qz = Some(slot);
                }
            }
            true
        });
        if ok {
            self.resolved = true;
        }
    }

    fn read(&mut self, sub: &mut Subscriber) -> Option<(u64, OrientationSample)> {
        self.resolve(sub);
        if !self.resolved {
            return None;
        }
        let mut ts = 0_u64;
        let mut any = false;
        let roll = self
            .roll
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        let pitch = self
            .pitch
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        let yaw = self
            .yaw
            .and_then(|s| s.read(sub, &mut ts, &mut any))
            .unwrap_or(0.0);
        let (qw, qx, qy, qz) = match (
            self.qw.and_then(|s| s.read(sub, &mut ts, &mut any)),
            self.qx.and_then(|s| s.read(sub, &mut ts, &mut any)),
            self.qy.and_then(|s| s.read(sub, &mut ts, &mut any)),
            self.qz.and_then(|s| s.read(sub, &mut ts, &mut any)),
        ) {
            (Some(w), Some(x), Some(y), Some(z)) => (w, x, y, z),
            _ => euler_to_quat(roll, pitch, yaw),
        };
        if !any {
            return None;
        }
        Some((
            ts,
            OrientationSample {
                timestamp_ns: if ts > 0 { ts } else { now_ns() },
                qw,
                qx,
                qy,
                qz,
                roll,
                pitch,
                yaw,
                valid: true,
            },
        ))
    }
}

fn run_orion_imu_worker(
    address: String,
    imu_topic: String,
    orientation_topic: String,
    shared: Arc<Mutex<ImuOrientSnapshot>>,
    stop: Arc<AtomicBool>,
) {
    let addr = parse_orion_address(&address);
    let mut backoff_ms = 200_u64;

    while !stop.load(Ordering::Relaxed) {
        let opts = Options {
            patience: Patience::Within(Duration::from_secs(2)),
            ..Options::default()
        };
        let Ok(orion) = Orion::connect_with(&addr, "helios-fusion-imu", opts) else {
            shared.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
            sleep_interruptible(Duration::from_millis(backoff_ms), &stop);
            backoff_ms = (backoff_ms * 2).min(4_000);
            continue;
        };
        backoff_ms = 200;
        let back = Back {
            within: Duration::ZERO,
            count: 1,
            after: None,
        };
        let mut imu_sub = if imu_topic.trim().is_empty() {
            None
        } else {
            orion
                .subscribe_back(&imu_topic, &back)
                .or_else(|_| orion.subscribe(&imu_topic))
                .ok()
        };
        let mut ori_sub = if orientation_topic.trim().is_empty() {
            None
        } else {
            orion
                .subscribe_back(&orientation_topic, &back)
                .or_else(|_| orion.subscribe(&orientation_topic))
                .ok()
        };
        shared.lock().unwrap_or_else(|e| e.into_inner()).connected = true;

        let mut imu_map = ImuFieldMap::default();
        let mut ori_map = OriFieldMap::default();
        let mut last_imu_ts = 0_u64;
        let mut last_ori_ts = 0_u64;
        let mut need_initial_read = true;

        while !stop.load(Ordering::Relaxed) {
            match orion.pump(Duration::from_millis(10)) {
                Ok(true) => {
                    if drain_orion(&orion, 64).is_err() {
                        shared.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
                        break;
                    }
                }
                Ok(false) if !need_initial_read => continue,
                Ok(false) => {}
                Err(_) => {
                    shared.lock().unwrap_or_else(|e| e.into_inner()).connected = false;
                    break;
                }
            }
            need_initial_read = false;
            let next_imu = imu_sub.as_mut().and_then(|sub| {
                let (ts, sample) = imu_map.read(sub)?;
                if ts > 0 && ts == last_imu_ts {
                    return None;
                }
                last_imu_ts = ts;
                Some(sample)
            });
            let next_ori = ori_sub.as_mut().and_then(|sub| {
                let (ts, sample) = ori_map.read(sub)?;
                if ts > 0 && ts == last_ori_ts {
                    return None;
                }
                last_ori_ts = ts;
                Some(sample)
            });
            if next_imu.is_some() || next_ori.is_some() {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                guard.connected = true;
                if let Some(imu) = next_imu {
                    guard.imu = imu;
                }
                if let Some(ori) = next_ori {
                    guard.orientation = ori;
                }
            }
        }
    }
}

fn sleep_interruptible(total: Duration, stop: &AtomicBool) {
    let step = Duration::from_millis(25);
    let mut rem = total;
    while !rem.is_zero() && !stop.load(Ordering::Relaxed) {
        let s = rem.min(step);
        thread::sleep(s);
        rem = rem.saturating_sub(s);
    }
}
