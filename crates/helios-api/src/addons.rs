//! Add-ons (docs/addons.md): helios-api serves the `addon.*` calls and asks helios-addond, the root helper, over
//! its socket, one JSON line each way. Nothing here names an add-on.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use orion::actions::{ActionCall, Outcome, Target};
use orion::{Address, Options, Orion, Patience};
use serde_json::{Value, json};

/// How long an add-on has to answer one of its own calls.
const RUN_WAIT: Duration = Duration::from_secs(10);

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
            | "addon.keys.add"
            | "addon.keys.remove"
    )
}

/// The calls an add-on may make while the board's security switch is on: what a vision add-on is for. Every other is
/// the board's, or another add-on's.
const ADD_ON_MAY: &[&str] = &[
    "addon.list",
    "board.hardware",
    "board.nt4.get",
    "board.pipeline.activate",
    "board.pipeline.catalog",
    "board.pipeline.detections",
    "board.pipeline.heatmap",
    "board.pipeline.list",
    "board.pipeline.mesh",
    "board.pipeline.stop",
    "board.pipeline.tags",
    "board.pipeline.tag_map",
    "calibration.get",
    "camera.mount.get",
    "camera.mount.set",
    "camera.publisher.alias",
    "imu.calibration.get",
    "led.release",
    "led.request",
    "led.states",
    "led.status",
];

/// The call that sets an add-on's robot keys: its own are its to set, and no other's.
const OWN_KEYS: &str = "addon.nt4.set";

/// Whether Orion lets an add-on ask for call `name` at all ([`refused`] says which of those it gets).
pub fn may_ask(name: &str) -> bool {
    ADD_ON_MAY.contains(&name) || name == OWN_KEYS
}

/// Why the board does not take call `name` from `caller` (as [`arguments`] has it) while its security switch is on.
/// `accounts`: the board's `/etc/passwd`; `addons`: where its add-ons are.
pub fn refused(
    name: &str,
    args: &Value,
    caller: &str,
    accounts: &str,
    addons: &Path,
) -> Option<String> {
    let keys = matches!(name, "addon.keys.add" | "addon.keys.remove");
    if keys && !caller.starts_with("operator:") && caller != "local:0" {
        return Some(
            "the board's security switch is on: the keys it trusts are an operator's to change"
                .into(),
        );
    }
    // An add-on is an app to Orion; `local` is what an Orion without `socket.app_groups` calls it.
    let uid = caller
        .strip_prefix("app:")
        .or_else(|| caller.strip_prefix("local:"))?;
    let account = accounts.lines().find_map(|line| {
        let mut of = line.split(':');
        let account = of.next().filter(|n| n.starts_with("helios-addon-"))?;
        (of.nth(1) == Some(uid)).then_some(account)
    })?;
    // Its own robot keys are its own to set.
    let own = || {
        args["name"]
            .as_str()
            .filter(|n| n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
            .and_then(|n| std::fs::read_to_string(addons.join(n).join("account")).ok())
            .is_some_and(|of| of == account)
    };
    let may = ADD_ON_MAY.contains(&name) || name == OWN_KEYS && own();
    (!may).then(|| {
        format!("{name} is not an add-on's to call while the board's security switch is on")
    })
}

/// One call to the helper at `sock`: its `ok`, or its refusal as said.
pub fn call(sock: &std::path::Path, name: &str, args: &Value) -> Result<Value, String> {
    let mut conn = UnixStream::connect(sock)
        .map_err(|e| format!("add-ons are not available on this board (helios-addond: {e})"))?;
    // An install unpacks and checks a whole package; everything else answers at once.
    let wait = if matches!(name, "addon.install" | "addon.stage_file") {
        120
    } else {
        20
    };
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

/// What `addon.call` sends to add-on `name`: its call's arguments as JSON, or why not. `described` is the add-on's
/// `addon.describe`; `caller` is Orion's name for who asks (`operator:<key>`, `local:<uid>`, `app:<uid>`, `peer:<node>`), empty
/// for an HTTP client, or none on an open board. The add-on sees this program as the caller, so who may make the
/// call is decided here.
pub fn arguments(
    described: &Value,
    name: &str,
    call: &str,
    given: &Value,
    caller: Option<&str>,
) -> Result<Vec<u8>, String> {
    let declared = described["calls"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["name"] == call)
        .ok_or_else(|| format!("{call} is not a call of add-on {name} on this board"))?;
    let policy = declared["policy"].as_str().unwrap_or_default();
    // A client on the network is let in as another node is.
    let kind = caller.map(|who| match who.split(':').next() {
        None | Some("") => "peer",
        Some(kind) => kind,
    });
    if let Some(kind) = kind
        && let Some(allowed) = described["policy"][policy].as_array()
        && !allowed.iter().any(|a| a == kind)
    {
        let allowed: Vec<&str> = allowed.iter().filter_map(Value::as_str).collect();
        return Err(format!(
            "add-on {name} lets only {} make its {policy} calls, {call} among them",
            allowed.join(" and ")
        ));
    }
    let empty = serde_json::Map::new();
    let given = match given {
        Value::Null => &empty,
        Value::Object(given) => given,
        _ => return Err(format!("{call}: `args` is an object of its arguments")),
    };
    let takes: Vec<&Value> = declared["args"].as_array().into_iter().flatten().collect();
    if let Some(extra) = given
        .keys()
        .find(|k| !takes.iter().any(|a| a["name"] == k.as_str()))
    {
        return Err(format!("{call} of add-on {name} takes no `{extra}`"));
    }
    let mut args = given.clone();
    for arg in takes {
        let key = arg["name"].as_str().unwrap_or_default();
        let nullable = arg["type"].as_str().is_some_and(|ty| ty.starts_with('?'));
        if args.get(key).is_some_and(|v| nullable || !v.is_null()) {
            continue;
        }
        match arg.get("default") {
            Some(default) => args.insert(key.to_owned(), default.clone()),
            None => return Err(format!("{call} of add-on {name} needs `{key}`")),
        };
    }
    match described["state"].as_str() {
        Some("running" | "starting") => Ok(Value::Object(args).to_string().into_bytes()),
        state => Err(format!(
            "add-on {name} is not running ({})",
            state.unwrap_or("unknown").replace('_', " ")
        )),
    }
}

/// Runs `call` of add-on `name` on the board's Orion: its JSON, or null for none.
pub fn run(address: &Address, name: &str, call: &str, args: &[u8]) -> Result<Value, String> {
    let resource = format!("addon-{name}");
    let target = resource
        .parse()
        .map_err(|_| format!("{resource} is not a resource name"))?;
    let options = Options {
        patience: Patience::Within(Duration::from_secs(3)),
        ..Options::default()
    };
    let orion = Orion::connect_with(address, "helios-api-addon", options)
        .map_err(|e| format!("connect ({address}): {e}"))?;
    let done = orion
        .run(&ActionCall {
            name: &format!("{resource}.{call}"),
            target: Target::Resource(target),
            args,
            deadline_ms: RUN_WAIT.as_millis() as u64,
            detached: false,
        })
        .map_err(|e| e.to_string())
        .and_then(|mut run| run.finish(RUN_WAIT).map_err(|e| e.to_string()))
        .map_err(|e| format!("add-on {name}: {call}: {e}"))?;
    let detail = done.detail.trim();
    match done.outcome {
        Outcome::Succeeded if done.output.is_empty() => Ok(Value::Null),
        Outcome::Succeeded => serde_json::from_slice(&done.output)
            .map_err(|e| format!("add-on {name} answered {call} with something unreadable: {e}")),
        outcome if detail.is_empty() => Err(format!("add-on {name}: {call}: {outcome:?}")),
        _ => Err(detail.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the switch on, from inside an add-on's account: its work goes on, the board's is refused.
    #[test]
    fn an_addon_does_not_run_a_secured_board() {
        let dir = std::env::temp_dir().join(format!("helios-api-refused-{}", std::process::id()));
        for (name, account) in [("mine", "helios-addon-1"), ("theirs", "helios-addon-2")] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("account"), account).unwrap();
        }
        let accounts = "root:x:0:0:::\nhelios:x:930:930:::\nhelios-addon-1:x:960:959:::\n";
        let ask = |call: &str, name: &str, caller: &str| {
            refused(call, &json!({"name": name}), caller, accounts, &dir).is_none()
        };
        for call in [
            "board.software.restart",
            "settings.set",
            "addon.remove",
            "addon.install",
            "addon.keys.add",
            "board.slots.default",
            "board.files.write",
            "board.nt4.set",
        ] {
            for addon in ["app:960", "local:960"] {
                assert!(!ask(call, "theirs", addon), "{call} was let through");
            }
            assert!(!may_ask(call), "{call}");
            assert!(ask(call, "theirs", "operator:ab12"), "{call}");
            assert!(ask(call, "theirs", "local:0"), "{call}");
        }
        for call in ["board.pipeline.activate", "camera.mount.set", "led.request"] {
            for addon in ["app:960", "local:960"] {
                assert!(ask(call, "x", addon), "{call} was refused");
            }
            assert!(may_ask(call), "{call}");
        }
        assert!(ask("addon.nt4.set", "mine", "app:960"));
        assert!(!ask("addon.nt4.set", "theirs", "app:960"));
        assert!(!ask("addon.nt4.set", "../theirs", "app:960"));
        // The board's other programs are its own, but the keys are an operator's.
        assert!(ask("addon.remove", "theirs", "local:930"));
        assert!(!ask("addon.keys.add", "x", "local:930"));
        // Every call named is one there is.
        for call in ADD_ON_MAY {
            assert!(crate::api::CALLS.iter().any(|c| c.name == *call), "{call}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What an add-on is sent: its own calls, its own arguments, from who it lets.
    #[test]
    fn an_addon_is_sent_only_what_its_page_declares() {
        let mut board = json!({
            "state": "running",
            "policy": { "read": null, "write": ["local", "operator"], "destructive": null },
            "calls": [
                { "name": "slots.get", "args": [{ "name": "camera", "type": "string" },
                    { "name": "full", "type": "bool", "default": false }], "ok": "json", "policy": "read" },
                { "name": "slot.set", "args": [{ "name": "pipeline", "type": "?string" }], "ok": "null", "policy": "write" },
            ],
        });
        let ask = |board: &Value, call: &str, args: Value, caller: &str| {
            arguments(board, "x", call, &args, Some(caller))
                .map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap())
        };
        assert_eq!(
            ask(&board, "slots.get", json!({ "camera": "cam0" }), ""),
            Ok(json!({ "camera": "cam0", "full": false }))
        );
        for (call, args, why) in [
            (
                "slots.put",
                json!({}),
                "slots.put is not a call of add-on x on this board",
            ),
            (
                "slots.get",
                json!(null),
                "slots.get of add-on x needs `camera`",
            ),
            (
                "slots.get",
                json!({ "camera": null }),
                "slots.get of add-on x needs `camera`",
            ),
            (
                "slots.get",
                json!({ "camera": "a", "b": 1 }),
                "slots.get of add-on x takes no `b`",
            ),
            (
                "slots.get",
                json!(["cam0"]),
                "slots.get: `args` is an object of its arguments",
            ),
        ] {
            assert_eq!(ask(&board, call, args, ""), Err(why.to_owned()));
        }
        // Its write calls are for programs on the board and operators: not for who comes over the network.
        let none = json!({ "pipeline": null });
        for who in ["local:1000", "operator:ab"] {
            assert_eq!(ask(&board, "slot.set", none.clone(), who), Ok(none.clone()));
        }
        for who in ["", "peer:cam2", "anonymous"] {
            let refused = ask(&board, "slot.set", none.clone(), who).unwrap_err();
            assert!(refused.contains("local and operator"), "{who}: {refused}");
        }
        // An open board holds no one.
        assert!(arguments(&board, "x", "slot.set", &none, None).is_ok());
        board["state"] = json!("starting_late");
        assert_eq!(
            ask(&board, "slots.get", json!({ "camera": "cam0" }), ""),
            Err("add-on x is not running (starting late)".to_owned())
        );
    }

    /// A call runs on the add-on's own resource, and its answer or its refusal comes back.
    #[test]
    fn an_addon_s_call_runs_on_its_resource() {
        let board = orion_test_board::TestBoard::start("helios-api-addon-call");
        let addon = board.connect("addon").unwrap();
        let mut offer = addon.provider().resource("addon-x", "addon").unwrap();
        let policy = Policy::new(Admits::LOCAL);
        for call in ["echo", "quiet", "wrong"] {
            offer.action(call, "", policy).unwrap();
        }
        let mut resource = offer.publish(ResourceState::Ready).unwrap();
        let address = board.address();
        let asked = std::thread::spawn(move || {
            let ask = |call: &str| run(&address, "x", call, br#"{"a":1}"#);
            (ask("echo"), ask("quiet"), ask("wrong"), ask("none"))
        });
        while !asked.is_finished() {
            let requests = resource.requests().unwrap();
            if let Some(Request::Run {
                call, name, args, ..
            }) = requests.wait(Duration::from_millis(20)).unwrap()
            {
                let (outcome, said, out) = match name.as_str() {
                    "addon-x.echo" => (Outcome::Succeeded, "", args),
                    "addon-x.quiet" => (Outcome::Succeeded, "", Vec::new()),
                    _ => (Outcome::Failed, "no such slot", Vec::new()),
                };
                requests.finish(call, outcome, &out, said).unwrap();
            }
        }
        let (echo, quiet, wrong, none) = asked.join().unwrap();
        assert_eq!(echo, Ok(json!({ "a": 1 })));
        assert_eq!(quiet, Ok(Value::Null));
        assert_eq!(wrong, Err("no such slot".to_owned()));
        assert!(none.unwrap_err().starts_with("add-on x: none: "));
    }
    use orion::actions::{Admits, Policy, Request};
    use orion::provider::ResourceState;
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
