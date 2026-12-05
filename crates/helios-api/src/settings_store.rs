//! The UI settings `settings.set` changes, kept across a restart in one JSON file on the data partition
//! (`/data/helios/settings.json`; `HELIOS_SETTINGS` names another). Read at start over the defaults; written whole
//! on every change, atomically: a temporary file beside it, synced, renamed over it, and the directory synced, so a
//! power cut leaves the old file or the new one, never a part of either.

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

/// The defaults with the stored settings merged over them, key by key. A file that is missing gives the
/// defaults; one that cannot be read or is not a JSON object gives the defaults and says why.
pub fn load(path: &Path, defaults: Map<String, Value>) -> (Value, Option<String>) {
    let mut settings = defaults;
    let said = match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(stored)) => {
                settings.extend(stored);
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
    (Value::Object(settings), said)
}

/// Writes the settings whole, atomically (see the module docs). The directory must exist.
pub fn store(path: &Path, settings: &Value) -> io::Result<()> {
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
    let bytes = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
    let written = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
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
        let Value::Object(map) = json!({ "theme": "dark", "keep_last": 3 }) else {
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
    fn a_stored_setting_is_read_back_over_the_defaults() {
        let dir = scratch("roundtrip");
        let path = dir.join("settings.json");
        let (missing, said) = load(&path, defaults());
        assert_eq!(missing, json!({ "theme": "dark", "keep_last": 3 }));
        assert!(said.is_none(), "a missing file is not a fault");

        store(
            &path,
            &json!({ "theme": "light", "keep_last": 3, "new": true }),
        )
        .expect("stored");
        assert!(
            !dir.join("settings.json.tmp").exists(),
            "no temporary file is left"
        );
        let (back, said) = load(&path, defaults());
        assert_eq!(
            back,
            json!({ "theme": "light", "keep_last": 3, "new": true })
        );
        assert!(said.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_file_gives_the_defaults_and_says_so() {
        let dir = scratch("broken");
        let path = dir.join("settings.json");
        fs::write(&path, b"{ not json").expect("write");
        let (back, said) = load(&path, defaults());
        assert_eq!(back, json!({ "theme": "dark", "keep_last": 3 }));
        assert!(said.is_some_and(|s| s.contains("defaults apply")));
        fs::write(&path, b"[1, 2]").expect("write");
        assert!(load(&path, defaults()).1.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_into_a_missing_directory_fails() {
        let dir = scratch("nodir");
        assert!(store(&dir.join("absent/settings.json"), &json!({})).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
