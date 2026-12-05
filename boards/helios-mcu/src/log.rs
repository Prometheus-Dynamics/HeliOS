//! The board's log: lines kept in memory, newest last, the oldest dropped past [`LOG_BYTES`]. The USB serial port
//! carries only Orion frames, so a line is never printed: the board serves its log through `support.logs`,
//! `board.logs.fetch` and `board.journal`. Write lines with [`crate::log!`].

use alloc::collections::VecDeque;
use alloc::string::String;
use core::cell::RefCell;
use core::fmt::{self, Write};

use critical_section::Mutex;

/// The most text the log keeps, in bytes.
pub const LOG_BYTES: usize = 6 * 1024;
/// The longest line, in bytes; a longer one is cut.
pub const LINE_MAX: usize = 240;

/// One line: its number (counting from 1 since boot, never reused), the clock's milliseconds when it was
/// written, and its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    pub seq: u64,
    pub ts_ms: u64,
    pub text: String,
}

struct Ring {
    lines: VecDeque<LogLine>,
    bytes: usize,
    next_seq: u64,
    now_ms: u64,
}

static LOG: Mutex<RefCell<Ring>> = Mutex::new(RefCell::new(Ring {
    lines: VecDeque::new(),
    bytes: 0,
    next_seq: 1,
    now_ms: 0,
}));

/// A `fmt::Write` that keeps at most [`LINE_MAX`] bytes, cut on a character boundary.
struct Capped(String);

impl Write for Capped {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            if self.0.len() + c.len_utf8() > LINE_MAX {
                break;
            }
            self.0.push(c);
        }
        Ok(())
    }
}

/// Sets the time new lines are stamped with: the loop calls it as its clock moves.
pub fn set_now_ms(now_ms: u64) {
    critical_section::with(|cs| LOG.borrow_ref_mut(cs).now_ms = now_ms);
}

/// Writes one line.
pub fn write_line(args: fmt::Arguments<'_>) {
    let mut text = Capped(String::new());
    let _ = text.write_fmt(args);
    let text = text.0;
    critical_section::with(|cs| {
        let mut ring = LOG.borrow_ref_mut(cs);
        let seq = ring.next_seq;
        ring.next_seq += 1;
        ring.bytes += text.len();
        let ts_ms = ring.now_ms;
        ring.lines.push_back(LogLine { seq, ts_ms, text });
        while ring.bytes > LOG_BYTES {
            match ring.lines.pop_front() {
                Some(old) => ring.bytes -= old.text.len(),
                None => break,
            }
        }
    });
}

/// Calls `f` with each kept line after line `after` (0: all), oldest first, at most the newest `limit` of them.
pub fn for_each_after(after: u64, limit: usize, mut f: impl FnMut(&LogLine)) {
    critical_section::with(|cs| {
        let ring = LOG.borrow_ref(cs);
        let newer = ring.lines.iter().filter(|line| line.seq > after).count();
        for line in ring
            .lines
            .iter()
            .filter(|line| line.seq > after)
            .skip(newer.saturating_sub(limit))
        {
            f(line);
        }
    });
}

/// The number of the newest line, 0 before the first.
pub fn last_seq() -> u64 {
    critical_section::with(|cs| LOG.borrow_ref(cs).next_seq - 1)
}

/// Writes a line to the board's log, as `format!` takes its arguments.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::write_line(::core::format_args!($($arg)*))
    };
}

/// Held by a test that reads the log or fills it, so another such test does not push its lines out meanwhile.
#[cfg(test)]
pub(crate) fn test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    /// The log is one static that other tests write to as well: this one looks only at its own lines.
    #[test]
    fn lines_are_kept_newest_last_numbered_cut_and_dropped_oldest_first() {
        let _log = test_guard();
        let first = last_seq();
        set_now_ms(1234);
        crate::log!("log-test hello {}", 1);
        crate::log!("log-test {}", "x".repeat(LINE_MAX + 50));
        let mut seen = Vec::new();
        for_each_after(first, usize::MAX, |line| {
            if line.text.starts_with("log-test") {
                seen.push(line.clone());
            }
        });
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].text, "log-test hello 1");
        assert!(seen[1].seq > seen[0].seq);
        assert_eq!(seen[1].text.len(), LINE_MAX);
        assert!(last_seq() >= seen[1].seq);

        let mut newest = Vec::new();
        for_each_after(seen[1].seq - 1, 1, |line| newest.push(line.seq));
        assert_eq!(newest.len(), 1);

        for i in 0..(LOG_BYTES / 10) {
            crate::log!("log-test line {i:05}");
        }
        let mut kept = 0;
        let mut oldest = u64::MAX;
        for_each_after(0, usize::MAX, |line| {
            kept += line.text.len();
            oldest = oldest.min(line.seq);
        });
        assert!(kept <= LOG_BYTES);
        assert!(oldest > seen[1].seq, "the first lines were dropped");
    }
}
