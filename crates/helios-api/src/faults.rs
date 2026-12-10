//! What helios-api tells the board's journal: its faults and state changes, a line each, and nothing per frame
//! or per call. A fault is kept by name: the line goes out when it begins and again when its reason changes, a
//! repeat says nothing, and its end says how long it lasted. So a stuck camera, a lost daedalusd or a lost Orion
//! leaves one line when it starts and one when it ends, however long it lasts and however often it is seen.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// The faults in force: name, reason, since when.
fn faults() -> &'static Mutex<BTreeMap<String, (String, Instant)>> {
    static FAULTS: OnceLock<Mutex<BTreeMap<String, (String, Instant)>>> = OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// A state change worth a line: a pipeline started or stopped, an add-on installed, a connection made.
pub(crate) fn note(what: &str) {
    eprintln!("helios-api: {what}");
}

/// `name` is at fault for `reason`: a line when the fault begins or its reason changes, nothing on a repeat.
pub(crate) fn fault(name: &str, reason: &str) {
    if let Some(line) = fault_line(
        &mut faults().lock().unwrap_or_else(|e| e.into_inner()),
        name,
        reason,
    ) {
        eprintln!("helios-api: {line}");
    }
}

/// `name` is no longer at fault: a line saying so and for how long it was, if it was.
pub(crate) fn clear(name: &str) {
    if let Some(line) = clear_line(
        &mut faults().lock().unwrap_or_else(|e| e.into_inner()),
        name,
    ) {
        eprintln!("helios-api: {line}");
    }
}

/// The faults in force now, for a diagnostics capture: `{name, reason, seconds}` each, by name.
pub(crate) fn in_force() -> Vec<serde_json::Value> {
    faults()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(name, (reason, since))| {
            serde_json::json!({ "name": name, "reason": reason, "seconds": since.elapsed().as_secs() })
        })
        .collect()
}

fn fault_line(
    faults: &mut BTreeMap<String, (String, Instant)>,
    name: &str,
    reason: &str,
) -> Option<String> {
    match faults.get_mut(name) {
        Some((was, _)) if was == reason => None,
        Some((was, _)) => {
            *was = reason.to_owned();
            Some(format!("{name}: fault: {reason}"))
        }
        None => {
            faults.insert(name.to_owned(), (reason.to_owned(), Instant::now()));
            Some(format!("{name}: fault: {reason}"))
        }
    }
}

fn clear_line(faults: &mut BTreeMap<String, (String, Instant)>, name: &str) -> Option<String> {
    let (reason, since) = faults.remove(name)?;
    Some(format!(
        "{name}: recovered after {:.1} s (was: {reason})",
        since.elapsed().as_secs_f64()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fault_says_so_once_when_it_begins_changes_and_ends() {
        let mut faults = BTreeMap::new();
        assert_eq!(
            fault_line(&mut faults, "daedalusd", "cannot connect").as_deref(),
            Some("daedalusd: fault: cannot connect")
        );
        assert_eq!(fault_line(&mut faults, "daedalusd", "cannot connect"), None);
        assert_eq!(
            fault_line(&mut faults, "daedalusd", "socket gone").as_deref(),
            Some("daedalusd: fault: socket gone")
        );
        let ended = clear_line(&mut faults, "daedalusd").unwrap();
        assert!(ended.starts_with("daedalusd: recovered after "), "{ended}");
        assert!(ended.ends_with("(was: socket gone)"), "{ended}");
        assert_eq!(clear_line(&mut faults, "daedalusd"), None);
    }
}
