//! The live map's mesh, kept on the board so a viewer can fetch it in pieces (`board.pipeline.mesh`).
//!
//! A mapping pipeline's `mesh_json` port (`eidos:export.mesh_json`) sends the mesh a piece at a time: `{epoch,
//! chunk?: {submap, revision, part, parts, vertices, indices}, submaps?: [{submap, revision, translation, quat}]}`.
//! A piece is keyed by its submap and part, and a later piece with the same key replaces the earlier one; a submap's
//! pose replaces its last; a new epoch, or another run, starts the mesh over. Each piece and pose is given a number
//! in the order it came, so a viewer asks for what came after the last number it holds and gets only that.

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// What the board keeps of one run's mesh at most (the pieces' JSON). Past it the oldest pieces are let go.
pub(crate) const MOST_BYTES: usize = 24 << 20;
/// What one answer holds at most when the caller names nothing smaller.
pub(crate) const ANSWER_BYTES: usize = 1 << 20;

struct Kept {
    seq: u64,
    value: Value,
    bytes: usize,
}

/// One run's mesh, as the pieces that make it now.
#[derive(Default)]
pub(crate) struct MeshStore {
    run: Option<u64>,
    epoch: Option<u64>,
    /// The number of the newest piece or pose; never goes back, not even when the mesh starts over.
    seq: u64,
    pieces: BTreeMap<(u64, u64), Kept>,
    submaps: BTreeMap<u64, Kept>,
    bytes: usize,
    /// Pieces let go to stay under `MOST_BYTES` since the mesh started over.
    dropped: u64,
}

impl MeshStore {
    /// Takes one `mesh_json` output of `run`; false if it is not a piece of a mesh.
    pub(crate) fn came(&mut self, run: u64, piece: &Value) -> bool {
        let Some(epoch) = piece["epoch"].as_u64() else {
            return false;
        };
        if self.run != Some(run) || self.epoch != Some(epoch) {
            self.start_over();
            self.run = Some(run);
            self.epoch = Some(epoch);
        }
        if let Some(chunk) = piece.get("chunk").filter(|c| c.is_object()) {
            let (Some(submap), Some(part)) = (chunk["submap"].as_u64(), chunk["part"].as_u64())
            else {
                return false;
            };
            self.seq += 1;
            let bytes = size_of(chunk);
            if let Some(old) = self.pieces.insert(
                (submap, part),
                Kept {
                    seq: self.seq,
                    value: chunk.clone(),
                    bytes,
                },
            ) {
                self.bytes -= old.bytes;
            }
            self.bytes += bytes;
            // A submap now made of fewer parts than before: the parts past its end are gone.
            if let Some(parts) = chunk["parts"].as_u64() {
                let gone: Vec<_> = self
                    .pieces
                    .range((submap, parts)..(submap, u64::MAX))
                    .map(|(k, _)| *k)
                    .collect();
                for key in gone {
                    if let Some(old) = self.pieces.remove(&key) {
                        self.bytes -= old.bytes;
                    }
                }
            }
            self.keep_under(MOST_BYTES);
        }
        for pose in piece["submaps"].as_array().into_iter().flatten() {
            let Some(submap) = pose["submap"].as_u64() else {
                continue;
            };
            self.seq += 1;
            self.submaps.insert(
                submap,
                Kept {
                    seq: self.seq,
                    value: pose.clone(),
                    bytes: 0,
                },
            );
        }
        true
    }

    /// The run whose mesh this is.
    pub(crate) fn run(&self) -> Option<u64> {
        self.run
    }

    /// Forgets the mesh, as when its run ends.
    pub(crate) fn start_over(&mut self) {
        self.run = None;
        self.epoch = None;
        self.pieces.clear();
        self.submaps.clear();
        self.bytes = 0;
        self.dropped = 0;
    }

    /// What a result says of the mesh: its epoch and newest number, or nothing while there is no mesh.
    pub(crate) fn head(&self) -> Option<Value> {
        let epoch = self.epoch?;
        Some(json!({
            "epoch": epoch,
            "seq": self.seq,
            "pieces": self.pieces.len(),
            "submaps": self.submaps.len(),
            "bytes": self.bytes,
        }))
    }

    /// The pieces and poses that came after `since`, oldest first, up to about `max_bytes` of pieces (one at
    /// least). `next` is what to ask with next; `more` says whether pieces were held back. A caller whose epoch is
    /// not `epoch` drops what it holds first. Every pose newer than `since` is in each answer: they are small.
    pub(crate) fn since(&self, since: u64, max_bytes: usize) -> Value {
        let mut newer: Vec<&Kept> = self.pieces.values().filter(|k| k.seq > since).collect();
        newer.sort_unstable_by_key(|k| k.seq);
        let mut pieces = Vec::new();
        let (mut bytes, mut next) = (0usize, since);
        let mut more = false;
        for kept in newer {
            if !pieces.is_empty() && bytes + kept.bytes > max_bytes {
                more = true;
                break;
            }
            bytes += kept.bytes;
            next = kept.seq;
            pieces.push(kept.value.clone());
        }
        let submaps: Vec<Value> = self
            .submaps
            .values()
            .filter(|k| k.seq > since)
            .map(|k| k.value.clone())
            .collect();
        if !more {
            next = next.max(self.seq);
        }
        json!({
            "epoch": self.epoch,
            "seq": self.seq,
            "next": next,
            "more": more,
            "pieces": pieces,
            "submaps": submaps,
            "dropped": self.dropped,
        })
    }

    /// Lets the oldest pieces go until the mesh is under `most` bytes.
    fn keep_under(&mut self, most: usize) {
        while self.bytes > most && self.pieces.len() > 1 {
            let Some(oldest) = self
                .pieces
                .iter()
                .min_by_key(|(_, k)| k.seq)
                .map(|(key, _)| *key)
            else {
                break;
            };
            if let Some(old) = self.pieces.remove(&oldest) {
                self.bytes -= old.bytes;
                self.dropped += 1;
            }
        }
    }
}

/// About what a value's JSON takes: the vertices and indices are nearly all of a piece.
fn size_of(chunk: &Value) -> usize {
    let n = |name: &str| chunk[name].as_array().map_or(0, Vec::len);
    64 + n("vertices") * 8 + n("indices") * 6
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(epoch: u64, submap: u64, part: u64, parts: u64, n: usize) -> Value {
        json!({
            "epoch": epoch,
            "chunk": {"submap": submap, "revision": 1, "part": part, "parts": parts,
                      "vertices": vec![0.5; n * 3], "indices": (0..n as u64).collect::<Vec<_>>()},
            "submaps": [{"submap": submap, "revision": 0, "translation": [0, 0, 0], "quat": [1, 0, 0, 0]}],
        })
    }

    #[test]
    fn a_viewer_gets_only_what_came_after_it_asked() {
        let mut mesh = MeshStore::default();
        assert!(mesh.head().is_none());
        assert!(mesh.came(7, &piece(1, 3, 0, 2, 9)));
        assert!(mesh.came(7, &piece(1, 3, 1, 2, 9)));
        let all = mesh.since(0, ANSWER_BYTES);
        assert_eq!(all["pieces"].as_array().unwrap().len(), 2);
        assert_eq!(all["submaps"].as_array().unwrap().len(), 1);
        assert_eq!(all["more"], false);
        let next = all["next"].as_u64().unwrap();
        assert_eq!(
            mesh.since(next, ANSWER_BYTES)["pieces"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        // The same key again replaces the piece, and only it is new.
        assert!(mesh.came(7, &piece(1, 3, 1, 2, 4)));
        let newer = mesh.since(next, ANSWER_BYTES);
        assert_eq!(newer["pieces"].as_array().unwrap().len(), 1);
        assert_eq!(newer["pieces"][0]["part"], 1);
        assert_eq!(mesh.head().unwrap()["pieces"], 2);

        // A pose alone, then a submap made of one part now: its second part goes.
        assert!(mesh.came(
            7,
            &json!({"epoch": 1, "submaps": [{"submap": 3, "revision": 1}]})
        ));
        assert!(mesh.came(7, &piece(1, 3, 0, 1, 4)));
        assert_eq!(mesh.head().unwrap()["pieces"], 1);
        assert!(!mesh.came(7, &json!({"chunk": {}})));
    }

    #[test]
    fn a_new_epoch_or_run_starts_over_and_numbers_keep_rising() {
        let mut mesh = MeshStore::default();
        mesh.came(7, &piece(1, 3, 0, 1, 9));
        let before = mesh.since(0, ANSWER_BYTES)["next"].as_u64().unwrap();
        mesh.came(7, &piece(2, 5, 0, 1, 9));
        let after = mesh.since(0, ANSWER_BYTES);
        assert_eq!(after["epoch"], 2);
        assert_eq!(after["pieces"].as_array().unwrap().len(), 1);
        assert_eq!(after["pieces"][0]["submap"], 5);
        // A viewer that held the old epoch at `before` still gets the new piece.
        assert_eq!(
            mesh.since(before, ANSWER_BYTES)["pieces"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        mesh.came(8, &piece(2, 6, 0, 1, 9));
        assert_eq!(mesh.head().unwrap()["pieces"], 1);
    }

    #[test]
    fn answers_and_the_whole_stay_bounded() {
        let mut mesh = MeshStore::default();
        for submap in 0..10 {
            mesh.came(7, &piece(1, submap, 0, 1, 1000));
        }
        let one = size_of(&piece(1, 0, 0, 1, 1000)["chunk"]);
        let mut since = 0;
        let mut got = 0;
        loop {
            let answer = mesh.since(since, one * 3);
            got += answer["pieces"].as_array().unwrap().len();
            since = answer["next"].as_u64().unwrap();
            if answer["more"] == false {
                break;
            }
            assert_eq!(answer["pieces"].as_array().unwrap().len(), 3);
        }
        assert_eq!(got, 10);
        mesh.keep_under(one * 4);
        assert_eq!(mesh.head().unwrap()["pieces"], 4);
        assert_eq!(mesh.since(0, ANSWER_BYTES)["dropped"], 6);
        assert_eq!(mesh.since(0, ANSWER_BYTES)["pieces"][0]["submap"], 6);
    }
}
