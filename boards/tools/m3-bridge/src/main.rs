//! Host-side Milestone 3 bridge for Waveshare ESP32-C5-LCD-1.47.
//!
//! Spins up an in-process Orion comm core (`Comm` + `DeviceGateway` + `Broker` +
//! `BrokerProxy` + `BrokerBuffers` + `Outbound` + `UnixCarrier` + `StreamCarrier` over
//! `/dev/ttyACM*`), pushes live Daedalus `ParamTable<3>` updates via `daedalus_cpu::param_host`,
//! receives chunked `160x160` `R8` processed CV frames over `c5.frames` via `styx-wire`, and
//! publishes them onto a local `styx-socket` shared-memory ring (`SocketBridge` + `Producer`)
//! verified end-to-end with an ordinary `styx-socket::Reader` (`FrameLease`).

use std::env;
use std::fs;
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use daedalus_cpu::chip::{ParamSpec, Scalar, ScalarKind};
use daedalus_cpu::param_host::{decode_updates, encode_updates};
use orion::topics::{Field as ClientField, FieldId, FieldType, Next, OnSubscribe, SampleTime, TopicDecl};
use orion::{Address, Orion};
use orion_broker::{Broker, BrokerConfig};
use orion_broker_buffers::BrokerBuffers;
use orion_broker_proxy::BrokerProxy;
use orion_device_gateway::DeviceGateway;
use orion_link_serial::{Serial, StreamCarrier};
use orion_outbound::{Outbound, OutboundLimits};
use orion_server::{Admits, Comm, Limits, Policy, Security};
use orion_types::{DeviceName, NodeName};
use orion_unix::UnixCarrier;
use styx_format::FourCc;
use styx_socket::{Limits as RingLimits, Producer, ProducerConfig, Reader};
use styx_wire::{COPY_WIRE_IN, FrameDescriptor, SocketBridge};

const CV_WIDTH: u32 = 160;
const CV_HEIGHT: u32 = 160;

const PARAM_NAMES: [&str; 3] = ["cv.mode", "cv.threshold", "cv.invert"];
const PARAM_SPECS: [ParamSpec; 3] = [
    ParamSpec {
        kind: ScalarKind::U8,
        min: Scalar::U8(0),
        max: Scalar::U8(4),
    },
    ParamSpec::full(ScalarKind::U8),
    ParamSpec::full(ScalarKind::Bool),
];

struct Cli {
    port: PathBuf,
    socket: Option<PathBuf>,
    demo: bool,
    mode: u8,
    threshold: u8,
    invert: bool,
    frames: usize,
    timeout_secs: u64,
}

fn parse_cli() -> Result<Cli, String> {
    let mut port: Option<PathBuf> = None;
    let mut socket: Option<PathBuf> = None;
    let mut demo = true;
    let mut mode = 0u8;
    let mut threshold = 28u8;
    let mut invert = false;
    let mut frames = 10usize;
    let mut timeout_secs = 20u64;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                let p = args.next().ok_or("--port requires a path")?;
                port = Some(PathBuf::from(p));
            }
            "--socket" => {
                let s = args.next().ok_or("--socket requires a path")?;
                socket = Some(PathBuf::from(s));
            }
            "--demo" => {
                demo = true;
            }
            "--mode" => {
                let v = args.next().ok_or("--mode requires 0..=4")?;
                mode = v.parse::<u8>().map_err(|e| format!("bad --mode: {e}"))?;
                demo = false;
            }
            "--threshold" => {
                let v = args.next().ok_or("--threshold requires 0..=255")?;
                threshold = v
                    .parse::<u8>()
                    .map_err(|e| format!("bad --threshold: {e}"))?;
                demo = false;
            }
            "--invert" => {
                invert = true;
                demo = false;
            }
            "--frames" => {
                let v = args.next().ok_or("--frames requires a count")?;
                frames = v
                    .parse::<usize>()
                    .map_err(|e| format!("bad --frames: {e}"))?;
            }
            "--timeout" => {
                let v = args.next().ok_or("--timeout requires seconds")?;
                timeout_secs = v
                    .parse::<u64>()
                    .map_err(|e| format!("bad --timeout: {e}"))?;
            }
            "-h" | "--help" => {
                return Err(concat!(
                    "Usage: m3-bridge --port <serial-tty> [--socket <styx-sock>] ",
                    "[--demo | --mode <0..4> --threshold <0..255> [--invert] --frames <N>] ",
                    "[--timeout <secs>]"
                )
                .to_owned());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let port = port.ok_or("missing required --port <serial-tty> (e.g. /dev/ttyACM4)")?;
    Ok(Cli {
        port,
        socket,
        demo,
        mode,
        threshold,
        invert,
        frames,
        timeout_secs,
    })
}

/// Embedded Orion comm core serving a Unix client socket + one serial `StreamCarrier`.
struct LocalOrionCore {
    socket: PathBuf,
    dir: PathBuf,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl LocalOrionCore {
    fn start(serial_path: PathBuf) -> io::Result<Self> {
        let dir = env::temp_dir().join(format!("m3-orion-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let socket = dir.join("orion.sock");
        orion_unix::fits(&socket)?;

        let (ready_tx, ready_rx) = mpsc::channel::<io::Result<()>>();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let sock_for_thread = socket.clone();

        let handle = thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            tokio::task::LocalSet::new().block_on(&runtime, async move {
                let node: NodeName = "m3host".parse().expect("node name");
                let limits = Limits {
                    outbox_bytes: 8 << 20,
                    heartbeat_ms: 500,
                    idle_ms: 3_000,
                    ..Limits::default()
                };
                let comm = Comm::new(node.clone(), Security::Off, None, limits);
                let devices = DeviceGateway::start(&comm, node.clone());
                let anyone = Policy::new(Admits::ANYONE).without_grant();
                let broker = Broker::new(
                    node,
                    BrokerConfig {
                        declare: anyone,
                        subscribe: anyone,
                        ..BrokerConfig::default()
                    },
                );
                let _outbound =
                    Outbound::start(&comm, &broker, OutboundLimits::default()).expect("outbound");
                comm.add_service(BrokerProxy::new(&broker, anyone));
                comm.add_service(BrokerBuffers::new(&broker, anyone));
                comm.add_service(devices.watch(broker));

                let unix = match UnixCarrier::bind(&sock_for_thread, Some(0o600), &[]) {
                    Ok(u) => u,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let link_name: DeviceName = "c5usb".parse().expect("device link name");
                let carrier = StreamCarrier::new(
                    link_name,
                    Serial {
                        path: serial_path,
                        baud: 115_200,
                    },
                );

                let _ = ready_tx.send(Ok(()));
                let comm_unix = comm.clone();
                let comm_serial = comm;
                tokio::task::spawn_local(async move { comm_serial.serve(carrier).await });
                tokio::task::spawn_local(async move { comm_unix.serve(unix).await });
                let _ = stop_rx.await;
            });
        });

        ready_rx
            .recv()
            .map_err(|_| io::Error::other("orion core thread exited early"))??;

        Ok(Self {
            socket,
            dir,
            stop: Some(stop_tx),
            thread: Some(handle),
        })
    }

    fn socket(&self) -> &Path {
        &self.socket
    }
}

impl Drop for LocalOrionCore {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Simple deterministic FNV-1a 64-bit hash to prove received pixel payloads change across modes.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn mode_name(mode: u8) -> &'static str {
    match mode {
        0 => "SOBL",
        1 => "OTSU",
        2 => "FAST",
        3 => "ORIG",
        4 => "BARS",
        _ => "????",
    }
}

struct StageCapture {
    frames: usize,
    first_seq: u64,
    last_seq: u64,
    elapsed: Duration,
    last_pixels: Vec<u8>,
    last_hash: u64,
    mean_luma: f64,
    nonzero: usize,
    keypoints: Option<i64>,
}

struct BridgeIo {
    frames_sub: orion::topics::Subscriber,
    state_sub: orion::topics::Subscriber,
    bridge: SocketBridge,
    producer: Producer<()>,
    reader: Reader,
}

fn wait_for_params_and_frames(
    io: &mut BridgeIo,
    expected: (u8, u8, bool),
    min_frames: usize,
    deadline: Instant,
) -> Result<StageCapture, String> {
    let mut params_confirmed = false;
    let mut keypoints: Option<i64> = None;

    // 1. Wait for C5 to confirm the Daedalus ParamTable snapshot on `c5.state` field 0.
    while !params_confirmed {
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for c5.state ParamTable confirmation of {expected:?}"
            ));
        }
        let _ = io.state_sub.wait(Duration::from_millis(50));
        loop {
            match io.state_sub.next() {
                Next::Sample(sample) if sample.field == FieldId(0) => {
                    if let Ok(decoded) = decode_updates(&PARAM_NAMES, sample.payload) {
                        let m = decoded.iter().find(|(k, _)| *k == "cv.mode").map(|(_, v)| *v);
                        let t = decoded
                            .iter()
                            .find(|(k, _)| *k == "cv.threshold")
                            .map(|(_, v)| *v);
                        let i = decoded
                            .iter()
                            .find(|(k, _)| *k == "cv.invert")
                            .map(|(_, v)| *v);
                        if m == Some(Scalar::U8(expected.0))
                            && t == Some(Scalar::U8(expected.1))
                            && i == Some(Scalar::Bool(expected.2))
                        {
                            params_confirmed = true;
                        }
                    }
                }
                Next::Sample(sample) if sample.field == FieldId(3) => {
                    if let Ok(arr) = sample.payload.try_into() {
                        keypoints = Some(i64::from_le_bytes(arr));
                    }
                }
                Next::Sample(_) | Next::Skipped(_) => {}
                Next::Empty => break,
            }
        }
        // Drain any stale frame chunks arriving before param confirmation so we capture fresh frames.
        loop {
            match io.frames_sub.next() {
                Next::Sample(sample) if sample.field == FieldId(0) => {
                    let _ = io
                        .bridge
                        .push(&mut io.producer, sample.payload, sample.time.as_nanos());
                    while let Ok(Some(_stale)) = io.reader.next_frame() {}
                }
                Next::Sample(_) | Next::Skipped(_) => {}
                Next::Empty => break,
            }
        }
    }

    // 2. Skip 1 in-flight frame right after parameter confirmation, then collect `min_frames` clean frames.
    let mut skipped_transition = false;
    let mut frames = 0usize;
    let mut first_seq = 0u64;
    let mut last_seq = 0u64;
    let mut start_collect: Option<Instant> = None;
    let mut last_pixels = Vec::new();

    while frames < min_frames {
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out collecting {min_frames} frames for {expected:?} (got {frames})"
            ));
        }

        // Also scoop latest keypoints scalar if published on c5.state.
        loop {
            match io.state_sub.next() {
                Next::Sample(sample) if sample.field == FieldId(3) => {
                    if let Ok(arr) = sample.payload.try_into() {
                        keypoints = Some(i64::from_le_bytes(arr));
                    }
                }
                Next::Sample(_) | Next::Skipped(_) => {}
                Next::Empty => break,
            }
        }

        let _ = io.frames_sub.wait(Duration::from_millis(50));
        loop {
            match io.frames_sub.next() {
                Next::Sample(sample) if sample.field == FieldId(0) => {
                    match io
                        .bridge
                        .push(&mut io.producer, sample.payload, sample.time.as_nanos())
                    {
                        Ok(Some(_ring_seq)) => {
                            while let Ok(Some(frame)) = io.reader.next_frame() {
                                let lease = frame.lease();
                                if lease.format().code != FourCc::R8
                                    || lease.format().resolution.width.get() != CV_WIDTH
                                    || lease.format().resolution.height.get() != CV_HEIGHT
                                {
                                    return Err(format!(
                                        "unexpected frame format: {:?}",
                                        lease.format()
                                    ));
                                }
                                if !skipped_transition {
                                    skipped_transition = true;
                                    continue;
                                }
                                let pixels = frame
                                    .read(|l| l.read().unwrap().plane(0).unwrap().data.to_vec())
                                    .map_err(|e| format!("ring read torn: {e:?}"))?;
                                if frames == 0 {
                                    first_seq = lease.id();
                                    start_collect = Some(Instant::now());
                                }
                                last_seq = lease.id();
                                last_pixels = pixels;
                                frames += 1;
                                if frames >= min_frames {
                                    break;
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            return Err(format!(
                                "styx SocketBridge::push error (payload {} B): {e}",
                                sample.payload.len()
                            ));
                        }
                    }
                }
                Next::Sample(_) | Next::Skipped(_) => {}
                Next::Empty => break,
            }
            if frames >= min_frames {
                break;
            }
        }
    }

    let elapsed = start_collect.map_or(Duration::ZERO, |t| t.elapsed());
    let last_hash = fnv1a64(&last_pixels);
    let sum: u64 = last_pixels.iter().map(|&b| u64::from(b)).sum();
    let mean_luma = (sum as f64) / (last_pixels.len().max(1) as f64);
    let nonzero = last_pixels.iter().filter(|&&b| b >= 32).count();

    Ok(StageCapture {
        frames,
        first_seq,
        last_seq,
        elapsed,
        last_pixels,
        last_hash,
        mean_luma,
        nonzero,
        keypoints,
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = parse_cli().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

    println!(
        "m3-bridge: starting Orion comm core on serial {}",
        cli.port.display()
    );
    let core = LocalOrionCore::start(cli.port.clone())?;
    let host = Orion::connect(&Address::Local(core.socket().to_owned()), "m3-bridge")?;

    // Declare `host.cv.params` with `OnSubscribe::Latest` so C5 receives the current knobs immediately.
    let mut params_pub = host.declare(&TopicDecl {
        name: "host.cv.params",
        fields: &[ClientField {
            name: "updates",
            ty: FieldType::Bytes,
            unit: "",
            type_name: "",
        }],
        history: 4,
        expiry_ms: 0,
        max_payload: 64,
        on_subscribe: OnSubscribe::Latest,
    })?;

    let frames_sub = host.subscribe("c5.frames")?;
    let state_sub = host.subscribe("c5.state")?;

    // Set up Styx local shared-memory ring (`styx-socket::Producer` + `SocketBridge`)
    // and attach an in-process `styx-socket::Reader` to verify ordinary `FrameLease` delivery.
    let desc = FrameDescriptor::packed(FourCc::R8, CV_WIDTH, CV_HEIGHT)?;
    let mut producer = Producer::new(ProducerConfig {
        payload: desc.total_len as usize,
        buffers: 4,
        history: 8,
    })?;
    let bridge = SocketBridge::new();

    let sock_path = cli.socket.clone().unwrap_or_else(|| {
        env::temp_dir().join(format!("m3-styx-{}.sock", std::process::id()))
    });
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)?;
    let connect_path = sock_path.clone();
    let reader_thread = thread::spawn(move || -> io::Result<Reader> {
        let stream = UnixStream::connect(&connect_path)?;
        Reader::connect(stream).map_err(|e| io::Error::other(format!("styx Reader::connect: {e}")))
    });
    let (stream, _) = listener.accept()?;
    producer.accept(
        stream,
        RingLimits {
            max_held: 2,
            max_hold: None,
        },
    )?;
    let reader = reader_thread
        .join()
        .map_err(|_| io::Error::other("styx reader thread panicked"))??;

    let mut bio = BridgeIo {
        frames_sub,
        state_sub,
        bridge,
        producer,
        reader,
    };

    println!(
        "m3-bridge: styx-socket ring active at {} ({}x{} R8, {} B/frame)",
        sock_path.display(),
        CV_WIDTH,
        CV_HEIGHT,
        desc.total_len
    );

    let wire_bytes_before = COPY_WIRE_IN.bytes();
    let deadline = Instant::now() + Duration::from_secs(cli.timeout_secs);
    let mut publish_ts = 1_000_000_u64;

    let push_params = |pub_handle: &mut orion::topics::Publisher,
                       ts: &mut u64,
                       mode: u8,
                       threshold: u8,
                       invert: bool|
     -> Result<(), Box<dyn std::error::Error>> {
        let payload = encode_updates(
            &PARAM_NAMES,
            &PARAM_SPECS,
            &[
                ("cv.mode", Scalar::U8(mode)),
                ("cv.threshold", Scalar::U8(threshold)),
                ("cv.invert", Scalar::Bool(invert)),
            ],
        )
        .map_err(|e| io::Error::other(format!("daedalus encode_updates: {e:?}")))?;
        *ts += 1_000_000;
        pub_handle.publish(FieldId(0), SampleTime::from_nanos(*ts), &payload)?;
        Ok(())
    };

    if cli.demo {
        let stages: [(&str, u8, u8, bool, usize); 5] = [
            ("SOBL default", 0, 28, false, 6),
            ("OTSU normal", 1, 28, false, 4),
            ("OTSU inverted", 1, 28, true, 4),
            ("FAST thr=28", 2, 28, false, 4),
            ("FAST thr=80", 2, 80, false, 4),
        ];

        let mut otsu_normal_pixels: Option<Vec<u8>> = None;
        let mut sobl_hash: Option<u64> = None;

        for (label, mode, threshold, invert, count) in stages {
            push_params(&mut params_pub, &mut publish_ts, mode, threshold, invert)?;
            let cap = wait_for_params_and_frames(
                &mut bio,
                (mode, threshold, invert),
                count,
                deadline,
            )
            .map_err(io::Error::other)?;

            let fps = if cap.frames > 1 && cap.elapsed.as_secs_f64() > 0.0 {
                ((cap.frames - 1) as f64) / cap.elapsed.as_secs_f64()
            } else {
                0.0
            };

            println!(
                "  stage {:<14} | mode={} thr={:<3} inv={:<5} | frames={} (seq {}..={}) | {:.1} FPS | mean={:.1} >=32={} | hash={:#018x}{}",
                label,
                mode_name(mode),
                threshold,
                invert,
                cap.frames,
                cap.first_seq,
                cap.last_seq,
                fps,
                cap.mean_luma,
                cap.nonzero,
                cap.last_hash,
                cap.keypoints
                    .map(|k| format!(" | kp={k}"))
                    .unwrap_or_default()
            );

            if mode == 0 && !invert {
                sobl_hash = Some(cap.last_hash);
                assert_eq!(
                    cap.nonzero, 4676,
                    "SOBL edges>=32 must match deterministic 4676"
                );
            } else if mode == 1 && !invert {
                if let Some(sh) = sobl_hash {
                    assert_ne!(cap.last_hash, sh, "OTSU pixels must differ from SOBL");
                }
                assert!(
                    cap.last_pixels.iter().all(|&b| b == 0 || b == 255),
                    "OTSU mask must be binary 0/255"
                );
                otsu_normal_pixels = Some(cap.last_pixels);
            } else if mode == 1 && invert {
                let norm = otsu_normal_pixels
                    .as_ref()
                    .expect("OTSU normal captured before inverted");
                let exact_inv = norm
                    .iter()
                    .zip(&cap.last_pixels)
                    .all(|(&a, &b)| b == 255 - a);
                assert!(
                    exact_inv,
                    "OTSU inverted frame must be exact bitwise inverse (255 - px) of OTSU normal"
                );
                println!("    -> verified exact 25,600/25,600 pixel inversion (OTSU normal vs OTSU inverted)!");
            }
        }

        // Restore C5 screen to SOBL default so it stays clean on the bench.
        push_params(&mut params_pub, &mut publish_ts, 0, 28, false)?;
        let _ = wait_for_params_and_frames(&mut bio, (0, 28, false), 2, deadline)
            .map_err(io::Error::other)?;
    } else {
        push_params(
            &mut params_pub,
            &mut publish_ts,
            cli.mode,
            cli.threshold,
            cli.invert,
        )?;
        let cap = wait_for_params_and_frames(
            &mut bio,
            (cli.mode, cli.threshold, cli.invert),
            cli.frames,
            deadline,
        )
        .map_err(io::Error::other)?;
        let fps = if cap.frames > 1 && cap.elapsed.as_secs_f64() > 0.0 {
            ((cap.frames - 1) as f64) / cap.elapsed.as_secs_f64()
        } else {
            0.0
        };
        println!(
            "  capture: mode={} thr={} inv={} | frames={} (seq {}..={}) | {:.1} FPS | mean={:.1} >=32={} | hash={:#018x}",
            mode_name(cli.mode),
            cli.threshold,
            cli.invert,
            cap.frames,
            cap.first_seq,
            cap.last_seq,
            fps,
            cap.mean_luma,
            cap.nonzero,
            cap.last_hash
        );
    }

    let stats = bio.bridge.stats();
    let prod_stats = bio.producer.stats();
    let wire_bytes = COPY_WIRE_IN.bytes() - wire_bytes_before;
    println!(
        "m3-bridge OK: styx-wire completed={} dropped={} ring_published={} wire_bytes={} B",
        stats.frames_completed, stats.incomplete_dropped, prod_stats.published, wire_bytes
    );

    if cli.socket.is_none() {
        let _ = fs::remove_file(&sock_path);
    }
    Ok(())
}
