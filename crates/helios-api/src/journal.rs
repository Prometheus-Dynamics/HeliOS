//! The board's journal, read with `journalctl -o json`: the newest lines of one unit or of all, the lines after a
//! cursor (follow mode: the UI asks again with the cursor it was given), and the units the journal has lines of.
//! helios-api reads it as a member of `systemd-journal` (its unit says so on a Raze); where it may not read the
//! journal, the call says what journalctl said.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The most lines one call gives.
pub const MAX_LINES: u64 = 2000;
/// The most bytes of journalctl's output one call reads.
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;
/// How long journalctl may take.
const WAIT: Duration = Duration::from_secs(5);

/// What `board.journal` asks for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Ask {
    /// One unit's lines (`helios-api.service`), or all.
    pub unit: Option<String>,
    /// At most this many, the newest.
    pub lines: u64,
    /// Only the lines after this cursor.
    pub after: Option<String>,
}

impl Ask {
    /// The call's arguments, checked: a unit is a unit name, a cursor is one printable word.
    pub fn from_args(args: &Value) -> Result<Self, String> {
        let text = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let unit = text("unit");
        if let Some(unit) = &unit
            && !is_unit_name(unit)
        {
            return Err(format!("`{unit}` is not a unit name"));
        }
        let after = text("after");
        if let Some(cursor) = &after
            && (cursor.len() > 512 || !cursor.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err("the cursor is not one the journal gave".into());
        }
        let lines = args
            .get("lines")
            .and_then(Value::as_u64)
            .unwrap_or(300)
            .clamp(1, MAX_LINES);
        Ok(Self { unit, lines, after })
    }

    /// journalctl's arguments for this ask.
    pub fn journalctl_args(&self) -> Vec<String> {
        let mut args = vec![
            "--no-pager".to_owned(),
            "--quiet".to_owned(),
            "--output=json".to_owned(),
            format!("--lines={}", self.lines),
        ];
        if let Some(unit) = &self.unit {
            args.push(format!("--unit={unit}"));
        }
        if let Some(cursor) = &self.after {
            args.push(format!("--after-cursor={cursor}"));
        }
        args
    }
}

/// Letters, digits and `@ . _ : - \`, as systemd names units; never starting with `-`.
fn is_unit_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._:-\\".contains(&b))
}

/// The lines the ask names, oldest first, and the cursor to follow from (the last line's, or the one asked
/// after when nothing is new).
pub fn read(ask: &Ask) -> Result<Value, String> {
    let out = journalctl(&ask.journalctl_args())?;
    let mut entries = Vec::new();
    let mut cursor = ask.after.clone();
    for line in out.lines() {
        let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(c) = fields.get("__CURSOR").and_then(Value::as_str) {
            cursor = Some(c.to_owned());
        }
        entries.push(entry(&fields));
    }
    Ok(json!({ "entries": entries, "cursor": cursor }))
}

/// The units the journal has lines of, sorted.
pub fn units() -> Result<Value, String> {
    let out = journalctl(&[
        "--no-pager".to_owned(),
        "--quiet".to_owned(),
        "--field=_SYSTEMD_UNIT".to_owned(),
    ])?;
    let mut units: Vec<&str> = out
        .lines()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .collect();
    units.sort_unstable();
    units.dedup();
    Ok(json!({ "units": units }))
}

/// One journal entry as the logs page shows it.
fn entry(fields: &serde_json::Map<String, Value>) -> Value {
    let text_of = |key: &str| -> Option<String> {
        match fields.get(key)? {
            Value::String(s) => Some(s.clone()),
            // A message that is not UTF-8 comes as an array of its bytes.
            Value::Array(bytes) => Some(
                String::from_utf8_lossy(
                    &bytes
                        .iter()
                        .filter_map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
                        .collect::<Vec<u8>>(),
                )
                .into_owned(),
            ),
            _ => None,
        }
    };
    let ts_ms = text_of("__REALTIME_TIMESTAMP")
        .and_then(|us| us.parse::<u64>().ok())
        .map_or(0, |us| us / 1000);
    let ident = text_of("SYSLOG_IDENTIFIER");
    let unit = text_of("_SYSTEMD_UNIT")
        .or_else(|| ident.clone())
        .unwrap_or_else(|| "kernel".to_owned());
    let level = match text_of("PRIORITY").and_then(|p| p.parse::<u8>().ok()) {
        Some(0..=3) => "error",
        Some(4) => "warn",
        Some(7) => "debug",
        _ => "info",
    };
    json!({
        "source": "journal",
        "ts_ms": ts_ms,
        "unit": unit,
        "ident": ident,
        "level": level,
        "text": text_of("MESSAGE").unwrap_or_default(),
    })
}

/// Runs journalctl with `args` and gives its output, or what it said when it failed or took too long.
fn journalctl(args: &[String]) -> Result<String, String> {
    let mut child = Command::new("journalctl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("journalctl could not be started: {e}"))?;
    let mut stdout = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = (&mut stdout).take(MAX_OUTPUT).read_to_end(&mut out);
        out
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < WAIT => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("journalctl took more than {} s", WAIT.as_secs()));
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    if !status.success() {
        let mut said = String::new();
        if let Some(mut err) = child.stderr.take() {
            let _ = err.read_to_string(&mut said);
        }
        let said = said.trim();
        return Err(if said.is_empty() {
            format!("journalctl failed ({status})")
        } else {
            format!("journalctl: {said}")
        });
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ask_is_checked_and_becomes_journalctl_arguments() {
        let ask = Ask::from_args(&json!({ "unit": "helios-api.service", "lines": 50 })).unwrap();
        assert_eq!(
            ask.journalctl_args(),
            [
                "--no-pager",
                "--quiet",
                "--output=json",
                "--lines=50",
                "--unit=helios-api.service"
            ]
        );
        let follow = Ask::from_args(&json!({ "after": "s=abc;i=1f" })).unwrap();
        assert_eq!(follow.lines, 300);
        assert!(
            follow
                .journalctl_args()
                .contains(&"--after-cursor=s=abc;i=1f".to_owned())
        );
        assert_eq!(
            Ask::from_args(&json!({ "lines": 99999 })).unwrap().lines,
            MAX_LINES
        );

        assert!(Ask::from_args(&json!({ "unit": "--root=/" })).is_err());
        assert!(Ask::from_args(&json!({ "unit": "a b" })).is_err());
        assert!(Ask::from_args(&json!({ "after": "two words" })).is_err());
    }

    #[test]
    fn an_entry_takes_its_unit_level_time_and_message() {
        let Value::Object(fields) = json!({
            "__CURSOR": "s=1",
            "__REALTIME_TIMESTAMP": "1764900000123456",
            "_SYSTEMD_UNIT": "styx-service.service",
            "SYSLOG_IDENTIFIER": "styx-service",
            "PRIORITY": "4",
            "MESSAGE": "camera 0 slow",
        }) else {
            unreachable!()
        };
        assert_eq!(
            entry(&fields),
            json!({
                "source": "journal",
                "ts_ms": 1764900000123u64,
                "unit": "styx-service.service",
                "ident": "styx-service",
                "level": "warn",
                "text": "camera 0 slow",
            })
        );
        let Value::Object(kernel) = json!({ "PRIORITY": "3", "MESSAGE": [104, 105] }) else {
            unreachable!()
        };
        let k = entry(&kernel);
        assert_eq!(k["unit"], "kernel");
        assert_eq!(k["level"], "error");
        assert_eq!(k["text"], "hi");
    }
}
