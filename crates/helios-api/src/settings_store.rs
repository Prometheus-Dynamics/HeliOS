//! The UI settings `settings.set` changes, kept across a restart in one JSON file on the data partition
//! (`/data/helios/settings.json`; `HELIOS_SETTINGS` names another). The file holds only what a user chose; the
//! defaults are the program's, so a changed default reaches every board whose user never picked that setting. Read
//! at start over the defaults; written whole on every change, atomically: a temporary file beside it, synced,
//! renamed over it, and the directory synced, so a power cut leaves the old file or the new one, never a part of
//! either.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// Where the settings are kept unless `HELIOS_SETTINGS` says otherwise.
pub const DEFAULT_PATH: &str = "/data/helios/settings.json";

/// The settings file's path.
pub fn path() -> PathBuf {
    std::env::var_os("HELIOS_SETTINGS")
        .filter(|p| !p.is_empty())
        .map_or_else(|| PathBuf::from(DEFAULT_PATH), PathBuf::from)
}

/// The program's defaults and what a user chose over them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    defaults: Map<String, Value>,
    chosen: Map<String, Value>,
}

impl Settings {
    pub fn new(defaults: Map<String, Value>) -> Self {
        Self {
            defaults,
            chosen: Map::new(),
        }
    }

    /// The settings the UI sees: the defaults with the user's choices over them, key by key.
    pub fn merged(&self) -> Value {
        let mut all = self.defaults.clone();
        all.extend(self.chosen.clone());
        Value::Object(all)
    }

    /// Drops a stored choice of a setting the program no longer has (`brightness`, which an earlier image kept).
    pub fn forget(&mut self, key: &str) -> bool {
        self.chosen.remove(key).is_some()
    }

    /// Takes the user's choices; a `null` value drops the choice, so that setting is the default again.
    pub fn choose(&mut self, changes: &Map<String, Value>) {
        for (key, value) in changes {
            if value.is_null() {
                self.chosen.remove(key);
            } else {
                self.chosen.insert(key.clone(), value.clone());
            }
        }
    }
}

/// The defaults with the stored choices. A file that is missing gives the defaults; one that cannot be read or is
/// not a JSON object gives the defaults and says why.
pub fn load(path: &Path, defaults: Map<String, Value>) -> (Settings, Option<String>) {
    let mut settings = Settings::new(defaults);
    let said = match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(stored)) => {
                settings.choose(&stored);
                None
            }
            Ok(_) => Some(format!(
                "{}: not a JSON object; the defaults apply",
                path.display()
            )),
            Err(e) => Some(format!("{}: {e}; the defaults apply", path.display())),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some(format!("{}: {e}; the defaults apply", path.display())),
    };
    (settings, said)
}

/// Writes the user's choices whole, atomically (see the module docs). The directory must exist.
pub fn store(path: &Path, settings: &Settings) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(&settings.chosen).map_err(io::Error::other)?;
    write_whole(path, &bytes)
}

/// Writes `bytes` and a last line end to `path`, atomically (see the module docs). The directory must exist.
pub(crate) fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the settings path names no file",
        )
    })?;
    let mut tmp_name = name.to_os_string();
    tmp_name.push(".tmp");
    let tmp = dir.join(tmp_name);
    let written = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        File::open(dir)?.sync_all()
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn defaults() -> Map<String, Value> {
        let Value::Object(map) = json!({ "theme": "system", "keep_last": 3 }) else {
            unreachable!()
        };
        map
    }

    fn object(value: Value) -> Map<String, Value> {
        let Value::Object(map) = value else {
            unreachable!()
        };
        map
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("helios-settings-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn a_stored_choice_is_read_back_over_the_defaults() {
        let dir = scratch("roundtrip");
        let path = dir.join("settings.json");
        let (mut settings, said) = load(&path, defaults());
        assert_eq!(
            settings.merged(),
            json!({ "theme": "system", "keep_last": 3 })
        );
        assert!(said.is_none(), "a missing file is not a fault");

        settings.choose(&object(json!({ "theme": "light", "new": true })));
        store(&path, &settings).expect("stored");
        assert!(
            !dir.join("settings.json.tmp").exists(),
            "no temporary file is left"
        );
        let (back, said) = load(&path, defaults());
        assert_eq!(
            back.merged(),
            json!({ "theme": "light", "keep_last": 3, "new": true })
        );
        assert!(said.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_choices_are_stored_so_a_new_default_reaches_the_rest() {
        let dir = scratch("choices");
        let path = dir.join("settings.json");
        let (mut settings, _) = load(&path, defaults());
        settings.choose(&object(json!({ "keep_last": 5 })));
        store(&path, &settings).expect("stored");
        let on_disk: Value = serde_json::from_slice(&fs::read(&path).expect("read")).expect("json");
        assert_eq!(
            on_disk,
            json!({ "keep_last": 5 }),
            "the defaults are not written"
        );

        let Value::Object(newer) = json!({ "theme": "dark", "keep_last": 3 }) else {
            unreachable!()
        };
        let (back, _) = load(&path, newer);
        assert_eq!(back.merged(), json!({ "theme": "dark", "keep_last": 5 }));

        let mut back = back;
        back.choose(&object(json!({ "keep_last": null })));
        assert_eq!(
            back.merged(),
            json!({ "theme": "dark", "keep_last": 3 }),
            "a null drops the choice"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_setting_the_program_dropped_is_forgotten_and_not_written_again() {
        let dir = scratch("forget");
        let path = dir.join("settings.json");
        fs::write(&path, br#"{ "brightness": 40, "keep_last": 5 }"#).expect("write");
        let (mut back, _) = load(&path, defaults());
        assert!(back.forget("brightness"));
        assert!(!back.forget("brightness"));
        assert_eq!(back.merged(), json!({ "theme": "system", "keep_last": 5 }));
        store(&path, &back).expect("stored");
        let on_disk: Value = serde_json::from_slice(&fs::read(&path).expect("read")).expect("json");
        assert_eq!(on_disk, json!({ "keep_last": 5 }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_file_gives_the_defaults_and_says_so() {
        let dir = scratch("broken");
        let path = dir.join("settings.json");
        fs::write(&path, b"{ not json").expect("write");
        let (back, said) = load(&path, defaults());
        assert_eq!(back.merged(), json!({ "theme": "system", "keep_last": 3 }));
        assert!(said.is_some_and(|s| s.contains("defaults apply")));
        fs::write(&path, b"[1, 2]").expect("write");
        assert!(load(&path, defaults()).1.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_into_a_missing_directory_fails() {
        let dir = scratch("nodir");
        assert!(store(&dir.join("absent/settings.json"), &Settings::default()).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
