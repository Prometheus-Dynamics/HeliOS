//! PhotonVision runs its host commands as `bash -c <command>`. Its Java is given a PATH holding only
//! this program under that name, so on every image (the Raze's has no bash) it gets:
//! - **a restart of its service** (Restart Software, and after an import or a factory reset): its
//!   Java is asked to end, as systemd would, and the add-on's unit starts it again;
//! - **the log download**: the add-on's own log, in the files it asks for;
//! - **a reboot** (Reboot Device): refused, and PhotonVision's own log, which its page shows, told why;
//! - **anything else** (nmcli, vcgencmd, hostnamectl...): refused. HeliOS does those.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// Where Start.java listens for what PhotonVision's log is to say, in the state directory both run in.
const TOLD: &str = "told.sock";
const REBOOT: &str = "reboot now";
const NO_REBOOT: &str = "Reboot Device does nothing here: an add-on may not restart the board. Restart it from Atlas.";
const RESTART: &str = "systemctl restart photonvision.service";
/// The most of the log that is handed out: its end.
const LOG_MAX: usize = 8 << 20;

/// What a command is, of those answered.
#[derive(Debug, PartialEq, Eq)]
enum Asked<'a> {
    Restart,
    Logs { log: &'a str, kernel: &'a str },
    Reboot,
    Other,
}

fn asked(command: &str) -> Asked<'_> {
    if command == RESTART {
        return Asked::Restart;
    }
    if command == REBOOT {
        return Asked::Reboot;
    }
    if command.starts_with("journalctl ")
        && let Some((journal, kernel)) = command.rsplit_once(" && dmesg > ")
        && let Some((_, log)) = journal.rsplit_once('>')
    {
        return Asked::Logs { log: log.trim(), kernel: kernel.trim() };
    }
    Asked::Other
}

/// `line` without terminal colours.
fn plain(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("\x1b[") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        rest = after.find(|c: char| c.is_ascii_alphabetic()).map_or("", |end| &after[end + 1..]);
    }
    out + rest
}

/// PhotonVision's log files in `dir`, oldest first (their names are their start times).
fn log_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> =
        std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "log")).collect();
    files.sort();
    files
}

/// The end of the logs in `dir`, at most `max` bytes, whole lines.
fn log_text(dir: &Path, max: usize) -> String {
    let mut parts = Vec::new();
    let mut left = max;
    for f in log_files(dir).into_iter().rev() {
        let text = plain(&String::from_utf8_lossy(&std::fs::read(&f).unwrap_or_default()));
        let head = format!("==== {}\n", f.file_name().unwrap_or_default().to_string_lossy());
        if text.len() + head.len() > left {
            let from = text.len() - left.saturating_sub(head.len()).min(text.len());
            let from = text.as_bytes()[from..].iter().position(|&b| b == b'\n').map_or(text.len(), |n| from + n + 1);
            parts.push(head + &text[from..]);
            break;
        }
        left -= text.len() + head.len();
        parts.push(head + &text);
    }
    parts.reverse();
    parts.concat()
}

/// Writes `text` to a file PhotonVision made for it: one of its temporary files, and no other.
fn fill(path: &str, text: &str) -> std::io::Result<()> {
    let p = Path::new(path);
    let named = p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("photonvision-"));
    if !named || p.parent() != Some(&std::env::temp_dir()) || !p.is_file() {
        return Err(std::io::Error::other(format!("{path} is not a file PhotonVision made for its log")));
    }
    std::fs::write(p, text)
}

fn restart() -> Result<(), String> {
    // SAFETY: no arguments, cannot fail.
    let parent = unsafe { libc::getppid() };
    let comm = std::fs::read_to_string(format!("/proc/{parent}/comm")).unwrap_or_default();
    if comm.trim() != "java" {
        return Err(format!("not started by PhotonVision (process {parent} is {:?})", comm.trim()));
    }
    // SAFETY: a signal to our own parent.
    if unsafe { libc::kill(parent, libc::SIGTERM) } != 0 {
        return Err(format!("the restart: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Has PhotonVision's log say `why`; what a command prints, PhotonVision drops.
fn tell(why: &str) {
    let told = UnixStream::connect(TOLD).and_then(|mut s| s.write_all(why.as_bytes()));
    if let Err(e) = told {
        eprintln!("photonvision add-on: {TOLD}: {e}");
    }
}

/// `bash <args>`; its exit code.
pub fn run(args: &[String]) -> i32 {
    let command = match args {
        [flag, command] if flag == "-c" => command.as_str(),
        _ => "",
    };
    let done = match asked(command) {
        Asked::Restart => restart(),
        Asked::Logs { log, kernel } => fill(log, &log_text(Path::new("photonvision_config/logs"), LOG_MAX))
            .and_then(|()| fill(kernel, "The kernel's log is not an add-on's to read. It is in HeliOS's diagnostics, in Atlas.\n"))
            .map_err(|e| format!("the log: {e}")),
        Asked::Reboot => {
            tell(NO_REBOOT);
            Err(NO_REBOOT.to_owned())
        }
        Asked::Other => Err(format!("{command:?} is HeliOS's to do, not an add-on's")),
    };
    match done {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("photonvision add-on: {e}");
            127
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_asked() {
        assert_eq!(asked("systemctl restart photonvision.service"), Asked::Restart);
        // RequestHandler.onLogExportRequest's.
        let logs = "journalctl -a --output cat -u photonvision.service | sed -E 's/\\x1B\\[(0|30|31|32|33|34|35|36|37)m//g' >/tmp/photonvision-journalctl12.txt && dmesg > /tmp/photonvision-kernelogs34.txt";
        assert_eq!(asked(logs), Asked::Logs { log: "/tmp/photonvision-journalctl12.txt", kernel: "/tmp/photonvision-kernelogs34.txt" });
        assert_eq!(asked("reboot now"), Asked::Reboot);
        for c in ["reboot", "systemctl reboot", "systemctl restart avahi-daemon.service", "nmcli --version", "", "id -u", "vcgencmd get_throttled", "journalctl > /etc/passwd"] {
            assert_eq!(asked(c), Asked::Other, "{c}");
        }
    }

    #[test]
    fn only_its_own_files_are_filled() {
        let dir = std::env::temp_dir();
        let ok = dir.join(format!("photonvision-journalctl{}.txt", std::process::id()));
        std::fs::write(&ok, "").unwrap();
        fill(ok.to_str().unwrap(), "text").unwrap();
        assert_eq!(std::fs::read_to_string(&ok).unwrap(), "text");
        std::fs::remove_file(&ok).unwrap();
        assert!(fill(ok.to_str().unwrap(), "text").is_err(), "a file PhotonVision did not make");
        for p in ["/etc/passwd", "photonvision-x.txt", "/tmp/../etc/photonvision-x"] {
            assert!(fill(p, "text").is_err(), "{p}");
        }
    }

    #[test]
    fn the_log_is_its_end_without_colours() {
        assert_eq!(plain("\x1b[32m[INFO]\x1b[0m text\x1b["), "[INFO] text");
        let dir = std::env::temp_dir().join(format!("pv-start-logs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("photonvision-2026-01-01.log"), "old 1\nold 2\n").unwrap();
        std::fs::write(dir.join("photonvision-2026-01-02.log"), "\x1b[1mnew\x1b[0m\n").unwrap();
        std::fs::write(dir.join("other.txt"), "no\n").unwrap();
        let all = log_text(&dir, 1000);
        assert_eq!(all, "==== photonvision-2026-01-01.log\nold 1\nold 2\n==== photonvision-2026-01-02.log\nnew\n");
        let end = log_text(&dir, all.len() - 3);
        assert!(end.contains("old 2\n") && !end.contains("old 1") && end.ends_with("new\n"), "{end}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
