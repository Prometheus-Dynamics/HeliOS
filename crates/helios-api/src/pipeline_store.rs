//! The board's pipelines, kept across a restart in one JSON file on the data partition (`pipelines.json`, beside the
//! settings): each with a number that is never given to another, its settings or its graph document, and which of
//! them were running. daedalusd holds graphs in memory alone, so what is here is what a board has after daedalusd,
//! helios-api or the board itself restarts.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::pipeline_bridge::{DEFAULT_GRAPH_NAME, DEFAULT_RUN_GRAPHS, PRESETS};

/// What a pipeline HeliOS builds is built from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub family: String,
    pub tracked: bool,
    pub pyramid_level: u8,
    pub tag_size_m: f64,
    /// The camera's socket; empty: the first camera the board has.
    pub socket: String,
    /// The cameras' sockets, `socket` the first, of a pipeline that makes one pose of several; else empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cameras: Vec<String>,
    /// Explicit left/right camera sockets (or remote `orion://<board>/<cam>` specs) for stereo pipelines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_socket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_socket: Option<String>,
    /// Unified depth input mode (`auto`, `mono`, `stereo_dual`, `stereo_sbs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth_mode: Option<String>,
    /// Stereo correspondence algorithm (`sgbm` or `bm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stereo_algorithm: Option<String>,
    /// Optional upstream pipeline name (e.g. `apriltag-live`) whose tag/detection settings this pipeline inherits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_pipeline: Option<String>,
    pub model_path: Option<String>,
    pub labels_path: Option<String>,
    pub confidence: f64,
    pub top_k: u32,
    pub accelerator: String,
    pub swap_eyes: Option<bool>,
    /// Where the tags are: `field` (the competition field's layout: poses are on the field) or `none` (no known
    /// tags: a map starts in the frame of the first tags it sees, and no pose is placed on a field).
    pub layout: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            family: "apriltag_36h11".to_owned(),
            tracked: true,
            pyramid_level: 1,
            tag_size_m: 0.1651,
            socket: String::new(),
            cameras: Vec::new(),
            left_socket: None,
            right_socket: None,
            depth_mode: None,
            stereo_algorithm: None,
            upstream_pipeline: None,
            model_path: None,
            labels_path: None,
            confidence: 0.25,
            top_k: 5,
            accelerator: "auto".to_owned(),
            swap_eyes: None,
            layout: "field".to_owned(),
        }
    }
}

impl Settings {
    /// Refuses a setting `args` names that is out of its range or of the wrong kind, so a call never answers as if
    /// it took a value it kept the old one over. An empty string or null names nothing.
    pub(crate) fn check(args: &Value) -> Result<(), String> {
        let named = |key: &str| {
            args.get(key)
                .filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()))
        };
        let refuse =
            |key: &str, range: &str, v: &Value| Err(format!("`{key}` is {range}, not {v}"));
        if let Some(v) = named("pyramid_level")
            && !v.as_u64().is_some_and(|n| n <= 3)
        {
            return refuse("pyramid_level", "a whole number from 0 to 3", v);
        }
        if let Some(v) = named("top_k")
            && !v.as_u64().is_some_and(|n| (1..=50).contains(&n))
        {
            return refuse("top_k", "a whole number from 1 to 50", v);
        }
        if let Some(v) = named("confidence")
            && !v.as_f64().is_some_and(|c| c > 0.0 && c < 1.0)
        {
            return refuse("confidence", "a number over 0 and under 1", v);
        }
        if let Some(v) = named("tag_size_m")
            && !v.as_f64().is_some_and(|m| m.is_finite() && m > 0.0)
        {
            return refuse("tag_size_m", "a size in metres over 0", v);
        }
        let one_of = |key: &str, choices: &[&str]| match named(key) {
            Some(v) if !v.as_str().is_some_and(|s| choices.contains(&s.trim())) => {
                refuse(key, &format!("one of {}", choices.join(", ")), v)
            }
            _ => Ok(()),
        };
        one_of("layout", &["field", "none"])?;
        one_of("accelerator", &["auto", "cpu", "npu"])?;
        one_of("stereo_algorithm", &["sgbm", "bm"])?;
        one_of("algorithm", &["sgbm", "bm"])?;
        for key in ["tracked", "swap_eyes"] {
            if let Some(v) = named(key)
                && !v.is_boolean()
            {
                return refuse(key, "true or false", v);
            }
        }
        Ok(())
    }

    /// Takes what a call's `args` name; what they leave out stays.
    pub(crate) fn take(&mut self, args: &Value) {
        let text = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let number = |key: &str| args.get(key).and_then(Value::as_f64);
        if let Some(family) = text("family") {
            self.family = family;
        }
        if let Some(tracked) = args.get("tracked").and_then(Value::as_bool) {
            self.tracked = tracked;
        }
        if let Some(level) = args.get("pyramid_level").and_then(Value::as_u64) {
            self.pyramid_level = level.min(3) as u8;
        }
        if let Some(size) = number("tag_size_m").filter(|v| v.is_finite() && *v > 0.0) {
            self.tag_size_m = size;
        }
        if let Some(socket) = text("socket") {
            self.socket = socket;
            self.cameras.clear();
        }
        let named = args.get("cameras").and_then(Value::as_array);
        if let Some(named) = named.filter(|all| !all.is_empty()) {
            let mut cameras: Vec<String> = Vec::new();
            for socket in named.iter().filter_map(Value::as_str).map(str::trim) {
                if !socket.is_empty() && !cameras.iter().any(|known| known == socket) {
                    cameras.push(socket.to_owned());
                }
            }
            if let Some(first) = cameras.first() {
                self.socket = first.clone();
            }
            self.cameras = if cameras.len() > 1 {
                cameras
            } else {
                Vec::new()
            };
        }
        if let Some(path) = text("model_path") {
            self.model_path = Some(path);
        }
        if let Some(path) = text("labels_path") {
            self.labels_path = Some(path);
        }
        if let Some(least) = number("confidence").filter(|v| *v > 0.0 && *v < 1.0) {
            self.confidence = least;
        }
        if let Some(n) = args.get("top_k").and_then(Value::as_u64) {
            self.top_k = n.clamp(1, 50) as u32;
        }
        if let Some(layout) = text("layout").filter(|s| matches!(&**s, "field" | "none")) {
            self.layout = layout;
        }
        if let Some(on) = text("accelerator").filter(|s| matches!(&**s, "auto" | "cpu" | "npu")) {
            self.accelerator = on;
        }
        if let Some(swap) = args.get("swap_eyes").and_then(Value::as_bool) {
            self.swap_eyes = Some(swap);
        }
        if let Some(left) = text("left_socket") {
            self.left_socket = Some(left);
        } else if args.get("left_socket").is_some_and(Value::is_null) {
            self.left_socket = None;
        }
        if let Some(right) = text("right_socket") {
            self.right_socket = Some(right);
        } else if args.get("right_socket").is_some_and(Value::is_null) {
            self.right_socket = None;
        }
        if let Some(mode) = text("depth_mode").filter(|s| {
            matches!(
                &**s,
                "auto" | "mono" | "stereo_dual" | "stereo_sbs" | "adaptive"
            )
        }) {
            self.depth_mode = Some(mode);
        } else if args.get("depth_mode").is_some_and(Value::is_null) {
            self.depth_mode = None;
        }
        if let Some(algo) = text("stereo_algorithm")
            .or_else(|| text("algorithm"))
            .filter(|s| matches!(&**s, "sgbm" | "bm"))
        {
            self.stereo_algorithm = Some(algo);
        }
        if let Some(upstream) = text("upstream_pipeline") {
            self.upstream_pipeline = Some(upstream);
        } else if args
            .get("upstream_pipeline")
            .is_some_and(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()))
        {
            self.upstream_pipeline = None;
        }
    }
}

/// One pipeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Pipeline {
    pub id: u32,
    pub name: String,
    /// The preset HeliOS builds it from; none when it is a graph of the user's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// The user's own graph document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph: Option<Value>,
    #[serde(default)]
    pub settings: Settings,
}

/// The board's pipelines.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Store {
    #[serde(skip)]
    path: PathBuf,
    /// The number the next new pipeline takes.
    next_id: u32,
    pipelines: Vec<Pipeline>,
    /// The pipelines that run, by name; none before one was ever started or stopped.
    #[serde(default)]
    running: Option<Vec<String>>,
}

impl Store {
    /// The pipelines kept at `path`, with a preset the board has not listed before added. A file that cannot be read
    /// as one is set aside (`.bad`) and said.
    pub(crate) fn open(path: &Path) -> Self {
        let read = std::fs::read(path)
            .and_then(|bytes| serde_json::from_slice::<Store>(&bytes).map_err(io::Error::other));
        let mut store = read.unwrap_or_else(|e| {
            if e.kind() != io::ErrorKind::NotFound {
                crate::faults::note(&format!(
                    "pipelines: {}: {e}; set aside, starting with the presets",
                    path.display()
                ));
                let _ = std::fs::rename(path, path.with_extension("json.bad"));
            }
            Store::default()
        });
        store.path = path.to_owned();
        let newest = store.pipelines.iter().map(|p| p.id).max().unwrap_or(0);
        store.next_id = store.next_id.max(newest + 1);
        let before = store.pipelines.len();
        // Prune retired stock presets (depth modes unified in `depth-live`; ML unified in `ml-live`)
        // unless the user saved a custom graph.
        const RETIRED_PRESETS: [&str; 5] = [
            "mono-depth-live",
            "stereo-depth-live",
            "stereo-mapping-3d-live",
            "ml-detect-live",
            "ml-classify-live",
        ];
        store.pipelines.retain(|p| {
            !(p.graph.is_none()
                && p.preset
                    .as_deref()
                    .is_some_and(|pr| RETIRED_PRESETS.contains(&pr))
                && RETIRED_PRESETS.contains(&p.name.as_str()))
        });
        for preset in PRESETS {
            if store.get(preset).is_none() {
                store.add(preset, Some(preset), None);
            }
        }
        if store.pipelines.len() != before {
            store.save();
        }
        store
    }

    fn save(&self) {
        let bytes = serde_json::to_vec_pretty(self).unwrap_or_default();
        match crate::settings_store::write_whole(&self.path, &bytes) {
            Ok(()) => crate::faults::clear("pipelines file"),
            Err(e) => crate::faults::fault(
                "pipelines file",
                &format!(
                    "{}: {e}: a change is lost at a restart",
                    self.path.display()
                ),
            ),
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Pipeline> {
        self.pipelines.iter().find(|p| p.name == name)
    }
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.pipelines.iter().map(|p| &*p.name)
    }

    fn add(&mut self, name: &str, preset: Option<&str>, graph: Option<Value>) -> &mut Pipeline {
        let id = self.next_id;
        self.next_id += 1;
        self.pipelines.push(Pipeline {
            id,
            name: name.to_owned(),
            preset: preset.map(str::to_owned),
            graph,
            settings: Settings::default(),
        });
        self.pipelines.last_mut().expect("just pushed")
    }

    /// `name`'s settings with what `args` name changed, not kept yet. A name the board has not heard of is a new
    /// pipeline built as [`DEFAULT_GRAPH_NAME`] is.
    pub(crate) fn settings(&self, name: &str, args: &Value) -> Settings {
        let mut settings = self
            .get(name)
            .map(|p| p.settings.clone())
            .unwrap_or_default();
        settings.take(args);
        settings
    }

    /// Keeps `settings` as `name`'s.
    pub(crate) fn keep_settings(&mut self, name: &str, settings: &Settings) {
        let known = self.pipelines.iter().position(|p| p.name == name);
        let pipeline = match known {
            Some(at) if self.pipelines[at].settings == *settings => return,
            Some(at) => &mut self.pipelines[at],
            None => self.add(name, Some(DEFAULT_GRAPH_NAME), None),
        };
        pipeline.settings = settings.clone();
        self.save();
    }

    /// Keeps the user's own graph document as `name`, which keeps its number when there is one by that name.
    pub(crate) fn keep_graph(&mut self, name: &str, graph: Value) {
        match self.pipelines.iter_mut().find(|p| p.name == name) {
            Some(p) => {
                p.preset = None;
                p.graph = Some(graph);
            }
            None => {
                self.add(name, None, Some(graph));
            }
        }
        self.save();
    }

    /// The `requires` daedalusd found for graph `name` (its document `stored`), on the user's own graph of that
    /// name when it has none.
    pub(crate) fn fill_requires(&mut self, name: &str, stored: &Value) {
        let Some(requires) = stored.get("requires") else {
            return;
        };
        let Some(graph) = self
            .pipelines
            .iter_mut()
            .find(|p| p.name == name)
            .and_then(|p| p.graph.as_mut())
        else {
            return;
        };
        if graph.get("requires").is_none() {
            graph["requires"] = requires.clone();
            self.save();
        }
    }

    /// Gives `from` the name `to`; its number stays. A renamed preset leaves the preset itself in place, as new.
    pub(crate) fn rename(&mut self, from: &str, to: &str) {
        if let Some(p) = self.pipelines.iter_mut().find(|p| p.name == from) {
            p.name = to.to_owned();
        }
        if PRESETS.contains(&from) {
            self.add(from, Some(from), None);
        }
        self.save();
    }

    /// Removes `name`; a preset stays, as new.
    pub(crate) fn delete(&mut self, name: &str) {
        if PRESETS.contains(&name) {
            if let Some(p) = self.pipelines.iter_mut().find(|p| p.name == name) {
                p.preset = Some(name.to_owned());
                p.graph = None;
                p.settings = Settings::default();
            }
        } else {
            self.pipelines.retain(|p| p.name != name);
        }
        self.save();
    }

    /// The pipelines to run: as the board was left, or the full default vision & localization stack
    /// on a board that has never customized its active pipelines.
    pub(crate) fn to_run(&self) -> Vec<String> {
        self.running
            .clone()
            .unwrap_or_else(|| DEFAULT_RUN_GRAPHS.iter().map(|s| (*s).to_owned()).collect())
    }

    /// Keeps which pipelines run.
    pub(crate) fn keep_running(&mut self, names: Vec<String>) {
        if self.to_run() != names {
            self.running = Some(names);
            self.save();
        }
    }

    /// The list as `board.pipeline.list` and the `pipelines` topic carry it; `running` says which run now.
    pub(crate) fn listed(&self, running: &[&str]) -> Vec<Value> {
        self.pipelines
            .iter()
            .map(|p| {
                json!({
                    "id": p.id,
                    "name": p.name,
                    "preset": p.preset,
                    "running": running.contains(&&*p.name),
                    // The node count of the user's own document, the host bridge included; a preset has none stored.
                    "nodes": p.graph.as_ref()
                        .and_then(|g| g.pointer("/graph/nodes"))
                        .and_then(Value::as_array)
                        .map(Vec::len),
                    "socket": (!p.settings.socket.is_empty()).then_some(&p.settings.socket),
                    "left_socket": p.settings.left_socket,
                    "right_socket": p.settings.right_socket,
                    "depth_mode": p.settings.depth_mode,
                    "stereo_algorithm": p.settings.stereo_algorithm,
                    "upstream_pipeline": p.settings.upstream_pipeline,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("helios-pipelines-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("pipelines.json")
    }

    fn id(store: &Store, name: &str) -> u32 {
        store.get(name).unwrap().id
    }

    #[test]
    fn a_number_stays_with_its_pipeline_and_is_never_given_again() {
        let path = scratch("ids");
        let mut store = Store::open(&path);
        assert_eq!(id(&store, PRESETS[0]), 1, "the presets come first");
        assert_eq!(store.to_run(), DEFAULT_RUN_GRAPHS);
        store.keep_graph("mine", json!({ "graph": 1 }));
        let mine = id(&store, "mine");
        store.keep_graph("mine", json!({ "graph": 2 }));
        store.rename("mine", "ours");
        store.keep_running(vec!["ours".into()]);
        assert_eq!(id(&store, "ours"), mine);

        let mut again = Store::open(&path);
        assert_eq!(again, store, "a restart keeps it all");
        assert_eq!(again.to_run(), ["ours"]);
        again.delete("ours");
        again.keep_graph("next", json!({}));
        assert!(
            id(&again, "next") > mine,
            "a deleted one's number is not reused"
        );
        let third = Store::open(&path);
        assert_eq!(id(&third, "next"), id(&again, "next"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_setting_out_of_its_range_is_refused_not_kept_over() {
        for bad in [
            json!({ "pyramid_level": 4 }),
            json!({ "top_k": 0 }),
            json!({ "top_k": 51 }),
            json!({ "confidence": 1.0 }),
            json!({ "confidence": "0.5" }),
            json!({ "tag_size_m": 0 }),
            json!({ "layout": "fields" }),
            json!({ "accelerator": "gpu" }),
            json!({ "tracked": "yes" }),
        ] {
            let why = Settings::check(&bad).unwrap_err();
            let key = bad.as_object().unwrap().keys().next().unwrap().clone();
            assert!(why.contains(&format!("`{key}`")), "{bad}: {why}");
        }
        for good in [
            json!({}),
            Value::Null,
            json!({ "pyramid_level": 3, "top_k": 50, "confidence": 0.25, "tag_size_m": 0.1651 }),
            json!({ "layout": "none", "accelerator": " npu ", "tracked": false, "swap_eyes": true }),
            json!({ "family": " ", "layout": "", "confidence": null }),
        ] {
            assert_eq!(Settings::check(&good), Ok(()), "{good}");
        }
    }

    #[test]
    fn a_preset_is_always_listed() {
        let path = scratch("presets");
        let mut store = Store::open(&path);
        let first = id(&store, DEFAULT_GRAPH_NAME);
        let settings = store.settings(
            DEFAULT_GRAPH_NAME,
            &json!({ "tag_size_m": 0.2, "family": " " }),
        );
        assert_eq!(settings.tag_size_m, 0.2);
        assert_eq!(settings.family, "apriltag_36h11", "an empty one stays");
        store.keep_settings(DEFAULT_GRAPH_NAME, &settings);
        store.rename(DEFAULT_GRAPH_NAME, "amp side");
        assert_eq!(id(&store, "amp side"), first);
        assert_eq!(store.get("amp side").unwrap().settings.tag_size_m, 0.2);
        assert_ne!(id(&store, DEFAULT_GRAPH_NAME), first);
        assert_eq!(
            store.get(DEFAULT_GRAPH_NAME).unwrap().settings,
            Settings::default()
        );
        // One deployed over by a user's graph is the preset again once that is deleted.
        store.keep_graph(DEFAULT_GRAPH_NAME, json!({}));
        assert!(store.get(DEFAULT_GRAPH_NAME).unwrap().preset.is_none());
        store.delete(DEFAULT_GRAPH_NAME);
        assert!(store.get(DEFAULT_GRAPH_NAME).unwrap().graph.is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_file_that_is_no_list_is_set_aside() {
        let path = scratch("bad");
        std::fs::write(&path, b"{ half").unwrap();
        let store = Store::open(&path);
        assert_eq!(store.names().count(), PRESETS.len());
        assert!(path.with_extension("json.bad").exists());
        assert!(path.exists(), "and a good one is in its place");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
