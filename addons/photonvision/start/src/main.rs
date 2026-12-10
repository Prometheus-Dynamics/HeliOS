//! `start`: the add-on's program. Runs upstream PhotonVision (its jar unmodified) under HeliOS's
//! add-on rules, and stays while it runs:
//! - **Its page is on the port HeliOS assigned** (`HELIOS_CLAIM_WEB`): its Java is given
//!   libpvport.so (src/lib.rs). Without the library or a port it is not started, since PhotonVision
//!   carries on without a page when its port is taken.
//! - **It is ready when its page answers,** told to systemd (`NOTIFY_SOCKET`), and not before; a page
//!   that never comes, or stops answering, ends the add-on, which its unit starts again.
//! - **Its host commands** come to this program as `bash` (src/shell.rs).
//! - **Its settings** are put within the rules by the Java entry (java/.../Start.java), at each start.
//!
//! The tree (`HELIOS_TREE`, else where this program is): bin/start, shell/bash (a link to it),
//! lib/libpvport.so, jre/, jar/{start,overlay,photonvision}.jar.

mod shell;

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr as UnixAddr, UnixDatagram};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::time::{Duration, Instant};

/// How long the page may take to come up, seconds; `--page-wait` changes it.
const PAGE_WAIT: u64 = 180;
/// How often a running page is asked for, and the misses in a row that end the add-on.
const PAGE_EVERY: Duration = Duration::from_secs(30);
const PAGE_MISSES: u32 = 3;
/// What PhotonVision's page has and another server's on the port would not.
const PAGE_MARK: &str = "Photon Client";
const LIB: &str = "libpvport.so";

fn say(text: &str) {
    println!("photonvision add-on: {text}");
}

/// Whether PhotonVision's page is what answers on `port`.
fn page(port: u16) -> bool {
    let ask = || -> std::io::Result<String> {
        let mut s = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), Duration::from_secs(2))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.set_write_timeout(Some(Duration::from_secs(2)))?;
        s.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut body = Vec::new();
        s.take(64 << 10).read_to_end(&mut body)?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    };
    ask().is_ok_and(|r| r.lines().next().is_some_and(|l| l.contains(" 200")) && r.contains(PAGE_MARK))
}

/// systemd's `sd_notify`, when the unit listens.
fn notify(state: &str) {
    let Some(to) = std::env::var_os("NOTIFY_SOCKET") else { return };
    let name = to.as_encoded_bytes();
    let addr = match name.strip_prefix(b"@") {
        Some(n) => UnixAddr::from_abstract_name(n),
        None => UnixAddr::from_pathname(&to),
    };
    if let Ok(addr) = addr
        && let Ok(s) = UnixDatagram::unbound()
    {
        let _ = s.send_to_addr(state.as_bytes(), &addr);
    }
}

fn tree() -> PathBuf {
    std::env::var_os("HELIOS_TREE").map(PathBuf::from).unwrap_or_else(|| {
        let exe = std::env::current_exe().unwrap_or_default();
        exe.parent().and_then(Path::parent).unwrap_or(Path::new("/")).to_owned()
    })
}

fn java(tree: &Path, state: &Path, port: u16) -> Result<Child, String> {
    let at = |p: &str| tree.join(p);
    for need in [format!("lib/{LIB}"), "shell/bash".into(), "jre/bin/java".into(), "jar/start.jar".into(), "jar/overlay.jar".into(), "jar/photonvision.jar".into()] {
        if !at(&need).exists() {
            return Err(format!("{need} is missing from the add-on; PhotonVision is not started"));
        }
    }
    let home = state.join("home");
    std::fs::create_dir_all(&home).map_err(|e| format!("{}: {e}", home.display()))?;
    let jars = ["start", "overlay", "photonvision"].map(|j| at(&format!("jar/{j}.jar")).to_string_lossy().into_owned()).join(":");
    let mut c = Command::new(at("jre/bin/java"));
    c.current_dir(state)
        .env("PATH", at("shell"))
        .env("HOME", &home)
        .env("LD_PRELOAD", at(&format!("lib/{LIB}")))
        .env("HELIOS_CLAIM_WEB", port.to_string())
        .env_remove("NOTIFY_SOCKET")
        .arg("--enable-native-access=ALL-UNNAMED")
        .arg(format!("-Duser.home={}", home.display()))
        .args(["-cp", &jars, "org.photonvision.addon.Start"])
        // HeliOS's network is not PhotonVision's to set, nor is the board a Raspberry Pi OS one,
        // whose tools (vcgencmd) it would run every second.
        .args(["-n", "-p", "LINUX_AARCH64"]);
    // SAFETY: prctl is async-signal-safe; the child ends with this program.
    unsafe {
        c.pre_exec(|| if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) });
    }
    c.spawn().map_err(|e| format!("jre/bin/java: {e}"))
}

/// The child's end, else `None` while it runs.
fn ended(child: &mut Child) -> Option<String> {
    child.try_wait().map_or_else(|e| Some(e.to_string()), |s| s.map(|s| s.to_string()))
}

fn run(args: &[String]) -> Result<(), String> {
    let wait = match args {
        [] => PAGE_WAIT,
        [flag, s] if flag == "--page-wait" => s.parse().map_err(|_| format!("--page-wait {s}: not seconds"))?,
        _ => return Err("usage: start [--page-wait SECONDS]".into()),
    };
    let port = std::env::var("HELIOS_CLAIM_WEB").ok().and_then(|p| p.parse::<u16>().ok()).filter(|&p| p != 0);
    let Some(port) = port else {
        return Err("HeliOS has assigned no port for the page (HELIOS_CLAIM_WEB); PhotonVision is not started".into());
    };
    let state = std::env::var_os("HELIOS_STATE").map_or_else(|| std::env::current_dir().unwrap_or_default(), PathBuf::from);
    if TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), Duration::from_secs(1)).is_ok() {
        return Err(format!("port {port} is in use by another program; PhotonVision is not started"));
    }
    let mut child = java(&tree(), &state, port)?;
    let stop = |child: &mut Child, why: String| {
        // SAFETY: a signal to our own child, not yet waited for.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        for _ in 0..100 {
            if ended(child).is_some() {
                return Err(why);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
        Err(why)
    };
    let begun = Instant::now();
    while !page(port) {
        if let Some(end) = ended(&mut child) {
            return Err(format!("PhotonVision ended before its page came up ({end})"));
        }
        if begun.elapsed() > Duration::from_secs(wait) {
            return stop(&mut child, format!("PhotonVision's page did not come up on port {port} in {wait} s"));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let maps = std::fs::read_to_string(format!("/proc/{}/maps", child.id())).unwrap_or_default();
    if !maps.contains(LIB) {
        return stop(&mut child, format!("{LIB} is not loaded in PhotonVision's Java"));
    }
    notify(&format!("READY=1\nSTATUS=page on port {port}"));
    say(&format!("page on port {port}"));
    let (mut misses, mut asked) = (0, Instant::now());
    loop {
        if let Some(end) = ended(&mut child) {
            say(&format!("PhotonVision ended ({end})"));
            return Ok(());
        }
        if asked.elapsed() >= PAGE_EVERY {
            asked = Instant::now();
            misses = if page(port) { 0 } else { misses + 1 };
            if misses == PAGE_MISSES {
                return stop(&mut child, format!("PhotonVision's page stopped answering on port {port}"));
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args();
    let name = args.next().unwrap_or_default();
    let args: Vec<String> = args.collect();
    if Path::new(&name).file_name().is_some_and(|n| n == "bash") {
        return ExitCode::from(shell::run(&args) as u8);
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("photonvision add-on: {e}");
            ExitCode::FAILURE
        }
    }
}
