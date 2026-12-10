//! Add-ons (docs/addons.md): helios-api serves the `addon.*` calls and asks helios-addond, the root helper, over
//! its socket, one JSON line each way. Nothing here names an add-on.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

/// The helper's socket.
pub fn socket() -> PathBuf {
    std::env::var_os("HELIOS_ADDOND_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/run/helios-addond/sock"))
}

/// Calls that change what is installed or running: the `addons` topic is published after each.
pub fn changes(name: &str) -> bool {
    matches!(
        name,
        "addon.install"
            | "addon.enable"
            | "addon.disable"
            | "addon.remove"
            | "addon.rollback"
            | "addon.settings.set"
            | "addon.claims.set"
            | "addon.cameras.set"
            | "addon.nt4.set"
    )
}

/// One call to the helper at `sock`: its `ok`, or its refusal as said.
pub fn call(sock: &std::path::Path, name: &str, args: &Value) -> Result<Value, String> {
    let mut conn = UnixStream::connect(sock)
        .map_err(|e| format!("add-ons are not available on this board (helios-addond: {e})"))?;
    // An install unpacks and checks a whole package; everything else answers at once.
    let wait = if name == "addon.install" { 120 } else { 20 };
    conn.set_read_timeout(Some(Duration::from_secs(wait)))
        .and_then(|()| conn.set_write_timeout(Some(Duration::from_secs(10))))
        .map_err(|e| format!("helios-addond: {e}"))?;
    let line = json!({ "call": name, "args": args }).to_string();
    conn.write_all(line.as_bytes())
        .and_then(|()| conn.write_all(b"\n"))
        .map_err(|e| format!("helios-addond: {e}"))?;
    let mut answer = String::new();
    BufReader::new(conn)
        .read_line(&mut answer)
        .map_err(|e| format!("helios-addond did not answer {name}: {e}"))?;
    let answer: Value = serde_json::from_str(&answer)
        .map_err(|e| format!("helios-addond answered {name} with something unreadable: {e}"))?;
    match (answer.get("ok"), answer.get("error")) {
        (Some(ok), _) => Ok(ok.clone()),
        (None, Some(Value::String(e))) => Err(e.clone()),
        _ => Err(format!(
            "helios-addond answered {name} with neither ok nor error"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn a_call_goes_out_as_one_line_and_its_answer_comes_back() {
        let dir = std::env::temp_dir().join(format!("helios-addons-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let helper = std::thread::spawn(move || {
            for _ in 0..2 {
                let (conn, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(conn.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let answer = if req["args"]["name"] == "a" {
                    json!({ "ok": { "asked": req["call"] } })
                } else {
                    json!({ "error": "no add-on named b" })
                };
                writeln!(&conn, "{answer}").unwrap();
            }
        });
        assert_eq!(
            call(&sock, "addon.enable", &json!({ "name": "a" })).unwrap(),
            json!({ "asked": "addon.enable" })
        );
        assert_eq!(
            call(&sock, "addon.enable", &json!({ "name": "b" })).unwrap_err(),
            "no add-on named b"
        );
        helper.join().unwrap();
        let gone = call(&dir.join("none"), "addon.list", &json!({})).unwrap_err();
        assert!(gone.starts_with("add-ons are not available"), "{gone}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
