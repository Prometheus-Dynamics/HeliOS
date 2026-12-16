use std::fs;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use orion::actions::{ActionDecl, Admits, Outcome, Policy, Registration, Request, Target};
use orion::provider::ResourceState;
use orion::records::{RecordClass, RecordEntry};
use orion::topics::{
    Back, Field, FieldId, FieldType, OnSubscribe, Publisher, SampleTime, Subscriber, TopicDecl,
};
use orion::types::{HlcTimestamp, ResourceName};
use orion::{Address, Options, Orion, Patience};
use orion_msg_records::{Offered, ResourceDescription, ResourceRecord};
use orion_wire::body::encode_fields;
use orion_wire::{Bytes, List};
use serde_json::{Value, json};
use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_jpeg::{JpegEncoder, PlanarInput};
use styx_socket::{Limits, Producer, ProducerConfig};

use crate::config::{LensModel, Pose6D, SimScene, SimState};
use crate::render::SimRenderer;

#[derive(Clone)]
pub struct HardwarePaths {
    pub orion_sock: PathBuf,
    pub styx_dir: PathBuf,
}

pub fn spawn_hardware_threads(
    paths: HardwarePaths,
    state: Arc<Mutex<SimState>>,
) -> Vec<thread::JoinHandle<()>> {
    let h_cam = {
        let p = paths.clone();
        let st = Arc::clone(&state);
        thread::Builder::new()
            .name("sim-camera-render".into())
            .spawn(move || run_camera_render_loop(p, st))
            .expect("spawn sim camera thread")
    };
    let h_orion = {
        let p = paths;
        let st = state;
        thread::Builder::new()
            .name("sim-orion-hw".into())
            .spawn(move || run_orion_hw_loop(p, st))
            .expect("spawn sim orion thread")
    };
    vec![h_cam, h_orion]
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes to valid `ts`.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec.max(0) as u64) * 1_000_000_000 + (ts.tv_nsec.max(0) as u64)
}

fn wall_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}

struct StreamEndpoint {
    sock_path: PathBuf,
    listener: UnixListener,
    producer: Producer,
    w: u32,
    h: u32,
}

impl StreamEndpoint {
    fn open(sock_path: PathBuf, w: u32, h: u32) -> Self {
        if let Some(parent) = sock_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind styx sim socket");
        listener.set_nonblocking(true).ok();
        let payload = (w * h * 3 / 2) as usize;
        let producer = Producer::new(ProducerConfig {
            payload,
            buffers: 8,
            history: 16,
        })
        .expect("create styx producer");
        Self {
            sock_path,
            listener,
            producer,
            w,
            h,
        }
    }

    fn accept_waiting(&mut self) {
        while let Ok((stream, _)) = self.listener.accept() {
            let _ = self.producer.accept(
                stream,
                Limits {
                    max_held: 4,
                    max_hold: None,
                },
            );
        }
    }

    fn publish_nv12(&mut self, seq: u64, ts_ns: u64, nv12: &[u8]) {
        self.accept_waiting();
        let Some(res) = Resolution::new(self.w, self.h) else {
            return;
        };
        let format = MediaFormat::new(FourCc::NV12, res, ColorSpace::Bt601, ColorRange::Full);
        let Ok(layouts) = packed_layouts(FourCc::NV12, self.w, self.h, None, None) else {
            return;
        };
        let entry = FrameEntry::new(seq, ts_ns, format, layouts);
        if let Ok(mut lease) = self.producer.begin(entry) {
            if let Some(mut w) = lease.write() {
                let dst = w.bytes();
                let n = dst.len().min(nv12.len());
                dst[..n].copy_from_slice(&nv12[..n]);
            }
            let _ = self.producer.publish(lease);
        }
    }
}

impl Drop for StreamEndpoint {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock_path);
    }
}

/// Latest rendered preview JPEG waiting for the Orion thread to publish.
struct SharedPreview {
    latest: Mutex<Option<Vec<u8>>>,
}

static PREVIEW_SLOT: std::sync::OnceLock<Arc<SharedPreview>> = std::sync::OnceLock::new();

fn preview_slot() -> &'static Arc<SharedPreview> {
    PREVIEW_SLOT.get_or_init(|| {
        Arc::new(SharedPreview {
            latest: Mutex::new(None),
        })
    })
}

fn run_camera_render_loop(paths: HardwarePaths, state: Arc<Mutex<SimState>>) {
    let isp0_path = paths.styx_dir.join("cam0.isp0.sock");
    let isp1_path = paths.styx_dir.join("cam0.isp1.sock");

    let (mut cur_w0, mut cur_h0, mut cur_w1, mut cur_h1) = {
        let g = state.lock().unwrap_or_else(|e| e.into_inner());
        let (w1, h1) = g.config.isp1_size();
        (g.config.width, g.config.height, w1, h1)
    };
    let mut ep0 = StreamEndpoint::open(isp0_path.clone(), cur_w0, cur_h0);
    let mut ep1 = StreamEndpoint::open(isp1_path.clone(), cur_w1, cur_h1);

    let mut renderer = SimRenderer::new();
    let mut jpeg_enc = JpegEncoder::new(70);
    let mut jpeg_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut last_quality = 70u8;
    let mut last_preview_at = Instant::now() - Duration::from_secs(1);
    let mut seq = 0u64;
    let mut fps_window_start = Instant::now();
    let mut fps_window_frames = 0u64;

    loop {
        let loop_start = Instant::now();
        let (snapshot, w0, h0, w1, h1, fps, elapsed_s, pq, pf_ms, isp0_on, isp1_on, stop) = {
            let g = state.lock().unwrap_or_else(|e| e.into_inner());
            let (w1, h1) = g.config.isp1_size();
            let stop = g.stop.load(Ordering::Relaxed);
            let elapsed_s = g.started.elapsed().as_secs_f64();
            let pq = g.preview_quality.clamp(10, 95);
            let pf_ms = (1_000_000 / g.preview_fps_milli.max(1000)).max(8);
            // Cheap clone of metadata via SimState snapshot holder:
            let clone_state = SimState {
                config: g.config.clone(),
                calibrations_dir: None,
                controls_seq: g.controls_seq,
                mode_switches: g.mode_switches,
                isp_changes: g.isp_changes,
                auto_exposure: g.auto_exposure,
                brightness: g.brightness,
                contrast: g.contrast,
                saturation: g.saturation,
                sharpness: g.sharpness,
                wb_mode: g.wb_mode.clone(),
                red_gain: g.red_gain,
                blue_gain: g.blue_gain,
                colour_temperature: g.colour_temperature,
                flicker: g.flicker.clone(),
                ae_target: g.ae_target,
                preview_fps_milli: g.preview_fps_milli,
                preview_max_width: g.preview_max_width,
                preview_quality: g.preview_quality,
                isp0_enabled: g.isp0_enabled,
                isp1_enabled: g.isp1_enabled,
                led_ring: Vec::new(),
                external_frame: g
                    .external_frame
                    .as_ref()
                    .map(|e| crate::config::ExternalFrame {
                        width: e.width,
                        height: e.height,
                        rgb: e.rgb.clone(),
                        updated: e.updated,
                    }),
                frame_count: g.frame_count,
                fps_actual: g.fps_actual,
                orion_addr: String::new(),
                http_url: String::new(),
                sim_url: String::new(),
                children: Vec::new(),
                started: g.started,
                stop: Arc::clone(&g.stop),
            };
            (
                clone_state,
                g.config.width,
                g.config.height,
                w1,
                h1,
                g.config.fps,
                elapsed_s,
                pq,
                pf_ms,
                g.isp0_enabled,
                g.isp1_enabled,
                stop,
            )
        };
        if stop {
            break;
        }
        if (w0, h0) != (cur_w0, cur_h0) {
            cur_w0 = w0;
            cur_h0 = h0;
            drop(ep0);
            ep0 = StreamEndpoint::open(isp0_path.clone(), cur_w0, cur_h0);
        }
        if (w1, h1) != (cur_w1, cur_h1) {
            cur_w1 = w1;
            cur_h1 = h1;
            drop(ep1);
            ep1 = StreamEndpoint::open(isp1_path.clone(), cur_w1, cur_h1);
        }

        renderer.render_into(&snapshot, elapsed_s, w0, h0, w1, h1);
        seq = seq.wrapping_add(1);
        let ts_ns = monotonic_ns();
        if isp0_on {
            ep0.publish_nv12(seq, ts_ns, &renderer.nv12_0);
        }
        if isp1_on {
            ep1.publish_nv12(seq, ts_ns, &renderer.nv12_1);
        }

        if last_preview_at.elapsed() >= Duration::from_millis(u64::from(pf_ms)) {
            last_preview_at = Instant::now();
            if pq != last_quality {
                jpeg_enc = JpegEncoder::new(pq);
                last_quality = pq;
            }
            let pw = w1 as usize;
            let ph = h1 as usize;
            let py_len = pw * ph;
            if renderer.nv12_1.len() >= py_len + py_len / 2 {
                let (y, uv) = renderer.nv12_1.split_at(py_len);
                let planar = PlanarInput::Nv12 {
                    y,
                    uv,
                    width: pw,
                    height: ph,
                    y_stride: pw,
                    uv_stride: pw,
                };
                jpeg_buf.clear();
                if jpeg_enc.encode(&planar, &mut jpeg_buf).is_ok() {
                    let spv1 = build_spv1_v2(
                        w1,
                        h1,
                        ts_ns,
                        seq,
                        (fps * 1000.0).round() as u32,
                        snapshot.config.exposure_us,
                        (10.0_f64.powf(snapshot.config.gain_db / 20.0) * 1000.0).round() as u32,
                        wall_ns(),
                        &jpeg_buf,
                    );
                    *preview_slot()
                        .latest
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(spv1);
                }
            }
        }

        fps_window_frames += 1;
        let dt_win = fps_window_start.elapsed().as_secs_f64();
        {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            g.frame_count = seq;
            if dt_win >= 0.5 {
                g.fps_actual = fps_window_frames as f64 / dt_win;
                fps_window_start = Instant::now();
                fps_window_frames = 0;
            }
        }

        let target = Duration::from_secs_f64(1.0 / fps.clamp(1.0, 240.0));
        let spent = loop_start.elapsed();
        if spent < target {
            std::thread::sleep(target - spent);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_spv1_v2(
    w: u32,
    h: u32,
    ts_ns: u64,
    seq: u64,
    fps_milli: u32,
    exposure_us: u32,
    gain_milli: u32,
    captured_ns: u64,
    jpeg: &[u8],
) -> Vec<u8> {
    let mut out = vec![0u8; 64 + jpeg.len()];
    out[0..4].copy_from_slice(b"SPV1");
    out[4..6].copy_from_slice(&2u16.to_le_bytes());
    out[6..8].copy_from_slice(&64u16.to_le_bytes());
    out[8..12].copy_from_slice(&w.to_le_bytes());
    out[12..16].copy_from_slice(&h.to_le_bytes());
    out[16..24].copy_from_slice(&ts_ns.to_le_bytes());
    out[24..32].copy_from_slice(&seq.to_le_bytes());
    out[40..44].copy_from_slice(&fps_milli.to_le_bytes());
    out[44..48].copy_from_slice(&exposure_us.to_le_bytes());
    out[48..52].copy_from_slice(&gain_milli.to_le_bytes());
    out[52..56].copy_from_slice(&(jpeg.len() as u32).to_le_bytes());
    out[56..64].copy_from_slice(&captured_ns.to_le_bytes());
    out[64..].copy_from_slice(jpeg);
    out
}

const fn field_f(name: &'static str) -> Field<'static> {
    Field {
        name,
        ty: FieldType::Float,
        unit: "",
        type_name: "",
    }
}

const fn field_t(name: &'static str) -> Field<'static> {
    Field {
        name,
        ty: FieldType::Text,
        unit: "",
        type_name: "",
    }
}

const fn field_i(name: &'static str) -> Field<'static> {
    Field {
        name,
        ty: FieldType::Int,
        unit: "",
        type_name: "",
    }
}

const fn field_bytes(name: &'static str) -> Field<'static> {
    Field {
        name,
        ty: FieldType::Bytes,
        unit: "",
        type_name: "",
    }
}

fn declare_latest(
    orion: &Orion,
    name: &str,
    fields: &[Field<'_>],
    max_payload: u32,
) -> Result<Publisher, String> {
    orion
        .declare(&TopicDecl {
            name,
            fields,
            history: 2,
            expiry_ms: 0,
            max_payload,
            on_subscribe: OnSubscribe::Latest,
        })
        .or_else(|_| {
            orion.declare(&TopicDecl {
                name,
                fields,
                history: 2,
                expiry_ms: 0,
                max_payload,
                on_subscribe: OnSubscribe::FromNow,
            })
        })
        .map_err(|e| format!("declare {name}: {e}"))
}

fn write_resource_record(
    orion: &Orion,
    name: &str,
    kind: &str,
    topics: &[&str],
    actions: &[&str],
    state: ResourceState,
) -> Result<(), String> {
    let rname: ResourceName = name
        .parse()
        .map_err(|e| format!("resource name {name}: {e}"))?;
    let t_list: Vec<Offered<'_>> = topics.iter().map(|&n| Offered { name: n }).collect();
    let a_list: Vec<Offered<'_>> = actions.iter().map(|&n| Offered { name: n }).collect();
    let desc = ResourceDescription {
        topics: List::new(&t_list),
        actions: List::new(&a_list),
        labels: List::default(),
    };
    let mut attrs = vec![0u8; 4096];
    let alen = encode_fields(&desc, &mut attrs).map_err(|e| format!("encode desc: {e}"))?;
    let node = orion.welcomed().node;
    let rec = ResourceRecord {
        name: rname,
        kind,
        node,
        state,
        attributes: Bytes(&attrs[..alen]),
    };
    let mut val = vec![0u8; alen + 512];
    let vlen = encode_fields(&rec, &mut val).map_err(|e| format!("encode record: {e}"))?;
    orion
        .records()
        .put(&[RecordEntry {
            class: RecordClass::Resource,
            key: name,
            stamp: HlcTimestamp::ZERO,
            deleted: false,
            value: Bytes(&val[..vlen]),
        }])
        .map(|_| ())
        .map_err(|e| format!("put resource {name}: {e}"))?;
    Ok(())
}

fn run_orion_hw_loop(paths: HardwarePaths, state: Arc<Mutex<SimState>>) {
    let Ok(addr) = format!("unix:{}", paths.orion_sock.display()).parse::<Address>() else {
        return;
    };
    loop {
        if state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop
            .load(Ordering::Relaxed)
        {
            break;
        }
        let opts = Options {
            patience: Patience::Within(Duration::from_secs(2)),
            ..Options::default()
        };
        let Ok(orion) = Orion::connect_with(&addr, "helios-sim-hw", opts) else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        if let Err(err) = serve_orion_session(&orion, &paths, &state) {
            eprintln!("helios-sim: orion hw session ended: {err}");
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn serve_orion_session(
    orion: &Orion,
    paths: &HardwarePaths,
    state: &Arc<Mutex<SimState>>,
) -> Result<(), String> {
    let node = orion.welcomed().node;
    let policy = Policy::new(Admits::LOCAL.and(Admits::OPERATOR).and(Admits::PEER));

    // Declare topics
    let mut pub_cameras = declare_latest(
        orion,
        "styx.cameras",
        &[
            field_i("generation"),
            field_i("count"),
            field_t("cameras_json"),
        ],
        32 * 1024,
    )?;
    let mut pub_cam_status = declare_latest(
        orion,
        "styx.cam0.status",
        &[
            field_t("state"),
            field_t("health"),
            field_i("frames"),
            field_i("controls_seq"),
        ],
        512,
    )?;
    let mut pub_preview = orion
        .declare(&TopicDecl {
            name: "styx.cam0.preview",
            fields: &[field_bytes("frame")],
            history: 4,
            expiry_ms: 0,
            max_payload: 512 * 1024,
            on_subscribe: OnSubscribe::Latest,
        })
        .map_err(|e| format!("declare preview: {e}"))?;

    let mut pub_imu = declare_latest(
        orion,
        "lemnos.imu0.values",
        &[
            field_f("ax"),
            field_f("ay"),
            field_f("az"),
            field_f("gx"),
            field_f("gy"),
            field_f("gz"),
        ],
        256,
    )?;
    let mut pub_imu_status = declare_latest(
        orion,
        "lemnos.imu0.status",
        &[field_t("state"), field_t("health")],
        128,
    )?;

    let mut pub_orient = declare_latest(
        orion,
        "lemnos.orientation.values",
        &[
            field_f("qw"),
            field_f("qx"),
            field_f("qy"),
            field_f("qz"),
            field_f("yaw_deg"),
            field_f("pitch_deg"),
            field_f("roll_deg"),
        ],
        256,
    )?;
    let mut pub_orient_status = declare_latest(
        orion,
        "lemnos.orientation.status",
        &[field_t("state"), field_t("health")],
        128,
    )?;

    let mut pub_led = declare_latest(orion, "lemnos.led0.values", &[field_i("pixel_count")], 128)?;
    let mut pub_led_status = declare_latest(
        orion,
        "lemnos.led0.status",
        &[field_t("state"), field_t("health")],
        128,
    )?;

    let mut pub_stats = declare_latest(
        orion,
        "lemnos.stats.values",
        &[
            field_f("cpu_percent"),
            field_f("mem_used_kib"),
            field_f("mem_total_kib"),
            field_f("temp_c"),
        ],
        256,
    )?;
    let mut pub_stats_status = declare_latest(
        orion,
        "lemnos.stats.status",
        &[field_t("state"), field_t("health")],
        128,
    )?;

    // Register Styx node actions & Lemnos device call actions onto a shared Registration.
    let mut reg: Option<Registration> = None;
    for (aname, desc) in [
        ("styx.list", "List cameras"),
        ("styx.modes", "List modes"),
        ("styx.switch_mode", "Switch mode"),
        ("styx.controls", "List controls"),
        ("styx.set_control", "Set control"),
        ("styx.set_preview", "Tune preview"),
        ("styx.set_isp_outputs", "Configure ISP outputs"),
        ("styx.record.status", "Recording status"),
    ] {
        let r = orion
            .register_action(
                &ActionDecl {
                    name: aname,
                    target: Target::Node(node.clone()),
                    description: desc,
                },
                policy,
            )
            .map_err(|e| format!("register {aname}: {e}"))?;
        if reg.is_none() {
            reg = Some(r);
        }
    }
    for res_name in [
        "lemnos.imu0",
        "lemnos.orientation",
        "lemnos.led0",
        "lemnos.stats",
    ] {
        let rn: ResourceName = res_name.parse().expect("valid res name");
        let aname = format!("{res_name}.call");
        let r = orion
            .register_action(
                &ActionDecl {
                    name: &aname,
                    target: Target::Resource(rn),
                    description: "Lemnos device method",
                },
                policy,
            )
            .map_err(|e| format!("register {aname}: {e}"))?;
        if reg.is_none() {
            reg = Some(r);
        }
    }
    let mut reg = reg.ok_or("no actions registered")?;

    // Write resource records so helios-api discovers virtual hardware & styx camera.
    write_resource_record(
        orion,
        "styx.cam0",
        "styx.camera",
        &["styx.cam0.status", "styx.cam0.preview"],
        &[
            "styx.list",
            "styx.modes",
            "styx.controls",
            "styx.set_control",
            "styx.switch_mode",
            "styx.set_preview",
            "styx.set_isp_outputs",
            "styx.record.status",
        ],
        ResourceState::Ready,
    )?;
    write_resource_record(
        orion,
        "lemnos.imu0",
        "lemnos.device",
        &["lemnos.imu0.values", "lemnos.imu0.status"],
        &["lemnos.imu0.call"],
        ResourceState::Ready,
    )?;
    write_resource_record(
        orion,
        "lemnos.orientation",
        "lemnos.device",
        &["lemnos.orientation.values", "lemnos.orientation.status"],
        &["lemnos.orientation.call"],
        ResourceState::Ready,
    )?;
    write_resource_record(
        orion,
        "lemnos.led0",
        "lemnos.device",
        &["lemnos.led0.values", "lemnos.led0.status"],
        &["lemnos.led0.call"],
        ResourceState::Ready,
    )?;
    write_resource_record(
        orion,
        "lemnos.stats",
        "lemnos.device",
        &["lemnos.stats.values", "lemnos.stats.status"],
        &["lemnos.stats.call"],
        ResourceState::Ready,
    )?;

    // Seed static device fields immediately.
    let t0 = SampleTime::from_nanos(monotonic_ns());
    let _ = pub_imu_status.publish(FieldId(0), t0, b"running");
    let _ = pub_imu_status.publish(FieldId(1), t0, b"ok");
    let _ = pub_orient_status.publish(FieldId(0), t0, b"running");
    let _ = pub_orient_status.publish(FieldId(1), t0, b"ok");
    let _ = pub_led.publish(FieldId(0), t0, &16i64.to_le_bytes());
    let _ = pub_led_status.publish(FieldId(0), t0, b"running");
    let _ = pub_led_status.publish(FieldId(1), t0, b"ok");
    let _ = pub_stats_status.publish(FieldId(0), t0, b"running");
    let _ = pub_stats_status.publish(FieldId(1), t0, b"ok");

    // Subscribe to PDLib SimCamera control topics (`sim.robot_pose`, `sim.camera_pose`, `sim.sensor_config`).
    let mut sub_robot_pose = subscribe_sim(orion, "sim.robot_pose");
    let mut sub_cam_pose = subscribe_sim(orion, "sim.camera_pose");
    let mut sub_sensor_cfg = subscribe_sim(orion, "sim.sensor_config");
    let mut last_rp_seq = None;
    let mut last_cp_seq = None;
    let mut last_sc_seq = None;

    let mut cam_gen = 1i64;
    let mut last_seq_seen = 0u64;
    let mut last_cam_pub = Instant::now() - Duration::from_secs(1);
    let mut last_imu_pub = Instant::now() - Duration::from_secs(1);
    let mut last_prev_yaw = 0.0f64;

    loop {
        if state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop
            .load(Ordering::Relaxed)
        {
            return Ok(());
        }

        while orion.pump(Duration::ZERO).map_err(|e| e.to_string())? {}

        // Consume PDLib SimCamera topic updates
        consume_sim_pose(&mut sub_robot_pose, &mut last_rp_seq, |val| {
            if let Some(rp) = Pose6D::from_value(&val) {
                let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                g.config.robot_pose = rp;
                g.config.motion = crate::config::SimMotion::PoseDriven;
                g.controls_seq += 1;
            }
        });
        consume_sim_pose(&mut sub_cam_pose, &mut last_cp_seq, |val| {
            if let Some(cp) = Pose6D::from_value(&val) {
                let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                if val.get("frame").and_then(Value::as_str) == Some("world") {
                    g.config.robot_pose = cp;
                    g.config.motion = crate::config::SimMotion::PoseDriven;
                } else {
                    g.config.camera_pose = cp;
                }
                g.controls_seq += 1;
            }
        });
        consume_sim_pose(&mut sub_sensor_cfg, &mut last_sc_seq, |val| {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(w) = val.get("width").and_then(Value::as_u64) {
                g.config.width = w as u32;
            }
            if let Some(h) = val.get("height").and_then(Value::as_u64) {
                g.config.height = h as u32;
            }
            if let Some(fps) = val.get("fps").and_then(Value::as_f64) {
                g.config.fps = fps;
            }
            if let Some(hfov) = val.get("hfov_deg").and_then(Value::as_f64) {
                g.config.hfov_deg = hfov;
            }
            if let Some(lens) = val.get("lens_model").and_then(Value::as_str)
                && let Ok(parsed) = LensModel::parse(lens)
            {
                g.config.lens_model = parsed;
            }
            if let Some(exp) = val.get("exposure_us").and_then(Value::as_f64) {
                g.config.exposure_us = exp.round().max(20.0) as u32;
            }
            if let Some(gain) = val.get("gain_db").and_then(Value::as_f64) {
                g.config.gain_db = gain;
            }
            if let Some(scene) = val.get("scene").and_then(Value::as_str)
                && let Ok(parsed) = SimScene::parse(scene)
            {
                g.config.scene = parsed;
            }
            g.config.sanitize();
            g.controls_seq += 1;
        });

        // Drain incoming actions cleanly without blocking frame/IMU publishing.
        while let Some(Request::Run {
            call, name, args, ..
        }) = reg.wait(Duration::ZERO).map_err(|e| e.to_string())?
        {
            let res = dispatch_action(&name, &args, paths, state);
            match res {
                Ok(out) => {
                    let _ = reg.finish(call, Outcome::Succeeded, &out, "");
                }
                Err(detail) => {
                    let _ = reg.finish(call, Outcome::Failed, &[], &detail);
                }
            }
        }

        // Publish latest preview frame if ready.
        if let Some(spv1) = preview_slot()
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let ts = SampleTime::from_nanos(monotonic_ns());
            let _ = pub_preview.publish(FieldId(0), ts, &spv1);
        }

        // Publish 50 Hz IMU / orientation / stats
        if last_imu_pub.elapsed() >= Duration::from_millis(20) {
            let dt = last_imu_pub.elapsed().as_secs_f64().max(1e-3);
            last_imu_pub = Instant::now();
            let (pose, elapsed_s, fps) = {
                let g = state.lock().unwrap_or_else(|e| e.into_inner());
                let el = g.started.elapsed().as_secs_f64();
                (g.effective_robot_pose(el), el, g.fps_actual)
            };
            let _ = elapsed_s;
            let [qw, qx, qy, qz] = euler_deg_to_quat(pose.roll_deg, pose.pitch_deg, pose.yaw_deg);
            let gz = (pose.yaw_deg - last_prev_yaw) / dt;
            last_prev_yaw = pose.yaw_deg;
            let ts = SampleTime::from_nanos(monotonic_ns());
            let _ = pub_imu.publish(FieldId(0), ts, &0.0_f64.to_le_bytes());
            let _ = pub_imu.publish(FieldId(1), ts, &0.0_f64.to_le_bytes());
            let _ = pub_imu.publish(FieldId(2), ts, &9.80665_f64.to_le_bytes());
            let _ = pub_imu.publish(FieldId(3), ts, &0.0_f64.to_le_bytes());
            let _ = pub_imu.publish(FieldId(4), ts, &0.0_f64.to_le_bytes());
            let _ = pub_imu.publish(FieldId(5), ts, &gz.to_radians().to_le_bytes());

            let _ = pub_orient.publish(FieldId(0), ts, &qw.to_le_bytes());
            let _ = pub_orient.publish(FieldId(1), ts, &qx.to_le_bytes());
            let _ = pub_orient.publish(FieldId(2), ts, &qy.to_le_bytes());
            let _ = pub_orient.publish(FieldId(3), ts, &qz.to_le_bytes());
            let _ = pub_orient.publish(FieldId(4), ts, &pose.yaw_deg.to_le_bytes());
            let _ = pub_orient.publish(FieldId(5), ts, &pose.pitch_deg.to_le_bytes());
            let _ = pub_orient.publish(FieldId(6), ts, &pose.roll_deg.to_le_bytes());

            let _ = pub_stats.publish(FieldId(0), ts, &(fps.min(99.0) * 0.25).to_le_bytes());
            let _ = pub_stats.publish(FieldId(1), ts, &128_000.0_f64.to_le_bytes());
            let _ = pub_stats.publish(FieldId(2), ts, &8_192_000.0_f64.to_le_bytes());
            let _ = pub_stats.publish(FieldId(3), ts, &42.5_f64.to_le_bytes());
        }

        // Publish Styx camera state at ~4 Hz or on controls change
        let seq_now = {
            let g = state.lock().unwrap_or_else(|e| e.into_inner());
            g.controls_seq
        };
        if seq_now != last_seq_seen || last_cam_pub.elapsed() >= Duration::from_millis(250) {
            last_seq_seen = seq_now;
            last_cam_pub = Instant::now();
            cam_gen += 1;
            let (cameras_json, frames, ctrl_seq) = {
                let g = state.lock().unwrap_or_else(|e| e.into_inner());
                let arr = vec![camera_summary_json(&g, paths)];
                (
                    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".to_owned()),
                    g.frame_count,
                    g.controls_seq,
                )
            };
            let ts = SampleTime::from_nanos(monotonic_ns());
            let _ = pub_cameras.publish(FieldId(0), ts, &cam_gen.to_le_bytes());
            let _ = pub_cameras.publish(FieldId(1), ts, &1i64.to_le_bytes());
            let _ = pub_cameras.publish(FieldId(2), ts, cameras_json.as_bytes());
            let _ = pub_cam_status.publish(FieldId(0), ts, b"streaming");
            let _ = pub_cam_status.publish(FieldId(1), ts, b"ok");
            let _ = pub_cam_status.publish(FieldId(2), ts, &(frames as i64).to_le_bytes());
            let _ = pub_cam_status.publish(FieldId(3), ts, &(ctrl_seq as i64).to_le_bytes());
        }

        thread::sleep(Duration::from_millis(5));
    }
}

fn subscribe_sim(orion: &Orion, topic: &str) -> Option<Subscriber> {
    let back = Back {
        within: Duration::ZERO,
        count: 1,
        after: None,
    };
    orion
        .subscribe_back(topic, &back)
        .or_else(|_| orion.subscribe(topic))
        .ok()
}

fn consume_sim_pose(
    sub: &mut Option<Subscriber>,
    last_seq: &mut Option<u64>,
    apply: impl FnOnce(Value),
) {
    let Some(s) = sub.as_mut() else {
        return;
    };
    if let Some(sample) = s.latest(FieldId(0))
        && *last_seq != Some(sample.seq)
    {
        *last_seq = Some(sample.seq);
        if let Ok(val) = serde_json::from_slice::<Value>(sample.payload) {
            apply(val);
        }
    }
}

fn dispatch_action(
    name: &str,
    args: &[u8],
    paths: &HardwarePaths,
    state: &Arc<Mutex<SimState>>,
) -> Result<Vec<u8>, String> {
    if name.ends_with(".call") && name.starts_with("lemnos.") {
        let txt = String::from_utf8_lossy(args);
        let cmd = txt.trim();
        if cmd == "describe" {
            return Ok(describe_doc(name).into_bytes());
        }
        if name == "lemnos.led0.call" {
            if let Some(rest) = cmd.strip_prefix("pixels/1:set ") {
                let mut parts = rest.split_whitespace();
                let offset = parts
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(0);
                let hex = parts.next().unwrap_or("");
                let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                let bytes = hex.as_bytes();
                for (i, chunk) in bytes.as_chunks::<8>().0.iter().enumerate() {
                    let idx = offset + i;
                    if idx < g.led_ring.len()
                        && let Ok(s) = std::str::from_utf8(chunk)
                        && let Ok(v) = u32::from_str_radix(s, 16)
                    {
                        g.led_ring[idx] = [
                            ((v >> 24) & 0xff) as u8,
                            ((v >> 16) & 0xff) as u8,
                            ((v >> 8) & 0xff) as u8,
                            (v & 0xff) as u8,
                        ];
                    }
                }
            }
            return Ok(b"ok".to_vec());
        }
        return Ok(b"ok".to_vec());
    }

    let ask: Value = if args.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(args).unwrap_or_else(|_| json!({}))
    };

    let out = match name {
        "styx.list" => {
            let g = state.lock().unwrap_or_else(|e| e.into_inner());
            json!({
                "cameras": [camera_summary_json(&g, paths)],
                "copies": [],
            })
        }
        "styx.modes" => {
            let g = state.lock().unwrap_or_else(|e| e.into_inner());
            let presets = [
                (1280u32, 800u32, 120_000u32),
                (640, 400, 240_000),
                (1920, 1080, 60_000),
            ];
            let modes: Vec<Value> = presets
                .iter()
                .enumerate()
                .map(|(i, &(w, h, mf))| {
                    json!({
                        "index": i,
                        "width": w,
                        "height": h,
                        "max_fps_milli": mf,
                        "bits": 8,
                        "format": "NV12",
                        "rates_milli": [30_000, 60_000, 90_000, 120_000],
                        "rate_range_milli": Value::Null,
                        "current": g.config.width == w && g.config.height == h,
                    })
                })
                .collect();
            json!({ "modes": modes, "ranges": [] })
        }
        "styx.switch_mode" => {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            let w = ask.get("width").and_then(Value::as_u64).unwrap_or(1280) as u32;
            let h = ask.get("height").and_then(Value::as_u64).unwrap_or(800) as u32;
            let fps_milli = ask
                .get("fps_milli")
                .and_then(Value::as_u64)
                .unwrap_or(60_000) as u32;
            g.config.width = w;
            g.config.height = h;
            if fps_milli > 0 {
                g.config.fps = f64::from(fps_milli) / 1000.0;
            }
            g.config.sanitize();
            g.mode_switches += 1;
            g.controls_seq += 1;
            json!({
                "pending": false,
                "mode": 0,
                "width": g.config.width,
                "height": g.config.height,
                "fps_milli": (g.config.fps * 1000.0).round() as u32,
                "format": "NV12",
                "generation": g.mode_switches,
                "aaa": "sim",
            })
        }
        "styx.controls" => {
            let g = state.lock().unwrap_or_else(|e| e.into_inner());
            controls_reply_json(&g)
        }
        "styx.set_control" => {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            apply_styx_control(&mut g, &ask)?;
            json!({ "ok": true })
        }
        "styx.set_preview" => {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(fps) = ask.get("fps_milli").and_then(Value::as_u64) {
                g.preview_fps_milli = (fps as u32).clamp(1_000, 120_000);
            }
            if let Some(mw) = ask.get("max_width").and_then(Value::as_u64) {
                g.preview_max_width = (mw as u32).clamp(16, 1920);
            }
            if let Some(q) = ask.get("quality").and_then(Value::as_u64) {
                g.preview_quality = (q as u8).clamp(1, 100);
            }
            g.controls_seq += 1;
            json!({
                "topic": "styx.cam0.preview",
                "fps_milli": g.preview_fps_milli,
                "max_width": g.preview_max_width,
                "quality": g.preview_quality,
            })
        }
        "styx.set_isp_outputs" => {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            g.isp_changes += 1;
            if let Some(second) = ask.get("second").and_then(Value::as_object)
                && second.get("kind").and_then(Value::as_str) == Some("off")
            {
                g.isp1_enabled = false;
            } else if ask.get("second").is_some() {
                g.isp1_enabled = true;
            }
            let (w1, h1) = g.config.isp1_size();
            json!({
                "state": "running",
                "output0": format!("NV12:{}x{}", g.config.width, g.config.height),
                "output1": if g.isp1_enabled { json!(format!("NV12:{w1}x{h1}")) } else { Value::Null },
                "generations": [g.isp_changes],
                "aaa": "sim",
            })
        }
        "styx.record.status" => json!({ "recordings": [] }),
        other => return Err(format!("unknown action {other}")),
    };
    serde_json::to_vec(&out).map_err(|e| e.to_string())
}

fn describe_doc(action: &str) -> String {
    match action {
        "lemnos.imu0.call" => "describe 1\n\
            device label=\"Sim IMU\" kind=imu bus=sim state=running\n\
            contract index=0 tag=\"imu/1\"\n\
            item name=ax kind=value reading=number unit=\"m/s^2\" settable=false\n\
            item name=ay kind=value reading=number unit=\"m/s^2\" settable=false\n\
            item name=az kind=value reading=number unit=\"m/s^2\" settable=false\n\
            item name=gx kind=value reading=number unit=\"rad/s\" settable=false\n\
            item name=gy kind=value reading=number unit=\"rad/s\" settable=false\n\
            item name=gz kind=value reading=number unit=\"rad/s\" settable=false\n"
            .to_owned(),
        "lemnos.orientation.call" => "describe 1\n\
            device label=\"Sim Attitude\" kind=imu bus=sim state=running\n\
            contract index=0 tag=\"orientation/1\"\n\
            item name=qw kind=value reading=number settable=false\n\
            item name=qx kind=value reading=number settable=false\n\
            item name=qy kind=value reading=number settable=false\n\
            item name=qz kind=value reading=number settable=false\n\
            item name=yaw_deg kind=value reading=number unit=\"deg\" settable=false\n\
            item name=pitch_deg kind=value reading=number unit=\"deg\" settable=false\n\
            item name=roll_deg kind=value reading=number unit=\"deg\" settable=false\n"
            .to_owned(),
        "lemnos.led0.call" => "describe 1\n\
            device label=\"Virtual LED Ring\" kind=led bus=sim state=running\n\
            contract index=0 tag=\"pixels/ws2812\"\n\
            contract index=1 tag=\"indicator/1\"\n\
            method contract=0 id=1 name=set label=\"Set Pixels\" job=false params=hex\n\
            method contract=0 id=2 name=show label=\"Show\" job=false params=none\n\
            item name=pixel_count kind=value reading=number settable=false\n"
            .to_owned(),
        _ => "describe 1\n\
            device label=\"Sim Host Stats\" kind=system bus=sim state=running\n\
            contract index=0 tag=\"stats/1\"\n\
            item name=cpu_percent kind=value reading=number unit=\"%\" settable=false\n\
            item name=mem_used_kib kind=value reading=number unit=\"KiB\" settable=false\n\
            item name=mem_total_kib kind=value reading=number unit=\"KiB\" settable=false\n\
            item name=temp_c kind=value reading=number unit=\"C\" settable=false\n"
            .to_owned(),
    }
}

fn camera_summary_json(g: &SimState, paths: &HardwarePaths) -> Value {
    let isp0 = paths.styx_dir.join("cam0.isp0.sock").display().to_string();
    let isp1 = paths.styx_dir.join("cam0.isp1.sock").display().to_string();
    let (w1, h1) = g.config.isp1_size();
    let fps_milli = (g.config.fps * 1000.0).round() as u32;
    let gain_scaled = (g.config.gain_db * 100.0).round() as u32;
    json!({
        "id": "cam0",
        "resource": "styx.cam0",
        "state": "streaming",
        "claimed_by": Value::Null,
        "owner": g.config.name,
        "health": "ok",
        "socket": isp0,
        "isp0_socket": isp0,
        "isp1_socket": if g.isp1_enabled { json!(isp1) } else { Value::Null },
        "frames": g.frame_count,
        "last_id": g.frame_count,
        "controls_seq": g.controls_seq,
        "requested_milli": fps_milli,
        "achieved_milli": (g.fps_actual.max(g.config.fps) * 1000.0).round() as u32,
        "measured_milli": (g.fps_actual * 1000.0).round() as u32,
        "mode_asked": format!("{}x{}@{}", g.config.width, g.config.height, g.config.fps as u32),
        "switches": g.mode_switches,
        "isp": "sim",
        "isp_out0": format!("NV12:{}x{}", g.config.width, g.config.height),
        "isp_out1": if g.isp1_enabled { json!(format!("NV12:{w1}x{h1}")) } else { Value::Null },
        "isp_changes": g.isp_changes,
        "isp_3a": "sim",
        "ae_state": if g.auto_exposure { "auto" } else { "manual" },
        "wb_gains": [(g.red_gain * 1000.0) as u64, (g.blue_gain * 1000.0) as u64],
        "colour_temperature": g.colour_temperature,
        "flicker": g.flicker,
        "gain_requested": gain_scaled,
        "gain_applied": gain_scaled,
        "exposure_requested": g.config.exposure_us,
        "exposure_applied": g.config.exposure_us,
        "preview_topic": "styx.cam0.preview",
        "preview_viewers": 1,
        "preview_achieved_fps": g.fps_actual,
        "label": format!("Virtual {} ({}x{})", g.config.name, g.config.width, g.config.height),
        "last_error": Value::Null,
        "recording": false,
        "mode": 0,
        "format": "NV12",
        "bits": 8,
        "mode_text": format!("NV12 {}x{} @ {} fps ({})", g.config.width, g.config.height, g.config.fps as u32, g.config.lens_model.as_str()),
    })
}

fn controls_reply_json(g: &SimState) -> Value {
    let std_ctrls = vec![
        json!({
            "name": "ae",
            "value": { "kind": "flag", "value": g.auto_exposure },
            "unit": Value::Null,
            "range": { "kind": "flag" },
            "step": Value::Null,
            "default": { "kind": "flag", "value": false },
            "effective": Value::Null,
            "auto": g.auto_exposure,
            "access": "rw",
        }),
        json!({
            "name": "exposure",
            "value": { "kind": "manual", "value": g.config.exposure_us },
            "unit": "us",
            "range": { "kind": "range", "min": 20, "max": 100_000 },
            "step": 10,
            "default": { "kind": "manual", "value": 2500 },
            "effective": [20, 100_000],
            "auto": g.auto_exposure,
            "access": "rw",
        }),
        json!({
            "name": "gain",
            "value": { "kind": "text", "value": format!("{:.2}", g.config.gain_db) },
            "unit": "dB",
            "range": { "kind": "float_range", "min": 0.0, "max": 36.0 },
            "step": Value::Null,
            "default": { "kind": "text", "value": "1.00" },
            "effective": Value::Null,
            "auto": Value::Null,
            "access": "rw",
        }),
        json!({
            "name": "brightness",
            "value": { "kind": "text", "value": g.brightness.to_string() },
            "unit": Value::Null,
            "range": { "kind": "float_range", "min": -100.0, "max": 100.0 },
            "step": Value::Null,
            "default": { "kind": "text", "value": "0" },
            "effective": Value::Null,
            "auto": Value::Null,
            "access": "rw",
        }),
        json!({
            "name": "contrast",
            "value": { "kind": "text", "value": format!("{:.2}", g.contrast) },
            "unit": Value::Null,
            "range": { "kind": "float_range", "min": 0.1, "max": 4.0 },
            "step": Value::Null,
            "default": { "kind": "text", "value": "1.00" },
            "effective": Value::Null,
            "auto": Value::Null,
            "access": "rw",
        }),
        json!({
            "name": "flicker",
            "value": { "kind": "text", "value": g.flicker },
            "unit": Value::Null,
            "range": { "kind": "enum", "options": ["off", "50hz", "60hz"] },
            "step": Value::Null,
            "default": { "kind": "text", "value": "off" },
            "effective": Value::Null,
            "auto": Value::Null,
            "access": "rw",
        }),
        json!({
            "name": "awb",
            "value": { "kind": "text", "value": g.wb_mode },
            "unit": Value::Null,
            "range": { "kind": "enum", "options": ["auto", "manual"] },
            "step": Value::Null,
            "default": { "kind": "text", "value": "auto" },
            "effective": Value::Null,
            "auto": g.wb_mode == "auto",
            "access": "rw",
        }),
    ];
    json!({
        "standard": std_ctrls,
        "device": [],
    })
}

fn apply_styx_control(g: &mut SimState, ask: &Value) -> Result<(), String> {
    let name = ask.get("name").and_then(Value::as_str).unwrap_or("");
    let val_str = match ask.get("value") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "on".to_owned()
            } else {
                "off".to_owned()
            }
        }
        Some(Value::Object(obj)) => match obj.get("value") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => {
                if *b {
                    "on".to_owned()
                } else {
                    "off".to_owned()
                }
            }
            _ => obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
        },
        _ => String::new(),
    };
    match name {
        "exposure" => {
            if let Ok(us) = val_str.trim().parse::<u32>() {
                g.config.exposure_us = us.clamp(20, 100_000);
            } else if val_str.eq_ignore_ascii_case("auto") {
                g.auto_exposure = true;
            }
        }
        "ae" => {
            g.auto_exposure = matches!(
                val_str.trim().to_ascii_lowercase().as_str(),
                "1" | "on" | "true" | "auto"
            );
        }
        "gain" => {
            if let Ok(db) = val_str.trim().parse::<f64>()
                && db.is_finite()
            {
                g.config.gain_db = db.clamp(0.0, 36.0);
            }
        }
        "brightness" => {
            if let Ok(b) = val_str.trim().parse::<f64>() {
                g.brightness = (b.round() as i32).clamp(-100, 100);
            }
        }
        "contrast" => {
            if let Ok(c) = val_str.trim().parse::<f64>() {
                g.contrast = c.clamp(0.1, 4.0);
            }
        }
        "flicker" => {
            let v = val_str.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "off" | "50hz" | "60hz") {
                g.flicker = v;
            } else {
                return Err(format!("invalid flicker mode {val_str:?}"));
            }
        }
        "awb" => {
            let v = val_str.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "auto" | "manual") {
                g.wb_mode = v;
            }
        }
        _ => {}
    }
    g.controls_seq += 1;
    Ok(())
}

fn euler_deg_to_quat(roll_deg: f64, pitch_deg: f64, yaw_deg: f64) -> [f64; 4] {
    let (sr, cr) = (roll_deg.to_radians() * 0.5).sin_cos();
    let (sp, cp) = (pitch_deg.to_radians() * 0.5).sin_cos();
    let (sy, cy) = (yaw_deg.to_radians() * 0.5).sin_cos();
    [
        cr * cp * cy + sr * sp * sy,
        sr * cp * cy - cr * sp * sy,
        cr * sp * cy + sr * cp * sy,
        cr * cp * sy - sr * sp * cy,
    ]
}
