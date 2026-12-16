//! The board's journal, read with `journalctl -o json`, a page at a time: the newest lines of one unit or of all,
//! the oldest lines after a cursor (follow mode asks again with `next`), or the newest before one (paging back
//! with `older`); and the units the journal has lines of. A page is cut to fit an answer ([`PAGE_BYTES`]).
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
/// The most entry JSON one page holds: well inside a frame of an Orion session (64 KiB), which a run's whole
/// output must fit (as `board.pipeline.catalog`'s pages).
pub const PAGE_BYTES: usize = 32 * 1024;

/// What `board.journal` asks for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Ask {
    /// One unit's lines (`helios-api.service`), or all.
    pub unit: Option<String>,
    /// At most this many, the newest.
    pub lines: u64,
    /// The oldest lines after this cursor.
    pub after: Option<String>,
    /// The newest lines before this cursor.
    pub before: Option<String>,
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
        let before = text("before");
        for cursor in after.iter().chain(&before) {
            if cursor.len() > 512 || !cursor.bytes().all(|b| b.is_ascii_graphic()) {
                return Err("the cursor is not one the journal gave".into());
            }
        }
        if after.is_some() && before.is_some() {
            return Err("ask for the lines `after` a cursor or `before` one, not both".into());
        }
        let lines = args
            .get("lines")
            .and_then(Value::as_u64)
            .unwrap_or(300)
            .clamp(1, MAX_LINES);
        Ok(Self {
            unit,
            lines,
            after,
            before,
        })
    }

    /// journalctl's arguments for this ask.
    pub fn journalctl_args(&self) -> Vec<String> {
        let mut args = vec![
            "--no-pager".to_owned(),
            "--quiet".to_owned(),
            "--output=json".to_owned(),
        ];
        match (&self.after, &self.before) {
            // The oldest lines after it.
            (Some(cursor), _) => {
                args.push(format!("--lines=+{}", self.lines));
                args.push(format!("--after-cursor={cursor}"));
            }
            // From it backwards: it and the lines before it, newest first.
            (None, Some(cursor)) => {
                args.push(format!("--lines={}", self.lines + 1));
                args.push(format!("--cursor={cursor}"));
                args.push("--reverse".to_owned());
            }
            (None, None) => args.push(format!("--lines={}", self.lines)),
        }
        if let Some(unit) = &self.unit {
            args.push(format!("--unit={unit}"));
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

/// The page the ask names: its lines oldest first, `older` and `next` (the cursors to page back and to follow
/// from) and whether it was cut to fit [`PAGE_BYTES`].
pub fn read(ask: &Ask) -> Result<Value, String> {
    Ok(page(&journalctl(&ask.journalctl_args())?, ask, PAGE_BYTES))
}

/// [`read`] of journalctl's output `out` for `ask`, entries cut to `budget` bytes.
fn page(out: &str, ask: &Ask, budget: usize) -> Value {
    let mut lines: Vec<(String, Value)> = out
        .lines()
        .filter_map(|line| match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(fields)) => Some((
                fields
                    .get("__CURSOR")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                entry(&fields),
            )),
            _ => None,
        })
        .collect();
    let backwards = ask.after.is_none() && ask.before.is_some();
    if backwards {
        // Newest first from the cursor itself: drop it, and put the rest oldest first.
        if lines.first().map(|(c, _)| c) == ask.before.as_ref() {
            lines.remove(0);
        }
        lines.truncate(ask.lines as usize);
        lines.reverse();
    }
    let read = lines.len();
    // Cut: a follow page keeps its oldest lines, any other its newest.
    let forward = ask.after.is_some();
    let mut used = 0;
    let mut fits = |(_, entry): &(String, Value)| {
        let len = serde_json::to_vec(entry).map_or(0, |b| b.len()) + 1;
        used += len;
        used <= budget
    };
    let kept = if forward {
        lines.iter().take_while(|l| fits(l)).count()
    } else {
        lines.iter().rev().take_while(|l| fits(l)).count()
    };
    if forward {
        lines.truncate(kept);
    } else {
        lines.drain(..read - kept);
    }
    let truncated = kept < read;
    let first = lines.first().map(|(c, _)| c.clone());
    let last = lines.last().map(|(c, _)| c.clone());
    // Older lines are there when this page follows a cursor, was cut, or is as long as asked.
    let older = if forward || truncated || read as u64 >= ask.lines {
        // An empty follow page starts after its cursor: paging back from it begins there.
        first.or_else(|| ask.after.clone())
    } else {
        None
    };
    let next = last.or_else(|| ask.after.clone());
    let entries: Vec<Value> = lines.into_iter().map(|(_, entry)| entry).collect();
    json!({
        "entries": entries,
        "cursor": next,
        "older": older,
        "next": next,
        "truncated": truncated,
    })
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

/// The board's own stack as journalctl `--unit` patterns: Orion, Lemnos, Styx, Daedalus and helios-api, under the
/// unit names each image gives them (`orion-comm`, `orion-node`, `lemnos-orion`, ...). Their logs are in the
/// journal: the units write to it, not to files.
const STACK_UNITS: [&str; 5] = ["orion*", "lemnos*", "styx*", "daedalus*", "helios-api*"];

/// The newest `lines` journal lines of the board's stack ([`STACK_UNITS`]), oldest first: `board.logs.fetch`'s
/// journal source.
pub fn stack_lines(lines: usize) -> Result<Vec<Value>, String> {
    let out = journalctl(&stack_args(lines))?;
    Ok(out
        .lines()
        .filter_map(|line| match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(fields)) => Some(entry(&fields)),
            _ => None,
        })
        .collect())
}

fn stack_args(lines: usize) -> Vec<String> {
    let mut args = vec![
        "--no-pager".to_owned(),
        "--quiet".to_owned(),
        "--output=json".to_owned(),
        format!("--lines={lines}"),
    ];
    args.extend(STACK_UNITS.iter().map(|unit| format!("--unit={unit}")));
    args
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
        let args = follow.journalctl_args();
        assert!(args.contains(&"--after-cursor=s=abc;i=1f".to_owned()));
        assert!(
            args.contains(&"--lines=+300".to_owned()),
            "the oldest after it"
        );
        let back = Ask::from_args(&json!({ "before": "s=abc;i=1f", "lines": 5 })).unwrap();
        assert_eq!(
            back.journalctl_args()[3..],
            ["--lines=6", "--cursor=s=abc;i=1f", "--reverse"]
        );
        assert!(Ask::from_args(&json!({ "after": "s=1", "before": "s=2" })).is_err());
        assert!(Ask::from_args(&json!({ "before": "two words" })).is_err());
        assert_eq!(
            Ask::from_args(&json!({ "lines": 99999 })).unwrap().lines,
            MAX_LINES
        );

        assert!(Ask::from_args(&json!({ "unit": "--root=/" })).is_err());
        assert!(Ask::from_args(&json!({ "unit": "a b" })).is_err());
        assert!(Ask::from_args(&json!({ "after": "two words" })).is_err());
    }

    /// journalctl's JSON for lines `seqs` (cursor `c<seq>`, message `line <seq>`), in that order.
    fn output(seqs: impl IntoIterator<Item = u32>) -> String {
        seqs.into_iter()
            .map(|seq| {
                json!({ "__CURSOR": format!("c{seq}"), "MESSAGE": format!("line {seq}") })
                    .to_string()
                    + "\n"
            })
            .collect()
    }

    fn texts(page: &Value) -> Vec<String> {
        page["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["text"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn a_page_says_where_the_lines_before_and_after_it_are() {
        let ask = |args: Value| Ask::from_args(&args).unwrap();
        // The newest 3: older lines are there.
        let newest = page(&output(8..=10), &ask(json!({ "lines": 3 })), PAGE_BYTES);
        assert_eq!(texts(&newest), ["line 8", "line 9", "line 10"]);
        assert_eq!(newest["older"], "c8");
        assert_eq!(newest["next"], "c10");
        assert_eq!(newest["cursor"], "c10");
        assert_eq!(newest["truncated"], false);
        // Fewer than asked: the oldest line is in it.
        let all = page(&output(1..=2), &ask(json!({ "lines": 3 })), PAGE_BYTES);
        assert_eq!(all["older"], Value::Null);

        // Back from c8: journalctl gives c8 and what is before it, newest first.
        let back = page(
            &output([8, 7, 6, 5]),
            &ask(json!({ "before": "c8", "lines": 3 })),
            PAGE_BYTES,
        );
        assert_eq!(texts(&back), ["line 5", "line 6", "line 7"]);
        assert_eq!(back["older"], "c5");
        assert_eq!(back["next"], "c7");
        let oldest = page(
            &output([2, 1]),
            &ask(json!({ "before": "c2", "lines": 3 })),
            PAGE_BYTES,
        );
        assert_eq!(texts(&oldest), ["line 1"]);
        assert_eq!(oldest["older"], Value::Null);

        // Following: nothing new keeps the cursor.
        let idle = page("", &ask(json!({ "after": "c10" })), PAGE_BYTES);
        assert_eq!(idle["next"], "c10");
        assert_eq!(idle["older"], "c10");
    }

    #[test]
    fn the_stack_is_read_by_unit_pattern() {
        let args = stack_args(50);
        assert!(args.contains(&"--lines=50".to_owned()));
        for unit in ["orion*", "lemnos*", "styx*", "daedalus*", "helios-api*"] {
            assert!(args.contains(&format!("--unit={unit}")), "{args:?}");
        }
    }

    #[test]
    fn a_page_too_big_is_cut_and_says_so() {
        let one = serde_json::to_vec(&entry(json!({ "MESSAGE": "line 10" }).as_object().unwrap()))
            .unwrap()
            .len()
            + 1;
        let budget = 2 * one;
        let ask = |args: Value| Ask::from_args(&args).unwrap();
        let newest = page(&output(10..=13), &ask(json!({ "lines": 4 })), budget);
        assert_eq!(texts(&newest), ["line 12", "line 13"]);
        assert_eq!(newest["truncated"], true);
        assert_eq!(newest["older"], "c12");
        let follow = page(
            &output(10..=13),
            &ask(json!({ "after": "c9", "lines": 4 })),
            budget,
        );
        assert_eq!(texts(&follow), ["line 10", "line 11"]);
        assert_eq!(follow["next"], "c11");
        assert_eq!(follow["truncated"], true);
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
