//! When the add-ons start. An add-on that takes the board down as it starts (more power than the supply gives, a
//! kernel fault) would take it down at every start, so the board could never be reached to stop it. A mark on /data
//! says the add-ons were started and have not run a minute yet. Once [`BOOTS`] boots in a row have left it behind,
//! the add-ons start late: once the board's OS counts this boot a good one, one at a time. They still start by
//! themselves, since a board switched off and on quickly leaves the same mark.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How many boots in a row ended soon after they started the add-ons, for the next to start them late. Two: after three
/// the board's firmware runs the image before this one, and the add-ons are to be ruled out before the image is.
pub const BOOTS: u32 = 2;
/// The time between one late start and the next.
pub const APART: Duration = Duration::from_secs(5);
/// How long the add-ons run before their start counts as a good one.
pub const GOOD: Duration = Duration::from_secs(60);
/// The longest a good boot is waited for, so one that never comes keeps no add-on off.
pub const BOOT_LIMIT: Duration = Duration::from_secs(60);

/// What is on /data while a start has not proved good.
#[derive(Serialize, Deserialize)]
struct Mark {
    /// The kernel's id of the boot that started the add-ons.
    boot: String,
    /// How many boots in a row before it did not get past their start.
    ended: u32,
}

/// The mark's file, under the add-ons' directory `root`.
fn file(root: &Path) -> PathBuf {
    root.join(".starting")
}

/// Takes the mark away. A clean shutdown does (`helios-addond --stopping`), so it never counts.
pub fn clear(root: &Path) -> Result<(), String> {
    match fs::remove_file(file(root)) {
        Ok(()) => sync(root),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", file(root).display())),
    }
}

/// A file made or removed in `root` is on the disk, not only in memory: the power may go the next second.
fn sync(root: &Path) -> Result<(), String> {
    fs::File::open(root)
        .and_then(|d| d.sync_all())
        .map_err(|e| format!("{}: {e}", root.display()))
}

/// This boot's starts. Times are since the helper started.
pub struct Starts {
    /// The add-ons' directory.
    root: PathBuf,
    boot: String,
    /// The boots in a row that ended soon after starting the add-ons.
    ended: u32,
    /// The mark is on /data.
    marked: bool,
    /// An add-on was started since [`Self::step`] last looked.
    started: bool,
    /// The add-ons that are to start late, the next one first.
    waiting: Vec<String>,
    /// When the next of them starts; `None` until the first has.
    next: Option<Duration>,
    /// When the starts count as good.
    good: Option<Duration>,
    /// Why the board holds its saved work at this start, while it does.
    held: Option<String>,
}

impl Starts {
    /// Those of the add-ons under `root`.
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            boot: String::new(),
            ended: 0,
            marked: false,
            started: false,
            waiting: Vec::new(),
            next: None,
            good: None,
            held: None,
        }
    }

    /// The board holds its saved work at this start: `enabled` wait, for `why`, until [`Self::release`].
    pub fn hold(&mut self, enabled: &[String], why: &str) {
        self.waiting = enabled.to_vec();
        self.held = Some(why.to_owned());
    }

    /// The board no longer holds its saved work: what waited starts late.
    pub fn release(&mut self) {
        self.held = None;
    }

    /// Reads the mark, in the boot whose id is `boot`; `enabled` are the add-ons to start. Answers whether they start
    /// late. The helper started again in one boot is not a new boot: its add-ons start at once.
    pub fn begin(&mut self, boot: &str, enabled: &[String]) -> bool {
        let text = fs::read(file(&self.root)).ok();
        self.marked = text.is_some();
        self.boot = boot.to_owned();
        // A mark that cannot be read is one left behind.
        let mark: Option<Mark> = text.map(|t| {
            serde_json::from_slice(&t).unwrap_or(Mark {
                boot: String::new(),
                ended: 0,
            })
        });
        let same = mark.as_ref().is_some_and(|m| m.boot == boot);
        self.ended = match mark {
            None => 0,
            Some(m) if same => m.ended,
            Some(m) => m.ended.saturating_add(1),
        };
        let late = !same && self.ended >= BOOTS;
        if late {
            self.waiting = enabled.to_vec();
        }
        late
    }

    /// Why `name` has not started yet, when it is to start late.
    pub fn late(&self, name: &str) -> Option<String> {
        self.waiting.iter().any(|w| w == name).then(|| {
            if let Some(why) = &self.held {
                return format!("the board holds its saved work at this start: {why}");
            }
            format!(
                "the board restarted {} times within a minute of starting these",
                self.ended
            )
        })
    }

    /// `name` starts now or is not to start: it no longer waits.
    pub fn decided(&mut self, name: &str) {
        self.waiting.retain(|w| w != name);
    }

    /// Called right before an add-on's programs start: the mark is on /data before they run.
    pub fn starting(&mut self) -> Result<(), String> {
        self.started = true;
        let mark = Mark {
            boot: self.boot.clone(),
            ended: self.ended,
        };
        let text = serde_json::to_vec(&mark).map_err(|e| e.to_string())?;
        let at = file(&self.root);
        if fs::read(&at).is_ok_and(|now| now == text) {
            return Ok(());
        }
        let new = at.with_extension("new");
        fs::File::create(&new)
            .and_then(|mut f| f.write_all(&text).and_then(|()| f.sync_all()))
            .and_then(|()| fs::rename(&new, &at))
            .map_err(|e| format!("{}: {e}", at.display()))?;
        self.marked = true;
        sync(&self.root)
    }

    /// Whether there is anything left to do: a late start, or a mark to take away.
    pub fn busy(&self) -> bool {
        self.marked || !self.waiting.is_empty()
    }

    /// The add-on whose late start is due. `good`: whether the board's OS counts this boot a good one.
    pub fn due(&mut self, now: Duration, good: impl FnOnce() -> bool) -> Option<String> {
        let first = self.waiting.first()?;
        match self.next {
            None if !good() && now < BOOT_LIMIT => None,
            Some(next) if now < next => None,
            None | Some(_) => {
                self.next = Some(now + APART);
                Some(first.clone())
            }
        }
    }

    /// Takes the mark away once every add-on has been started and the last has run [`GOOD`].
    pub fn step(&mut self, now: Duration) -> Result<(), String> {
        if std::mem::take(&mut self.started) {
            self.good = Some(now + GOOD);
        }
        if !self.marked || !self.waiting.is_empty() || self.good.is_some_and(|good| now < good) {
            return Ok(());
        }
        self.marked = false;
        self.ended = 0;
        clear(&self.root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_start_keeps_them_waiting_until_released() {
        let root = crate::package::tests::scratch("starts-held");
        let names: Vec<String> = ["a", "b"].map(String::from).into();
        let mut s = Starts::new(&root);
        assert!(!s.begin("1", &names));
        s.hold(&names, "power?");
        assert!(s.busy());
        assert!(s.late("a").unwrap().contains("holds its saved work"));
        s.release();
        assert!(!s.late("a").unwrap().contains("holds"));
        let first = s.due(Duration::from_secs(0), || true).unwrap();
        assert_eq!(first, "a");
        assert_eq!(s.due(Duration::from_secs(1), || true), None);
        assert_eq!(s.due(APART, || true).as_deref(), Some("a"));
    }

    #[test]
    fn late_ones_start_one_at_a_time() {
        let root = crate::package::tests::scratch("starts-order");
        let names: Vec<String> = ["a", "b", "c"].map(String::from).into();
        for boot in ["1", "2"] {
            let mut s = Starts::new(&root);
            assert!(!s.begin(boot, &names));
            s.starting().unwrap();
        }
        let mut s = Starts::new(&root);
        assert!(s.begin("3", &names));
        let mut at = Vec::new();
        for t in 0..200 {
            if let Some(name) = s.due(Duration::from_secs(t), || true) {
                assert!(s.late(&name).is_some());
                s.decided(&name);
                s.starting().unwrap();
                at.push((t, name));
            }
            s.step(Duration::from_secs(t)).unwrap();
            // Good a minute after the last of them.
            assert_eq!(s.busy(), t < 70, "at {t}");
        }
        let [a, b, c] = names.try_into().unwrap();
        assert_eq!(at, [(0, a), (5, b), (10, c)]);
        let _ = fs::remove_dir_all(&root);
    }
}
