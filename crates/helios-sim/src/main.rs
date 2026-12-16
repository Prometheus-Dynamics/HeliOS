mod config;
mod http;
mod render;
mod virtual_hw;

use std::env;
use std::fs;
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::config::{LensModel, Pose6D, SimConfig, SimMotion, SimScene, SimState};
use crate::virtual_hw::HardwarePaths;

const VERSION: &str = match option_env!("HELIOS_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

static GLOBAL_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    GLOBAL_STOP.store(true, Ordering::Release);
}

fn install_signals() {
    // SAFETY: Standard POSIX signal handler installing atomic flag flip.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

struct RunArgs {
    config: SimConfig,
    data_dir: Option<PathBuf>,
    bundle_dir: Option<PathBuf>,
    orion_port: u16,
    http_port: u16,
    sim_port: u16,
    no_daemons: bool,
}

fn usage() {
    eprintln!(
        "usage: helios-sim --version\n       \
         helios-sim run --name <name> [--serial <serial>] [--data-dir <dir>] [--bundle-dir <dir>]\n                      \
         [--orion-port <0|port>] [--http-port <0|port>] [--sim-port <0|port>]\n                      \
         [--width 1280] [--height 800] [--fps 60] [--hfov 120] [--lens fisheye|pinhole]\n                      \
         [--scene frc2026|ftc2026|ftc2027|empty-frc|empty-ftc|open-world|charuco|macbeth|external]\n                      \
         [--motion static|orbit|drive|waypoints|charuco-sweep|pose-driven]\n                      \
         [--exposure-us 2500] [--gain-db 1.0] [--noise 2.0] [--nt4 <host:port>] [--no-daemons]"
    );
}

fn parse_run_args(mut args: impl Iterator<Item = String>) -> Result<RunArgs, String> {
    let pid = std::process::id();
    let mut config = SimConfig {
        serial: format!("sim-{pid:08x}"),
        ..SimConfig::default()
    };
    let mut data_dir = None;
    let mut bundle_dir = None;
    let mut orion_port = 0u16;
    let mut http_port = 0u16;
    let mut sim_port = 0u16;
    let mut no_daemons = false;

    while let Some(arg) = args.next() {
        let mut next_val = || args.next().ok_or_else(|| format!("{arg} requires a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                usage();
                std::process::exit(0);
            }
            "--name" => config.name = next_val()?,
            "--serial" => config.serial = next_val()?,
            "--data-dir" => data_dir = Some(PathBuf::from(next_val()?)),
            "--bundle-dir" => bundle_dir = Some(PathBuf::from(next_val()?)),
            "--orion-port" => {
                orion_port = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --orion-port: {e}"))?;
            }
            "--http-port" => {
                http_port = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --http-port: {e}"))?;
            }
            "--sim-port" => {
                sim_port = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --sim-port: {e}"))?;
            }
            "--width" => {
                config.width = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --width: {e}"))?;
            }
            "--height" => {
                config.height = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --height: {e}"))?;
            }
            "--fps" => {
                config.fps = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --fps: {e}"))?;
            }
            "--hfov" => {
                config.hfov_deg = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --hfov: {e}"))?;
            }
            "--lens" => config.lens_model = LensModel::parse(&next_val()?)?,
            "--scene" => config.scene = SimScene::parse(&next_val()?)?,
            "--motion" => config.motion = SimMotion::parse(&next_val()?)?,
            "--exposure-us" => {
                config.exposure_us = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --exposure-us: {e}"))?;
            }
            "--gain-db" => {
                config.gain_db = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --gain-db: {e}"))?;
            }
            "--noise" => {
                config.noise_sigma = next_val()?
                    .parse()
                    .map_err(|e| format!("invalid --noise: {e}"))?;
            }
            "--nt4" => {
                let s = next_val()?;
                config.nt4_server = if s.trim().is_empty() { None } else { Some(s) };
            }
            "--no-daemons" => no_daemons = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }

    if matches!(
        config.scene,
        SimScene::Ftc2026 | SimScene::Ftc2027 | SimScene::EmptyFtc
    ) && config.motion != SimMotion::PoseDriven
    {
        config.robot_pose = Pose6D {
            x: 1.818,
            y: 1.60,
            z: 0.0,
            roll_deg: 0.0,
            pitch_deg: 0.0,
            yaw_deg: 90.0,
        };
    } else if config.scene == SimScene::OpenWorld && config.motion != SimMotion::PoseDriven {
        config.robot_pose = Pose6D::default();
    }
    config.sanitize();
    Ok(RunArgs {
        config,
        data_dir,
        bundle_dir,
        orion_port,
        http_port,
        sim_port,
        no_daemons,
    })
}

fn allocate_ephemeral_port(requested: u16) -> Result<u16, String> {
    if requested != 0 {
        return Ok(requested);
    }
    let l = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind ephemeral port: {e}"))?;
    Ok(l.local_addr()
        .map_err(|e| format!("local_addr: {e}"))?
        .port())
}

fn resolve_bundle_root(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir;
    }
    if let Ok(exe) = env::current_exe()
        && let Some(parent) = exe.parent()
    {
        if parent.file_name().and_then(|s| s.to_str()) == Some("bin")
            && let Some(root) = parent.parent()
        {
            return root.to_path_buf();
        }
        return parent.to_path_buf();
    }
    PathBuf::from(".")
}

fn find_in_bundle(root: &Path, candidates: &[&str]) -> Option<PathBuf> {
    for rel in candidates {
        let p = root.join(rel);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn spawn_managed(cmd: &mut Command) -> Result<Child, String> {
    // SAFETY: `pre_exec` calls async-signal-safe `prctl(PR_SET_PDEATHSIG, SIGTERM)` so child processes
    // never outlive `helios-sim` even on hard kill.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| format!("spawn child: {e}"))
}

struct ChildGuard {
    children: Vec<(String, Child)>,
    registry_path: PathBuf,
    cleanup_dir: Option<PathBuf>,
}

impl ChildGuard {
    fn terminate_all(&mut self) {
        let _ = fs::remove_file(&self.registry_path);
        for (name, child) in self.children.iter_mut().rev() {
            let pid = child.id() as libc::pid_t;
            // SAFETY: Valid child PID owned by this process.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let wait_start = Instant::now();
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if wait_start.elapsed() < Duration::from_secs(2) => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
            let _ = name;
        }
        self.children.clear();
        if let Some(dir) = self.cleanup_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate_all();
    }
}

pub fn runtime_registry_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("helios-sim")
}

fn sanitize_filename(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() || s == "." || s == ".." {
        s = "sim-cam".to_owned();
    }
    s
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(cmd) = args.next() else {
        usage();
        return ExitCode::from(2);
    };
    match cmd.as_str() {
        "--version" | "-V" => {
            println!("helios-sim {VERSION}");
            ExitCode::SUCCESS
        }
        "-h" | "--help" => {
            usage();
            ExitCode::SUCCESS
        }
        "run" => match parse_run_args(args) {
            Ok(parsed) => match run_sim(parsed) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("helios-sim: {err}");
                    ExitCode::FAILURE
                }
            },
            Err(err) => {
                eprintln!("helios-sim: {err}");
                ExitCode::from(2)
            }
        },
        other => {
            eprintln!("helios-sim: unknown subcommand {other:?}");
            usage();
            ExitCode::from(2)
        }
    }
}

fn run_sim(args: RunArgs) -> Result<(), String> {
    install_signals();

    let bundle_dir = resolve_bundle_root(args.bundle_dir);
    let owns_temp_dir = args.data_dir.is_none();
    let data_dir = args.data_dir.unwrap_or_else(|| {
        env::temp_dir().join(format!(
            "helios-sim-data-{}-{}",
            sanitize_filename(&args.config.serial),
            std::process::id()
        ))
    });
    let orion_dir = data_dir.join("orion");
    let styx_dir = data_dir.join("styx");
    let helios_dir = data_dir.join("helios");
    for d in [
        &orion_dir,
        &orion_dir.join("state"),
        &orion_dir.join("keys"),
        &styx_dir,
        &helios_dir,
        &helios_dir.join("calibrations"),
        &helios_dir.join("models"),
        &helios_dir.join("tls"),
    ] {
        fs::create_dir_all(d).map_err(|e| format!("create dir {}: {e}", d.display()))?;
    }

    let orion_port = allocate_ephemeral_port(args.orion_port)?;
    let http_port = allocate_ephemeral_port(args.http_port)?;
    let sim_listener = TcpListener::bind(("127.0.0.1", args.sim_port))
        .map_err(|e| format!("bind sim HTTP: {e}"))?;
    let sim_port = sim_listener
        .local_addr()
        .map_err(|e| format!("sim local_addr: {e}"))?
        .port();

    let euid = unsafe { libc::geteuid() };
    let orion_sock = orion_dir.join("comm.sock");
    let daedalus_sock = data_dir.join("daedalusd.sock");
    let orion_conf = orion_dir.join("orion.conf");
    let daedalus_conf = data_dir.join("daedalusd.toml");

    let mut orion_cfg = format!(
        "node.name = {name}\n\
         socket = {sock}\n\
         socket.mode = 0660\n\
         socket.node_uids = {euid}\n\
         name.uids = {euid}\n\
         nt4.uids = {euid}\n\
         state.dir = {state_dir}\n\
         keys.dir = {keys_dir}\n\
         ssh.host_key = {keys_dir}/ssh_host_ed25519_key\n\
         peer.listen = 127.0.0.1:{orion_port}\n\
         mdns = true\n\
         hello.family = raze\n\
         hello.serial = {serial}\n\
         hello.model = HeliOS Virtual Camera\n\
         hello.name = {name}\n",
        name = args.config.name,
        serial = args.config.serial,
        sock = orion_sock.display(),
        state_dir = orion_dir.join("state").display(),
        keys_dir = orion_dir.join("keys").display(),
    );
    if let Some(nt4) = &args.config.nt4_server {
        orion_cfg.push_str(&format!("nt4.server = {nt4}\n"));
    }
    fs::write(&orion_conf, orion_cfg).map_err(|e| format!("write orion.conf: {e}"))?;

    let plugin_dir = find_in_bundle(
        &bundle_dir,
        &["lib/daedalusd/plugins", "usr/lib/daedalusd/plugins"],
    )
    .unwrap_or_else(|| bundle_dir.join("lib/daedalusd/plugins"));
    let daedalus_cfg = format!(
        "listen = [\"unix:{sock}\"]\n\
         plugin_dir = \"{plugins}\"\n\
         max_runs = 64\n\
         connections = 64\n\
         log_level = \"info\"\n",
        sock = daedalus_sock.display(),
        plugins = plugin_dir.display(),
    );
    fs::write(&daedalus_conf, daedalus_cfg).map_err(|e| format!("write daedalusd.toml: {e}"))?;

    let reg_dir = runtime_registry_dir();
    fs::create_dir_all(&reg_dir).map_err(|e| format!("create registry dir: {e}"))?;
    let reg_path = reg_dir.join(format!("{}.json", sanitize_filename(&args.config.serial)));

    let stop = Arc::new(AtomicBool::new(false));
    let calibrations_dir = helios_dir.join("calibrations");
    let state = Arc::new(Mutex::new({
        let mut s = SimState::new(args.config.clone(), Arc::clone(&stop));
        s.calibrations_dir = Some(calibrations_dir);
        s.sync_calibrations();
        s
    }));
    {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        g.orion_addr = format!("orion+tcp://127.0.0.1:{orion_port}");
        g.http_url = format!("http://127.0.0.1:{http_port}");
        g.sim_url = format!("http://127.0.0.1:{sim_port}");
    }

    let mut guard = ChildGuard {
        children: Vec::new(),
        registry_path: reg_path.clone(),
        cleanup_dir: if owns_temp_dir {
            Some(data_dir.clone())
        } else {
            None
        },
    };

    if !args.no_daemons {
        let orion_bin = find_in_bundle(&bundle_dir, &["bin/orion", "usr/bin/orion"])
            .unwrap_or_else(|| PathBuf::from("orion"));
        let daedalus_bin = find_in_bundle(&bundle_dir, &["bin/daedalusd", "usr/bin/daedalusd"])
            .unwrap_or_else(|| PathBuf::from("daedalusd"));
        let api_bin = find_in_bundle(&bundle_dir, &["bin/helios-api", "usr/bin/helios-api"])
            .unwrap_or_else(|| PathBuf::from("helios-api"));
        let web_dir = find_in_bundle(&bundle_dir, &["usr/share/helios-ui", "share/helios-ui"]);

        // 1. orion comm
        let mut comm_cmd = Command::new(&orion_bin);
        comm_cmd
            .arg("comm")
            .arg(&orion_conf)
            .env("ORION_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let comm_child = spawn_managed(&mut comm_cmd)?;
        let comm_pid = comm_child.id();
        guard.children.push(("orion-comm".to_owned(), comm_child));

        // Wait briefly for comm.sock
        let deadline = Instant::now() + Duration::from_secs(5);
        while !orion_sock.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }

        // 2. orion node
        let mut node_cmd = Command::new(&orion_bin);
        node_cmd
            .arg("node")
            .arg(&orion_conf)
            .env("ORION_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let node_child = spawn_managed(&mut node_cmd)?;
        let node_pid = node_child.id();
        guard.children.push(("orion-node".to_owned(), node_child));

        // 3. daedalusd
        let mut daedalus_cmd = Command::new(&daedalus_bin);
        daedalus_cmd
            .arg("--config")
            .arg(&daedalus_conf)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let daedalus_child = spawn_managed(&mut daedalus_cmd)?;
        let daedalus_pid = daedalus_child.id();
        guard
            .children
            .push(("daedalusd".to_owned(), daedalus_child));

        // 4. helios-api
        let mut api_cmd = Command::new(&api_bin);
        api_cmd
            .env(
                "HELIOS_ORION_ADDR",
                format!("unix:{}", orion_sock.display()),
            )
            .env("DAEDALUS_SOCK", &daedalus_sock)
            .env("HELIOS_STYX_DIR", &styx_dir)
            .env("HELIOS_BIND", format!("127.0.0.1:{http_port}"))
            .env("HELIOS_SETTINGS", helios_dir.join("settings.json"))
            .env("HELIOS_CALIBRATIONS", helios_dir.join("calibrations"))
            .env("HELIOS_MODELS_DIR", helios_dir.join("models"))
            .env("HELIOS_TLS_DIR", helios_dir.join("tls"))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if let Some(wd) = web_dir {
            api_cmd.env("HELIOS_WEB_DIR", wd);
        }
        let api_child = spawn_managed(&mut api_cmd)?;
        let api_pid = api_child.id();
        guard.children.push(("helios-api".to_owned(), api_child));

        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        g.children = vec![comm_pid, node_pid, daedalus_pid, api_pid];
    }

    // Write discovery registry JSON atomically.
    let reg_json = {
        let g = state.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "name": g.config.name,
            "serial": g.config.serial,
            "pid": std::process::id(),
            "orion_addr": g.orion_addr,
            "http_url": g.http_url,
            "sim_url": g.sim_url,
            "config": g.config,
        })
    };
    let tmp_reg = reg_path.with_extension("json.tmp");
    fs::write(
        &tmp_reg,
        serde_json::to_vec_pretty(&reg_json).unwrap_or_default(),
    )
    .map_err(|e| format!("write registry: {e}"))?;
    fs::rename(&tmp_reg, &reg_path).map_err(|e| format!("rename registry: {e}"))?;

    // Start virtual hardware (camera ring + Orion resources) + Sim HTTP control server.
    let hw_paths = HardwarePaths {
        orion_sock,
        styx_dir,
    };
    let hw_threads = virtual_hw::spawn_hardware_threads(hw_paths, Arc::clone(&state));
    let http_thread = {
        let st = Arc::clone(&state);
        thread::Builder::new()
            .name("sim-http".into())
            .spawn(move || http::serve_http(sim_listener, st))
            .expect("spawn sim http thread")
    };

    eprintln!(
        "helios-sim {} running: name={} serial={} orion=127.0.0.1:{} http=127.0.0.1:{} sim=127.0.0.1:{}",
        VERSION, args.config.name, args.config.serial, orion_port, http_port, sim_port
    );

    while !GLOBAL_STOP.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::Release);

    let _ = http_thread.join();
    for h in hw_threads {
        let _ = h.join();
    }
    guard.terminate_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{SimRenderer, luma_stats};
    use std::io::{Read, Write};
    use std::net::TcpStream;

    #[test]
    fn renders_apriltag_with_high_contrast_and_responds_to_exposure() {
        let stop = Arc::new(AtomicBool::new(false));
        let cfg = SimConfig {
            noise_sigma: 0.0,
            motion: SimMotion::Static,
            exposure_us: 2500,
            ..SimConfig::default()
        };
        let state = SimState::new(cfg, Arc::clone(&stop));
        let mut renderer = SimRenderer::new();
        renderer.render_into(&state, 0.0, 640, 400, 320, 200);
        let (mean_norm, lo, hi) = luma_stats(&renderer.nv12_0, 640, 400);
        assert!(
            lo <= 30 && hi >= 220,
            "expected crisp tag contrast, got {lo}..{hi}"
        );

        let mut bright_state = SimState::new(
            SimConfig {
                noise_sigma: 0.0,
                motion: SimMotion::Static,
                exposure_us: 6000,
                ..SimConfig::default()
            },
            Arc::clone(&stop),
        );
        renderer.render_into(&bright_state, 0.0, 640, 400, 320, 200);
        let (mean_bright, _, _) = luma_stats(&renderer.nv12_0, 640, 400);
        assert!(
            mean_bright > mean_norm + 20.0,
            "higher exposure should raise luma: norm={mean_norm}, bright={mean_bright}"
        );

        bright_state.config.exposure_us = 2500;
        bright_state.config.scene = SimScene::Charuco;
        bright_state.config.robot_pose = Pose6D {
            x: -0.95,
            y: 0.0,
            z: 0.0,
            roll_deg: 0.0,
            pitch_deg: 0.0,
            yaw_deg: 0.0,
        };
        renderer.render_into(&bright_state, 0.0, 640, 400, 320, 200);
        let (_, clo, chi) = luma_stats(&renderer.nv12_0, 640, 400);
        assert!(
            clo <= 30 && chi >= 220,
            "charuco contrast check {clo}..{chi}"
        );
    }

    #[test]
    fn pose_change_shifts_projected_frame_and_quaternion_parses() {
        let stop = Arc::new(AtomicBool::new(false));
        let mut st_a = SimState::new(
            SimConfig {
                noise_sigma: 0.0,
                motion: SimMotion::Static,
                ..SimConfig::default()
            },
            Arc::clone(&stop),
        );
        let mut r = SimRenderer::new();
        r.render_into(&st_a, 0.0, 640, 400, 320, 200);
        let frame_a = r.nv12_0[..640 * 400].to_vec();

        // Parse PDLib quaternion wire format directly
        let q_val = json!({
            "translation": [9.3, 4.15, 0.0],
            "quat": [0.98480775, 0.0, 0.0, 0.17364818], // ~20 deg yaw
            "timestamp_ns": 100
        });
        st_a.config.robot_pose = Pose6D::from_value(&q_val).expect("parse pdlib quat pose");
        assert!((st_a.config.robot_pose.yaw_deg - 20.0).abs() < 0.05);
        r.render_into(&st_a, 0.0, 640, 400, 320, 200);
        assert_ne!(frame_a, r.nv12_0[..640 * 400]);
    }

    #[test]
    fn http_control_roundtrip_and_child_guard_cleanup() {
        let stop = Arc::new(AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(SimState::new(
            SimConfig::default(),
            Arc::clone(&stop),
        )));
        let server_state = Arc::clone(&state);
        let srv = thread::spawn(move || http::serve_http(listener, server_state));

        let send_http = |req: &str| -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect http");
            s.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).unwrap();
            resp
        };

        let status = send_http(
            "GET /v1/sim/status HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(status.contains("200 OK"), "{status}");

        let body = r#"{"exposure_us":4200,"gain_db":6.0,"scene":"ftc2027"}"#;
        let cfg_req = format!(
            "POST /v1/sim/config HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let cfg_resp = send_http(&cfg_req);
        assert!(cfg_resp.contains("4200"), "{cfg_resp}");

        let pose_body = r#"{"robot_pose":{"x":2.0,"y":1.5,"z":0.0,"yaw_deg":45.0}}"#;
        let pose_req = format!(
            "POST /v1/sim/pose HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            pose_body.len(),
            pose_body
        );
        let pose_resp = send_http(&pose_req);
        assert!(pose_resp.contains("45.0"), "{pose_resp}");

        // Push external RGB via base64 JSON frame (4x4x3 = 48 bytes = 16x `QUFB` = 64 base64 chars)
        let b64 = "QUFB".repeat(16);
        let frame_body = format!(r#"{{"width":4,"height":4,"data_base64":"{b64}"}}"#);
        let frame_req = format!(
            "POST /v1/sim/frame HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            frame_body.len(),
            frame_body
        );
        let frame_resp = send_http(&frame_req);
        assert!(frame_resp.contains("\"ok\":true"), "{frame_resp}");

        let stop_resp =
            send_http("POST /v1/sim/stop HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
        assert!(stop_resp.contains("\"stopping\":true"), "{stop_resp}");
        assert!(stop.load(Ordering::Acquire));
        srv.join().unwrap();

        // Test ChildGuard cleans up dummy child & registry file
        let reg = env::temp_dir().join(format!("helios-sim-test-reg-{}.json", std::process::id()));
        fs::write(&reg, "{}").unwrap();
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        {
            let _cg = ChildGuard {
                children: vec![("sleep".to_owned(), child)],
                registry_path: reg.clone(),
                cleanup_dir: None,
            };
        }
        assert!(!reg.exists());
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn calibration_sync_scenes_waypoints_and_tag_alignment() {
        use crate::config::{Waypoint, evaluate_waypoints};

        let tmp = env::temp_dir().join(format!("helios-sim-cal-sync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let stop = Arc::new(AtomicBool::new(false));
        let mut st = SimState::new(SimConfig::default(), Arc::clone(&stop));
        st.calibrations_dir = Some(tmp.clone());
        st.sync_calibrations();
        let cal_raw = fs::read_to_string(tmp.join("cam0.isp0/1280x800.json")).unwrap();
        let cal: serde_json::Value = serde_json::from_str(&cal_raw).unwrap();
        assert_eq!(cal["width"], 1280);
        assert_eq!(cal["cx"], 639.5);
        assert_eq!(cal["cy"], 399.5);
        let mount_raw = fs::read_to_string(tmp.join("cam0.isp0/mount.json")).unwrap();
        let mount: serde_json::Value = serde_json::from_str(&mount_raw).unwrap();
        assert_eq!(mount["translation"]["x"], 0.25);
        assert_eq!(mount["translation"]["z"], 0.45);
        let _ = fs::remove_dir_all(&tmp);

        // Waypoints interpolation wraps yaw cleanly across +-180 deg and respects dwell.
        let wps = vec![
            Waypoint {
                pose: Pose6D {
                    x: 1.0,
                    y: 0.0,
                    z: 0.0,
                    roll_deg: 0.0,
                    pitch_deg: 0.0,
                    yaw_deg: 170.0,
                },
                dwell_s: 1.0,
                duration_s: 2.0,
            },
            Waypoint {
                pose: Pose6D {
                    x: 3.0,
                    y: 2.0,
                    z: 0.0,
                    roll_deg: 0.0,
                    pitch_deg: 0.0,
                    yaw_deg: -170.0,
                },
                dwell_s: 0.5,
                duration_s: 2.0,
            },
        ];
        let p_dwell = evaluate_waypoints(&wps, false, 0.5, Pose6D::default());
        assert!((p_dwell.x - 1.0).abs() < 1e-9);
        let p_mid = evaluate_waypoints(&wps, false, 2.0, Pose6D::default());
        assert!((p_mid.x - 2.0).abs() < 1e-6);
        assert!(
            (p_mid.yaw_deg.abs() - 180.0).abs() < 1e-6,
            "yaw={}",
            p_mid.yaw_deg
        );
        let p_end = evaluate_waypoints(&wps, false, 99.0, Pose6D::default());
        assert!((p_end.x - 3.0).abs() < 1e-9);

        // EmptyFrc / EmptyFtc / OpenWorld render cleanly without panics.
        let mut renderer = SimRenderer::new();
        for scene in [
            SimScene::Ftc2026,
            SimScene::EmptyFrc,
            SimScene::EmptyFtc,
            SimScene::OpenWorld,
        ] {
            st.config.scene = scene;
            renderer.render_into(&st, 0.0, 640, 400, 320, 200);
            let (_, lo, hi) = luma_stats(&renderer.nv12_0, 640, 400);
            assert!(hi > lo, "{scene:?} rendered flat frame");
        }

        // Reef Tag 3 (y=4.390 > cam y=4.15) projects upper-left; Tag 4 (y=4.035 < cam y=4.15) projects upper-right.
        st.config.scene = SimScene::Frc2026;
        st.config.motion = SimMotion::Static;
        st.config.gain_db = 0.0;
        st.config.noise_sigma = 0.0;
        renderer.render_into(&st, 0.0, 640, 400, 320, 200);
        let top_left_dark = (0..200).any(|y| (0..320).any(|x| renderer.nv12_0[y * 640 + x] <= 25));
        let top_right_dark =
            (0..200).any(|y| (320..640).any(|x| renderer.nv12_0[y * 640 + x] <= 25));
        assert!(
            top_left_dark && top_right_dark,
            "expected Reef tags 3 & 4 in upper-left and upper-right quadrants"
        );
    }
}
