//! The slots robot code picks pipelines by: ten to a camera, and the rules of who sits in them. A slot changes only
//! when the user changes it or its pipeline is deleted; a new pipeline takes the lowest free one; nothing moves.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const SLOTS: usize = 10;
/// The robot's gyro's deviation when the user has not said it (degrees).
pub const GYRO_ERROR: f64 = 1.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    /// Filled by itself, or free to be.
    #[default]
    Auto,
    /// Set by the user.
    Manual,
    /// Held empty by the user.
    KeptEmpty,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Row {
    /// The pipeline's id.
    pub pipeline: Option<u32>,
    pub mark: Mark,
    /// Whether the `json` dump goes out while this slot runs.
    pub json: bool,
}

/// A pipeline of the board's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pipeline {
    pub id: u32,
    pub name: String,
    /// Whether the user made it, not HeliOS.
    pub own: bool,
}

/// One camera's slots, and its table's settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Table {
    rows: [Row; SLOTS],
    /// Pipelines the user took out of their slot: none goes back by itself.
    out: BTreeSet<u32>,
    /// How far off the robot's gyro may be (degrees, 1 sigma), if the user said: MegaTag2's `stddevs` with the robot's
    /// heading (`imumode_set` 0 and 1), and how much the board's is drawn by it.
    gyro_error: Option<f64>,
}

impl Table {
    /// A camera's first table: the tag pipeline in slot 0.
    pub fn first(pipelines: &[Pipeline]) -> Table {
        let mut table = Table::default();
        table.rows[0].pipeline = pipelines
            .iter()
            .find(|p| p.name == "apriltag-live")
            .map(|p| p.id);
        table
    }

    pub fn rows(&self) -> &[Row; SLOTS] {
        &self.rows
    }

    /// The slot pipeline `id` sits in.
    pub fn slot_of(&self, id: u32) -> Option<usize> {
        self.rows.iter().position(|r| r.pipeline == Some(id))
    }

    /// Keeps in step with the board's pipelines: a deleted one's slot is freed, and with `fill` each of the user's
    /// with no slot takes the lowest free one, oldest first. True if anything changed.
    pub fn sync(&mut self, pipelines: &[Pipeline], fill: bool) -> bool {
        let before = self.clone();
        let here: BTreeSet<u32> = pipelines.iter().map(|p| p.id).collect();
        self.out.retain(|id| here.contains(id));
        for row in &mut self.rows {
            if row.pipeline.is_some_and(|id| !here.contains(&id)) {
                row.pipeline = None;
                row.mark = Mark::Auto;
            }
        }
        if fill {
            let own: BTreeSet<u32> = pipelines.iter().filter(|p| p.own).map(|p| p.id).collect();
            for id in own {
                if self.slot_of(id).is_some() || self.out.contains(&id) {
                    continue;
                }
                let free = |r: &&mut Row| r.pipeline.is_none() && r.mark != Mark::KeptEmpty;
                let Some(row) = self.rows.iter_mut().find(free) else {
                    break;
                };
                row.pipeline = Some(id);
                row.mark = Mark::Auto;
            }
        }
        *self != before
    }

    /// The user's choice for a slot; a pipeline that had another gives that one up.
    pub fn set(&mut self, slot: usize, pipeline: Option<u32>) {
        if let Some(id) = pipeline {
            self.out.remove(&id);
            if let Some(old) = self.slot_of(id) {
                self.rows[old].pipeline = None;
                self.rows[old].mark = Mark::Auto;
            }
        }
        if let Some(old) = self.rows[slot].pipeline
            && Some(old) != pipeline
        {
            self.out.insert(old);
        }
        self.rows[slot].pipeline = pipeline;
        self.rows[slot].mark = if pipeline.is_some() {
            Mark::Manual
        } else {
            Mark::Auto
        };
    }

    /// `kept_empty` empties the slot and keeps it so.
    pub fn mark(&mut self, slot: usize, mark: Mark) {
        if mark == Mark::KeptEmpty {
            self.set(slot, None);
        }
        self.rows[slot].mark = mark;
    }

    pub fn json(&mut self, slot: usize, on: bool) {
        self.rows[slot].json = on;
    }

    /// The robot's gyro's deviation (degrees): the user's, else 1°.
    pub fn gyro_error(&self) -> f64 {
        self.gyro_error.unwrap_or(GYRO_ERROR)
    }

    pub fn set_gyro_error(&mut self, deg: f64) -> Result<(), String> {
        if !(0.0..=45.0).contains(&deg) {
            return Err("the gyro's error is 0° to 45°".into());
        }
        self.gyro_error = Some(deg);
        Ok(())
    }
}

/// Every camera's slots, kept in one file.
pub fn load(path: &Path) -> BTreeMap<String, Table> {
    let Ok(bytes) = std::fs::read(path) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|why| {
        eprintln!("{}: {why}; it is set aside", path.display());
        let _ = std::fs::rename(path, path.with_extension("bad"));
        BTreeMap::new()
    })
}

/// Written before it is answered: a slot set is a slot kept.
pub fn save(path: &Path, tables: &BTreeMap<String, Table>) -> Result<(), String> {
    use std::io::Write;
    let tmp = path.with_extension("new");
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(tables)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().map_err(|why| format!("{}: {why}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(ids: &[u32]) -> Vec<Pipeline> {
        let preset = Pipeline {
            id: 1,
            name: "apriltag-live".into(),
            own: false,
        };
        let mine = ids.iter().map(|id| Pipeline {
            id: *id,
            name: format!("mine-{id}"),
            own: true,
        });
        std::iter::once(preset).chain(mine).collect()
    }

    fn filled(table: &Table) -> Vec<Option<u32>> {
        table.rows().iter().map(|r| r.pipeline).collect()
    }

    #[test]
    fn slots_follow_the_board_and_never_shuffle() {
        let twelve: Vec<u32> = (11..=22).collect();
        let mut table = Table::first(&own(&[]));
        assert!(table.sync(&own(&twelve), true));
        let want: Vec<_> = [1, 11, 12, 13, 14, 15, 16, 17, 18, 19].map(Some).into();
        assert_eq!(filled(&table), want, "the rest have no slot");
        assert!(
            !table.sync(&own(&twelve), true),
            "and nothing changes again"
        );

        // Slot 4's pipeline is deleted: only slot 4 changes, and the oldest without one takes it.
        let left: Vec<u32> = twelve.iter().copied().filter(|id| *id != 14).collect();
        assert!(table.clone().sync(&own(&left), false));
        table.sync(&own(&left), true);
        let want: Vec<_> = [1, 11, 12, 13, 20, 15, 16, 17, 18, 19].map(Some).into();
        assert_eq!(filled(&table), want);
    }

    #[test]
    fn the_users_own_choices_stay() {
        let mut table = Table::first(&own(&[]));
        table.set(5, Some(30));
        table.mark(1, Mark::KeptEmpty);
        table.sync(&own(&[30, 31]), true);
        assert_eq!(table.rows()[5].pipeline, Some(30));
        assert_eq!(table.rows()[5].mark, Mark::Manual);
        assert_eq!(table.rows()[1].pipeline, None, "kept empty");
        assert_eq!(table.rows()[2].pipeline, Some(31));

        // Moved: its old slot is free, and it sits in one only.
        table.set(7, Some(31));
        assert_eq!(table.slot_of(31), Some(7));
        assert_eq!(table.rows()[2].pipeline, None);
        // Taken out: it does not come back by itself.
        table.set(7, None);
        assert!(!table.sync(&own(&[30, 31]), true));
        assert_eq!(table.slot_of(31), None);
        table.set(3, Some(31));
        assert_eq!(table.slot_of(31), Some(3));
    }

    #[test]
    fn kept_across_a_restart_and_a_bad_file_is_set_aside() {
        let dir = std::env::temp_dir().join(format!("limelight-slots-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("slots.json");
        let mut table = Table::first(&own(&[]));
        table.set(2, Some(9));
        table.json(2, true);
        let tables = BTreeMap::from([("cam0".to_owned(), table)]);
        save(&path, &tables).unwrap();
        assert_eq!(load(&path), tables);
        std::fs::write(&path, "{").unwrap();
        assert!(load(&path).is_empty());
        assert!(path.with_extension("bad").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
