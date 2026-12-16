//! Holds cameras for add-ons. Styx lets root claim a camera for one account: until the claim ends, only that account
//! may change the camera's mode and controls (everyone still reads its frames). A claim lasts as long as the
//! connection that made it, so the helper keeps one connection open while an add-on is to hold a camera.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// Who is to hold a camera: the account's uid, and the add-on's name, which Styx shows as the holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub uid: u32,
    pub name: String,
}

/// The cameras to hold, by Styx's id.
pub type Held = BTreeMap<String, Holder>;

const ANSWER: Duration = Duration::from_secs(2);

pub struct Keeper {
    control: PathBuf,
    conn: Option<BufReader<UnixStream>>,
    /// The cameras claimed on this connection.
    mine: BTreeSet<String>,
    /// What was last said of each camera, so a thing that stays wrong is said once.
    said: BTreeMap<String, String>,
}

impl Keeper {
    /// Styx's control socket is at `control`.
    pub fn new(control: impl Into<PathBuf>) -> Self {
        Self {
            control: control.into(),
            conn: None,
            mine: BTreeSet::new(),
            said: BTreeMap::new(),
        }
    }

    /// Makes Styx's claims those of `held`; what stands in the way is said, once, and tried again at the next call.
    pub fn step(&mut self, held: &Held) {
        if held.is_empty() && self.mine.is_empty() {
            return;
        }
        if let Err(why) = self.try_step(held) {
            self.conn = None;
            self.mine.clear();
            self.say("the cameras", &why);
        } else {
            self.said.remove("the cameras");
            if held.is_empty() {
                self.conn = None;
            }
        }
    }

    fn try_step(&mut self, held: &Held) -> Result<(), String> {
        let claimed = claims(&self.ask("list")?);
        for camera in std::mem::take(&mut self.mine) {
            let stays = held.get(&camera).map(|h| &h.name);
            match claimed.get(&camera) {
                Some(by) if Some(by) == stays => {
                    self.mine.insert(camera);
                }
                Some(_) => {
                    self.ask(&format!("unclaim {camera}"))?;
                    eprintln!("helios-addond: camera {camera}: no longer held");
                }
                None => {}
            }
        }
        for (camera, Holder { uid, name }) in held {
            if self.mine.contains(camera) {
                continue;
            }
            let answer = self.ask(&format!("claim {camera} {uid} {name}"))?;
            match answer.last().and_then(|l| l.strip_prefix("err ")) {
                Some(why) => self.say(camera, why),
                None => {
                    self.said.remove(camera);
                    self.mine.insert(camera.clone());
                    eprintln!("helios-addond: camera {camera}: held for {name}");
                }
            }
        }
        Ok(())
    }

    fn say(&mut self, of: &str, why: &str) {
        if self.said.get(of).map(String::as_str) != Some(why) {
            eprintln!("helios-addond: {of}: {why}");
            self.said.insert(of.to_owned(), why.to_owned());
        }
    }

    /// One request and its answer, whose last line starts `ok` or `err`.
    fn ask(&mut self, request: &str) -> Result<Vec<String>, String> {
        let at = self.control.display().to_string();
        let said = |e: std::io::Error| format!("{at}: {e}");
        if self.conn.is_none() {
            let conn = UnixStream::connect(&self.control).map_err(said)?;
            conn.set_read_timeout(Some(ANSWER)).map_err(said)?;
            conn.set_write_timeout(Some(ANSWER)).map_err(said)?;
            self.conn = Some(BufReader::new(conn));
        }
        let conn = self.conn.as_mut().expect("connected");
        writeln!(conn.get_mut(), "{request}").map_err(said)?;
        let mut answer = Vec::new();
        loop {
            let mut line = String::new();
            if conn.read_line(&mut line).map_err(said)? == 0 {
                return Err(format!("{at}: closed"));
            }
            let line = line.trim_end().to_owned();
            let last = matches!(line.split(' ').next(), Some("ok" | "err"));
            answer.push(line);
            if last {
                return Ok(answer);
            }
        }
    }
}

/// Who holds each camera, out of `list`'s lines.
fn claims(list: &[String]) -> BTreeMap<String, String> {
    list.iter()
        .filter_map(|line| {
            let mut words = line.strip_prefix("camera ")?.split(' ');
            let camera = words.next()?;
            let by = words.find_map(|w| w.strip_prefix("claimed_by="))?;
            (by != "-").then(|| (camera.to_owned(), by.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    /// Styx's control socket as a claim sees it: the claims, dropped when their connection ends.
    fn styx(listener: UnixListener, claims: Arc<Mutex<BTreeMap<String, String>>>, serve: usize) {
        for conn in listener.incoming().take(serve) {
            let conn = conn.unwrap();
            let mut out = conn.try_clone().unwrap();
            for line in BufReader::new(conn).lines() {
                let Ok(line) = line else { break };
                let mut claims = claims.lock().unwrap();
                let words: Vec<&str> = line.split(' ').collect();
                let answer = match words[..] {
                    ["list"] => ["cam0", "cam1"]
                        .iter()
                        .map(|c| {
                            let by = claims.get(*c).map_or("-", String::as_str);
                            format!("camera {c} state=streaming claimed_by={by}\n")
                        })
                        .chain(["ok\n".to_owned()])
                        .collect(),
                    ["claim", "cam9", ..] => "err no camera cam9\n".to_owned(),
                    ["claim", camera, uid, name] => {
                        assert_eq!(uid, "960");
                        claims.insert(camera.to_owned(), name.to_owned());
                        "ok\n".to_owned()
                    }
                    ["unclaim", camera] => {
                        claims.remove(camera);
                        "ok\n".to_owned()
                    }
                    _ => panic!("{line}"),
                };
                out.write_all(answer.as_bytes()).unwrap();
            }
            claims.lock().unwrap().clear();
        }
    }

    #[test]
    fn cameras_are_held_given_back_and_held_again_after_styx_restarts() {
        let dir = std::env::temp_dir().join(format!("addon-cameras-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let at = dir.join("control.sock");
        let claims = Arc::new(Mutex::new(BTreeMap::new()));
        let start = || {
            let listener = UnixListener::bind(&at).unwrap();
            let claims = Arc::clone(&claims);
            std::thread::spawn(move || styx(listener, claims, 1))
        };
        let of = |cameras: &[&str]| -> Held {
            let holder = Holder {
                uid: 960,
                name: "photonvision".into(),
            };
            cameras
                .iter()
                .map(|c| ((*c).to_owned(), holder.clone()))
                .collect()
        };
        let held = || claims.lock().unwrap().keys().cloned().collect::<Vec<_>>();

        let first = start();
        let mut keeper = Keeper::new(&at);
        keeper.step(&Held::new());
        assert!(keeper.conn.is_none(), "with none to hold it asks nothing");
        keeper.step(&of(&["cam0", "cam9"]));
        assert_eq!(held(), ["cam0"], "one that is not there holds up no other");
        keeper.step(&of(&["cam1"]));
        assert_eq!(held(), ["cam1"]);

        // Styx restarts: the claim is gone with the connection, and is made again.
        keeper
            .conn
            .as_ref()
            .unwrap()
            .get_ref()
            .shutdown(std::net::Shutdown::Both)
            .unwrap();
        first.join().unwrap();
        std::fs::remove_file(&at).unwrap();
        keeper.step(&of(&["cam1"]));
        assert!(held().is_empty());
        let second = start();
        keeper.step(&of(&["cam1"]));
        assert_eq!(held(), ["cam1"]);
        // A claim Styx dropped by itself (the camera went and came) is made again too.
        claims.lock().unwrap().clear();
        keeper.step(&of(&["cam1"]));
        assert_eq!(held(), ["cam1"]);
        keeper.step(&Held::new());
        second.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
