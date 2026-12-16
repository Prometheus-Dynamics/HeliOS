//! The board's own calls, made on a thread and a connection of their own: one may take a while, and no result waits
//! for it.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use orion::actions::{ActionCall, Outcome, Target};
use orion::{Address, Options, Orion, Patience};
use serde_json::{Value, json};

use crate::keys::{mount_from, mount_six};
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
    /// Table `.0`'s camera's network name (`camera.publisher.alias`).
    Alias(usize),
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

/// A mount as `camera.mount.set` takes it: kept on the board, as Atlas's calibration keeps one, so it lasts a restart
/// and the later of the two is the one that counts.
pub fn mount_args(camera: &str, mount: &Pose) -> Value {
    let [x, y, z] = mount.t;
    let [qw, qx, qy, qz] = mount.quat();
    json!({
        "camera": camera,
        "keep": true,
        "transform": {
            "translation": {"x": x, "y": y, "z": z},
            "rotation": {"w": qw, "x": qx, "y": qy, "z": qz},
        },
    })
}

/// The mount robot code asked for, as `asked` (`camerapose_robotspace_set`), when the board keeps another; `None` when
/// it already keeps that one, so that robot code saying it again at every start writes nothing.
pub fn to_keep(asked: [f64; 6], kept: Option<&Pose>) -> Option<Pose> {
    let same = kept.is_some_and(|kept| {
        let kept = mount_six(kept);
        asked.iter().zip(kept).all(|(a, k)| (a - k).abs() <= 1e-6)
    });
    (!same).then(|| mount_from(asked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::math::near;

    #[test]
    fn a_mount_set_is_the_mount_read_back() {
        let six = [0.3, -0.2, 0.5, 2.0, 20.0, -90.0];
        let args = mount_args("cam0", &mount_from(six));
        assert_eq!(
            args["keep"], true,
            "robot code's mount lasts a restart, as Atlas's does"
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

    #[test]
    fn a_mount_the_board_keeps_already_is_not_written_again() {
        let six = [0.3, -0.2, 0.5, 2.0, 20.0, -90.0];
        let kept =
            mount_of(&json!({"transform": mount_args("cam0", &mount_from(six))["transform"]}))
                .unwrap();
        assert!(to_keep(six, Some(&kept)).is_none());
        let moved = [0.3, -0.2, 0.5, 2.0, 21.0, -90.0];
        assert!(near(
            &mount_six(&to_keep(moved, Some(&kept)).unwrap()),
            &moved,
            1e-9
        ));
        assert!(
            to_keep(six, None).is_some(),
            "a board with none kept is given one"
        );
    }
}
