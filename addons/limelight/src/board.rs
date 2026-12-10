//! The board's own calls, made on a thread and a connection of their own: one may take a while, and no result waits
//! for it.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use orion::actions::{ActionCall, Outcome, Target};
use orion::{Address, Options, Orion, Patience};
use serde_json::{Value, json};

use crate::math::Pose;

/// A call to make, and what it is for.
pub struct Ask {
    pub call: &'static str,
    pub args: Value,
    pub why: Why,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Why {
    /// Table `.0` switches to slot `.1`.
    Switch(usize, usize),
    /// Where table `.0`'s camera sits.
    Mount(usize),
    /// Table `.0`'s lens.
    Lens(usize),
    /// The NetworkTables names.
    Names,
    /// Anything else: a failure is said.
    Do,
}

pub struct Answer {
    pub why: Why,
    pub result: Result<Value, String>,
}

/// Starts the thread; it ends when the sender does.
pub fn start(address: Address, resource: String) -> (Sender<Ask>, Receiver<Answer>) {
    let (ask, asked) = channel::<Ask>();
    let (answer, answers) = channel();
    thread::spawn(move || {
        let mut orion = None;
        for Ask { call, args, why } in asked {
            let result = make(&mut orion, &address, &resource, call, &args);
            if answer.send(Answer { why, result }).is_err() {
                return;
            }
        }
    });
    (ask, answers)
}

fn make(
    orion: &mut Option<Orion>,
    address: &Address,
    resource: &str,
    call: &str,
    args: &Value,
) -> Result<Value, String> {
    let session = match orion {
        Some(session) => session,
        None => orion.insert(connect(address, "limelight-calls")?),
    };
    let target = resource
        .parse()
        .map_err(|why| format!("{resource}: {why}"))?;
    let run = session.run(&ActionCall {
        name: call,
        target: Target::Resource(target),
        args: args.to_string().as_bytes(),
        deadline_ms: 10_000,
        detached: false,
    });
    let done = match run.map_err(|why| why.to_string()).and_then(|mut run| {
        run.finish(Duration::from_secs(10))
            .map_err(|why| why.to_string())
    }) {
        Ok(done) => done,
        Err(why) => {
            // The connection broke, or the board says nothing: the next call starts afresh.
            *orion = None;
            return Err(format!("{call}: {why}"));
        }
    };
    if done.outcome != Outcome::Succeeded {
        return Err(format!("{call}: {:?}: {}", done.outcome, done.detail));
    }
    Ok(serde_json::from_slice(&done.output).unwrap_or(Value::Null))
}

pub fn connect(address: &Address, name: &str) -> Result<Orion, String> {
    let options = Options {
        patience: Patience::Within(Duration::from_secs(5)),
        ..Options::default()
    };
    Orion::connect_with(address, name, options).map_err(|why| format!("{address}: {why}"))
}

/// The mount `camera.mount.get` gives: the one set for now, over the kept one.
pub fn mount_of(answer: &Value) -> Option<Pose> {
    let mount = [&answer["for_now"], &answer["transform"]]
        .into_iter()
        .find(|v| v.is_object())?;
    let number = |of: &str, k: &str| mount[of][k].as_f64();
    let t = [
        number("translation", "x")?,
        number("translation", "y")?,
        number("translation", "z")?,
    ];
    let q = ["w", "x", "y", "z"].map(|k| number("rotation", k));
    Pose::from_quat(t, [q[0]?, q[1]?, q[2]?, q[3]?])
}

/// A mount as `camera.mount.set` takes it.
pub fn mount_args(camera: &str, mount: &Pose) -> Value {
    let [x, y, z] = mount.t;
    let [qw, qx, qy, qz] = mount.quat();
    json!({
        "camera": camera,
        "keep": false,
        "transform": {
            "translation": {"x": x, "y": y, "z": z},
            "rotation": {"w": qw, "x": qx, "y": qy, "z": qz},
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::{mount_from, mount_six};
    use crate::math::near;

    #[test]
    fn a_mount_set_is_the_mount_read_back() {
        let six = [0.3, -0.2, 0.5, 2.0, 20.0, -90.0];
        let args = mount_args("cam0", &mount_from(six));
        assert_eq!(
            args["keep"], false,
            "robot code's mount never writes over the stored one"
        );
        let kept = mount_args("cam0", &mount_from([0.0; 6]));
        let answer = json!({"for_now": args["transform"], "transform": kept["transform"]});
        assert!(near(&mount_six(&mount_of(&answer).unwrap()), &six, 1e-9));
        let answer = json!({"for_now": null, "transform": kept["transform"]});
        assert!(near(
            &mount_six(&mount_of(&answer).unwrap()),
            &[0.0; 6],
            1e-9
        ));
        assert!(mount_of(&json!({"transform": null})).is_none());
    }
}
