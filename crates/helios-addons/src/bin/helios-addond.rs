//! helios-addond: the root helper that installs and runs add-ons (docs/addons.md section 8). It does the
//! privileged steps (unpacking a root-owned tree, systemd drop-ins, mDNS records) and nothing else; helios-api
//! serves the board calls and asks it over a local socket that only helios-api's group can open.
//!
//! The socket: one JSON request per line, `{"call": NAME, "args": ARGS}`, answered by one line,
//! `{"ok": RESULT}` or `{"error": TEXT}`.
//!
//! usage: `helios-addond [--socket PATH] [--root DIR] [--facts FILE] [--keys FILE] [--group GROUP]`, or `helios-addond --stopping
//! [--root DIR]`, which its unit runs when it is stopped

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use helios_addons::cameras::Keeper;
use helios_addons::package;
use helios_addons::starts::{self, Starts};
use helios_addons::store::{BoardFacts, Store, System, UnitSpec};
use serde_json::{Value, json};

const UNIT_DIR: &str = "/run/systemd/system";
const MDNS_DIR: &str = "/run/orion/mdns.d";
const CAMERA_DIR: &str = "/run/styx/cameras";
const STYX_CONTROL: &str = "/run/styx/control.sock";
/// Where lemnosd says whether the board's security switch is on.
const SECURITY: &str = "/etc/board/security";
/// Where lemnosd says a boot was a good one: `boot <the kernel's id of it>` on a line.
const BOOT_GOOD: &str = "/run/lemnos/boot-good";
/// Lemnos's `system.start/1` fact for this boot: `held` or `go` on its first line, then why when held.
const START: &str = "/run/lemnos/start";

/// Why `/run/lemnos/start`'s text holds the board's saved work, `None` when it does not.
fn start_held_in(text: &str) -> Option<String> {
    let mut lines = text.lines().map(str::trim);
    if lines.next()? != "held" {
        return None;
    }
    Some(
        lines
            .find_map(|l| l.strip_prefix("reason "))
            .unwrap_or("restarted several times in a row without shutting down")
            .to_owned(),
    )
}
/// How often the board's cameras, those held for add-ons (Styx drops a claim when it restarts) and the add-ons' starts
/// are looked at.
const LOOK: Duration = Duration::from_secs(2);

/// The real system. `live` is the board's live `addon-*` Orion resources, as helios-api sends them with each
/// install (only helios-api talks to Orion).
#[derive(Default)]
struct Real {
    live: BTreeSet<String>,
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("systemctl")
        .args(args)
        .output()
        .map_err(|e| format!("systemctl: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "systemctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn units_args<'a>(verb: &'a str, units: &'a [String]) -> Vec<&'a str> {
    std::iter::once(verb)
        .chain(units.iter().map(String::as_str))
        .collect()
}

/// `id:port` columns of /proc/net/* for sockets in `state`.
fn ports_in(file: &str, states: &[&str]) -> Vec<u16> {
    let Ok(t) = fs::read_to_string(file) else {
        return Vec::new();
    };
    t.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let port = f.get(1)?.rsplit(':').next()?;
            states
                .contains(f.get(3)?)
                .then(|| u16::from_str_radix(port, 16).ok())
                .flatten()
        })
        .collect()
}

fn id_of(file: &str, name: &str) -> Option<u32> {
    fs::read_to_string(file).ok()?.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next()? == name)
            .then(|| f.nth(1)?.parse().ok())
            .flatten()
    })
}

impl System for Real {
    fn write_units(&self, units: &[UnitSpec]) -> Result<(), String> {
        for u in units {
            let d = Path::new(UNIT_DIR).join(format!("{}.d", u.unit));
            fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
            fs::write(d.join("50-addon.conf"), &u.dropin)
                .map_err(|e| format!("{}: {e}", d.display()))?;
        }
        systemctl(&["daemon-reload"]).map(|_| ())
    }
    fn remove_units(&self, units: &[String]) -> Result<(), String> {
        for u in units {
            let _ = fs::remove_dir_all(Path::new(UNIT_DIR).join(format!("{u}.d")));
        }
        systemctl(&["daemon-reload"]).map(|_| ())
    }
    fn stop(&self, units: &[String]) -> Result<(), String> {
        if units.is_empty() {
            Ok(())
        } else {
            systemctl(&units_args("stop", units))?;
            // One that failed stays a failed unit of the board when it is stopped, and when it is gone.
            let _ = systemctl(&units_args("reset-failed", units));
            Ok(())
        }
    }
    fn restart(&self, units: &[String], wait: bool) -> Result<(), String> {
        if units.is_empty() {
            return Ok(());
        }
        // A unit that failed before is reset, so its start limit does not hold back the new version.
        let _ = systemctl(&units_args("reset-failed", units));
        let mut a = units_args("restart", units);
        if !wait {
            a.push("--no-block");
        }
        systemctl(&a).map(|_| ())
    }
    fn signal_hup(&self, units: &[String]) -> Result<(), String> {
        let mut a = vec!["kill", "-s", "HUP"];
        a.extend(units.iter().map(String::as_str));
        systemctl(&a).map(|_| ())
    }
    fn unit_state(&self, unit: &str) -> String {
        let Ok(t) = systemctl(&["show", "-p", "ActiveState", "-p", "Job", unit]) else {
            return "unknown".into();
        };
        let of = |k: &str| t.lines().find_map(|l| l.strip_prefix(k));
        match of("ActiveState=").unwrap_or("unknown") {
            // Asked to start and not begun yet.
            "inactive" if of("Job=").is_some_and(|j| !matches!(j, "" | "0")) => "activating".into(),
            s => s.to_owned(),
        }
    }
    fn journal(&self, units: &[String], lines: u32) -> Result<String, String> {
        let mut c = Command::new("journalctl");
        c.args(["--no-pager", "-o", "short-iso", "-n", &lines.to_string()]);
        for u in units {
            c.args(["-u", u]);
        }
        let out = c.output().map_err(|e| format!("journalctl: {e}"))?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
    fn mdns(&self, addon: &str, aliases: &[String]) -> Result<(), String> {
        let f = Path::new(MDNS_DIR).join(format!("addon-{addon}.conf"));
        let changed = if aliases.is_empty() {
            fs::remove_file(&f).is_ok()
        } else {
            let text: String =
                std::iter::once(format!("# The add-on {addon}'s names (helios-addond).\n"))
                    .chain(aliases.iter().map(|a| format!("alias {a}\n")))
                    .collect();
            let kept = fs::symlink_metadata(&f).is_ok_and(|m| m.is_file() && m.uid() == 0)
                && fs::read_to_string(&f).ok().as_deref() == Some(text.as_str());
            if kept {
                false
            } else {
                fs::create_dir_all(MDNS_DIR).map_err(|e| format!("{MDNS_DIR}: {e}"))?;
                // Made new, never written through what is there: Orion reads only a file root made.
                let _ = fs::remove_file(&f);
                fs::write(&f, text).map_err(|e| format!("{}: {e}", f.display()))?;
                // Orion reads only a root-owned file no one else may write.
                fs::set_permissions(&f, fs::Permissions::from_mode(0o644))
                    .map_err(|e| format!("{}: {e}", f.display()))?;
                true
            }
        };
        if changed {
            eprintln!(
                "helios-addond: mDNS names of {addon}: {}",
                if aliases.is_empty() {
                    "none".into()
                } else {
                    aliases.join(" ")
                }
            );
            // Orion reads the files again on asking, and says goodbye only for what was removed. The add-on runs
            // whether or not its names are announced, so a failed reload is said, not fatal.
            match Command::new("orion").args(["mdns", "reload"]).output() {
                Ok(out) if out.status.success() => {}
                Ok(out) => eprintln!(
                    "helios-addond: orion mdns reload for {addon} failed ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                Err(e) => eprintln!("helios-addond: orion mdns reload for {addon}: {e}"),
            }
        }
        Ok(())
    }
    fn listening_ports(&self) -> BTreeSet<u16> {
        let mut s = BTreeSet::new();
        for f in ["/proc/net/tcp", "/proc/net/tcp6"] {
            s.extend(ports_in(f, &["0A"]));
        }
        for f in ["/proc/net/udp", "/proc/net/udp6"] {
            s.extend(ports_in(f, &["07"]));
        }
        s
    }
    fn hostname(&self) -> String {
        fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    }
    fn cameras(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(CAMERA_DIR)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".sock"))
            .filter_map(|n| n.split('.').next().map(camera_name))
            .collect();
        v.sort();
        v.dedup();
        v
    }
    fn account_ids(&self, user: &str, group: &str) -> Option<(u32, u32)> {
        Some((id_of("/etc/passwd", user)?, id_of("/etc/group", group)?))
    }
    fn chown(&self, path: &Path, uid: u32, gid: u32) -> Result<(), String> {
        std::os::unix::fs::chown(path, Some(uid), Some(gid))
            .map_err(|e| format!("{}: {e}", path.display()))
    }
    fn resource_live(&self, resource: &str) -> bool {
        self.live.contains(resource)
    }
    fn boot_id(&self) -> String {
        fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    }
    fn security_on(&self) -> bool {
        helios_diagnostics::security_on(Path::new(SECURITY))
    }
    fn start_held(&self) -> Option<String> {
        start_held_in(&fs::read_to_string(START).ok()?)
    }
    fn boot_good(&self) -> bool {
        // lemnosd leaves its mark for this boot once it has taken the boot off the firmware's count.
        let this = format!("boot {}", self.boot_id());
        fs::read_to_string(BOOT_GOOD).is_ok_and(|mark| mark.lines().any(|l| l == this))
    }
}

/// A camera's name for add-ons (docs/addons.md section 6, `${camera}`), from its Styx socket stem
/// (`<provider>_<device>-<16 hex>`, Styx's sanitized camera id and its hash): the device, without a `-sensor` role
/// suffix. `lemnos_cam0-sensor-b46698758b984a67` is `cam0`.
fn camera_name(stem: &str) -> String {
    let id = match stem.rsplit_once('-') {
        Some((head, hash)) if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            head
        }
        _ => stem,
    };
    let device = id.split_once('_').map_or(id, |(_, d)| d);
    device.strip_suffix("-sensor").unwrap_or(device).to_owned()
}

fn arg(args: &[String], flag: &str, default: &str) -> String {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_else(|| default.to_owned())
}

/// Holds the cameras the add-ons are to hold, sees to their starts, and tells them of cameras that come and go: looked
/// at after each `call`, and every few seconds. `began`: when the helper started.
fn look_after(store: &Mutex<Store<Real>>, calls: &mpsc::Receiver<()>, began: Instant) {
    let mut keeper = Keeper::new(STYX_CONTROL);
    let mut looked: Option<Instant> = None;
    loop {
        let held = {
            let store = store.lock().unwrap_or_else(|e| e.into_inner());
            if store.busy()
                && let Some(line) = store.step(began.elapsed())
            {
                eprintln!("helios-addond: {line}");
            }
            // Every look, and not after a call too: what comes and goes has that long to settle.
            if looked.is_none_or(|at| at.elapsed() >= LOOK) {
                looked = Some(Instant::now());
                for line in store.look_at_security() {
                    eprintln!("helios-addond: {line}");
                }
                if let Some(line) = store.look_at_cameras() {
                    eprintln!("helios-addond: {line}");
                }
            }
            store.held_cameras()
        };
        keeper.step(&held);
        if calls.recv_timeout(LOOK) == Err(mpsc::RecvTimeoutError::Disconnected) {
            return;
        }
        while calls.try_recv().is_ok() {}
    }
}

fn serve(conn: UnixStream, store: &Mutex<Store<Real>>, calls: &mpsc::Sender<()>) {
    let Ok(read) = conn.try_clone() else { return };
    let mut w = conn;
    for line in BufReader::new(read).lines() {
        let Ok(line) = line else { return };
        let answer = match serde_json::from_str::<Value>(&line) {
            Ok(req) => {
                let name = req["call"].as_str().unwrap_or("");
                let args = req.get("args").cloned().unwrap_or(Value::Null);
                let mut s = store.lock().unwrap_or_else(|e| e.into_inner());
                s.sys.live = args
                    .get("live_resources")
                    .and_then(Value::as_array)
                    .map(|l| {
                        l.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                match s.call(name, &args) {
                    Ok(ok) => json!({"ok": ok}),
                    Err(e) => {
                        eprintln!("helios-addond: {name}: {e}");
                        json!({"error": e})
                    }
                }
            }
            Err(e) => json!({"error": format!("not a request: {e}")}),
        };
        let _ = calls.send(());
        if writeln!(w, "{answer}").is_err() {
            return;
        }
    }
}

fn main() {
    let began = Instant::now();
    let args: Vec<String> = std::env::args().collect();
    let socket = PathBuf::from(arg(&args, "--socket", "/run/helios-addond/sock"));
    let root = PathBuf::from(arg(&args, "--root", "/data/addons"));
    // The board or the helper is being stopped, not cut off: the add-ons' start does not count against them.
    if args.iter().any(|a| a == "--stopping") {
        if let Err(e) = starts::clear(&root) {
            eprintln!("helios-addond: {e}");
        }
        return;
    }
    let facts_path = arg(&args, "--facts", "/usr/share/helios/addons.toml");
    let keys_path = arg(&args, "--keys", "/etc/lemnos/slot-keys");
    let group = arg(&args, "--group", "helios");

    let facts: BoardFacts = match fs::read_to_string(&facts_path)
        .map_err(|e| e.to_string())
        .and_then(|t| toml::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("helios-addond: {facts_path}: {e}");
            std::process::exit(1);
        }
    };
    let keys = package::parse_keys(&fs::read_to_string(&keys_path).unwrap_or_default());
    if keys.is_empty() {
        eprintln!("helios-addond: {keys_path} holds no key: no package is known to be anyone's");
    }
    let store = Store {
        starts: Starts::new(&root).into(),
        seen: Default::default(),
        root,
        run_dir: PathBuf::from("/run/helios-addons"),
        keys,
        secured: helios_diagnostics::security_on(Path::new(SECURITY)).into(),
        facts,
        arch: std::env::consts::ARCH.into(),
        sys: Real::default(),
    };
    for line in store.boot() {
        eprintln!("helios-addond: {line}");
    }

    let _ = fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("helios-addond: {}: {e}", socket.display());
            std::process::exit(1);
        }
    };
    let _ = fs::set_permissions(&socket, fs::Permissions::from_mode(0o660));
    if let Some(gid) = id_of("/etc/group", &group) {
        let _ = std::os::unix::fs::chown(&socket, Some(0), Some(gid));
    }
    eprintln!("helios-addond: serving {}", socket.display());
    let store = Arc::new(Mutex::new(store));
    let (called, calls) = mpsc::channel();
    let s = Arc::clone(&store);
    std::thread::spawn(move || look_after(&s, &calls, began));
    for conn in listener.incoming().flatten() {
        let (s, called) = (Arc::clone(&store), called.clone());
        std::thread::spawn(move || serve(conn, &s, &called));
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_start_fact_holds_only_when_it_says_held() {
        assert_eq!(
            super::start_held_in(
                "held\nunclean 3\nspread_ms 500\nreason restarted 3 times: power?\n"
            )
            .as_deref(),
            Some("restarted 3 times: power?")
        );
        assert_eq!(super::start_held_in("go\nunclean 0\nspread_ms 0\n"), None);
        assert_eq!(super::start_held_in(""), None);
    }

    use super::camera_name;

    #[test]
    fn camera_names() {
        assert_eq!(camera_name("lemnos_cam0-sensor-b46698758b984a67"), "cam0");
        assert_eq!(camera_name("lemnos_cam1-sensor-0123456789abcdef"), "cam1");
        assert_eq!(camera_name("usb_front-0123456789abcdef"), "front");
        assert_eq!(camera_name("plain"), "plain");
    }
}
