//! Whether the pipelines the board ran before it restarted start again, and when. Lemnos's `system.start/1` fact on
//! the slots device says it: `held` after several restarts in a row without a clean shutdown (the supply or a start
//! that takes the board down), `go` otherwise, with how many unclean starts came in a row and how long to wait before
//! the first heavy start (`spread_ms`, from the board's serial, so boards powered together do not all start at once).
//!
//! A board without the fact (an older Lemnos, an MCU board) starts its pipelines as before, once the fact has been
//! asked for long enough. After a start that followed no clean shutdown, the pipelines are not started again: a reset
//! never brings back its own load. They start again after a clean one, or when the user starts them.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a board that says nothing of its start is waited for before its pipelines start as before.
pub const UNKNOWN_LIMIT: Duration = Duration::from_secs(45);
/// The time between one restored pipeline's start and the next.
pub const APART: Duration = Duration::from_secs(3);
/// A helios-api started this long after the board's boot is a restart of the program, not of the board: the board's
/// start was already judged, and what it ran starts again.
pub const FRESH_BOOT: Duration = Duration::from_secs(600);

/// What the board said of its start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    /// Why its saved work is held; `None` when it may go.
    pub held: Option<String>,
    /// Unclean starts in a row, this one included; 0 after a clean shutdown.
    pub unclean: u32,
    /// How long to wait before the first heavy start.
    pub spread: Duration,
}

/// What the pipelines the board ran before may do now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Restore {
    /// Not yet: the board's start is not known, it is held, or its spread has not passed.
    Wait,
    /// Never in this boot, for this reason.
    Drop(String),
    /// Start them, one at a time.
    Go,
}

/// The text of `system.start/1`'s `state`: `held` or `go` on the first line, then `unclean N`, `spread_ms N` and,
/// while held, `reason ...`. `None` when it is not that.
pub fn parse(text: &str) -> Option<Start> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let held = match lines.next()? {
        "held" => true,
        "go" => false,
        _ => return None,
    };
    let (mut unclean, mut spread_ms, mut reason) = (0u32, 0u64, None);
    for line in lines {
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "unclean" => unclean = value.trim().parse().ok()?,
            "spread_ms" => spread_ms = value.trim().parse().ok()?,
            "reason" => reason = Some(value.trim().to_owned()),
            _ => {}
        }
    }
    Some(Start {
        held: held.then(|| reason.unwrap_or_else(|| "the board holds its saved work".to_owned())),
        unclean,
        spread: Duration::from_millis(spread_ms.min(60_000)),
    })
}

/// This boot's start, as the board said it.
pub struct StartGate {
    since: Instant,
    /// Whether this program started soon after the board did.
    fresh_boot: bool,
    said: Mutex<Option<(Start, Instant)>>,
}

impl StartGate {
    /// The gate of a program started `uptime` after the board's boot.
    pub fn new(uptime: Duration) -> Self {
        Self {
            since: Instant::now(),
            fresh_boot: uptime < FRESH_BOOT,
            said: Mutex::new(None),
        }
    }

    /// The gate of this board, by its `/proc/uptime`; one that cannot be read counts as a fresh boot.
    pub fn of_this_boot() -> Self {
        let uptime = std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s >= 0.0)
            .map_or(Duration::ZERO, Duration::from_secs_f64);
        Self::new(uptime)
    }

    /// Takes what the board said; answers whether it was the fact's text.
    pub fn take(&self, text: &str) -> bool {
        let Some(start) = parse(text) else {
            return false;
        };
        let mut said = self.said.lock().unwrap_or_else(|e| e.into_inner());
        let changed = said.as_ref().is_none_or(|(s, _)| *s != start);
        if changed {
            *said = Some((start, Instant::now()));
        }
        true
    }

    /// Whether the board's start is still to be asked: unknown, or held (a release may come).
    pub fn asking(&self) -> bool {
        let said = self.said.lock().unwrap_or_else(|e| e.into_inner());
        match &*said {
            None => self.since.elapsed() < UNKNOWN_LIMIT,
            Some((s, _)) => s.held.is_some(),
        }
    }

    /// What the pipelines the board ran before may do at `now`.
    pub fn restore(&self, now: Instant) -> Restore {
        let said = self.said.lock().unwrap_or_else(|e| e.into_inner());
        match &*said {
            None if now.saturating_duration_since(self.since) < UNKNOWN_LIMIT => Restore::Wait,
            None => Restore::Go,
            Some((s, _)) if s.held.is_some() => Restore::Wait,
            Some((s, _)) if s.unclean > 0 && self.fresh_boot => Restore::Drop(format!(
                "the board started without a clean shutdown before ({} in a row), so the pipelines it ran are not \
                 started again; start them when the board's power is sure",
                s.unclean
            )),
            Some((s, at)) if now.saturating_duration_since(*at) < s.spread => Restore::Wait,
            Some(_) => Restore::Go,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fact_is_read_as_lemnos_writes_it() {
        let held = parse(
            "held\nunclean 3\nspread_ms 1250\nreason restarted 3 times in a row without shutting down, each within 2 minutes: power?\n",
        )
        .unwrap();
        assert_eq!(held.unclean, 3);
        assert_eq!(held.spread, Duration::from_millis(1250));
        assert!(
            held.held
                .as_deref()
                .unwrap()
                .starts_with("restarted 3 times")
        );
        let go = parse("go\nunclean 0\nspread_ms 0\nreleased by caller 7\n").unwrap();
        assert_eq!(go.held, None);
        assert_eq!(go.unclean, 0);
        assert_eq!(parse("busy"), None);
        assert_eq!(parse("go\nunclean x"), None);
    }

    #[test]
    fn held_or_unknown_waits_and_an_unclean_start_restores_nothing() {
        let t0 = Instant::now();
        let gate = StartGate::new(Duration::from_secs(20));
        assert_eq!(gate.restore(t0), Restore::Wait);
        assert!(gate.asking());
        assert!(gate.take("held\nunclean 3\nspread_ms 0\nreason power?"));
        assert_eq!(gate.restore(Instant::now()), Restore::Wait);
        assert!(gate.asking());
        // Released in this boot: the count stays, so what the board ran still does not come back by itself.
        assert!(gate.take("go\nunclean 3\nspread_ms 0\nreleased by caller 2"));
        assert!(!gate.asking());
        assert!(matches!(gate.restore(Instant::now()), Restore::Drop(_)));
    }

    #[test]
    fn a_clean_start_waits_its_spread_then_goes() {
        let gate = StartGate::new(Duration::from_secs(20));
        assert!(gate.take("go\nunclean 0\nspread_ms 2000"));
        let now = Instant::now();
        assert_eq!(gate.restore(now), Restore::Wait);
        assert_eq!(gate.restore(now + Duration::from_secs(3)), Restore::Go);
    }

    #[test]
    fn a_program_restart_late_in_a_boot_and_a_board_without_the_fact_start_as_before() {
        let late = StartGate::new(FRESH_BOOT + Duration::from_secs(1));
        assert!(late.take("go\nunclean 2\nspread_ms 0"));
        assert_eq!(late.restore(Instant::now()), Restore::Go);
        let silent = StartGate::new(Duration::from_secs(20));
        assert_eq!(silent.restore(Instant::now() + UNKNOWN_LIMIT), Restore::Go);
        assert!(!silent.take("not the fact"));
    }
}
