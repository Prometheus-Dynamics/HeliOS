//! The board's log: lines kept in memory, newest last, the oldest dropped past [`LOG_BYTES`]. The USB serial port
//! carries only Orion frames, so a line is never printed: the board serves its log through `support.logs`,
//! `board.logs.fetch` and `board.journal`. Write lines with [`crate::log!`].

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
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

/// The lines a page asks for: those after line `after` and before line `before` (the cursors, line numbers),
/// at most `lines` of them. With `after` alone it is the oldest of them, so following never skips a line;
/// otherwise the newest, so paging back with `before` goes on from where the page starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageAsk {
    pub after: Option<u64>,
    pub before: Option<u64>,
    pub lines: usize,
}

/// A page of the log: each line's entry (as the call renders it), oldest first, and its cursors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub entries: Vec<String>,
    /// The cursor to ask `before` for the lines before this page; `None` when no older line is kept.
    pub older: Option<u64>,
    /// The cursor to ask `after` for the lines after this page.
    pub next: u64,
    /// The page holds fewer lines than asked for and kept, so its entries fit `budget`.
    pub truncated: bool,
}

/// The page `ask` names, each line rendered by `render`, cut to the lines whose entries (and a separator each)
/// fit in `budget` bytes: a cut page keeps the lines nearest to where it reads from (the oldest when following
/// with `after`, else the newest), and its cursors say where the rest is.
pub fn page(ask: PageAsk, budget: usize, render: impl FnMut(&LogLine) -> String) -> Page {
    let (kept, last) = critical_section::with(|cs| {
        let ring = LOG.borrow_ref(cs);
        let kept: Vec<LogLine> = ring.lines.iter().cloned().collect();
        (kept, ring.next_seq - 1)
    });
    page_of(&kept, last, ask, budget, render)
}

/// [`page`] over `kept` (the log's lines, oldest first; `last` the newest line's number).
fn page_of(
    kept: &[LogLine],
    last: u64,
    ask: PageAsk,
    budget: usize,
    mut render: impl FnMut(&LogLine) -> String,
) -> Page {
    let window: Vec<&LogLine> = kept
        .iter()
        .filter(|line| ask.after.is_none_or(|a| line.seq > a))
        .filter(|line| ask.before.is_none_or(|b| line.seq < b))
        .collect();
    let forward = ask.after.is_some() && ask.before.is_none();
    let take = ask.lines.min(window.len());
    let chosen = if forward {
        &window[..take]
    } else {
        &window[window.len() - take..]
    };
    let mut rendered: Vec<String> = chosen.iter().map(|line| render(line)).collect();
    let mut used = 0;
    let fits = |entry: &String, used: &mut usize| {
        let len = entry.len() + 1;
        let fit = *used + len <= budget;
        if fit {
            *used += len;
        }
        fit
    };
    let n = if forward {
        rendered.iter().take_while(|e| fits(e, &mut used)).count()
    } else {
        rendered
            .iter()
            .rev()
            .take_while(|e| fits(e, &mut used))
            .count()
    };
    let truncated = n < rendered.len();
    let lines = if forward {
        rendered.truncate(n);
        &chosen[..n]
    } else {
        rendered.drain(..rendered.len() - n);
        &chosen[chosen.len() - n..]
    };
    // Where this page starts: its first line, or where an empty page would have been.
    let start = lines.first().map_or_else(
        || ask.before.or(ask.after.map(|a| a + 1)).unwrap_or(last + 1),
        |line| line.seq,
    );
    Page {
        entries: rendered,
        older: kept.iter().any(|line| line.seq < start).then_some(start),
        next: lines
            .last()
            .map_or(start.saturating_sub(1), |line| line.seq),
        truncated,
    }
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

    /// Lines 11 to 20, each `line NN`.
    fn ten() -> Vec<LogLine> {
        (11..=20)
            .map(|seq| LogLine {
                seq,
                ts_ms: seq * 10,
                text: std::format!("line {seq}"),
            })
            .collect()
    }

    fn text(line: &LogLine) -> String {
        line.text.clone()
    }

    #[test]
    fn a_page_is_the_newest_lines_and_its_cursors_say_where_the_rest_is() {
        let kept = ten();
        let ask = PageAsk {
            lines: 4,
            ..PageAsk::default()
        };
        let page = page_of(&kept, 20, ask, usize::MAX, text);
        assert_eq!(page.entries, ["line 17", "line 18", "line 19", "line 20"]);
        assert_eq!(
            (page.older, page.next, page.truncated),
            (Some(17), 20, false)
        );

        // Back with `before`, to the oldest line kept.
        let back = PageAsk {
            before: page.older,
            lines: 10,
            ..PageAsk::default()
        };
        let page = page_of(&kept, 20, back, usize::MAX, text);
        assert_eq!(page.entries.len(), 6);
        assert_eq!(page.entries[0], "line 11");
        assert_eq!(
            (page.older, page.next),
            (None, 16),
            "nothing is older than line 11"
        );

        // Following with `after` takes the oldest lines after it, so none is skipped.
        let follow = PageAsk {
            after: Some(12),
            lines: 3,
            ..PageAsk::default()
        };
        let page = page_of(&kept, 20, follow, usize::MAX, text);
        assert_eq!(page.entries, ["line 13", "line 14", "line 15"]);
        assert_eq!((page.older, page.next), (Some(13), 15));

        // Nothing new: the cursors stay where they were.
        let idle = PageAsk {
            after: Some(20),
            lines: 3,
            ..PageAsk::default()
        };
        let page = page_of(&kept, 20, idle, usize::MAX, text);
        assert!(page.entries.is_empty());
        assert_eq!(
            (page.older, page.next, page.truncated),
            (Some(21), 20, false)
        );
    }

    #[test]
    fn a_page_too_big_for_its_budget_is_cut_and_says_so() {
        let kept = ten();
        // Each entry is 7 bytes and a separator: 3 fit in 24.
        let newest = PageAsk {
            lines: 10,
            ..PageAsk::default()
        };
        let page = page_of(&kept, 20, newest, 24, text);
        assert_eq!(page.entries, ["line 18", "line 19", "line 20"]);
        assert_eq!(
            (page.older, page.next, page.truncated),
            (Some(18), 20, true)
        );

        let follow = PageAsk {
            after: Some(10),
            lines: 10,
            ..PageAsk::default()
        };
        let page = page_of(&kept, 20, follow, 24, text);
        assert_eq!(page.entries, ["line 11", "line 12", "line 13"]);
        assert_eq!((page.older, page.next, page.truncated), (None, 13, true));
    }
}
