//! `board.diagnostics.capture` and `board.diagnostics.fetch` (docs/diagnostics.md): what the board's software is
//! doing now, read only, into one bounded archive a client fetches a piece at a time.
//!
//! A capture runs its parts side by side, each within its own time limit and its own byte cap, so a stuck part
//! (a journal that does not answer, a control socket that hangs) costs its own limit and nothing else, and the
//! archive is bounded by construction. Every text a part takes is scrubbed of secrets before it is written. The
//! archive is a plain tar: the parts' files, `manifest.json` (each part's outcome and each file's size and SHA-256)
//! and `SHA256SUMS` last. With the board's security switch on, only an operator (an enrolled key, through Orion) or
//! root on the board may capture or fetch.
//!
//! helios-api serves it on the board ([`Places::board`]); Atlas's simulated board links it with a [`Places`] of its
//! own folders, the programs' outputs read from files ([`Places::programs`]), so a simulated capture is this code.
//! The library builds on Windows (Atlas's release); there a part that needs a Unix socket says so, and the root side
//! ([`root_answer`]) is not there.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Where captures are kept (helios-api's own data): the newest [`KEEP`].
const CAPTURES: &str = "/data/helios/diagnostics";
/// The board's diagnostics, one folder per service (`/data/diagnostics/lemnos`, ...), collected whole.
const COLLECT: &str = "/data/diagnostics";
/// The board's security view (docs/slots.md "The security switch"), as the console gate reads it.
const SECURITY_VIEW: &str = "/etc/board/security";
/// The root helper's folder (raze-base-files: board-diagnostics-threads): a token written to `ask` is answered
/// with `<token>.txt`, every thread's wchan and stack and every fd, which only root can read.
const ROOT_HELPER: &str = "/run/board-diagnostics";
/// Styx's control socket: `list` gives each camera's status line.
const STYX_CONTROL: &str = "/run/styx/control.sock";
/// The board's own services, whose processes the thread parts read.
const WATCHED: [&str; 7] = [
    "styx-service",
    "helios-api",
    "daedalusd",
    "lemnosd",
    "orion-comm",
    "orion-node",
    "helios-addond",
];
/// The units whose status the `units` part reads.
const UNITS: [&str; 8] = [
    "helios-api",
    "helios-addond",
    "lemnosd",
    "orion-comm",
    "orion-node",
    "styx-service",
    "daedalusd",
    "daedalusd.socket",
];

/// Captures kept; older ones are removed when a new one is made.
pub const KEEP: usize = 3;
/// The most bytes one `fetch` gives. Its answer is an Orion action's output, which holds under 64 KiB (65,394 bytes
/// for this action): the piece as base64, a third larger, with its offset, size and hash beside it.
pub const PIECE_MAX: u64 = 48_000;
/// The most bytes of all the parts' files together (each part's cap below adds up to it): the archive is this, its
/// headers, the manifest and the sums.
pub const PARTS_MAX: usize = 8 * 1024 * 1024;
/// The most bytes of one collected file (its newest bytes are kept) and of all of them.
const COLLECT_FILE_MAX: usize = 1024 * 1024;

/// Where a capture reads and writes: the board's paths, or a test's.
#[derive(Clone, Debug)]
pub struct Places {
    pub captures: PathBuf,
    pub collect: PathBuf,
    pub security_view: PathBuf,
    pub root_helper: PathBuf,
    pub styx_control: PathBuf,
    pub proc: PathBuf,
    /// The OS release file.
    pub os_release: PathBuf,
    /// `None` on a board: the parts run journalctl, systemctl and df. `Some(dir)`: each program's output is read from
    /// `<dir>/<program>.txt` instead (a simulated board's), and a missing file says the program is not there.
    pub programs: Option<PathBuf>,
}

impl Places {
    /// The board's own paths.
    pub fn board() -> Self {
        Places {
            captures: CAPTURES.into(),
            collect: COLLECT.into(),
            security_view: SECURITY_VIEW.into(),
            root_helper: ROOT_HELPER.into(),
            styx_control: STYX_CONTROL.into(),
            proc: "/proc".into(),
            os_release: "/etc/os-release".into(),
            programs: None,
        }
    }
}

/// Whether the board's security switch is on, as the console gate (raze-base-files: console-allowed) reads the
/// view: absent is off (it is absent until Lemnos renders it), exactly `off` then `generation N` is off, and anything
/// else (on, or a view that does not read) is on.
pub fn security_on(view: &Path) -> bool {
    let text = match fs::read_to_string(view) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let lines: Vec<&str> = text.lines().collect();
    let generation = lines
        .get(1)
        .and_then(|l| l.strip_prefix("generation "))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
    !(lines.len() == 2 && lines[0] == "off" && generation)
}

/// Whether `caller` (Orion's name for who asked, `operator:<key>`, `local:<uid>`, ...; empty for an HTTP client)
/// may capture or fetch: anyone with the switch off, an operator or root with it on.
pub fn admit(caller: &str, security_on: bool) -> Result<(), String> {
    if !security_on || caller.starts_with("operator:") || caller == "local:0" {
        return Ok(());
    }
    Err(refusal(caller))
}

/// The words a caller is refused with while the switch is on (`caller` as [`admit`] takes it).
pub fn refusal(caller: &str) -> String {
    let who = if caller.is_empty() {
        "an HTTP client"
    } else {
        caller
    };
    format!(
        "the board's security switch is on: a diagnostics capture is for an operator (an enrolled key, through \
         Orion) or root on the board, not {who}"
    )
}

/// What a part made: files (a path inside the capture, its bytes), and whether a cap cut any of them.
#[derive(Default)]
struct Made {
    files: Vec<(String, Vec<u8>)>,
    truncated: bool,
    /// Something the part could not read, said in the manifest beside a part that still made files.
    note: Option<String>,
}

type PartFn = fn(&Places, &Ask) -> Result<Made, String>;

/// One part: its name, time limit, byte cap and what it does.
struct Part {
    name: &'static str,
    limit: Duration,
    cap: usize,
    run: PartFn,
}

/// What the caller asked, and what helios-api knows of itself.
#[derive(Clone)]
pub struct Ask {
    pub journal_seconds: u64,
    /// helios-api's own state (its faults, its health, its log), as JSON.
    pub helios: Value,
}

const PARTS: [Part; 8] = [
    Part {
        name: "system",
        limit: Duration::from_secs(5),
        cap: 256 * 1024,
        run: part_system,
    },
    Part {
        name: "units",
        limit: Duration::from_secs(10),
        cap: 512 * 1024,
        run: part_units,
    },
    Part {
        name: "journal",
        limit: Duration::from_secs(20),
        cap: 3 * 1024 * 1024 + 448 * 1024,
        run: part_journal,
    },
    Part {
        name: "threads",
        limit: Duration::from_secs(5),
        cap: 512 * 1024,
        run: part_threads,
    },
    Part {
        name: "threads-root",
        limit: Duration::from_secs(10),
        cap: 1024 * 1024,
        run: part_threads_root,
    },
    Part {
        name: "styx",
        limit: Duration::from_secs(3),
        cap: 64 * 1024,
        run: part_styx,
    },
    Part {
        name: "collected",
        limit: Duration::from_secs(10),
        cap: 2 * 1024 * 1024,
        run: part_collected,
    },
    Part {
        name: "helios",
        limit: Duration::from_secs(2),
        cap: 256 * 1024,
        run: part_helios,
    },
];

/// What a capture may add after its parts: scrubbing, hashing and writing an archive of at most [`PARTS_MAX`].
pub const WRITE_ALLOWANCE: Duration = Duration::from_secs(3);

/// The longest a capture takes: its slowest part's limit (each part is waited for only up to its own), then
/// [`WRITE_ALLOWANCE`]. A client waits this for `board.diagnostics.capture`, plus its own answer margin.
pub const CAPTURE_LIMIT: Duration =
    Duration::from_millis(longest_part().as_millis() as u64 + WRITE_ALLOWANCE.as_millis() as u64);

const fn longest_part() -> Duration {
    let (mut longest, mut i) = (Duration::ZERO, 0);
    while i < PARTS.len() {
        if PARTS[i].limit.as_millis() > longest.as_millis() {
            longest = PARTS[i].limit;
        }
        i += 1;
    }
    longest
}

// The archive is bounded by construction: the parts' caps add up to no more than PARTS_MAX.
const _: () = {
    let (mut total, mut i) = (0, 0);
    while i < PARTS.len() {
        total += PARTS[i].cap;
        i += 1;
    }
    assert!(
        total <= PARTS_MAX,
        "the diagnostics parts' caps add up to more than PARTS_MAX"
    );
};

/// One capture at a time.
static RUNNING: Mutex<()> = Mutex::new(());

/// `board.diagnostics.capture`: every part, side by side, each within its limit; the archive is written, the
/// oldest captures beyond [`KEEP`] are removed, and the answer is `{name, bytes, sha256, parts}`.
pub fn capture(
    places: &Places,
    board: &str,
    version: &str,
    caller: &str,
    ask: &Ask,
) -> Result<Value, String> {
    admit(caller, security_on(&places.security_view))?;
    let _one = RUNNING
        .try_lock()
        .map_err(|_| "a diagnostics capture is already running".to_owned())?;
    capture_parts(places, board, version, caller, ask, &PARTS)
}

fn capture_parts(
    places: &Places,
    board: &str,
    version: &str,
    caller: &str,
    ask: &Ask,
    parts: &[Part],
) -> Result<Value, String> {
    let started = SystemTime::now();
    let stamp = utc_stamp(started);
    let name = format!("capture-{stamp}.tar");
    let top = format!("capture-{stamp}");

    // Every part at once: the slowest part's limit is the capture's.
    let (tx, rx) = mpsc::channel::<(usize, Result<Made, String>, f64)>();
    for (index, part) in parts.iter().enumerate() {
        let sender = tx.clone();
        let (places, ask, run) = (places.clone(), ask.clone(), part.run);
        let spawned = thread::Builder::new()
            .name(format!("helios-diag-{}", part.name))
            .spawn(move || {
                let t0 = Instant::now();
                let made = run(&places, &ask);
                let _ = sender.send((index, made, t0.elapsed().as_secs_f64()));
            });
        if let Err(err) = spawned {
            let _ = tx.send((index, Err(format!("no thread for it: {err}")), 0.0));
        }
    }
    drop(tx);
    // Each part is waited for up to its own limit and no longer: the capture ends when every part has answered or
    // is past its limit, so a stuck part costs its own limit, not the longest one.
    let started_at = Instant::now();
    let mut outcomes: BTreeMap<usize, (Result<Made, String>, f64)> = BTreeMap::new();
    loop {
        let wait = parts
            .iter()
            .enumerate()
            .filter(|(index, _)| !outcomes.contains_key(index))
            .filter_map(|(_, part)| {
                (started_at + part.limit).checked_duration_since(Instant::now())
            })
            .max();
        let Some(wait) = wait else { break };
        match rx.recv_timeout(wait) {
            Ok((index, made, seconds)) => {
                // A part that answered after its own limit is late: what it made is not taken.
                let made = if seconds > parts[index].limit.as_secs_f64() {
                    Err(format!("did not finish within {:?}", parts[index].limit))
                } else {
                    made
                };
                outcomes.insert(index, (made, seconds));
            }
            Err(_) => break,
        }
    }

    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut manifest_parts = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let (made, seconds) = outcomes.remove(&index).unwrap_or_else(|| {
            (
                Err(format!("did not finish within {:?}", part.limit)),
                part.limit.as_secs_f64(),
            )
        });
        let mut entry =
            json!({ "name": part.name, "seconds": (seconds * 1000.0).round() / 1000.0 });
        match made {
            Ok(mut made) => {
                let mut bytes = 0usize;
                for (_, data) in &mut made.files {
                    let mut text = scrub(&String::from_utf8_lossy(data)).into_bytes();
                    if bytes + text.len() > part.cap {
                        let keep = part.cap.saturating_sub(bytes);
                        text = tail(&text, keep);
                        made.truncated = true;
                    }
                    bytes += text.len();
                    *data = text;
                }
                entry["ok"] = json!(true);
                entry["bytes"] = json!(bytes);
                entry["truncated"] = json!(made.truncated);
                if let Some(note) = made.note {
                    entry["note"] = json!(scrub(&note));
                }
                for (path, data) in made.files {
                    files.push((format!("{top}/{path}"), data));
                }
            }
            Err(err) => {
                entry["ok"] = json!(false);
                entry["bytes"] = json!(0);
                entry["truncated"] = json!(false);
                entry["error"] = json!(scrub(&err));
            }
        }
        manifest_parts.push(entry);
    }

    let listed: Vec<Value> = files
        .iter()
        .map(|(path, data)| json!({ "path": path, "bytes": data.len(), "sha256": hex(&Sha256::digest(data)) }))
        .collect();
    let manifest = json!({
        "format": "helios.diagnostics",
        "board": board,
        "version": version,
        "time": stamp,
        "caller": if caller.is_empty() { "http" } else { caller },
        "journal_seconds": ask.journal_seconds,
        "parts": manifest_parts,
        "files": listed,
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    files.push((format!("{top}/manifest.json"), manifest_bytes));
    let sums: String = files
        .iter()
        .map(|(path, data)| {
            format!(
                "{}  {}\n",
                hex(&Sha256::digest(data)),
                path.trim_start_matches(&format!("{top}/"))
            )
        })
        .collect();
    files.push((format!("{top}/SHA256SUMS"), sums.into_bytes()));

    let mtime = started
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let archive = tar(&files, mtime)?;
    let sha = hex(&Sha256::digest(&archive));
    fs::create_dir_all(&places.captures)
        .map_err(|e| format!("cannot make {}: {e}", places.captures.display()))?;
    let path = places.captures.join(&name);
    let part_path = places.captures.join(format!(".{name}.part"));
    fs::write(&part_path, &archive)
        .and_then(|()| fs::write(places.captures.join(format!("{name}.sha256")), &sha))
        .and_then(|()| fs::rename(&part_path, &path))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    prune(&places.captures, KEEP);
    Ok(json!({ "name": name, "bytes": archive.len(), "sha256": sha, "parts": manifest["parts"] }))
}

/// `board.diagnostics.fetch`: `length` bytes from `offset` of capture `name`, as base64, with its size and hash.
pub fn fetch(
    places: &Places,
    caller: &str,
    name: &str,
    offset: u64,
    length: u64,
) -> Result<Value, String> {
    admit(caller, security_on(&places.security_view))?;
    if !valid_name(name) {
        return Err(format!(
            "{name:?} is not a capture's name (capture-<time>.tar)"
        ));
    }
    let path = places.captures.join(name);
    let mut file = fs::File::open(&path)
        .map_err(|_| format!("there is no capture {name} (the newest {KEEP} are kept)"))?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let sha = fs::read_to_string(places.captures.join(format!("{name}.sha256")))
        .map_err(|e| e.to_string())?;
    if offset > size {
        return Err(format!(
            "offset {offset} is past the end of {name} ({size} bytes)"
        ));
    }
    let length = length.clamp(1, PIECE_MAX).min(size - offset);
    let mut data = vec![0u8; length as usize];
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    file.read_exact(&mut data).map_err(|e| e.to_string())?;
    Ok(json!({
        "offset": offset,
        "size": size,
        "sha256": sha.trim(),
        "data_base64": base64(&data),
    }))
}

fn valid_name(name: &str) -> bool {
    name.strip_prefix("capture-")
        .and_then(|rest| rest.strip_suffix(".tar"))
        .is_some_and(|stamp| {
            !stamp.is_empty()
                && stamp
                    .bytes()
                    .all(|c| c.is_ascii_digit() || c == b'T' || c == b'Z')
        })
}

/// Removes the oldest captures beyond `keep` (the names sort by time).
fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| valid_name(n))
        .collect();
    names.sort();
    let drop = names.len().saturating_sub(keep);
    for name in &names[..drop] {
        let _ = fs::remove_file(dir.join(name));
        let _ = fs::remove_file(dir.join(format!("{name}.sha256")));
    }
}

// ---------------------------------------------------------------------------------------------------------- parts

/// The kernel, uptime, load, memory and pressure, the OS release, the switch, the disks.
fn part_system(places: &Places, _: &Ask) -> Result<Made, String> {
    let mut out = String::new();
    for file in [
        "version",
        "uptime",
        "loadavg",
        "meminfo",
        "pressure/cpu",
        "pressure/memory",
        "pressure/io",
    ] {
        let text = fs::read_to_string(places.proc.join(file))
            .unwrap_or_else(|e| format!("(not read: {e})\n"));
        out.push_str(&format!("== /proc/{file}\n{text}\n"));
    }
    let release =
        fs::read_to_string(&places.os_release).unwrap_or_else(|e| format!("(not read: {e})\n"));
    out.push_str(&format!("== {}\n{release}\n", places.os_release.display()));
    out.push_str(&format!(
        "== security switch ({})\n{}\n\n",
        places.security_view.display(),
        if security_on(&places.security_view) {
            "on"
        } else {
            "off"
        }
    ));
    out.push_str(&format!(
        "== df -h\n{}\n",
        command(places, "df", &["-h"], Duration::from_secs(3))
    ));
    Ok(Made {
        files: vec![("system.txt".into(), out.into_bytes())],
        ..Made::default()
    })
}

/// Failed units and each board service's status.
fn part_units(places: &Places, _: &Ask) -> Result<Made, String> {
    let limit = Duration::from_secs(4);
    let mut out = format!(
        "== systemctl --failed\n{}\n",
        command(places, "systemctl", &["--no-pager", "--failed"], limit)
    );
    let mut args = vec!["--no-pager", "status", "-n", "0"];
    args.extend(UNITS);
    out.push_str(&format!(
        "== systemctl status\n{}\n",
        command(places, "systemctl", &args, limit)
    ));
    Ok(Made {
        files: vec![("units.txt".into(), out.into_bytes())],
        ..Made::default()
    })
}

/// The journal of the last `journal_seconds`, every unit, oldest first (the newest kept when it is cut).
fn part_journal(places: &Places, ask: &Ask) -> Result<Made, String> {
    let since = format!("--since=-{}s", ask.journal_seconds.clamp(10, 86_400));
    let out = command(
        places,
        "journalctl",
        &["--no-pager", "-o", "short-iso-precise", &since],
        Duration::from_secs(18),
    );
    Ok(Made {
        files: vec![("journal.txt".into(), out.into_bytes())],
        ..Made::default()
    })
}

/// Each watched process's threads as this program can read them: name and state always, wchan and the fds where
/// the kernel lets it (root reads them all: `threads-root`).
fn part_threads(places: &Places, _: &Ask) -> Result<Made, String> {
    let (text, unreadable) = threads_text(&places.proc, false);
    Ok(Made {
        files: vec![("threads.txt".into(), text.into_bytes())],
        truncated: false,
        note: unreadable
            .then(|| "some wchan and fds are root's to read: see threads-root".to_owned()),
    })
}

/// Each watched process (`== <comm> pid <pid>`), a line per thread (`tid <tab> name <tab> state <tab> wchan`, then
/// with `stacks` its kernel stack, indented) and its fds by kind (`fd <tab> kind <tab> count`); and whether anything
/// could not be read.
fn threads_text(proc_dir: &Path, stacks: bool) -> (String, bool) {
    let mut out = String::new();
    let mut unreadable = false;
    for (pid, comm) in watched(proc_dir) {
        out.push_str(&format!("== {comm} pid {pid}\n"));
        let tasks = proc_dir.join(pid.to_string()).join("task");
        let mut tids: Vec<u32> = fs::read_dir(&tasks)
            .map(|d| {
                d.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        tids.sort_unstable();
        for tid in tids {
            let task = tasks.join(tid.to_string());
            let name = read_trim(&task.join("comm"));
            let state = fs::read_to_string(task.join("stat"))
                .ok()
                .and_then(|s| {
                    s.rsplit_once(") ")
                        .and_then(|(_, r)| r.split(' ').next().map(str::to_owned))
                })
                .unwrap_or_else(|| "?".into());
            let wchan = match read_trim(&task.join("wchan")).as_str() {
                "" | "0" => {
                    unreadable = true;
                    "-".to_owned()
                }
                w => w.to_owned(),
            };
            out.push_str(&format!("{tid}\t{name}\t{state}\t{wchan}\n"));
            if stacks {
                match fs::read_to_string(task.join("stack")) {
                    Ok(stack) => {
                        for frame in stack.lines() {
                            out.push_str(&format!("\t\t{frame}\n"));
                        }
                    }
                    Err(_) => unreadable = true,
                }
            }
        }
        match fd_counts(&proc_dir.join(pid.to_string()).join("fd")) {
            Some(counts) => {
                for (class, n) in counts {
                    out.push_str(&format!("fd\t{class}\t{n}\n"));
                }
            }
            None => {
                unreadable = true;
                out.push_str("fd\t(not readable as this user)\n");
            }
        }
        out.push('\n');
    }
    (out, unreadable)
}

/// `helios-api diagnostics-threads`, run as root by board-diagnostics-threads.service when helios-api writes a token
/// to `<dir>/ask`: the watched threads with their kernel stacks, into `<dir>/<token>.txt` (0640, the unit's group
/// diagcapture), the one answer kept. It takes nothing but the token (hex, 1 to 32 characters), reads `/proc`, and
/// writes only a file it makes itself (create_new: never one another user put there, a link above all).
#[cfg(unix)]
pub fn root_answer(dir: &Path, proc_dir: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let ask = fs::read_to_string(dir.join("ask"))
        .map_err(|e| format!("no ask in {}: {e}", dir.display()))?;
    let token = ask.lines().next().unwrap_or_default();
    if token.is_empty()
        || token.len() > 32
        || !token
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err("refused a token that is not 1 to 32 hex digits: the ask is ignored".into());
    }
    let (text, _) = threads_text(proc_dir, true);
    let part = dir.join(format!(".answer.{token}.{}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(&part)
        .map_err(|e| format!("cannot make {}: {e}", part.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.set_permissions(fs::Permissions::from_mode(0o640)))
        .map_err(|e| format!("cannot write {}: {e}", part.display()))?;
    drop(file);
    // One answer kept: the older ones go (remove and rename replace a name; they follow no link).
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.ends_with(".txt"))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let answer = dir.join(format!("{token}.txt"));
    fs::rename(&part, &answer)
        .map_err(|e| format!("cannot put the answer at {}: {e}", answer.display()))?;
    Ok(answer)
}

/// The root helper's answer: every watched thread's wchan and kernel stack, and each process's fds by kind.
fn part_threads_root(places: &Places, _: &Ask) -> Result<Made, String> {
    let dir = &places.root_helper;
    if !dir.is_dir() {
        return Err(format!(
            "no root helper on this board ({}): the threads part has what this program can read",
            dir.display()
        ));
    }
    let token = format!(
        "{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let answer = dir.join(format!("{token}.txt"));
    fs::write(dir.join("ask"), format!("{token}\n"))
        .map_err(|e| format!("cannot ask the root helper: {e}"))?;
    let until = Instant::now() + Duration::from_secs(9);
    while Instant::now() < until {
        if let Ok(text) = fs::read(&answer) {
            let _ = fs::remove_file(&answer);
            return Ok(Made {
                files: vec![("threads-root.txt".into(), text)],
                ..Made::default()
            });
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err("the root helper did not answer within 9 s".to_owned())
}

/// Styx's camera status lines (the control socket's `list`: state, isp active and reason, health, last error,
/// stall).
fn part_styx(places: &Places, _: &Ask) -> Result<Made, String> {
    let lines = control_list(&places.styx_control, Duration::from_millis(2500))?;
    Ok(Made {
        files: vec![(
            "styx-status.txt".into(),
            (lines.join("\n") + "\n").into_bytes(),
        )],
        ..Made::default()
    })
}

/// Every service's folder under /data/diagnostics, whole: text files, each at most 1 MiB (its newest bytes).
fn part_collected(places: &Places, _: &Ask) -> Result<Made, String> {
    let mut made = Made::default();
    let Ok(services) = fs::read_dir(&places.collect) else {
        made.note = Some(format!("{} is not there", places.collect.display()));
        return Ok(made);
    };
    let mut skipped = Vec::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    for service in services.flatten() {
        let Ok(entries) = fs::read_dir(service.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_file()) {
                paths.push(entry.path());
            }
        }
    }
    paths.sort();
    for path in paths {
        let rel = path
            .strip_prefix(&places.collect)
            .unwrap_or(&path)
            .display()
            .to_string();
        let Ok(data) = fs::read(&path) else {
            skipped.push(format!("{rel} (not readable)"));
            continue;
        };
        if std::str::from_utf8(&data).is_err() {
            skipped.push(format!("{rel} (not text)"));
            continue;
        }
        if data.len() > COLLECT_FILE_MAX {
            made.truncated = true;
        }
        made.files
            .push((format!("collected/{rel}"), tail(&data, COLLECT_FILE_MAX)));
    }
    if !skipped.is_empty() {
        made.note = Some(format!("not taken: {}", skipped.join(", ")));
    }
    Ok(made)
}

/// helios-api's own state, as the bridge gave it.
fn part_helios(_: &Places, ask: &Ask) -> Result<Made, String> {
    let text = serde_json::to_vec_pretty(&ask.helios).map_err(|e| e.to_string())?;
    Ok(Made {
        files: vec![("helios-api.json".into(), text)],
        ..Made::default()
    })
}

// -------------------------------------------------------------------------------------------------------- helpers

/// The watched processes (pid, comm), by pid.
fn watched(proc_dir: &Path) -> Vec<(u32, String)> {
    let mut found: Vec<(u32, String)> = fs::read_dir(proc_dir)
        .map(|d| {
            d.filter_map(|e| {
                let pid: u32 = e.ok()?.file_name().to_str()?.parse().ok()?;
                let comm = read_trim(&proc_dir.join(pid.to_string()).join("comm"));
                WATCHED.contains(&comm.as_str()).then_some((pid, comm))
            })
            .collect()
        })
        .unwrap_or_default();
    found.sort_unstable();
    found
}

/// A process's fds by what they are (Styx's question): memfd:shm-ring, memfd:camera, other memfds, dmabuf,
/// socket, pipe, anon_inode, device, file. `None` when the folder cannot be read.
fn fd_counts(fd_dir: &Path) -> Option<BTreeMap<&'static str, usize>> {
    let entries = fs::read_dir(fd_dir).ok()?;
    let mut counts = BTreeMap::new();
    for entry in entries.flatten() {
        let target = fs::read_link(entry.path())
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        *counts.entry(fd_class(&target)).or_insert(0) += 1;
    }
    Some(counts)
}

fn fd_class(target: &str) -> &'static str {
    let memfd = target.strip_prefix("/memfd:");
    match () {
        _ if memfd.is_some_and(|m| m.starts_with("shm-ring")) => "memfd:shm-ring",
        _ if memfd.is_some_and(|m| m.starts_with("camera")) => "memfd:camera",
        _ if memfd.is_some() => "memfd:other",
        _ if target.starts_with("/dmabuf:") || target.contains("dmabuf") => "dmabuf",
        _ if target.starts_with("socket:") => "socket",
        _ if target.starts_with("pipe:") => "pipe",
        _ if target.starts_with("anon_inode:") => "anon_inode",
        _ if target.starts_with("/dev/") => "device",
        _ => "file",
    }
}

/// A control socket's `list` answer: the lines before `ok`, or the service's `err`.
#[cfg(not(unix))]
fn control_list(socket: &Path, _: Duration) -> Result<Vec<String>, String> {
    Err(format!(
        "{} is a Unix socket, and this system has none",
        socket.display()
    ))
}

/// A control socket's `list` answer: the lines before `ok`, or the service's `err`.
#[cfg(unix)]
fn control_list(socket: &Path, limit: Duration) -> Result<Vec<String>, String> {
    let deadline = Instant::now() + limit;
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("cannot reach {}: {e}", socket.display()))?;
    stream
        .set_write_timeout(Some(limit))
        .map_err(|e| e.to_string())?;
    stream.write_all(b"list\n").map_err(|e| e.to_string())?;
    let mut answer = Vec::new();
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| {
                format!(
                    "{} did not answer within {} ms",
                    socket.display(),
                    limit.as_millis()
                )
            })?;
        stream
            .set_read_timeout(Some(left))
            .map_err(|e| e.to_string())?;
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(format!(
                    "{} closed before its answer ended",
                    socket.display()
                ));
            }
            Ok(_) if byte[0] == b'\n' => {
                let line = String::from_utf8_lossy(&buf)
                    .trim_end_matches('\r')
                    .to_owned();
                buf.clear();
                if line == "ok" {
                    return Ok(answer);
                }
                if let Some(why) = line.strip_prefix("err") {
                    return Err(format!("the service says: {}", why.trim()));
                }
                if answer.len() >= 256 {
                    return Err("the answer has too many lines".into());
                }
                answer.push(line);
            }
            Ok(_) if buf.len() >= 16 * 1024 => {
                return Err("a line of the answer is too long".into());
            }
            Ok(_) => buf.push(byte[0]),
            // A read that waited out its time is the deadline, said as such (the kernel says EAGAIN).
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(format!(
                    "{} did not answer within {} ms",
                    socket.display(),
                    limit.as_millis()
                ));
            }
            Err(e) => return Err(format!("{} did not answer: {e}", socket.display())),
        }
    }
}

/// A command's stdout and stderr, or why there is none; killed at `limit`. With [`Places::programs`], the output is
/// read from `<dir>/<program>.txt` instead.
fn command(places: &Places, program: &str, args: &[&str], limit: Duration) -> String {
    if let Some(dir) = &places.programs {
        return fs::read_to_string(dir.join(format!("{program}.txt")))
            .unwrap_or_else(|_| format!("({program} is not on this board)\n"));
    }
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => return format!("({program} did not start: {err})\n"),
    };
    let (mut stdout, mut stderr) = (child.stdout.take(), child.stderr.take());
    let out = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(s) = stderr.as_mut() {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let until = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < until => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let mut text = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
    let stderr = err.join().unwrap_or_default();
    if !stderr.is_empty() {
        text.push_str(&String::from_utf8_lossy(&stderr));
    }
    match status {
        None => text.push_str(&format!(
            "({program} was stopped at {} s)\n",
            limit.as_secs()
        )),
        Some(s) if !s.success() => text.push_str(&format!("({program} ended: {s})\n")),
        Some(_) => {}
    }
    text
}

fn read_trim(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

/// The last `keep` bytes of `data`.
fn tail(data: &[u8], keep: usize) -> Vec<u8> {
    data[data.len().saturating_sub(keep)..].to_vec()
}

/// The words a secret follows: on a line holding one, what comes after its `=` or `:` is scrubbed.
const SECRET_WORDS: [&str; 14] = [
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "psk",
    "private_key",
    "privatekey",
    "private-key",
    "api_key",
    "apikey",
    "authorization",
    "cookie",
    "seed",
];

/// `text` with its secrets taken out: a private key block (PEM) whole, and on a line naming a secret
/// ([`SECRET_WORDS`], case ignored), everything after the first `=` or `:` that follows the word.
pub fn scrub(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_key = false;
    for line in text.split_inclusive('\n') {
        let lower = line.to_ascii_lowercase();
        if lower.contains("-----begin") && lower.contains("private key") {
            in_key = true;
            out.push_str("[scrubbed: a private key]\n");
            continue;
        }
        if in_key {
            if lower.contains("-----end") {
                in_key = false;
            }
            continue;
        }
        let cut = SECRET_WORDS
            .iter()
            .filter_map(|word| {
                let at = lower.find(word)? + word.len();
                lower[at..].find(['=', ':']).map(|sep| at + sep + 1)
            })
            .min();
        match cut {
            Some(at) => {
                out.push_str(&line[..at]);
                out.push_str(" [scrubbed]");
                if line.ends_with('\n') {
                    out.push('\n');
                }
            }
            None => out.push_str(line),
        }
    }
    out
}

/// A plain (ustar) tar of `files`, each 0644 root's, at `mtime`.
fn tar(files: &[(String, Vec<u8>)], mtime: u64) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for (path, data) in files {
        if path.len() > 100 {
            return Err(format!("{path} is longer than a tar name may be (100)"));
        }
        let mut header = [0u8; 512];
        header[..path.len()].copy_from_slice(path.as_bytes());
        let mut field = |at: usize, len: usize, value: u64| {
            let text = format!("{value:0width$o}\0", width = len - 1);
            header[at..at + len].copy_from_slice(text.as_bytes());
        };
        field(100, 8, 0o644);
        field(108, 8, 0);
        field(116, 8, 0);
        field(124, 12, data.len() as u64);
        field(136, 12, mtime);
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

/// Standard Base64 (RFC 4648), padded.
pub fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `YYYYMMDDTHHMMSSZ` for `time` (UTC).
fn utc_stamp(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("helios-diag-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn places(dir: &Path) -> Places {
        Places {
            captures: dir.join("captures"),
            collect: dir.join("collect"),
            security_view: dir.join("security"),
            root_helper: dir.join("helper"),
            styx_control: dir.join("control.sock"),
            proc: dir.join("proc"),
            os_release: dir.join("os-release"),
            programs: Some(dir.join("programs")),
        }
    }

    fn ask() -> Ask {
        Ask {
            journal_seconds: 60,
            helios: json!({ "faults": [], "token": "abc" }),
        }
    }

    /// Reads a tar back: (path, bytes) each.
    fn untar(mut data: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        while data.len() >= 512 && data[0] != 0 {
            let header = &data[..512];
            let name = String::from_utf8(header[..100].split(|&b| b == 0).next().unwrap().to_vec())
                .unwrap();
            let size =
                usize::from_str_radix(std::str::from_utf8(&header[124..135]).unwrap(), 8).unwrap();
            let stored =
                u32::from_str_radix(std::str::from_utf8(&header[148..154]).unwrap(), 8).unwrap();
            let mut blank = header.to_vec();
            blank[148..156].copy_from_slice(b"        ");
            assert_eq!(
                stored,
                blank.iter().map(|&b| u32::from(b)).sum::<u32>(),
                "{name}: header checksum"
            );
            out.push((name, data[512..512 + size].to_vec()));
            data = &data[512 + size.div_ceil(512) * 512..];
        }
        out
    }

    #[test]
    fn the_switch_reads_as_the_console_gate_reads_it() {
        let dir = scratch("switch");
        let view = dir.join("security");
        assert!(!security_on(&view), "absent is off");
        for (text, on) in [
            ("off\ngeneration 3\n", false),
            ("on\ngeneration 3\n", true),
            ("off\n", true),
            ("off\ngeneration x\n", true),
            ("garbage", true),
        ] {
            fs::write(&view, text).unwrap();
            assert_eq!(security_on(&view), on, "{text:?}");
        }
    }

    #[test]
    fn with_the_switch_on_only_an_operator_or_root_is_let_in() {
        for caller in ["", "local:1000", "peer:node", "anonymous"] {
            assert!(admit(caller, false).is_ok());
            let err = admit(caller, true).unwrap_err();
            assert!(err.contains("security switch is on"), "{err}");
        }
        assert!(admit("", true).unwrap_err().contains("not an HTTP client"));
        assert!(admit("operator:ab12", true).is_ok());
        assert!(admit("local:0", true).is_ok());
    }

    #[test]
    fn secrets_are_scrubbed_and_the_rest_is_kept() {
        let text = "a line\nwifi psk=hunter2 here\nAuthorization: Bearer xyz\n-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n\"seed\": \"00ff\"\nthe consumer holds every buffer\n";
        let out = scrub(text);
        for gone in ["hunter2", "Bearer", "AAAA", "00ff"] {
            assert!(!out.contains(gone), "{gone} left in:\n{out}");
        }
        for kept in [
            "a line\n",
            "wifi psk= [scrubbed]\n",
            "[scrubbed: a private key]\n",
            "the consumer holds every buffer\n",
        ] {
            assert!(out.contains(kept), "{kept:?} missing from:\n{out}");
        }
    }

    fn slow(_: &Places, _: &Ask) -> Result<Made, String> {
        thread::sleep(Duration::from_millis(1500));
        Ok(Made::default())
    }

    fn big(_: &Places, _: &Ask) -> Result<Made, String> {
        let mut text = "old\n".repeat(1000);
        text.push_str("token: abc\nnewest\n");
        Ok(Made {
            files: vec![("big.txt".into(), text.into_bytes())],
            ..Made::default()
        })
    }

    fn broken(_: &Places, _: &Ask) -> Result<Made, String> {
        Err("cannot reach it".into())
    }

    /// Parts run side by side within their own limits; a slow part is cut at its limit and the rest are taken; a
    /// part over its cap keeps its newest bytes; the archive holds the files, a manifest and SHA256SUMS that match.
    #[test]
    fn a_capture_is_bounded_and_its_manifest_and_sums_match() {
        let dir = scratch("capture");
        let p = places(&dir);
        let parts = [
            Part {
                name: "slow",
                limit: Duration::from_millis(300),
                cap: 1024,
                run: slow,
            },
            Part {
                name: "big",
                limit: Duration::from_secs(2),
                cap: 64,
                run: big,
            },
            Part {
                name: "broken",
                limit: Duration::from_secs(2),
                cap: 64,
                run: broken,
            },
            Part {
                name: "helios",
                limit: Duration::from_secs(2),
                cap: 1024,
                run: part_helios,
            },
        ];
        let t0 = Instant::now();
        let answer = capture_parts(&p, "raze-test", "dev", "operator:ab", &ask(), &parts).unwrap();
        assert!(
            t0.elapsed() < Duration::from_millis(1400),
            "the slow part held the capture"
        );
        let parts = answer["parts"].as_array().unwrap();
        assert_eq!(parts[0]["ok"], false);
        assert!(
            parts[0]["error"]
                .as_str()
                .unwrap()
                .contains("did not finish")
        );
        assert_eq!(parts[1]["ok"], true);
        assert_eq!(parts[1]["truncated"], true);
        assert_eq!(parts[2]["error"], "cannot reach it");

        let name = answer["name"].as_str().unwrap();
        assert!(valid_name(name), "{name}");
        let archive = fs::read(p.captures.join(name)).unwrap();
        assert_eq!(answer["sha256"], hex(&Sha256::digest(&archive)));
        let files = untar(&archive);
        let names: Vec<&str> = files
            .iter()
            .map(|(n, _)| n.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(
            names,
            ["big.txt", "helios-api.json", "manifest.json", "SHA256SUMS"]
        );
        let big = String::from_utf8(files[0].1.clone()).unwrap();
        assert!(
            big.len() <= 64 && big.ends_with("newest\n") && !big.contains("abc"),
            "{big:?}"
        );
        assert!(
            !String::from_utf8_lossy(&files[1].1).contains("abc"),
            "helios-api.json not scrubbed"
        );
        let sums = String::from_utf8(files[3].1.clone()).unwrap();
        for (path, data) in &files[..3] {
            let line = format!(
                "{}  {}",
                hex(&Sha256::digest(data)),
                path.rsplit('/').next().unwrap()
            );
            assert!(
                sums.lines().any(|l| l == line),
                "{line} not in SHA256SUMS:\n{sums}"
            );
        }
        let manifest: Value = serde_json::from_slice(&files[2].1).unwrap();
        assert_eq!(manifest["caller"], "operator:ab");
        assert_eq!(manifest["files"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_capture_is_fetched_in_pieces_and_the_oldest_are_removed() {
        let dir = scratch("fetch");
        let p = places(&dir);
        fs::create_dir_all(&p.captures).unwrap();
        let data: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        for stamp in [
            "20261201T000000Z",
            "20261202T000000Z",
            "20261203T000000Z",
            "20261204T000000Z",
        ] {
            fs::write(p.captures.join(format!("capture-{stamp}.tar")), &data).unwrap();
            fs::write(p.captures.join(format!("capture-{stamp}.tar.sha256")), "ab").unwrap();
        }
        prune(&p.captures, KEEP);
        assert!(!p.captures.join("capture-20261201T000000Z.tar").exists());
        assert!(p.captures.join("capture-20261204T000000Z.tar").exists());

        let piece = fetch(&p, "", "capture-20261204T000000Z.tar", 990, 100).unwrap();
        assert_eq!(piece["size"], 1000);
        assert_eq!(piece["sha256"], "ab");
        assert_eq!(piece["data_base64"], base64(&data[990..]));

        // The largest piece is an Orion action's output: that run fails over 65,393 bytes.
        let big = "capture-20261205T000000Z.tar";
        fs::write(p.captures.join(big), vec![0xff; 2 * PIECE_MAX as usize]).unwrap();
        fs::write(p.captures.join(format!("{big}.sha256")), "f".repeat(64)).unwrap();
        let piece = fetch(&p, "", big, PIECE_MAX, u64::MAX).unwrap();
        assert_eq!(
            piece["data_base64"].as_str().unwrap().len() as u64,
            PIECE_MAX.div_ceil(3) * 4
        );
        assert!(piece.to_string().len() <= 65_393);

        assert!(
            fetch(&p, "", "../etc/passwd", 0, 10)
                .unwrap_err()
                .contains("not a capture's name")
        );
        assert!(
            fetch(&p, "", "capture-20261201T000000Z.tar", 0, 10)
                .unwrap_err()
                .contains("no capture")
        );
        fs::write(&p.security_view, "on\ngeneration 2\n").unwrap();
        assert!(
            fetch(&p, "", "capture-20261204T000000Z.tar", 0, 10)
                .unwrap_err()
                .contains("security switch is on")
        );
    }

    #[test]
    fn styx_status_lines_are_read_to_ok() {
        let dir = scratch("styx");
        let socket = dir.join("control.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = [0u8; 5];
            conn.read_exact(&mut line).unwrap();
            assert_eq!(&line, b"list\n");
            conn.write_all(b"camera cam0 state=streaming isp active=1 reason=-\nok\n")
                .unwrap();
        });
        let lines = control_list(&socket, Duration::from_secs(2)).unwrap();
        server.join().unwrap();
        assert_eq!(lines, ["camera cam0 state=streaming isp active=1 reason=-"]);
        assert!(control_list(&dir.join("none.sock"), Duration::from_secs(1)).is_err());
    }

    #[test]
    fn threads_are_read_from_proc_and_fds_are_classed() {
        let dir = scratch("threads");
        let p = places(&dir);
        let task = p.proc.join("42/task/43");
        fs::create_dir_all(&task).unwrap();
        fs::create_dir_all(p.proc.join("42/fd")).unwrap();
        fs::write(p.proc.join("42/comm"), "styx-service\n").unwrap();
        fs::write(task.join("comm"), "styx-soft-1\n").unwrap();
        fs::write(task.join("stat"), "43 (styx soft) D 1 2 3\n").unwrap();
        fs::write(task.join("wchan"), "0").unwrap();
        std::os::unix::fs::symlink("/memfd:shm-ring (deleted)", p.proc.join("42/fd/3")).unwrap();
        std::os::unix::fs::symlink("socket:[123]", p.proc.join("42/fd/4")).unwrap();
        let made = part_threads(&p, &ask()).unwrap();
        let text = String::from_utf8(made.files[0].1.clone()).unwrap();
        assert!(
            text.contains("== styx-service pid 42\n43\tstyx-soft-1\tD\t-\n"),
            "{text}"
        );
        assert!(
            text.contains("fd\tmemfd:shm-ring\t1\n") && text.contains("fd\tsocket\t1\n"),
            "{text}"
        );
        assert!(made.note.is_some());
    }

    /// The root side answers a hex token with the threads and their stacks, keeps one answer, refuses any other
    /// token, and writes through no link put in its folder.
    #[test]
    fn the_root_side_answers_a_token_and_nothing_else() {
        let dir = scratch("root");
        let p = places(&dir);
        let task = p.proc.join("42/task/43");
        fs::create_dir_all(&task).unwrap();
        fs::create_dir_all(&p.root_helper).unwrap();
        fs::write(p.proc.join("42/comm"), "styx-service\n").unwrap();
        fs::write(task.join("comm"), "styx-isp:cam0\n").unwrap();
        fs::write(task.join("stat"), "43 (styx isp) S 1\n").unwrap();
        fs::write(task.join("wchan"), "futex_wait_queue").unwrap();
        fs::write(task.join("stack"), "[<0>] futex_wait\n").unwrap();
        let victim = dir.join("victim");
        fs::write(&victim, "untouched").unwrap();
        std::os::unix::fs::symlink(&victim, p.root_helper.join("old.txt")).unwrap();
        fs::write(p.root_helper.join("ask"), "ab12\n").unwrap();
        let answer = root_answer(&p.root_helper, &p.proc).unwrap();
        assert_eq!(answer, p.root_helper.join("ab12.txt"));
        let text = fs::read_to_string(&answer).unwrap();
        assert!(
            text.contains("43\tstyx-isp:cam0\tS\tfutex_wait_queue\n\t\t[<0>] futex_wait\n"),
            "{text}"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(!p.root_helper.join("old.txt").exists());
        for bad in ["../x", "AB12", "", "0123456789abcdef0123456789abcdef0"] {
            fs::write(p.root_helper.join("ask"), format!("{bad}\n")).unwrap();
            assert!(root_answer(&p.root_helper, &p.proc).is_err(), "{bad:?}");
        }
    }

    /// Off means open: with the view saying off (and with no view at all), every caller on every link gets a
    /// capture's pieces, an HTTP client (no name, no key) included; only `on` restricts.
    #[test]
    fn with_the_switch_off_every_caller_is_let_in_http_included() {
        let dir = scratch("off");
        let p = places(&dir);
        fs::create_dir_all(&p.captures).unwrap();
        let name = "capture-20261210T000000Z.tar";
        fs::write(p.captures.join(name), b"archive").unwrap();
        fs::write(p.captures.join(format!("{name}.sha256")), "ab").unwrap();
        let callers = [
            "",
            "anonymous",
            "local:1000",
            "peer:other-board",
            "device:cam",
            "operator:ab12",
        ];
        for view in [None, Some("off\ngeneration 7\n")] {
            if let Some(text) = view {
                fs::write(&p.security_view, text).unwrap();
            }
            assert!(!security_on(&p.security_view), "{view:?}");
            for caller in callers {
                assert!(
                    admit(caller, security_on(&p.security_view)).is_ok(),
                    "{caller:?} with {view:?}"
                );
                let piece = fetch(&p, caller, name, 0, 100)
                    .unwrap_or_else(|e| panic!("{caller:?} with {view:?}: {e}"));
                assert_eq!(piece["size"], 7);
            }
        }
        fs::write(&p.security_view, "on\ngeneration 8\n").unwrap();
        assert!(fetch(&p, "", name, 0, 100).is_err());
        assert!(fetch(&p, "operator:ab12", name, 0, 100).is_ok());
    }

    #[test]
    fn base64_is_rfc_4648() {
        for (raw, b64) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(raw.as_bytes()), b64);
        }
    }

    /// A simulated board: the programs' outputs come from its folder, a missing one says so, and a control socket
    /// that never answers makes the Styx part fail within its limit with the words a board would give.
    #[test]
    fn a_simulated_board_reads_its_programs_from_files_and_a_silent_socket_fails_its_part() {
        let dir = scratch("sim");
        let p = places(&dir);
        fs::create_dir_all(p.programs.as_ref().unwrap()).unwrap();
        fs::write(
            p.programs.as_ref().unwrap().join("journalctl.txt"),
            "Dec 10 sim: a line\n",
        )
        .unwrap();
        let journal = part_journal(&p, &ask()).unwrap();
        assert_eq!(journal.files[0].1, b"Dec 10 sim: a line\n");
        let units = part_units(&p, &ask()).unwrap();
        assert!(
            String::from_utf8_lossy(&units.files[0].1).contains("(systemctl is not on this board)")
        );

        let listener = std::os::unix::net::UnixListener::bind(&p.styx_control).unwrap();
        let keep = thread::spawn(move || {
            let conn = listener.accept();
            thread::sleep(Duration::from_secs(4));
            drop(conn);
        });
        let t0 = Instant::now();
        let err = part_styx(&p, &ask()).err().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        assert!(err.contains("did not answer within 2500 ms"), "{err}");
        keep.join().unwrap();
        assert!(refusal("").ends_with("not an HTTP client"));
    }

    #[test]
    fn the_capture_limit_is_the_slowest_part_and_the_write() {
        assert_eq!(CAPTURE_LIMIT, Duration::from_secs(23));
        assert!(
            PARTS
                .iter()
                .all(|part| part.limit + WRITE_ALLOWANCE <= CAPTURE_LIMIT)
        );
    }

    #[test]
    fn the_stamp_is_utc() {
        assert_eq!(
            utc_stamp(UNIX_EPOCH + Duration::from_secs(1_796_947_200)),
            "20261211T000000Z"
        );
        assert_eq!(utc_stamp(UNIX_EPOCH), "19700101T000000Z");
    }
}
