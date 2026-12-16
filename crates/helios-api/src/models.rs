//! On-board AI model file storage (`/data/models`) for `helios-api`.
//!
//! Allows Atlas Desktop / Web Mode to list, upload (binary `.tflite`, `.onnx`, label files,
//! metadata JSON up to 64 MiB), and delete vision models that `daedalusd` / `eidos-ml` loads
//! read-only from disk.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};

pub const DEFAULT_MODELS_DIR: &str = "/data/models";
pub const MAX_MODEL_BYTES: usize = 64 * 1024 * 1024;

pub fn models_dir() -> PathBuf {
    env::var_os("HELIOS_MODELS_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_MODELS_DIR))
}

/// Validates a flat model filename (no directories, no traversal, safe ASCII + allowed extension).
pub fn validate_model_name(name: &str) -> Result<(&str, &'static str), String> {
    if name.is_empty() || name.len() > 160 {
        return Err("model filename must be 1..=160 characters".into());
    }
    if name.starts_with('.') || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("model filename must not contain path separators or leading dots".into());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("model filename may only contain ASCII letters, digits, '.', '_', '-'".into());
    }
    let lower = name.to_ascii_lowercase();
    let kind = if lower.ends_with(".tflite") {
        "tflite"
    } else if lower.ends_with(".onnx") {
        "onnx"
    } else if lower.ends_with(".txt") || lower.ends_with(".labels") {
        "labels"
    } else if lower.ends_with(".json") {
        "metadata"
    } else {
        return Err(
            "unsupported model file extension (allowed: .tflite, .onnx, .txt, .labels, .json)"
                .into(),
        );
    };
    Ok((name, kind))
}

pub fn list_models(dir: &Path) -> Value {
    let mut entries = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for item in rd.flatten() {
            let path = item.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok((_, kind)) = validate_model_name(name) else {
                continue;
            };
            let Ok(meta) = item.metadata() else {
                continue;
            };
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as u64);
            entries.push(json!({
                "name": name,
                "path": path.to_string_lossy(),
                "size_bytes": meta.len(),
                "kind": kind,
                "modified_ms": modified_ms,
            }));
        }
    }
    entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    json!({
        "ok": true,
        "dir": dir.to_string_lossy(),
        "models": entries,
    })
}

pub fn save_model(dir: &Path, name: &str, bytes: &[u8]) -> Result<Value, (u16, String)> {
    let (clean, kind) = validate_model_name(name).map_err(|e| (400u16, e))?;
    if bytes.is_empty() {
        return Err((400, "model file body must not be empty".into()));
    }
    if bytes.len() > MAX_MODEL_BYTES {
        return Err((
            413,
            format!("model exceeds maximum size of {MAX_MODEL_BYTES} bytes"),
        ));
    }
    fs::create_dir_all(dir)
        .map_err(|e| (500, format!("failed to prepare models directory: {e}")))?;
    let target = dir.join(clean);
    let tmp = dir.join(format!(".{clean}.tmp.{}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
        }
        fs::rename(&tmp, &target)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err((500, format!("failed to store model `{clean}`: {e}")));
    }
    Ok(json!({
        "ok": true,
        "name": clean,
        "path": target.to_string_lossy(),
        "size_bytes": bytes.len(),
        "kind": kind,
    }))
}

pub fn delete_model(dir: &Path, name: &str) -> Result<Value, (u16, String)> {
    let (clean, _) = validate_model_name(name).map_err(|e| (400u16, e))?;
    let target = dir.join(clean);
    match fs::remove_file(&target) {
        Ok(()) => Ok(json!({ "ok": true, "deleted": clean })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err((404, format!("model `{clean}` not found")))
        }
        Err(e) => Err((500, format!("failed to delete model `{clean}`: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_model_names_and_rejects_traversal_and_bad_extensions() {
        assert_eq!(
            validate_model_name("yolov8n_edgetpu.tflite").unwrap(),
            ("yolov8n_edgetpu.tflite", "tflite")
        );
        assert_eq!(
            validate_model_name("coral-algae.onnx").unwrap(),
            ("coral-algae.onnx", "onnx")
        );
        assert_eq!(
            validate_model_name("labels.txt").unwrap(),
            ("labels.txt", "labels")
        );
        assert!(validate_model_name("../evil.tflite").is_err());
        assert!(validate_model_name(".hidden.tflite").is_err());
        assert!(validate_model_name("sub/model.tflite").is_err());
        assert!(validate_model_name("script.sh").is_err());
        assert!(validate_model_name("").is_err());
    }

    #[test]
    fn save_list_and_delete_models_roundtrip_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "helios-models-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);

        let saved = save_model(&dir, "yolov8n.tflite", b"TFL3fake-model-bytes").expect("save");
        assert_eq!(saved["ok"], true);
        assert_eq!(saved["kind"], "tflite");
        assert_eq!(saved["size_bytes"], 20);

        save_model(&dir, "yolov8n.txt", b"algae\ncoral\n").expect("save labels");

        let listed = list_models(&dir);
        let arr = listed["models"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["name"], "yolov8n.tflite");
        assert_eq!(arr[1]["name"], "yolov8n.txt");

        let del = delete_model(&dir, "yolov8n.tflite").expect("delete");
        assert_eq!(del["deleted"], "yolov8n.tflite");
        assert_eq!(list_models(&dir)["models"].as_array().unwrap().len(), 1);
        assert_eq!(delete_model(&dir, "yolov8n.tflite").unwrap_err().0, 404);

        let _ = fs::remove_dir_all(&dir);
    }
}
