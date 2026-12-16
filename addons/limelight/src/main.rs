//! Robot code written for Limelight's library, answered with this board's own results: the same NetworkTables keys,
//! pipeline numbers and controls. It reads HeliOS's results from the board's Orion, says them again as the library's
//! keys, and turns what robot code asks for into the board's own calls.

mod board;
mod deviations;
mod imu;
mod inputs;
mod keys;
mod math;
mod session;
mod slots;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

/// What HeliOS tells the add-on (`config.toml`): the table each camera has, and the settings.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Config {
    claims: BTreeMap<String, toml::Value>,
    settings: BTreeMap<String, toml::Value>,
    board: Board,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Board {
    cameras: Vec<String>,
}

impl Config {
    fn read(path: &Path) -> Result<Config, String> {
        let text =
            std::fs::read_to_string(path).map_err(|why| format!("{}: {why}", path.display()))?;
        toml::from_str(&text).map_err(|why| format!("{}: {why}", path.display()))
    }

    /// Every camera and the table robot code reads it under; the first has the library's own default when it is ours.
    pub fn tables(&self) -> Vec<(String, String)> {
        self.per_camera("default-table", "table")
    }

    /// Every camera and the network name (`<name>.local`) the board answers for it, as a Limelight's would be; the
    /// first has a Limelight's own when it is ours.
    pub fn hosts(&self) -> Vec<(String, String)> {
        self.per_camera("default-host", "host")
    }

    fn per_camera(&self, first: &str, each: &str) -> Vec<(String, String)> {
        let claim = |name: &str| self.claims.get(name)?.as_str().map(str::to_owned);
        let value = |(at, camera): (usize, &String)| {
            let first = (at == 0).then(|| claim(first)).flatten();
            let value = first.or_else(|| claim(&format!("{each}@{camera}")))?;
            Some((camera.clone(), value))
        };
        self.board
            .cameras
            .iter()
            .enumerate()
            .filter_map(value)
            .collect()
    }

    /// Whether new pipelines take the lowest free slot by themselves.
    pub fn autofill(&self) -> bool {
        self.settings
            .get("autofill")
            .and_then(toml::Value::as_bool)
            .unwrap_or(true)
    }
}

fn main() {
    let mut config = PathBuf::from("/run/helios-addons/limelight/config.toml");
    let mut state = PathBuf::from(".");
    let mut socket = PathBuf::from("/run/orion/orion.sock");
    let mut args = std::env::args().skip(1);
    let mut print_rules = false;
    while let Some(arg) = args.next() {
        let to = match arg.as_str() {
            // What it asks the board's NetworkTables gateway for (`addon.nt4.set`), printed: for a run with no
            // helios-addond to pass it on, such as tests/replay's on a PC.
            "--nt4-rules" => {
                print_rules = true;
                continue;
            }
            "--config" => &mut config,
            "--state" => &mut state,
            "--socket" => &mut socket,
            _ => {
                eprintln!("limelight [--config FILE] [--state DIR] [--socket PATH] [--nt4-rules]");
                std::process::exit(2);
            }
        };
        if let Some(value) = args.next() {
            *to = PathBuf::from(value);
        }
    }
    if print_rules {
        match Config::read(&config) {
            Ok(config) => {
                let tables = config.tables();
                println!(
                    "{}",
                    session::nt4_rules(tables.iter().map(|(_, t)| t.as_str()))
                );
                return;
            }
            Err(why) => {
                eprintln!("{why}");
                std::process::exit(1);
            }
        }
    }
    let address = orion::Address::Local(socket);
    loop {
        let ended = Config::read(&config).and_then(|now| {
            let changed = || Config::read(&config).is_ok_and(|then| then != now);
            session::run(&now, &state, &address, changed)
        });
        match ended {
            Ok(()) => eprintln!("the configuration changed"),
            Err(why) => {
                eprintln!("{why}");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_camera_has_the_default_table() {
        let config: Config = toml::from_str(
            r#"
            [claims]
            default-table = "limelight"
            "table@cam0" = "limelight-cam0"
            "table@cam1" = "limelight-back"
            "host@cam0" = "limelight-cam0"
            "host@cam1" = "limelight-back"
            [settings]
            autofill = false
            [board]
            id = "raze-1"
            cameras = ["cam0", "cam1"]
            "#,
        )
        .unwrap();
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(
            config.tables(),
            [pair("cam0", "limelight"), pair("cam1", "limelight-back")]
        );
        // No default host (a real Limelight holds it): the first camera's own.
        assert_eq!(
            config.hosts(),
            [
                pair("cam0", "limelight-cam0"),
                pair("cam1", "limelight-back")
            ]
        );
        assert!(!config.autofill());
        assert!(Config::default().autofill() && Config::default().tables().is_empty());
    }

    /// Every camera the board has is a table, Styx's replay cameras as much as its sensors: helios-addond lists them
    /// all (each socket in Styx's folder) and claims `limelight-<camera>` for each. Raze #2's, as it gives them.
    #[test]
    fn every_camera_is_a_table() {
        let config: Config = toml::from_str(
            r#"
            [claims]
            default-table = "limelight"
            "table@cam0" = "limelight-cam0"
            "table@replay-field" = "limelight-replay-field"
            "table@replay-room" = "limelight-replay-room"
            "table@usb-046d_0825-video0" = "limelight-usb-046d_0825-video0"
            "host@replay-field" = "limelight-replay-field"
            [board]
            cameras = ["cam0", "replay-field", "replay-room", "usb-046d_0825-video0"]
            "#,
        )
        .unwrap();
        let tables = config.tables();
        let names: Vec<&str> = tables.iter().map(|(_, t)| &**t).collect();
        assert_eq!(
            names,
            [
                "limelight",
                "limelight-replay-field",
                "limelight-replay-room",
                "limelight-usb-046d_0825-video0"
            ]
        );
        assert!(
            config
                .hosts()
                .contains(&("replay-field".into(), "limelight-replay-field".into()))
        );
    }
}
