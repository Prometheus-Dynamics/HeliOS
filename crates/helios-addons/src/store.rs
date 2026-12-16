//! The add-ons on a board (docs/addons.md sections 4 to 6, 8 and 11): where they live, installing, enabling,
//! rolling back and removing them, their claims, settings and generated config. Everything that touches the
//! running system (systemd, mDNS, accounts) goes through [`System`], so this is tested in a scratch directory.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::manifest::{self, Checked, Claim};
use crate::package::{self, TrustedKey};
use crate::page;
use crate::starts::Starts;
use crate::version::{Iv, Semver};

/// The board's add-on facts, from `/usr/share/helios/addons.toml` (written by the image).
#[derive(Clone, Debug, Deserialize)]
pub struct BoardFacts {
    pub family: String,
    /// Interface name to `major.minor`.
    pub interfaces: BTreeMap<String, String>,
    pub accounts: Accounts,
    #[serde(default)]
    pub reserved: Reserved,
    #[serde(default = "default_port_range")]
    pub port_range: [u16; 2],
}

fn default_port_range() -> [u16; 2] {
    [5820, 5899]
}

#[derive(Clone, Debug, Deserialize)]
pub struct Accounts {
    pub pool: Vec<String>,
    pub group: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Reserved {
    #[serde(default)]
    pub ports: Vec<u16>,
    #[serde(default)]
    pub mdns: Vec<String>,
    #[serde(default, rename = "nt-tables")]
    pub nt_tables: Vec<String>,
    #[serde(default)]
    pub hardware: Vec<String>,
}

/// One unit instance to run.
#[derive(Clone, Debug, PartialEq)]
pub struct UnitSpec {
    pub unit: String,
    pub dropin: String,
}

/// What the store asks of the running system.
pub trait System {
    /// Writes each unit's drop-in (replacing any) and reloads systemd.
    fn write_units(&self, units: &[UnitSpec]) -> Result<(), String>;
    /// Removes the drop-ins of these units and reloads systemd.
    fn remove_units(&self, units: &[String]) -> Result<(), String>;
    fn stop(&self, units: &[String]) -> Result<(), String>;
    /// Starts them, or starts them again. `wait`: until systemd has; without it a slow start (a program that
    /// says when it is ready) holds nothing up, and reads `activating` meanwhile.
    fn restart(&self, units: &[String], wait: bool) -> Result<(), String>;
    fn signal_hup(&self, units: &[String]) -> Result<(), String>;
    /// `active`, `activating`, `failed`, `inactive`, ...
    fn unit_state(&self, unit: &str) -> String;
    fn journal(&self, units: &[String], lines: u32) -> Result<String, String>;
    /// The add-on's mDNS aliases (empty: none); writes or removes its record and asks Orion to read it.
    fn mdns(&self, addon: &str, aliases: &[String]) -> Result<(), String>;
    /// Ports something on the board listens on (TCP and UDP).
    fn listening_ports(&self) -> BTreeSet<u16>;
    /// The board's own host name.
    fn hostname(&self) -> String;
    /// The board's cameras (`cam0`, ...).
    fn cameras(&self) -> Vec<String>;
    /// The uid and gid of an account, to own its state.
    fn account_ids(&self, user: &str, group: &str) -> Option<(u32, u32)>;
    fn chown(&self, path: &Path, uid: u32, gid: u32) -> Result<(), String>;
    /// Whether an Orion resource of this name is live on the board.
    fn resource_live(&self, resource: &str) -> bool;
    /// The kernel's id of this boot.
    fn boot_id(&self) -> String;
    /// Whether the board's OS counts this boot a good one, so cutting it off no longer costs the OS its place.
    fn boot_good(&self) -> bool;
    /// Whether the board's security switch is on.
    fn security_on(&self) -> bool;
    /// Why the board holds its saved work at this start (Lemnos's `system.start/1`: several restarts in a row
    /// without a clean shutdown), `None` when it does not or does not say.
    fn start_held(&self) -> Option<String> {
        None
    }
}

pub struct Store<S: System> {
    pub root: PathBuf,
    pub run_dir: PathBuf,
    /// The keys the image trusts. The board's own, which its users add, are in a file ([`Store::trusted`]).
    pub keys: Vec<TrustedKey>,
    /// Whether the security switch was on when last looked at.
    pub secured: std::cell::Cell<bool>,
    pub facts: BoardFacts,
    pub arch: String,
    pub sys: S,
    pub starts: RefCell<Starts>,
    /// The cameras at the last look ([`Store::look_at_cameras`]).
    pub seen: RefCell<Vec<String>>,
}

const UPLOAD_CHUNK_MAX: usize = 48 << 10;

fn read_json(p: &Path) -> Value {
    fs::read(p)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}

fn write_atomic(p: &Path, data: &[u8]) -> Result<(), String> {
    let tmp = p.with_extension("tmp");
    let mut f = fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(data)
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    fs::rename(&tmp, p).map_err(|e| format!("{}: {e}", p.display()))
}

fn link_target(p: &Path) -> Option<String> {
    fs::read_link(p)
        .ok()
        .map(|t| t.to_string_lossy().into_owned())
}

fn set_link(dir: &Path, name: &str, target: Option<&str>) -> Result<(), String> {
    let p = dir.join(name);
    match target {
        None => match fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{}: {e}", p.display())),
        },
        Some(t) => {
            let tmp = dir.join(format!(".{name}.new"));
            let _ = fs::remove_file(&tmp);
            std::os::unix::fs::symlink(t, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
            fs::rename(&tmp, &p).map_err(|e| format!("{}: {e}", p.display()))
        }
    }
}

fn dir_bytes(p: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(p) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_bytes(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

/// systemd's quoting for one word of `ExecStart=` or `Environment=`.
fn sd_quote(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '%' => o.push_str("%%"),
            '$' => o.push_str("$$"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn env_name(claim: &str) -> String {
    claim
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// One claim as it applies on this board: `per = "camera"` claims are one per camera.
#[derive(Clone, Debug)]
struct Want {
    key: String,
    kind: String,
    proto: String,
    prefer: Value,
    exact: bool,
    needed: bool,
}

fn wants(claims: &[Claim], cameras: &[String]) -> Vec<Want> {
    let mut out = Vec::new();
    for c in claims {
        let base = |key: String, prefer: Value| Want {
            key,
            kind: c.kind.clone(),
            proto: c.proto.clone().unwrap_or_else(|| "tcp".into()),
            prefer,
            exact: c.exact,
            needed: c.needed,
        };
        let prefer = serde_json::to_value(&c.prefer).unwrap_or(Value::Null);
        if c.per.as_deref() == Some("camera") {
            for cam in cameras {
                let p = prefer.as_str().unwrap_or("").replace("${camera}", cam);
                out.push(base(format!("{}@{cam}", c.name), Value::String(p)));
            }
        } else {
            out.push(base(c.name.clone(), prefer));
        }
    }
    out
}

/// A claim's slot in the board-wide space: kind, protocol (ports), value.
fn slot(kind: &str, proto: &str, value: &Value) -> String {
    match kind {
        "port" => format!("port/{proto}/{value}"),
        k => format!("{k}/{}", value.as_str().unwrap_or("")),
    }
}

impl<S: System> Store<S> {
    fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// The installed add-ons' names.
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| manifest::valid_name(n) && self.dir(n).join("current").exists())
            .collect();
        v.sort();
        v
    }

    fn current(&self, name: &str) -> Option<String> {
        link_target(&self.dir(name).join("current"))
    }

    fn previous(&self, name: &str) -> Option<String> {
        link_target(&self.dir(name).join("previous"))
    }

    /// The installed manifest of `version`, checked again (the board may have changed under it).
    fn manifest_of(&self, name: &str, version: &str) -> Result<Checked, String> {
        let t = fs::read_to_string(
            self.dir(name)
                .join("package")
                .join(version)
                .join("addon.toml"),
        )
        .map_err(|e| format!("{name} {version}: addon.toml: {e}"))?;
        manifest::check(&t, &self.arch, &self.facts.family)
    }

    /// The icon of `version` for `variant` (`light`, `dark`), checked again: its type and bytes.
    fn icon_of(
        &self,
        name: &str,
        version: &str,
        m: &Checked,
        variant: &str,
    ) -> Option<(&'static str, Vec<u8>)> {
        let a = &m.manifest.addon;
        let file = match variant {
            "light" => a.icon.as_ref(),
            "dark" => a.icon_dark.as_ref(),
            _ => None,
        }?;
        let bytes = fs::read(self.dir(name).join("package").join(version).join(file)).ok()?;
        let kind = crate::icon::check(file, &bytes).ok()?;
        Some((kind, bytes))
    }

    /// `addon.icon`: the current version's icon, as base64, with its type and hash.
    fn icon(&self, name: &str, variant: &str) -> Result<Value, String> {
        let n = self.known(name)?;
        if !matches!(variant, "light" | "dark") {
            return Err(format!(
                "addon.icon: variant is light or dark, not `{variant}`"
            ));
        }
        let version = self.current(&n).unwrap_or_default();
        let m = self.manifest_of(&n, &version)?;
        let (kind, bytes) = self
            .icon_of(&n, &version, &m, variant)
            .ok_or_else(|| format!("{n} {version} has no {variant} icon"))?;
        Ok(json!({
            "type": kind,
            "sha256": package::hex(&package::sha256(&bytes)),
            "data_base64": crate::b64::encode(&bytes),
        }))
    }

    fn page_of(&self, name: &str, version: &str) -> Option<(page::Checked, String)> {
        let t = fs::read_to_string(
            self.dir(name)
                .join("package")
                .join(version)
                .join("page.toml"),
        )
        .ok()?;
        let digest = package::hex(&package::sha256(t.as_bytes()));
        page::check(&t).ok().map(|p| (p, digest))
    }

    fn enabled(&self, name: &str) -> bool {
        self.dir(name).join("enabled").exists()
    }

    fn account(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.dir(name).join("account"))
            .ok()
            .map(|s| s.trim().to_owned())
    }

    fn units(&self, name: &str, m: &Checked) -> Vec<String> {
        m.manifest
            .run
            .iter()
            .map(|r| format!("helios-addon@{name}_{}.service", r.instance))
            .collect()
    }

    // ---------------------------------------------------------------------------------------- interfaces

    /// Each named interface and add-on: (name, range, offered, met).
    fn interface_rows(&self, m: &Checked) -> Vec<(String, String, Option<String>, bool)> {
        let mut rows = Vec::new();
        for (n, r) in &m.interfaces {
            let offered = self.facts.interfaces.get(n).cloned();
            let met = offered
                .as_deref()
                .and_then(|o| Iv::parse(o).ok())
                .is_some_and(|v| r.contains(v));
            rows.push((n.clone(), r.to_string(), offered, met));
        }
        for (n, r) in &m.addons {
            // An add-on's version is compared by its major.minor against the range.
            let ver = self.current(n).filter(|_| self.enabled(n));
            let met = ver.as_deref().is_some_and(|v| {
                let mut p = v.split(['.', '-', '+']);
                let major = p.next().and_then(|x| x.parse().ok());
                let minor = p.next().and_then(|x| x.parse().ok());
                matches!((major, minor), (Some(major), Some(minor)) if r.contains(Iv { major, minor }))
            });
            rows.push((format!("addon:{n}"), r.to_string(), ver, met));
        }
        rows
    }

    /// Why the add-on cannot start for its interfaces, if it cannot.
    fn interfaces_unmet(&self, m: &Checked) -> Option<String> {
        self.interface_rows(m)
            .into_iter()
            .find(|r| !r.3)
            .map(
                |(n, range, offered, _)| match (n.strip_prefix("addon:"), offered) {
                    (Some(a), None) => {
                        format!("needs add-on {a} {range}, which is not installed and enabled")
                    }
                    (Some(a), Some(v)) => format!("needs add-on {a} {range}; {v} is installed"),
                    (None, None) => format!("needs {n} {range}; this board does not offer {n}"),
                    (None, Some(v)) => format!("needs {n} {range}; this board has {v}"),
                },
            )
    }

    // -------------------------------------------------------------------------------------------- claims

    fn claims_file(&self, name: &str) -> PathBuf {
        self.dir(name).join("claims.json")
    }

    /// Every add-on's met claims, slot to holder, but `except`'s.
    fn held(&self, except: &str) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for n in self.names() {
            if n == except {
                continue;
            }
            if let Some(map) = read_json(&self.claims_file(&n)).as_object() {
                for c in map.values() {
                    if c["met"] == true {
                        out.insert(
                            slot(
                                c["kind"].as_str().unwrap_or(""),
                                c["proto"].as_str().unwrap_or("tcp"),
                                &c["value"],
                            ),
                            n.clone(),
                        );
                    }
                }
            }
        }
        out
    }

    /// Who holds a value: `None` if free, `Some("the board")` or `Some(add-on)`.
    fn holder(
        &self,
        w: &Want,
        value: &Value,
        held: &BTreeMap<String, String>,
        listening: &BTreeSet<u16>,
        own_ports: &BTreeSet<u16>,
    ) -> Option<String> {
        if let Some(h) = held.get(&slot(&w.kind, &w.proto, value)) {
            return Some(h.clone());
        }
        let board = match w.kind.as_str() {
            "port" => {
                let p = value.as_u64().unwrap_or(0) as u16;
                self.facts.reserved.ports.contains(&p)
                    || (listening.contains(&p) && !own_ports.contains(&p))
            }
            "mdns" => {
                let s = value.as_str().unwrap_or("");
                self.facts.reserved.mdns.iter().any(|r| r == s) || s == self.sys.hostname()
            }
            "nt-table" => self
                .facts
                .reserved
                .nt_tables
                .iter()
                .any(|r| r == value.as_str().unwrap_or("")),
            "hardware" => self
                .facts
                .reserved
                .hardware
                .iter()
                .any(|r| r == value.as_str().unwrap_or("")),
            _ => true,
        };
        board.then(|| "the board".to_owned())
    }

    /// Assigns the add-on's claims, keeping assignments that still hold (they survive updates).
    fn assign_claims(&self, name: &str, m: &Checked) -> Result<Value, String> {
        let cameras = self.cameras_here();
        let old = read_json(&self.claims_file(name));
        let held = self.held(name);
        let listening = self.sys.listening_ports();
        let own_ports: BTreeSet<u16> = old
            .as_object()
            .into_iter()
            .flat_map(|o| o.values())
            .filter(|c| c["kind"] == "port" && c["met"] == true)
            .filter_map(|c| c["value"].as_u64().map(|p| p as u16))
            .collect();
        let wanted = wants(&m.manifest.claim, &cameras);
        let mut out = serde_json::Map::new();
        // A camera that is away keeps what is its own for when it is back, the user's choices with it.
        let away = |key: &str| {
            let per = |c: &Claim| c.per.as_deref() == Some("camera");
            let of = |c: &&Claim| key.split_once('@').is_some_and(|(name, _)| name == c.name);
            m.manifest.claim.iter().filter(of).any(per) && wanted.iter().all(|w| w.key != key)
        };
        let mut taken_here = BTreeSet::new();
        for (key, c) in old.as_object().into_iter().flatten() {
            if c["met"] == true && away(key) {
                let text = |k: &str| c[k].as_str().unwrap_or_default();
                taken_here.insert(slot(text("kind"), text("proto"), &c["value"]));
                out.insert(key.clone(), c.clone());
            }
        }
        for w in wanted.iter().cloned() {
            let prev = &old[&w.key];
            let mut entry = json!({"kind": w.kind, "proto": w.proto, "prefer": w.prefer, "exact": w.exact, "needed": w.needed});
            // A value the user set, or an earlier assignment, is kept while it is still free.
            let keep = (prev["met"] == true && prev["kind"] == w.kind.as_str())
                .then(|| prev["value"].clone())
                .filter(|v| {
                    self.holder(&w, v, &held, &listening, &own_ports).is_none()
                        && !taken_here.contains(&slot(&w.kind, &w.proto, v))
                })
                .filter(|v| !w.exact || *v == w.prefer);
            let chosen = keep.or_else(|| {
                let free = |v: &Value| {
                    self.holder(&w, v, &held, &listening, &own_ports).is_none()
                        && !taken_here.contains(&slot(&w.kind, &w.proto, v))
                };
                if prev["unmet_by_user"] == true {
                    return None;
                }
                if free(&w.prefer) {
                    return Some(w.prefer.clone());
                }
                if w.exact {
                    return None;
                }
                match w.kind.as_str() {
                    "port" => (self.facts.port_range[0]..=self.facts.port_range[1])
                        .map(|p| json!(p))
                        .find(|v| free(v)),
                    "mdns" | "nt-table" => {
                        let base = w.prefer.as_str().unwrap_or("");
                        (2..100)
                            .map(|i| json!(format!("{base}-{i}")))
                            .find(|v| free(v))
                    }
                    _ => None,
                }
            });
            match chosen {
                Some(v) => {
                    taken_here.insert(slot(&w.kind, &w.proto, &v));
                    entry["value"] = v;
                    entry["met"] = json!(true);
                }
                None => {
                    entry["met"] = json!(false);
                    entry["holder"] =
                        json!(self.holder(&w, &w.prefer, &held, &listening, &own_ports));
                    if prev["unmet_by_user"] == true {
                        entry["unmet_by_user"] = json!(true);
                    }
                }
            }
            out.insert(w.key, entry);
        }
        let v = Value::Object(out);
        write_atomic(
            &self.claims_file(name),
            serde_json::to_string_pretty(&v)
                .unwrap_or_default()
                .as_bytes(),
        )?;
        Ok(v)
    }

    fn claims_unmet(claims: &Value) -> Option<String> {
        claims
            .as_object()?
            .iter()
            .find(|(_, c)| c["needed"] == true && c["met"] != true)
            .map(|(k, c)| match c["holder"].as_str() {
                Some(h) => format!(
                    "its claim {k} ({} {}) is held by {h}",
                    c["kind"].as_str().unwrap_or(""),
                    c["prefer"]
                ),
                None => format!("its claim {k} is not assigned"),
            })
    }

    // ------------------------------------------------------------------------------------------ settings

    fn settings_file(&self, name: &str) -> PathBuf {
        self.dir(name).join("settings.json")
    }

    /// Settings with the declarations' defaults filled in; keys no longer declared are dropped, and values
    /// that no longer fit are reset. Answers the notes.
    fn migrate_settings(&self, name: &str, m: &Checked) -> Result<Vec<String>, String> {
        let old = read_json(&self.settings_file(name));
        let mut notes = Vec::new();
        let mut out = serde_json::Map::new();
        for s in &m.manifest.setting {
            let default = serde_json::to_value(&s.default).unwrap_or(Value::Null);
            let v = match old.get(&s.key) {
                Some(v) if manifest::check_setting_value(s, v).is_ok() => v.clone(),
                Some(v) => {
                    notes.push(format!(
                        "setting {}: {v} no longer fits; reset to {default}",
                        s.key
                    ));
                    default
                }
                None => default,
            };
            out.insert(s.key.clone(), v);
        }
        for k in old.as_object().into_iter().flat_map(|o| o.keys()) {
            if !out.contains_key(k) {
                notes.push(format!("setting {k} is no longer declared; dropped"));
            }
        }
        write_atomic(
            &self.settings_file(name),
            serde_json::to_string_pretty(&Value::Object(out))
                .unwrap_or_default()
                .as_bytes(),
        )?;
        Ok(notes)
    }

    // ------------------------------------------------------------------------------------- run and config

    fn state_dir(&self, name: &str) -> PathBuf {
        self.dir(name).join("state")
    }

    fn config_path(&self, name: &str) -> PathBuf {
        self.run_dir.join(name).join("config.toml")
    }

    /// Writes `${CONFIG}` and answers the environment the units get.
    fn write_config(&self, name: &str, claims: &Value) -> Result<Vec<(String, String)>, String> {
        let mut c = toml::Table::new();
        let mut env = Vec::new();
        let mut ct = toml::Table::new();
        for (k, v) in claims.as_object().into_iter().flatten() {
            if v["met"] != true {
                continue;
            }
            let tv = match &v["value"] {
                Value::Number(n) => toml::Value::Integer(n.as_i64().unwrap_or(0)),
                other => toml::Value::String(other.as_str().unwrap_or("").to_owned()),
            };
            env.push((
                format!("HELIOS_CLAIM_{}", env_name(k)),
                match &tv {
                    toml::Value::Integer(i) => i.to_string(),
                    t => t.as_str().unwrap_or("").to_owned(),
                },
            ));
            ct.insert(k.clone(), tv);
        }
        c.insert("claims".into(), toml::Value::Table(ct));
        let settings = read_json(&self.settings_file(name));
        c.insert(
            "settings".into(),
            toml::Value::try_from(&settings).unwrap_or(toml::Value::Table(toml::Table::new())),
        );
        let mut board = toml::Table::new();
        board.insert("host".into(), self.sys.hostname().into());
        board.insert(
            "cameras".into(),
            toml::Value::Array(
                self.cameras_here()
                    .into_iter()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
        c.insert("board".into(), toml::Value::Table(board));
        let mut a = toml::Table::new();
        a.insert(
            "state_dir".into(),
            self.state_dir(name).to_string_lossy().into_owned().into(),
        );
        a.insert(
            "tree".into(),
            self.dir(name)
                .join("current")
                .to_string_lossy()
                .into_owned()
                .into(),
        );
        c.insert("addon".into(), toml::Value::Table(a));
        let dir = self.run_dir.join(name);
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        write_atomic(
            &self.config_path(name),
            toml::to_string(&c).unwrap_or_default().as_bytes(),
        )?;
        if let Some(acc) = self.account(name)
            && let Some((uid, gid)) = self.sys.account_ids(&acc, &self.facts.accounts.group)
        {
            self.sys.chown(&dir, uid, gid)?;
            self.sys.chown(&self.config_path(name), uid, gid)?;
            set_mode(&dir, 0o700)?;
            set_mode(&self.config_path(name), 0o400)?;
        }
        env.push((
            "HELIOS_CONFIG".into(),
            self.config_path(name).to_string_lossy().into_owned(),
        ));
        env.push((
            "HELIOS_STATE".into(),
            self.state_dir(name).to_string_lossy().into_owned(),
        ));
        env.push((
            "HELIOS_TREE".into(),
            self.dir(name)
                .join("current")
                .to_string_lossy()
                .into_owned(),
        ));
        Ok(env)
    }

    fn unit_specs(
        &self,
        name: &str,
        version: &str,
        m: &Checked,
        env: &[(String, String)],
    ) -> Vec<UnitSpec> {
        let tree = self.dir(name).join("current");
        let account = self.account(name).unwrap_or_default();
        let has_port = m.manifest.claim.iter().any(|c| c.kind == "port");
        let subst = |s: &str| {
            s.replace("${TREE}", &tree.to_string_lossy())
                .replace("${STATE}", &self.state_dir(name).to_string_lossy())
                .replace("${CONFIG}", &self.config_path(name).to_string_lossy())
                .replace("${NAME}", name)
                .replace("${VERSION}", version)
        };
        m.manifest
            .run
            .iter()
            .map(|r| {
                let mut d = String::from("# Written by helios-addond from the add-on's manifest; rewritten at every boot.\n[Service]\n");
                d += &format!("User={account}\nGroup={}\n", self.facts.accounts.group);
                if !m.manifest.account.groups.is_empty() {
                    d += &format!("SupplementaryGroups={}\n", m.manifest.account.groups.join(" "));
                }
                let mut exec = sd_quote(&tree.join(&r.exec).to_string_lossy());
                for a in &r.args {
                    exec.push(' ');
                    exec.push_str(&sd_quote(&subst(a)));
                }
                d += &format!("ExecStart=\nExecStart={exec}\n");
                d += &format!("WorkingDirectory={}\n", self.state_dir(name).display());
                for (k, v) in r.env.iter().map(|(k, v)| (k.clone(), subst(v))).chain(env.iter().cloned()) {
                    d += &format!("Environment={}\n", sd_quote(&format!("{k}={v}")));
                }
                d += &format!("ReadWritePaths={}\n", self.state_dir(name).display());
                d += &format!("Restart={}\n", r.restart.as_deref().unwrap_or("always"));
                if let Some(mm) = &r.memory_max {
                    d += &format!("MemoryMax={mm}\n");
                }
                if r.network || has_port {
                    d += "RestrictAddressFamilies=AF_INET AF_INET6\n";
                }
                if r.ready.is_some() {
                    let s = r.start_seconds.unwrap_or(90);
                    d += &format!("Type=notify\nNotifyAccess=main\nTimeoutStartSec={s}\n");
                    // Five starts that never get ready are a failure too: the template's minute is too short to see them.
                    d += &format!("[Unit]\nStartLimitIntervalSec={}\n", 60 + 6 * s);
                }
                UnitSpec { unit: format!("helios-addon@{name}_{}.service", r.instance), dropin: d }
            })
            .collect()
    }

    /// Prepares an enabled add-on and starts it, or says why it cannot start. Answers the reason it is
    /// not running, if any.
    fn bring_up(&self, name: &str) -> Result<Option<String>, String> {
        self.starts.borrow_mut().decided(name);
        let version = self
            .current(name)
            .ok_or_else(|| format!("{name} is not installed"))?;
        let m = self.manifest_of(name, &version)?;
        let units = self.units(name, &m);
        if let Some(why) = self
            .refused(name, &version)
            .or_else(|| self.interfaces_unmet(&m))
        {
            self.sys.stop(&units)?;
            return Ok(Some(why));
        }
        let claims = self.assign_claims(name, &m)?;
        if let Some(why) = Self::claims_unmet(&claims) {
            self.sys.stop(&units)?;
            return Ok(Some(why));
        }
        self.prepare(name, &version, &m, &claims)?;
        let waits = m.manifest.run.iter().all(|r| r.ready.is_none());
        if !units.is_empty()
            && let Err(e) = self.starts.borrow_mut().starting()
        {
            eprintln!("helios-addond: {name} starts unmarked: {e}");
        }
        self.sys.restart(&units, waits)?;
        Ok(None)
    }

    /// Writes what the add-on starts from: its configuration, its names on the network, its units.
    fn prepare(
        &self,
        name: &str,
        version: &str,
        m: &Checked,
        claims: &Value,
    ) -> Result<(), String> {
        let env = self.write_config(name, claims)?;
        let mdns: Vec<String> = claims
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, c)| c["kind"] == "mdns" && c["met"] == true)
            .filter_map(|(_, c)| c["value"].as_str().map(str::to_owned))
            .collect();
        self.sys.mdns(name, &mdns)?;
        let specs = self.unit_specs(name, version, m, &env);
        self.sys.write_units(&specs)
    }

    /// Has a running add-on take its new configuration, each program as its `reload` says, or all by a `restart`.
    fn deliver(&self, name: &str, m: &Checked, restart: bool) -> Result<(), String> {
        for (r, u) in m.manifest.run.iter().zip(&self.units(name, m)) {
            let u = std::slice::from_ref(u);
            match (restart, r.reload.as_deref()) {
                (true, _) | (false, None) => self.sys.restart(u, r.ready.is_none())?,
                (false, Some("sighup")) => self.sys.signal_hup(u)?,
                _ => {}
            }
        }
        Ok(())
    }

    fn cameras_file(&self) -> PathBuf {
        self.root.join("cameras.json")
    }

    /// The board's cameras as the add-ons have them: kept over a restart, as they start before Styx has any.
    fn cameras_here(&self) -> Vec<String> {
        let kept: Option<Vec<String>> =
            serde_json::from_value(read_json(&self.cameras_file())).ok();
        kept.unwrap_or_else(|| self.sys.cameras())
    }

    /// Looked at every few seconds: cameras that came or went, and stayed so for two looks, are told to the running
    /// add-ons. No camera at all is Styx being away. Answers what it did.
    pub fn look_at_cameras(&self) -> Option<String> {
        let now = self.sys.cameras();
        let before = self.seen.replace(now.clone());
        if now.is_empty() || now != before || read_json(&self.cameras_file()) == json!(now) {
            return None;
        }
        let text = json!(now).to_string();
        if let Err(e) = write_atomic(&self.cameras_file(), text.as_bytes()) {
            return Some(e);
        }
        let mut said = format!("the cameras are {}", now.join(", "));
        for name in self.names() {
            match self.tell(&name) {
                Ok(true) => said += &format!("; {name} told"),
                Ok(false) => {}
                Err(e) => said += &format!("; {name}: {e}"),
            }
        }
        Some(said)
    }

    /// Gives a running add-on the cameras there are now; whether that is news to it. One that has no `reload` is
    /// started again only if its claims changed.
    fn tell(&self, name: &str) -> Result<bool, String> {
        let Ok(before) = fs::read(self.config_path(name)) else {
            return Ok(false);
        };
        let version = self.current(name).unwrap_or_default();
        let m = self.manifest_of(name, &version)?;
        let had = read_json(&self.claims_file(name));
        let claims = self.assign_claims(name, &m)?;
        if Self::claims_unmet(&claims).is_some() {
            return self.bring_up(name).map(|_| true);
        }
        self.prepare(name, &version, &m, &claims)?;
        if fs::read(self.config_path(name)).is_ok_and(|now| now == before) {
            return Ok(false);
        }
        if claims != had || m.manifest.run.iter().all(|r| r.reload.is_some()) {
            self.deliver(name, &m, false)?;
        }
        Ok(true)
    }

    fn bring_down(&self, name: &str, version: Option<&str>) -> Result<(), String> {
        self.starts.borrow_mut().decided(name);
        let version = version.map(str::to_owned).or_else(|| self.current(name));
        if let Some(v) = version
            && let Ok(m) = self.manifest_of(name, &v)
        {
            let units = self.units(name, &m);
            self.sys.stop(&units)?;
            self.sys.remove_units(&units)?;
        }
        self.sys.mdns(name, &[])?;
        let _ = fs::remove_dir_all(self.run_dir.join(name));
        Ok(())
    }

    /// At boot: every enabled add-on is checked and started, or is to start late ([`crate::starts`]). Answers one
    /// line per add-on.
    pub fn boot(&self) -> Vec<String> {
        let _ = fs::create_dir_all(&self.root);
        let _ = fs::remove_dir_all(self.root.join(".incoming"));
        let mut names = self.names();
        names.retain(|n| self.enabled(n));
        let mut late = self.starts.borrow_mut().begin(&self.sys.boot_id(), &names);
        if let Some(why) = self.sys.start_held() {
            self.starts.borrow_mut().hold(&names, &why);
            late = true;
        }
        if late {
            let starts = self.starts.borrow();
            let why = |n: &String| starts.late(n).unwrap_or_default();
            return names
                .iter()
                .map(|n| format!("{n}: starts late: {}", why(n)))
                .collect();
        }
        names.iter().map(|n| self.start(n)).collect()
    }

    /// Starts one, and says how that went.
    fn start(&self, name: &str) -> String {
        match self.bring_up(name) {
            Ok(None) => format!("{name}: started"),
            Ok(Some(why)) => format!("{name}: not started: {why}"),
            Err(e) => format!("{name}: {e}"),
        }
    }

    /// Whether [`Self::step`] has anything to do.
    pub fn busy(&self) -> bool {
        self.starts.borrow().busy()
    }

    /// Looked at every few seconds while [`Self::busy`]: the next late start, and the end of a good one. `now` is the
    /// time since the helper started. Answers what it did.
    pub fn step(&self, now: Duration) -> Option<String> {
        // While the board holds its saved work, nothing starts; a release lets them start late, one at a time.
        let held = self.sys.start_held();
        if held.is_none() {
            self.starts.borrow_mut().release();
        }
        let due = if held.is_some() {
            None
        } else {
            self.starts.borrow_mut().due(now, || self.sys.boot_good())
        };
        let said = due.map(|name| self.start(&name));
        match self.starts.borrow_mut().step(now) {
            Ok(()) => said,
            Err(e) => Some(e),
        }
    }

    // -------------------------------------------------------------------------------------------- calls

    pub fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        let s = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{name}: `{k}` is required"))
        };
        match name {
            "addon.list" => Ok(json!(
                self.names()
                    .iter()
                    .map(|n| self.item(n))
                    .collect::<Vec<_>>()
            )),
            "addon.keys" => Ok(self.keys_list()),
            "addon.keys.add" => self.keys_add(s("public_key")?, s("owner")?),
            "addon.keys.remove" => self.keys_remove(s("public_key")?),
            "addon.upload" => self.upload(
                s("sha256")?,
                args.get("offset").and_then(Value::as_u64).unwrap_or(0),
                args.get("total")
                    .and_then(Value::as_u64)
                    .ok_or("addon.upload: `total` is required")?,
                s("data_base64")?,
            ),
            "addon.stage_file" => self.stage_file(s("sha256")?, s("path")?),
            "addon.install" => self.install(s("sha256")?),
            "addon.enable" => self.enable(s("name")?),
            "addon.disable" => self.disable(s("name")?),
            "addon.remove" => self.remove(
                s("name")?,
                args.get("keep_state")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            ),
            "addon.rollback" => self.rollback(s("name")?),
            "addon.verify" => self.verify(s("name")?),
            "addon.logs" => {
                let n = self.known(s("name")?)?;
                let m = self.manifest_of(&n, &self.current(&n).unwrap_or_default())?;
                let mut units = self.units(&n, &m);
                if let Some(i) = args.get("instance").and_then(Value::as_str) {
                    units.retain(|u| u == &format!("helios-addon@{n}_{i}.service"));
                }
                let lines = args
                    .get("lines")
                    .and_then(Value::as_u64)
                    .unwrap_or(200)
                    .min(5000) as u32;
                Ok(json!({"text": self.sys.journal(&units, lines)?}))
            }
            "addon.describe" => self.describe(s("name")?),
            "addon.icon" => self.icon(
                s("name")?,
                args.get("variant")
                    .and_then(Value::as_str)
                    .unwrap_or("light"),
            ),
            "addon.settings.get" => self.settings_get(s("name")?),
            "addon.settings.set" => {
                self.settings_set(s("name")?, args.get("values").unwrap_or(&Value::Null))
            }
            "addon.claims.get" => self.claims_get(args.get("name").and_then(Value::as_str)),
            "addon.claims.set" => self.claims_set(
                s("name")?,
                s("claim")?,
                args.get("value").cloned().unwrap_or(Value::Null),
                args.get("take").and_then(Value::as_bool).unwrap_or(false),
            ),
            "addon.cameras.set" => {
                let cameras = args.get("cameras").and_then(Value::as_array);
                let cameras: Option<Vec<&str>> = cameras
                    .ok_or("addon.cameras.set: `cameras` is required")?
                    .iter()
                    .map(Value::as_str)
                    .collect();
                self.cameras_set(s("name")?, &cameras.ok_or("`cameras` are camera ids")?)
            }
            "addon.nt4.set" => self.nt4_set(s("name")?, args),
            // helios-api's own: the fragments it holds on the gateway for the add-ons (not a board-api call).
            "nt4.fragments" => Ok(self.nt4_fragments()),
            _ => Err(format!("`{name}` is not a call of the add-on manager")),
        }
    }

    fn known(&self, name: &str) -> Result<String, String> {
        if manifest::valid_name(name) && self.current(name).is_some() {
            Ok(name.to_owned())
        } else {
            Err(format!("no add-on {name} is installed"))
        }
    }

    /// The cameras add-on `name` holds, by Styx's id.
    fn cameras(&self, name: &str) -> Vec<String> {
        serde_json::from_value(read_json(&self.dir(name).join("cameras.json"))).unwrap_or_default()
    }

    fn keep_cameras(&self, name: &str, cameras: &[&str]) -> Result<(), String> {
        let text = json!(cameras).to_string();
        write_atomic(&self.dir(name).join("cameras.json"), text.as_bytes())
    }

    /// The cameras an add-on holds, all of them: one it is given is taken from the add-on that had it.
    fn cameras_set(&self, name: &str, cameras: &[&str]) -> Result<Value, String> {
        let name = self.known(name)?;
        let ok = |id: &str| {
            (1..=128).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b":._/-".contains(&b))
        };
        if let Some(bad) = cameras.iter().find(|id| !ok(id)) {
            return Err(format!(
                "`{bad}` is not a camera's id (styx.list gives them)"
            ));
        }
        let version = self.current(&name).unwrap_or_default();
        let takes_cameras = self
            .manifest_of(&name, &version)
            .is_ok_and(|m| m.manifest.account.groups.iter().any(|g| g == "styx"));
        if !cameras.is_empty() && !takes_cameras {
            let title = self
                .manifest_of(&name, &version)
                .map(|m| m.manifest.addon.title)
                .unwrap_or_else(|_| name.clone());
            return Err(format!("{title} does not take direct camera ownership"));
        }
        if !cameras.is_empty() && self.account(&name).is_none() {
            return Err(format!("{name} runs no program to hold a camera"));
        }
        let cameras: BTreeSet<&str> = cameras.iter().copied().collect();
        for other in self.names().into_iter().filter(|n| *n != name) {
            let had = self.cameras(&other);
            let left: Vec<&str> = had
                .iter()
                .map(String::as_str)
                .filter(|id| !cameras.contains(id))
                .collect();
            if left.len() != had.len() {
                self.keep_cameras(&other, &left)?;
            }
        }
        self.keep_cameras(&name, &cameras.iter().copied().collect::<Vec<_>>())?;
        Ok(json!({"name": name, "cameras": cameras}))
    }

    /// The cameras the enabled add-ons hold, and the account each is held for.
    pub fn held_cameras(&self) -> crate::cameras::Held {
        let mut held = crate::cameras::Held::new();
        for name in self.names().into_iter().filter(|n| self.enabled(n)) {
            let cameras = self.cameras(&name);
            if cameras.is_empty() {
                continue;
            }
            let Some((uid, _)) = self
                .account(&name)
                .and_then(|a| self.sys.account_ids(&a, &self.facts.accounts.group))
            else {
                continue;
            };
            for camera in cameras {
                held.insert(
                    camera,
                    crate::cameras::Holder {
                        uid,
                        name: name.clone(),
                    },
                );
            }
        }
        held
    }

    /// One entry of addon.list.
    pub fn item(&self, name: &str) -> Value {
        let version = self.current(name).unwrap_or_default();
        let m = match self.manifest_of(name, &version) {
            Ok(m) => m,
            Err(e) => return json!({"name": name, "version": version, "state": "failed", "why": e}),
        };
        let a = &m.manifest.addon;
        let units = self.units(name, &m);
        let claims = read_json(&self.claims_file(name));
        let (state, why) = if !self.enabled(name) {
            ("stopped", None)
        } else if let Some(w) = self.refused(name, &version) {
            ("stopped", Some(w))
        } else if let Some(w) = self.interfaces_unmet(&m) {
            ("needs_update", Some(w))
        } else if let Some(w) = Self::claims_unmet(&claims) {
            ("stopped", Some(w))
        } else if let Some(w) = self.starts.borrow().late(name) {
            ("starting_late", Some(w))
        } else {
            let st: Vec<String> = units.iter().map(|u| self.sys.unit_state(u)).collect();
            if st.iter().any(|s| s == "failed") {
                (
                    "failed",
                    Some("an instance keeps failing; see its logs".to_owned()),
                )
            } else if st.iter().all(|s| s == "active") {
                ("running", None)
            } else if st.iter().any(|s| s == "activating" || s == "reloading") {
                ("starting", None)
            } else {
                ("stopped", Some("not running".to_owned()))
            }
        };
        let url = (m.manifest.page.kind() == "web")
            .then(|| {
                let claim = m.manifest.page.claim.as_deref().unwrap_or("");
                claims[claim]["value"].as_u64().map(|p| {
                    format!(
                        "http://{}.local:{p}{}",
                        self.sys.hostname(),
                        m.manifest.page.path.as_deref().unwrap_or("/")
                    )
                })
            })
            .flatten();
        let page_sha = self.page_of(name, &version).map(|p| p.1);
        let icon = |variant: &str| {
            self.icon_of(name, &version, &m, variant)
                .map(|(kind, bytes)| json!({"type": kind, "sha256": package::hex(&package::sha256(&bytes))}))
        };
        json!({
            "name": name,
            "title": a.title,
            "version": version,
            "previous": self.previous(name),
            "summary": a.summary,
            "state": state,
            "why": why,
            "page": m.manifest.page.kind(),
            "page_placement": m.manifest.page.placement(),
            "url": url,
            "page_sha256": page_sha,
            "icon": icon("light"),
            "icon_dark": icon("dark"),
            "interfaces": self.interface_rows(&m).into_iter().map(|(n, r, o, met)| json!({"name": n, "range": r, "offered": o, "met": met})).collect::<Vec<_>>(),
            "claims": claims.as_object().into_iter().flatten().map(|(k, c)| json!({
                "name": k, "kind": c["kind"], "value": c.get("value"), "met": c["met"], "holder": c.get("holder")})).collect::<Vec<_>>(),
            "content": m.manifest.content.iter().map(|c| json!({"kind": c.kind, "path": self.dir(name).join("current").join(&c.path), "title": c.title})).collect::<Vec<_>>(),
            "signed_by": self.signer(name, &version),
            "account": self.account(name),
            "takes_cameras": m.manifest.account.groups.iter().any(|g| g == "styx"),
            "cameras": self.cameras(name),
            "size_bytes": dir_bytes(&self.dir(name).join(&version)),
            "state_bytes": dir_bytes(&self.state_dir(name)),
            "warnings": m.warnings,
        })
    }

    fn upload(&self, sha: &str, offset: u64, total: u64, data: &str) -> Result<Value, String> {
        if package::unhex32(sha).is_none() {
            return Err("addon.upload: sha256 is 64 hex digits".into());
        }
        let bytes = crate::b64::decode(data).ok_or("addon.upload: data_base64 is not base64")?;
        if bytes.len() > UPLOAD_CHUNK_MAX {
            return Err(format!(
                "addon.upload: a chunk is at most {UPLOAD_CHUNK_MAX} bytes"
            ));
        }
        let inc = self.root.join(".incoming");
        fs::create_dir_all(&inc).map_err(|e| format!("{}: {e}", inc.display()))?;
        let part = inc.join(format!("{sha}.part"));
        let len = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if offset == 0 && len > 0 {
            let _ = fs::remove_file(&part);
        } else if offset != len {
            return Ok(json!({"next": len, "total": total, "done": false}));
        }
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part)
            .map_err(|e| format!("{}: {e}", part.display()))?;
        f.write_all(&bytes)
            .map_err(|e| format!("{}: {e}", part.display()))?;
        let next = offset + bytes.len() as u64;
        if next < total {
            return Ok(json!({"next": next, "total": total, "done": false}));
        }
        drop(f);
        let got = package::hex(&package::hash_file(&part).map_err(|e| e.to_string())?);
        if got != sha || next != total {
            let _ = fs::remove_file(&part);
            return Err(format!(
                "the upload's sha256 is {got}, not {sha}; send it again"
            ));
        }
        fs::rename(&part, inc.join(format!("{sha}.addon"))).map_err(|e| e.to_string())?;
        Ok(json!({"next": next, "total": total, "done": true}))
    }

    /// Verifies and promotes a binary package streamed by `helios-api` into `.incoming/<sha>.addon`.
    fn stage_file(&self, sha: &str, staged_path: &str) -> Result<Value, String> {
        let sha = sha.trim().to_ascii_lowercase();
        if package::unhex32(&sha).is_none() {
            return Err("addon.stage_file: sha256 is 64 hex digits".into());
        }
        let src = Path::new(staged_path);
        if !src.is_file() {
            return Err(format!(
                "addon.stage_file: missing staged file {}",
                src.display()
            ));
        }
        let got = package::hex(&package::hash_file(src).map_err(|e| e.to_string())?);
        if got != sha {
            let _ = fs::remove_file(src);
            return Err(format!(
                "the upload's sha256 is {got}, not {sha}; send it again"
            ));
        }
        let inc = self.root.join(".incoming");
        fs::create_dir_all(&inc).map_err(|e| format!("{}: {e}", inc.display()))?;
        let dst = inc.join(format!("{sha}.addon"));
        if fs::rename(src, &dst).is_err() {
            let tmp = inc.join(format!("{sha}.stage.tmp"));
            fs::copy(src, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
            fs::rename(&tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
            let _ = fs::remove_file(src);
        }
        Ok(json!({"ok": true, "sha256": sha, "staged": true}))
    }

    /// Installs a staged package (`addon.upload`) or a file already in `.incoming`.
    pub fn install(&self, sha: &str) -> Result<Value, String> {
        if package::unhex32(sha).is_none() {
            return Err("addon.install: sha256 is 64 hex digits".into());
        }
        let staged = self.root.join(".incoming").join(format!("{sha}.addon"));
        if !staged.is_file() {
            return Err(format!("no uploaded package {}", &sha[..12]));
        }
        let res = self.install_file(&staged);
        let _ = fs::remove_file(&staged);
        res
    }

    pub fn install_file(&self, staged: &Path) -> Result<Value, String> {
        let keys = self.trusted();
        let v = if self.sys.security_on() {
            package::verify(staged, &keys)?
        } else {
            package::verify_open(staged, &keys)?
        };
        let checked = manifest::check(&v.manifest_text, &self.arch, &self.facts.family)?;
        let name = checked.manifest.addon.name.clone();
        let version = checked.manifest.addon.version.clone();
        package::check_signed_identity(&v, &name, &version)?;
        if let Some(p) = &v.page_text {
            page::check(p)?;
        } else if checked.manifest.page.kind() == "described" {
            return Err("not an add-on package: a described page needs page.toml".into());
        }
        let dir = self.dir(&name);
        let installed = self.current(&name);
        if let Some(cur) = &installed
            && let Ok(cv) = Semver::parse(cur)
            && checked.version < cv
        {
            return Err(format!(
                "{version} is older than the installed {cur}; use rollback"
            ));
        }
        if installed.is_none() && self.sys.resource_live(&format!("addon-{name}")) {
            return Err(format!(
                "the name {name} cannot be used: a program on the board already offers addon-{name}"
            ));
        }
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        set_mode(&dir, 0o755)?;
        let account = match self.account(&name) {
            Some(a) => a,
            None => {
                let used: BTreeSet<String> = self
                    .names()
                    .iter()
                    .filter_map(|n| self.account(n))
                    .collect();
                let a = self
                    .facts
                    .accounts
                    .pool
                    .iter()
                    .find(|a| !used.contains(*a))
                    .cloned()
                    .ok_or_else(|| format!("no add-on account is free ({} in use)", used.len()))?;
                write_atomic(&dir.join("account"), a.as_bytes())?;
                a
            }
        };

        // Unpack into a fresh directory, then swap it in.
        let fresh = dir.join(format!(".unpack-{version}"));
        let _ = fs::remove_dir_all(&fresh);
        package::unpack(&v, &fresh)?;
        let pkg = dir.join("package").join(format!(".{version}.new"));
        let _ = fs::remove_dir_all(&pkg);
        fs::create_dir_all(&pkg).map_err(|e| e.to_string())?;
        fs::write(pkg.join("addon.toml"), &v.manifest_text).map_err(|e| e.to_string())?;
        if let Some(p) = &v.page_text {
            fs::write(pkg.join("page.toml"), p).map_err(|e| e.to_string())?;
        }
        // The icons stay with the version they came with, so an update or a rollback shows that version's.
        for (_, file, _, bytes) in &v.icons {
            fs::write(pkg.join(file), bytes).map_err(|e| e.to_string())?;
        }
        fs::write(pkg.join("SHA256SUMS"), &v.sums).map_err(|e| e.to_string())?;
        fs::write(pkg.join("addon.sig"), &v.sig).map_err(|e| e.to_string())?;

        if installed.is_some() {
            self.bring_down(&name, installed.as_deref())?;
        }
        let target = dir.join(&version);
        let pkg_target = dir.join("package").join(&version);
        if target.exists() {
            let _ = fs::remove_dir_all(&target);
            let _ = fs::remove_dir_all(&pkg_target);
        }
        fs::rename(&fresh, &target).map_err(|e| e.to_string())?;
        fs::rename(&pkg, &pkg_target).map_err(|e| e.to_string())?;
        let old_prev = self.previous(&name);
        let new_prev = installed.clone().filter(|c| *c != version);
        set_link(&dir, "current", Some(&version))?;
        if new_prev.is_some() {
            set_link(&dir, "previous", new_prev.as_deref())?;
        }
        if let Some(op) = old_prev
            && Some(&op) != new_prev.as_ref()
            && op != version
            && new_prev.is_some()
        {
            let _ = fs::remove_dir_all(dir.join(&op));
            let _ = fs::remove_dir_all(dir.join("package").join(&op));
        }

        let state = self.state_dir(&name);
        fs::create_dir_all(&state).map_err(|e| e.to_string())?;
        if let Some((uid, gid)) = self.sys.account_ids(&account, &self.facts.accounts.group) {
            self.sys.chown(&state, uid, gid)?;
        }
        set_mode(&state, 0o750)?;
        let mut warnings = checked.warnings.clone();
        warnings.extend(self.migrate_settings(&name, &checked)?);
        if installed.is_none() {
            write_atomic(&dir.join("enabled"), b"")?;
        }
        let why = if self.enabled(&name) {
            self.bring_up(&name)?
        } else {
            None
        };
        Ok(json!({
            "name": name,
            "version": version,
            "previous": self.previous(&name),
            "state": self.item(&name)["state"],
            "why": why,
            "warnings": warnings,
            "signed_by": v.key_owner,
        }))
    }

    fn enable(&self, name: &str) -> Result<Value, String> {
        let n = self.known(name)?;
        write_atomic(&self.dir(&n).join("enabled"), b"")?;
        let why = self.bring_up(&n)?;
        let mut item = self.item(&n);
        if why.is_some() {
            item["why"] = json!(why);
        }
        Ok(item)
    }

    fn disable(&self, name: &str) -> Result<Value, String> {
        let n = self.known(name)?;
        let _ = fs::remove_file(self.dir(&n).join("enabled"));
        self.bring_down(&n, None)?;
        Ok(self.item(&n))
    }

    fn remove(&self, name: &str, keep_state: bool) -> Result<Value, String> {
        let n = self.known(name)?;
        self.bring_down(&n, None)?;
        let dir = self.dir(&n);
        let rd = fs::read_dir(&dir).map_err(|e| e.to_string())?;
        for e in rd.flatten() {
            if keep_state && e.file_name() == "state" {
                continue;
            }
            let p = e.path();
            let r = if e.file_type().is_ok_and(|t| t.is_dir()) {
                fs::remove_dir_all(&p)
            } else {
                fs::remove_file(&p)
            };
            r.map_err(|err| format!("{}: {err}", p.display()))?;
        }
        if !keep_state {
            let _ = fs::remove_dir(&dir);
        }
        Ok(json!({"name": n, "state_kept": keep_state}))
    }

    fn rollback(&self, name: &str) -> Result<Value, String> {
        let n = self.known(name)?;
        let prev = self
            .previous(&n)
            .ok_or_else(|| format!("{n} has no previous version to return to"))?;
        let cur = self.current(&n).unwrap_or_default();
        self.manifest_of(&n, &prev)?;
        self.bring_down(&n, Some(&cur))?;
        let dir = self.dir(&n);
        set_link(&dir, "current", Some(&prev))?;
        set_link(&dir, "previous", Some(&cur))?;
        let m = self.manifest_of(&n, &prev)?;
        let mut warnings = self.migrate_settings(&n, &m)?;
        let why = if self.enabled(&n) {
            self.bring_up(&n)?
        } else {
            None
        };
        warnings.extend(m.warnings);
        Ok(
            json!({"name": n, "version": prev, "previous": cur, "state": self.item(&n)["state"], "why": why, "warnings": warnings}),
        )
    }

    fn verify(&self, name: &str) -> Result<Value, String> {
        let n = self.known(name)?;
        let ver = self.current(&n).unwrap_or_default();
        let mut bad = package::verify_tree(&self.dir(&n).join(&ver))?;
        if self.signer(&n, &ver).is_none() {
            bad.push("addon.sig".into());
        }
        Ok(json!({"ok": bad.is_empty(), "bad": bad}))
    }

    /// The owner of the key that signed an installed version: the kept signature over the kept sums, with today's
    /// keys.
    fn signer(&self, name: &str, version: &str) -> Option<String> {
        let pkg = self.dir(name).join("package").join(version);
        let sums = fs::read(pkg.join("SHA256SUMS")).ok()?;
        let sig = fs::read(pkg.join("addon.sig")).ok()?;
        signer(&self.trusted(), name, version, &sums, &sig).map(|key| key.owner.clone())
    }

    /// Why the board's security switch keeps an add-on from running: it is on, and no key the board trusts signed this
    /// version.
    fn refused(&self, name: &str, version: &str) -> Option<String> {
        (self.sys.security_on() && self.signer(name, version).is_none()).then(|| UNKNOWN.to_owned())
    }

    /// The security switch as it is now: one just turned on stops the add-ons it refuses, and one turned off starts
    /// them. Answers what it did.
    pub fn look_at_security(&self) -> Vec<String> {
        let on = self.sys.security_on();
        if self.secured.replace(on) == on {
            return Vec::new();
        }
        self.start_each(&self.trusted_by_none())
    }

    /// The enabled add-ons no key the board trusts signed.
    fn trusted_by_none(&self) -> Vec<String> {
        let mut names = self.names();
        names.retain(|n| {
            let version = self.current(n).unwrap_or_default();
            self.enabled(n) && self.signer(n, &version).is_none()
        });
        names
    }

    /// Starts each of `names`, or stops it when the switch and the keys say so now.
    fn start_each(&self, names: &[String]) -> Vec<String> {
        names.iter().map(|n| self.start(n)).collect()
    }

    fn keys_file(&self) -> PathBuf {
        self.root.join(".keys")
    }

    /// The keys the board's users added.
    fn own_keys(&self) -> Vec<TrustedKey> {
        package::parse_keys(&fs::read_to_string(self.keys_file()).unwrap_or_default())
    }

    /// Every key the board trusts: the image's, and those its users added.
    fn trusted(&self) -> Vec<TrustedKey> {
        let mut keys = self.keys.clone();
        keys.extend(self.own_keys());
        keys
    }

    fn keys_list(&self) -> Value {
        let row = |k: &TrustedKey, added: bool| json!({"id": package::hex(&k.id), "public_key": package::hex(&k.public), "owner": k.owner, "added": added});
        let image = self.keys.iter().map(|k| row(k, false));
        let own = self.own_keys();
        json!({"keys": image.chain(own.iter().map(|k| row(k, true))).collect::<Vec<_>>()})
    }

    fn keys_add(&self, public_key: &str, owner: &str) -> Result<Value, String> {
        let public = package::unhex32(public_key)
            .ok_or("addon.keys.add: a public key is 64 hex digits (an Ed25519 key's)")?;
        ed25519_dalek::VerifyingKey::from_bytes(&public)
            .map_err(|_| "addon.keys.add: that is not an Ed25519 public key")?;
        let owner = owner.trim();
        if owner.is_empty() || owner.len() > 64 || owner.chars().any(char::is_control) {
            return Err("addon.keys.add: the owner is 1 to 64 characters, on one line".into());
        }
        if self.trusted().iter().any(|k| k.public == public) {
            return Err("addon.keys.add: the board already trusts that key".into());
        }
        let mut own = self.own_keys();
        own.extend(package::parse_keys(&format!("{public_key} {owner}")));
        self.keys_keep(&own)
    }

    fn keys_remove(&self, public_key: &str) -> Result<Value, String> {
        let public = package::unhex32(public_key)
            .ok_or("addon.keys.remove: a public key is 64 hex digits (an Ed25519 key's)")?;
        let mut own = self.own_keys();
        let had = own.len();
        own.retain(|k| k.public != public);
        if own.len() == had {
            return Err("addon.keys.remove: not a key that was added to this board".into());
        }
        self.keys_keep(&own)
    }

    /// Keeps `own` as the keys the board's users added, and has the add-ons this is about start or stop.
    fn keys_keep(&self, own: &[TrustedKey]) -> Result<Value, String> {
        let before = self.trusted_by_none();
        let text: String = own
            .iter()
            .map(|k| format!("{} {}\n", package::hex(&k.public), k.owner))
            .collect();
        fs::create_dir_all(&self.root).map_err(|e| format!("{}: {e}", self.root.display()))?;
        write_atomic(&self.keys_file(), text.as_bytes())?;
        if self.sys.security_on() {
            let after = self.trusted_by_none();
            let changed: Vec<String> = self
                .names()
                .into_iter()
                .filter(|n| before.contains(n) != after.contains(n))
                .collect();
            self.start_each(&changed);
        }
        Ok(self.keys_list())
    }

    fn describe(&self, name: &str) -> Result<Value, String> {
        let n = self.known(name)?;
        let ver = self.current(&n).unwrap_or_default();
        let m = self.manifest_of(&n, &ver)?;
        let item = self.item(&n);
        let page = self.page_of(&n, &ver);
        Ok(json!({
            "name": n,
            "title": m.manifest.addon.title,
            "version": ver,
            "state": item["state"],
            "page_kind": m.manifest.page.kind(),
            "page_placement": m.manifest.page.placement(),
            "page": page.as_ref().map(|p| p.0.json.clone()),
            "page_sha256": page.as_ref().map(|p| p.1.clone()),
            "calls": page.map(|p| p.0.calls).unwrap_or_default(),
            "url": item["url"],
            "settings": m.manifest.setting,
            "policy": {
                "read": m.manifest.policy.read, "write": m.manifest.policy.write, "destructive": m.manifest.policy.destructive,
            },
            "nt4_fragment": m.manifest.nt4.fragment,
        }))
    }

    fn settings_get(&self, name: &str) -> Result<Value, String> {
        let n = self.known(name)?;
        let m = self.manifest_of(&n, &self.current(&n).unwrap_or_default())?;
        let values = read_json(&self.settings_file(&n));
        Ok(json!({
            "name": n,
            "settings": m.manifest.setting.iter().map(|s| json!({"declared": s, "value": values.get(&s.key)})).collect::<Vec<_>>(),
        }))
    }

    fn settings_set(&self, name: &str, values: &Value) -> Result<Value, String> {
        let n = self.known(name)?;
        let ver = self.current(&n).unwrap_or_default();
        let m = self.manifest_of(&n, &ver)?;
        let obj = values
            .as_object()
            .ok_or("addon.settings.set: `values` is an object of key to value")?;
        let mut cur = read_json(&self.settings_file(&n));
        if !cur.is_object() {
            cur = json!({});
        }
        let mut restart = false;
        for (k, v) in obj {
            let decl = m
                .manifest
                .setting
                .iter()
                .find(|s| &s.key == k)
                .ok_or_else(|| format!("{n} has no setting {k}"))?;
            manifest::check_setting_value(decl, v).map_err(|e| format!("setting {k}: {e}"))?;
            restart |= decl.restart && cur[k] != *v;
            cur[k] = v.clone();
        }
        write_atomic(
            &self.settings_file(&n),
            serde_json::to_string_pretty(&cur)
                .unwrap_or_default()
                .as_bytes(),
        )?;
        // One that is yet to start late reads them when it does.
        let late = self.starts.borrow().late(&n).is_some();
        if self.enabled(&n) && !late && self.item(&n)["state"] != "needs_update" {
            let claims = read_json(&self.claims_file(&n));
            self.write_config(&n, &claims)?;
            self.deliver(&n, &m, restart)?;
        }
        self.settings_get(&n)
    }

    fn claims_get(&self, name: Option<&str>) -> Result<Value, String> {
        let names = match name {
            Some(n) => vec![self.known(n)?],
            None => self.names(),
        };
        let mut rows = Vec::new();
        for n in names {
            for (k, c) in read_json(&self.claims_file(&n))
                .as_object()
                .into_iter()
                .flatten()
            {
                let mut r = c.clone();
                r["addon"] = json!(n);
                r["name"] = json!(k);
                rows.push(r);
            }
        }
        Ok(json!({"claims": rows}))
    }

    fn claims_set(
        &self,
        name: &str,
        claim: &str,
        value: Value,
        take: bool,
    ) -> Result<Value, String> {
        let n = self.known(name)?;
        let mut claims = read_json(&self.claims_file(&n));
        let entry = claims
            .get(claim)
            .cloned()
            .ok_or_else(|| format!("{n} has no claim {claim}"))?;
        let kind = entry["kind"].as_str().unwrap_or("").to_owned();
        let proto = entry["proto"].as_str().unwrap_or("tcp").to_owned();
        let value = if value.is_null() {
            entry["prefer"].clone()
        } else {
            value
        };
        if entry["exact"] == true && value != entry["prefer"] {
            return Err(format!("{claim} must be {}", entry["prefer"]));
        }
        let want = Want {
            key: claim.into(),
            kind: kind.clone(),
            proto: proto.clone(),
            prefer: entry["prefer"].clone(),
            exact: entry["exact"] == true,
            needed: entry["needed"] == true,
        };
        let held = self.held(&n);
        let listening = self.sys.listening_ports();
        let own: BTreeSet<u16> = entry["value"]
            .as_u64()
            .map(|p| p as u16)
            .into_iter()
            .collect();
        let mut taken_from = None;
        match self.holder(&want, &value, &held, &listening, &own) {
            None => {}
            Some(h) if h == "the board" => return Err(format!("{value} is the board's own")),
            Some(h) if take => taken_from = Some(h),
            Some(h) => return Err(format!("{value} is held by {h}; take it to move it")),
        }
        claims[claim]["value"] = value;
        claims[claim]["met"] = json!(true);
        if let Some(o) = claims[claim].as_object_mut() {
            o.remove("holder");
            o.remove("unmet_by_user");
        }
        write_atomic(
            &self.claims_file(&n),
            serde_json::to_string_pretty(&claims)
                .unwrap_or_default()
                .as_bytes(),
        )?;
        if let Some(h) = taken_from {
            // The holder's claim becomes unmet and stays so; the holder stops if the claim is needed.
            let mut theirs = read_json(&self.claims_file(&h));
            for (_, c) in theirs.as_object_mut().into_iter().flatten() {
                if c["met"] == true
                    && slot(
                        c["kind"].as_str().unwrap_or(""),
                        c["proto"].as_str().unwrap_or("tcp"),
                        &c["value"],
                    ) == slot(&kind, &proto, &claims[claim]["value"])
                {
                    c["met"] = json!(false);
                    c["holder"] = json!(n);
                    c["unmet_by_user"] = json!(true);
                    c.as_object_mut().map(|o| o.remove("value"));
                }
            }
            write_atomic(
                &self.claims_file(&h),
                serde_json::to_string_pretty(&theirs)
                    .unwrap_or_default()
                    .as_bytes(),
            )?;
            if self.enabled(&h) {
                self.bring_up(&h)?;
            }
        }
        if self.enabled(&n) {
            self.bring_up(&n)?;
        }
        self.claims_get(Some(&n))
    }

    /// Stores the add-on's NT rules, each under a table it holds by claim. Sending them to Orion is
    /// helios-api's (it has the board's Orion session); this answers what to send.
    fn nt4_set(&self, name: &str, args: &Value) -> Result<Value, String> {
        let n = self.known(name)?;
        let version = self.current(&n).unwrap_or_default();
        if !self.manifest_of(&n, &version)?.manifest.nt4.fragment {
            return Err(format!(
                "{n} sets no NT4 fragment: its addon.toml has no `[nt4] fragment = true`"
            ));
        }
        let tables: Vec<String> = read_json(&self.claims_file(&n))
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, c)| c["kind"] == "nt-table" && c["met"] == true)
            .filter_map(|(_, c)| c["value"].as_str().map(str::to_owned))
            .collect();
        let rules = |k: &str| -> Result<Vec<String>, String> {
            let list: Vec<String> = args
                .get(k)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            for r in &list {
                let nt = r.rsplit_once('@').map(|x| x.1).unwrap_or("");
                if !tables.iter().any(|t| nt.starts_with(&format!("/{t}/"))) {
                    return Err(format!(
                        "{r}: its name is not under a table {n} holds ({})",
                        tables.join(", ")
                    ));
                }
            }
            Ok(list)
        };
        let publish = rules("publish")?;
        // A field that changes per frame or per result is marked `*` and goes at once; an unmarked one waits for
        // the gateway's period (100 ms by default), so the add-on names it in `on_period` with the reason.
        let on_period = args.get("on_period").and_then(Value::as_object);
        for r in &publish {
            if r.starts_with('*') {
                continue;
            }
            let field = r.split('=').next().unwrap_or_default();
            let reason = on_period
                .and_then(|o| o.get(field))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if reason.trim().is_empty() {
                return Err(format!(
                    "{r}: not marked `*` (sent as it changes) and not named in `on_period` with the reason it may \
                     wait for the gateway's period"
                ));
            }
        }
        let frag =
            json!({"owner": format!("addon-{n}"), "publish": publish, "accept": rules("accept")?});
        write_atomic(&self.dir(&n).join("nt4.json"), frag.to_string().as_bytes())?;
        Ok(frag)
    }

    /// The NT4 fragments helios-api holds on the gateway: one for each enabled add-on whose manifest says
    /// `[nt4] fragment = true` and that has set its rules. An add-on missing here (disabled, removed, or no
    /// longer saying so) has its fragment withdrawn by helios-api.
    fn nt4_fragments(&self) -> Value {
        let list: Vec<Value> = self
            .names()
            .into_iter()
            .filter(|n| self.enabled(n))
            .filter(|n| {
                let v = self.current(n).unwrap_or_default();
                self.manifest_of(n, &v)
                    .is_ok_and(|m| m.manifest.nt4.fragment)
            })
            .map(|n| read_json(&self.dir(&n).join("nt4.json")))
            .filter(|f| f["owner"].is_string())
            .collect();
        Value::Array(list)
    }
}

fn set_mode(p: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", p.display()))
}

/// Why an add-on is not run with the security switch on.
const UNKNOWN: &str = "no key this board trusts signed it, and the board's security switch is on";

/// The key of `keys` whose signature `sig` is over the package's sums.
fn signer<'k>(
    keys: &'k [TrustedKey],
    name: &str,
    version: &str,
    sums: &[u8],
    sig: &[u8],
) -> Option<&'k TrustedKey> {
    use ed25519_dalek::{Signature, VerifyingKey};
    if sig.len() != package::SIG_LEN || &sig[..8] != b"LMNSSIG1" {
        return None;
    }
    let key = keys.iter().find(|k| k.id[..] == sig[12..44])?;
    let public = VerifyingKey::from_bytes(&key.public).ok()?;
    let signature = Signature::from_bytes(sig[44..108].try_into().ok()?);
    public
        .verify_strict(&package::signed_message(name, version, sums), &signature)
        .is_ok()
        .then_some(key)
}

#[cfg(test)]
mod tests;
