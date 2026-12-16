use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use super::*;
use crate::package::tests::{
    ICON_SVG, SEED, icon_png, keys, sample, sample_icons, sample_with, scratch,
};

#[derive(Default)]
struct Fake {
    active: RefCell<BTreeSet<String>>,
    dropins: RefCell<BTreeMap<String, String>>,
    /// Whether the last start was waited for.
    waited: RefCell<bool>,
    mdns: RefCell<BTreeMap<String, Vec<String>>>,
    listening: BTreeSet<u16>,
    live: BTreeSet<String>,
    /// This boot's id, and whether it has finished.
    boot: String,
    good: RefCell<bool>,
    secure: RefCell<bool>,
    /// The cameras, when not these two: cam0 and cam1.
    cameras: RefCell<Option<Vec<String>>>,
    restarts: RefCell<usize>,
}

impl System for Fake {
    fn write_units(&self, units: &[UnitSpec]) -> Result<(), String> {
        for u in units {
            self.dropins
                .borrow_mut()
                .insert(u.unit.clone(), u.dropin.clone());
        }
        Ok(())
    }
    fn remove_units(&self, units: &[String]) -> Result<(), String> {
        for u in units {
            self.dropins.borrow_mut().remove(u);
        }
        Ok(())
    }
    fn stop(&self, units: &[String]) -> Result<(), String> {
        for u in units {
            self.active.borrow_mut().remove(u);
        }
        Ok(())
    }
    fn restart(&self, units: &[String], wait: bool) -> Result<(), String> {
        self.active.borrow_mut().extend(units.iter().cloned());
        *self.waited.borrow_mut() = wait;
        *self.restarts.borrow_mut() += 1;
        Ok(())
    }
    fn signal_hup(&self, _: &[String]) -> Result<(), String> {
        Ok(())
    }
    fn unit_state(&self, unit: &str) -> String {
        if self.active.borrow().contains(unit) {
            "active"
        } else {
            "inactive"
        }
        .into()
    }
    fn journal(&self, units: &[String], _: u32) -> Result<String, String> {
        Ok(units.join(","))
    }
    fn mdns(&self, addon: &str, aliases: &[String]) -> Result<(), String> {
        self.mdns
            .borrow_mut()
            .insert(addon.into(), aliases.to_vec());
        Ok(())
    }
    fn listening_ports(&self) -> BTreeSet<u16> {
        self.listening.clone()
    }
    fn hostname(&self) -> String {
        "raze-test".into()
    }
    fn cameras(&self) -> Vec<String> {
        let two = || vec!["cam0".into(), "cam1".into()];
        self.cameras.borrow().clone().unwrap_or_else(two)
    }
    fn account_ids(&self, _: &str, _: &str) -> Option<(u32, u32)> {
        Some((960, 960))
    }
    fn chown(&self, _: &Path, _: u32, _: u32) -> Result<(), String> {
        Ok(())
    }
    fn resource_live(&self, r: &str) -> bool {
        self.live.contains(r)
    }
    fn boot_id(&self) -> String {
        self.boot.clone()
    }
    fn boot_good(&self) -> bool {
        *self.good.borrow()
    }
    fn security_on(&self) -> bool {
        *self.secure.borrow()
    }
}

fn facts(board_api: &str) -> BoardFacts {
    toml::from_str(&format!(
        "family = \"raze\"\n[interfaces]\nboard-api = \"{board_api}\"\naddon-format = \"1.0\"\naddon-page = \"1.0\"\n\
         [accounts]\npool = [\"helios-addon-1\", \"helios-addon-2\"]\ngroup = \"helios-addons\"\n\
         [reserved]\nports = [5800, 5810]\nnt-tables = [\"helios\"]\n"
    ))
    .unwrap()
}

fn store(dir: &Path, sys: Fake) -> Store<Fake> {
    Store {
        root: dir.join("addons"),
        run_dir: dir.join("run"),
        keys: keys(),
        secured: Default::default(),
        facts: facts("1.0"),
        arch: "aarch64".into(),
        sys,
        starts: Starts::new(&dir.join("addons")).into(),
        seen: Default::default(),
    }
}

fn stage(s: &Store<Fake>, pkg: &Path) -> String {
    let sha = crate::package::hex(&crate::package::hash_file(pkg).unwrap());
    let inc = s.root.join(".incoming");
    fs::create_dir_all(&inc).unwrap();
    fs::copy(pkg, inc.join(format!("{sha}.addon"))).unwrap();
    sha
}

fn install(s: &Store<Fake>, pkg: &Path) -> Result<Value, String> {
    let sha = stage(s, pkg);
    s.call("addon.install", &json!({"sha256": sha}))
}

#[test]
fn install_runs_with_claims_config_and_units() {
    let d = scratch("store-install");
    let s = store(&d, Fake::default());
    let r = install(&s, &sample(&d, "0.1.0")).unwrap();
    assert_eq!(r["state"], "running", "{r}");
    let item = &s.call("addon.list", &json!({})).unwrap()[0];
    assert_eq!(item["account"], "helios-addon-1");
    assert!(r["signed_by"].is_string(), "{r}");
    assert_eq!(item["signed_by"], r["signed_by"]);
    assert_eq!(item["page"], "described");
    assert!(item["page_sha256"].is_string());
    let claims: BTreeMap<String, Value> = item["claims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap().to_owned(), c["value"].clone()))
        .collect();
    assert_eq!(claims["table@cam0"], "limelight-cam0");
    assert_eq!(claims["table@cam1"], "limelight-cam1");
    assert_eq!(claims["default-table"], "limelight");
    let unit = "helios-addon@robot-keys_main.service";
    let dropin = s.sys.dropins.borrow()[unit].clone();
    assert!(dropin.contains("User=helios-addon-1"), "{dropin}");
    assert!(dropin.contains("SupplementaryGroups=orion"));
    assert!(dropin.contains("robot-keys/current/bin/robot-keys\" \"--config\""));
    assert!(dropin.contains("HELIOS_CLAIM_TABLE_CAM0=limelight-cam0"));
    assert!(!dropin.contains("AF_INET"), "no network: {dropin}");
    assert!(!dropin.contains("Type=") && *s.sys.waited.borrow());
    let config = fs::read_to_string(d.join("run/robot-keys/config.toml")).unwrap();
    assert!(
        config.contains("default-table = \"limelight\"") && config.contains("json_default = false"),
        "{config}"
    );
    // The tree is in place and checks.
    assert_eq!(
        s.call("addon.verify", &json!({"name": "robot-keys"}))
            .unwrap()["ok"],
        true
    );
    let desc = s
        .call("addon.describe", &json!({"name": "robot-keys"}))
        .unwrap();
    assert_eq!(desc["page_kind"], "described");
    assert!(desc["calls"].as_array().unwrap().len() >= 8);
    let _ = fs::remove_dir_all(&d);
}

/// An add-on starts before Styx has the cameras, and has them all the same; one that comes or goes is told to it, and
/// keeps the table the user chose.
#[test]
fn cameras_outlive_a_restart_and_are_told_as_they_change() {
    let d = scratch("store-cameras-change");
    let of = |list: &[&str]| Some(list.iter().map(|c| (*c).to_owned()).collect());
    let config = || fs::read_to_string(d.join("run/robot-keys/config.toml")).unwrap();
    let s = store(&d, Fake::default());
    install(&s, &sample(&d, "0.1.0")).unwrap();
    let table = json!({"name": "robot-keys", "claim": "table@cam1", "value": "back"});
    s.call("addon.claims.set", &table).unwrap();
    assert!(s.look_at_cameras().is_none(), "not before two looks agree");
    s.look_at_cameras().unwrap();
    assert!(s.look_at_cameras().is_none(), "once");

    // A restart: Styx has no camera yet, and then the same ones.
    fs::remove_dir_all(d.join("run")).unwrap();
    let s = store(&d, Fake::default());
    *s.sys.cameras.borrow_mut() = of(&[]);
    s.boot();
    assert!(config().contains("\"cam0\", \"cam1\""), "{}", config());
    assert!(
        config().contains("\"table@cam1\" = \"back\""),
        "{}",
        config()
    );
    for _ in 0..3 {
        assert!(s.look_at_cameras().is_none());
    }
    *s.sys.cameras.borrow_mut() = None;
    for _ in 0..3 {
        assert!(s.look_at_cameras().is_none());
    }

    // One goes, and its table with it; the add-on takes the change without a restart.
    *s.sys.cameras.borrow_mut() = of(&["cam0"]);
    s.look_at_cameras();
    assert!(s.look_at_cameras().unwrap().contains("robot-keys told"));
    assert!(config().contains("cameras = [\"cam0\"]"), "{}", config());
    // It is back.
    *s.sys.cameras.borrow_mut() = None;
    s.look_at_cameras();
    s.look_at_cameras().unwrap();
    assert!(
        config().contains("\"table@cam1\" = \"back\""),
        "{}",
        config()
    );
    assert_eq!(*s.sys.restarts.borrow(), 1, "it watches its configuration");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn a_camera_is_held_for_the_add_on_it_is_given_to() {
    let d = scratch("store-cameras");
    let s = store(&d, Fake::default());
    let pkg = sample_with(&d, "0.1.0", |m| {
        m.replace("groups = [\"orion\"]", "groups = [\"styx\"]")
    });
    install(&s, &pkg).unwrap();
    let give = |cameras: &[&str]| {
        s.call(
            "addon.cameras.set",
            &json!({"name": "robot-keys", "cameras": cameras}),
        )
    };
    assert!(s.held_cameras().is_empty());
    give(&["lemnos:cam0-sensor"]).unwrap();
    let held = s.held_cameras();
    assert_eq!(held["lemnos:cam0-sensor"].uid, 960);
    assert_eq!(held["lemnos:cam0-sensor"].name, "robot-keys");
    let item = &s.call("addon.list", &json!({})).unwrap()[0];
    assert_eq!(item["takes_cameras"], json!(true));
    assert_eq!(item["cameras"], json!(["lemnos:cam0-sensor"]));
    // A name that would be more than one word to Styx is refused, and changes nothing.
    assert!(give(&["cam0 0 root"]).is_err());
    assert_eq!(s.held_cameras().len(), 1);
    // A stopped add-on holds none; started again, it has its own back.
    s.call("addon.disable", &json!({"name": "robot-keys"}))
        .unwrap();
    assert!(s.held_cameras().is_empty());
    s.call("addon.enable", &json!({"name": "robot-keys"}))
        .unwrap();
    assert_eq!(s.held_cameras().len(), 1);
    give(&[]).unwrap();
    assert!(s.held_cameras().is_empty());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn non_styx_addon_reports_takes_cameras_false_and_refuses_cameras_set() {
    let d = scratch("store-no-cameras");
    let s = store(&d, Fake::default());
    // Default sample add-on only asks for `groups = ["orion"]` (like Limelight).
    install(&s, &sample(&d, "0.1.0")).unwrap();
    let item = &s.call("addon.list", &json!({})).unwrap()[0];
    assert_eq!(item["takes_cameras"], json!(false));
    let err = s
        .call(
            "addon.cameras.set",
            &json!({"name": "robot-keys", "cameras": ["lemnos:cam0-sensor"]}),
        )
        .unwrap_err();
    assert!(
        err.contains("does not take direct camera ownership"),
        "{err}"
    );
    // Clearing to empty remains allowed.
    s.call(
        "addon.cameras.set",
        &json!({"name": "robot-keys", "cameras": []}),
    )
    .unwrap();
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn update_rollback_older_and_state_survive() {
    let d = scratch("store-update");
    let s = store(&d, Fake::default());
    install(&s, &sample(&d, "0.1.0")).unwrap();
    fs::write(d.join("addons/robot-keys/state/kept"), b"slot table").unwrap();
    s.call(
        "addon.settings.set",
        &json!({"name": "robot-keys", "values": {"boot_slot": 3}}),
    )
    .unwrap();
    let r = install(&s, &sample(&d, "0.2.0")).unwrap();
    assert_eq!(
        (r["version"].as_str(), r["previous"].as_str()),
        (Some("0.2.0"), Some("0.1.0"))
    );
    assert_eq!(
        fs::read(d.join("addons/robot-keys/state/kept")).unwrap(),
        b"slot table"
    );
    let st = s
        .call("addon.settings.get", &json!({"name": "robot-keys"}))
        .unwrap();
    assert!(
        st["settings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["declared"]["key"] == "boot_slot" && x["value"] == 3)
    );
    // Older over newer is refused; rollback is the way.
    assert_eq!(
        install(&s, &sample(&d, "0.1.0")).unwrap_err(),
        "0.1.0 is older than the installed 0.2.0; use rollback"
    );
    let r = s
        .call("addon.rollback", &json!({"name": "robot-keys"}))
        .unwrap();
    assert_eq!(
        (
            r["version"].as_str(),
            r["previous"].as_str(),
            r["state"].as_str()
        ),
        (Some("0.1.0"), Some("0.2.0"), Some("running"))
    );
    // A third version drops the oldest kept one.
    install(&s, &sample(&d, "0.3.0")).unwrap();
    assert!(
        !d.join("addons/robot-keys/0.2.0").exists() || !d.join("addons/robot-keys/0.1.0").exists()
    );
    assert_eq!(
        s.call("addon.list", &json!({})).unwrap()[0]["previous"],
        "0.1.0"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tampered_package_changes_nothing() {
    let d = scratch("store-tamper");
    let s = store(&d, Fake::default());
    install(&s, &sample(&d, "0.1.0")).unwrap();
    let p = sample(&d, "0.2.0");
    let mut b = fs::read(&p).unwrap();
    let i = b.windows(12).position(|w| w == b"robot-keys\"\n").unwrap();
    b[i] = b'R';
    fs::write(&p, &b).unwrap();
    assert!(install(&s, &p).is_err());
    let item = &s.call("addon.list", &json!({})).unwrap()[0];
    assert_eq!(
        (item["version"].as_str(), item["state"].as_str()),
        (Some("0.1.0"), Some("running"))
    );
    assert!(!d.join("addons/robot-keys/0.2.0").exists());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn disable_enable_remove() {
    let d = scratch("store-remove");
    let s = store(&d, Fake::default());
    install(&s, &sample(&d, "0.1.0")).unwrap();
    let unit = "helios-addon@robot-keys_main.service";
    assert_eq!(
        s.call("addon.disable", &json!({"name": "robot-keys"}))
            .unwrap()["state"],
        "stopped"
    );
    assert!(!s.sys.active.borrow().contains(unit) && !s.sys.dropins.borrow().contains_key(unit));
    // Disabled stays disabled across a boot.
    assert!(s.boot().is_empty());
    assert_eq!(
        s.call("addon.enable", &json!({"name": "robot-keys"}))
            .unwrap()["state"],
        "running"
    );
    s.call("addon.remove", &json!({"name": "robot-keys"}))
        .unwrap();
    assert!(
        s.call("addon.list", &json!({}))
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        d.join("addons/robot-keys/state").is_dir() && !d.join("addons/robot-keys/current").exists()
    );
    // Reinstalled, it gets its state back and the account is free again.
    install(&s, &sample(&d, "0.1.0")).unwrap();
    assert_eq!(
        s.call("addon.list", &json!({})).unwrap()[0]["account"],
        "helios-addon-1"
    );
    s.call(
        "addon.remove",
        &json!({"name": "robot-keys", "keep_state": false}),
    )
    .unwrap();
    assert!(!d.join("addons/robot-keys").exists());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn interface_major_bump_is_needs_update_naming_it() {
    let d = scratch("store-iface");
    let mut s = store(&d, Fake::default());
    install(&s, &sample(&d, "0.1.0")).unwrap();
    // A minor release: untouched.
    s.facts = facts("1.7");
    assert_eq!(s.boot(), vec!["robot-keys: started"]);
    // A major release of an interface it names.
    s.facts = facts("2.0");
    assert_eq!(
        s.boot(),
        vec!["robot-keys: not started: needs board-api ^1.0; this board has 2.0"]
    );
    let item = &s.call("addon.list", &json!({})).unwrap()[0];
    assert_eq!(item["state"], "needs_update");
    let _ = fs::remove_dir_all(&d);
}

/// A second add-on with an exact claim another holds installs unmet, and the user moves it.
#[test]
fn exact_claim_held_installs_unmet_then_taken() {
    let d = scratch("store-claims");
    let s = store(&d, Fake::default());
    install(&s, &sample(&d, "0.1.0")).unwrap();
    // A second add-on, built from the same tree under another name, wants `limelight` exactly too.
    let tree = d.join("tree-0.1.0");
    let man = include_str!("../../testdata/robot-keys/addon.toml")
        .replace("name = \"robot-keys\"", "name = \"other-keys\"");
    let pkg = crate::package::build(
        "other-keys",
        "0.1.0",
        &[
            ("addon.toml", man.into_bytes()),
            (
                "page.toml",
                include_bytes!("../../testdata/robot-keys/page.toml").to_vec(),
            ),
        ],
        &tree,
        &SEED,
    )
    .unwrap();
    let p = d.join("other.addon");
    fs::write(&p, pkg).unwrap();
    let r = install(&s, &p).unwrap();
    assert_eq!(r["state"], "running", "the claim is optional: {r}");
    let claims = s
        .call("addon.claims.get", &json!({"name": "other-keys"}))
        .unwrap();
    let dt = claims["claims"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "default-table")
        .unwrap()
        .clone();
    assert_eq!(
        (dt["met"].as_bool(), dt["holder"].as_str()),
        (Some(false), Some("robot-keys"))
    );
    // Flexible per-camera tables moved aside.
    let t0 = claims["claims"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "table@cam0")
        .unwrap()
        .clone();
    assert_eq!(t0["value"], "limelight-cam0-2");
    // Not without `take`; with it, the holder's claim becomes unmet and stays so.
    assert!(
        s.call(
            "addon.claims.set",
            &json!({"name": "other-keys", "claim": "default-table"})
        )
        .unwrap_err()
        .contains("held by robot-keys")
    );
    s.call(
        "addon.claims.set",
        &json!({"name": "other-keys", "claim": "default-table", "take": true}),
    )
    .unwrap();
    let theirs = s
        .call("addon.claims.get", &json!({"name": "robot-keys"}))
        .unwrap();
    let dt = theirs["claims"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "default-table")
        .unwrap()
        .clone();
    assert_eq!(
        (dt["met"].as_bool(), dt["holder"].as_str()),
        (Some(false), Some("other-keys"))
    );
    s.boot();
    let theirs = s
        .call("addon.claims.get", &json!({"name": "robot-keys"}))
        .unwrap();
    assert!(
        theirs["claims"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "default-table" && c["met"] == false)
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn upload_in_chunks() {
    let d = scratch("store-upload");
    let s = store(&d, Fake::default());
    let p = sample(&d, "0.1.0");
    let bytes = fs::read(&p).unwrap();
    let sha = crate::package::hex(&crate::package::sha256(&bytes));
    let mut off = 0;
    for ch in bytes.chunks(40 << 10) {
        let r = s.call("addon.upload", &json!({"sha256": sha, "offset": off, "total": bytes.len(), "data_base64": crate::b64::encode(ch)})).unwrap();
        off += ch.len();
        assert_eq!(r["next"], off);
    }
    assert_eq!(
        s.call("addon.install", &json!({"sha256": sha})).unwrap()["state"],
        "running"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn live_resource_name_refused() {
    let d = scratch("store-live");
    let s = store(
        &d,
        Fake {
            live: ["addon-robot-keys".to_owned()].into(),
            ..Fake::default()
        },
    );
    assert!(
        install(&s, &sample(&d, "0.1.0"))
            .unwrap_err()
            .starts_with("the name robot-keys cannot be used")
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn nt4_fragment_needs_the_manifest_and_a_claimed_table() {
    let d = scratch("store-nt4");
    // Without `[nt4] fragment = true` an add-on sets no fragment.
    let s = store(&d, Fake::default());
    let plain = sample_with(&d, "0.1.0", |m| m.replace("[nt4]\nfragment = true", ""));
    install(&s, &plain).unwrap();
    let rule = "*helios-raze-x.detections:json=string@/limelight/json";
    let err = s
        .call(
            "addon.nt4.set",
            &json!({"name": "robot-keys", "publish": [rule]}),
        )
        .unwrap_err();
    assert!(err.contains("[nt4] fragment = true"), "{err}");
    assert_eq!(s.call("nt4.fragments", &json!({})).unwrap(), json!([]));
    s.call(
        "addon.remove",
        &json!({"name": "robot-keys", "keep_state": false}),
    )
    .unwrap();

    // With it: a rule under a table it holds is kept, one under another table is refused whole.
    install(&s, &sample(&d, "0.2.0")).unwrap();
    let err = s
        .call(
            "addon.nt4.set",
            &json!({"name": "robot-keys", "publish": [rule, "x.y:json=string@/SmartDashboard/y"]}),
        )
        .unwrap_err();
    assert!(err.contains("not under a table robot-keys holds"), "{err}");
    // A field not marked `*` waits for the gateway's period, so it is named with the reason or refused.
    let slow = "helios-raze-x.status:json=string@/limelight/status";
    let err = s
        .call(
            "addon.nt4.set",
            &json!({"name": "robot-keys", "publish": [rule, slow]}),
        )
        .unwrap_err();
    assert!(err.contains("not marked `*`"), "{err}");
    let named = s
        .call(
            "addon.nt4.set",
            &json!({"name": "robot-keys", "publish": [rule, slow],
                    "on_period": {"helios-raze-x.status:json": "state: changes when the pipeline does"}}),
        )
        .unwrap();
    assert_eq!(named["publish"], json!([rule, slow]), "{named}");
    let set = s
        .call(
            "addon.nt4.set",
            &json!({"name": "robot-keys", "publish": [rule], "accept": ["robot.yaw:value=double[]@/limelight-cam0/robot_orientation_set"]}),
        )
        .unwrap();
    assert_eq!(set["owner"], "addon-robot-keys", "{set}");
    let held = s.call("nt4.fragments", &json!({})).unwrap();
    assert_eq!(held, json!([set]), "the enabled add-on's fragment is held");

    // Disabled, it is withdrawn (helios-api sends the owner empty); enabled again, it is held again.
    s.call("addon.disable", &json!({"name": "robot-keys"}))
        .unwrap();
    assert_eq!(s.call("nt4.fragments", &json!({})).unwrap(), json!([]));
    s.call("addon.enable", &json!({"name": "robot-keys"}))
        .unwrap();
    assert_eq!(s.call("nt4.fragments", &json!({})).unwrap(), json!([set]));
    // Removed, it is gone.
    s.call(
        "addon.remove",
        &json!({"name": "robot-keys", "keep_state": true}),
    )
    .unwrap();
    assert_eq!(s.call("nt4.fragments", &json!({})).unwrap(), json!([]));
    let _ = fs::remove_dir_all(&d);
}

/// addon.list says whether each add-on has an icon, its type and hash; addon.icon gives the bytes; the icon stays
/// with the version it came with across an update and a rollback.
#[test]
fn icons_are_listed_served_and_kept_with_their_version() {
    let d = scratch("store-icons");
    let s = store(&d, Fake::default());
    let first = ICON_SVG.as_bytes().to_vec();
    install(
        &s,
        &sample_icons(&d, "0.1.0", &[("icon", "icon.svg", first.clone())]),
    )
    .unwrap();
    let item = |s: &Store<Fake>| s.call("addon.list", &json!({})).unwrap()[0].clone();
    let hash = |b: &[u8]| crate::package::hex(&crate::package::sha256(b));
    assert_eq!(
        item(&s)["icon"],
        json!({"type": "svg", "sha256": hash(&first)})
    );
    assert_eq!(item(&s)["icon_dark"], Value::Null);
    let got = s
        .call("addon.icon", &json!({"name": "robot-keys"}))
        .unwrap();
    assert_eq!(got["type"], "svg");
    assert_eq!(
        crate::b64::decode(got["data_base64"].as_str().unwrap()),
        Some(first.clone())
    );
    let err = s
        .call(
            "addon.icon",
            &json!({"name": "robot-keys", "variant": "dark"}),
        )
        .unwrap_err();
    assert!(err.contains("has no dark icon"), "{err}");

    // An update brings its own icons; a rollback shows the older version's again.
    let second = icon_png(128);
    install(
        &s,
        &sample_icons(
            &d,
            "0.2.0",
            &[
                ("icon", "icon.png", second.clone()),
                ("icon-dark", "icon-dark.svg", first.clone()),
            ],
        ),
    )
    .unwrap();
    assert_eq!(
        item(&s)["icon"],
        json!({"type": "png", "sha256": hash(&second)})
    );
    assert_eq!(item(&s)["icon_dark"]["type"], "svg");
    s.call("addon.rollback", &json!({"name": "robot-keys"}))
        .unwrap();
    assert_eq!(item(&s)["version"], "0.1.0");
    assert_eq!(
        item(&s)["icon"],
        json!({"type": "svg", "sha256": hash(&first)})
    );
    assert_eq!(item(&s)["icon_dark"], Value::Null);
    let _ = fs::remove_dir_all(&d);
}

/// An add-on that says when it is ready: systemd waits for its notice as long as it asks, and the store does not.
#[test]
fn a_run_that_says_when_it_is_ready() {
    let d = scratch("store-ready");
    let s = store(&d, Fake::default());
    let p = sample_with(&d, "0.1.0", |m| {
        m.replace(
            "[[run]]",
            "[[run]]\nready = \"notify\"\nstart_seconds = 200",
        )
    });
    install(&s, &p).unwrap();
    let dropin = s.sys.dropins.borrow()["helios-addon@robot-keys_main.service"].clone();
    assert!(
        dropin.contains("Type=notify\nNotifyAccess=main\nTimeoutStartSec=200\n")
            && dropin.ends_with("[Unit]\nStartLimitIntervalSec=1260\n"),
        "{dropin}"
    );
    assert!(!*s.sys.waited.borrow());
}

/// A board with one add-on, whose power goes when a test says.
struct Board {
    dir: std::path::PathBuf,
    boots: u32,
}

const MAIN: &str = "helios-addon@robot-keys_main.service";

impl Board {
    fn new(name: &str) -> Self {
        let dir = scratch(name);
        let s = store(&dir, Fake::default());
        install(&s, &sample(&dir, "0.1.0")).unwrap();
        // The install's own start is a good one.
        assert_eq!(s.step(secs(0)), None);
        assert_eq!(s.step(secs(60)), None);
        assert!(!s.busy());
        Self { dir, boots: 0 }
    }

    /// The next boot's helper, and what it said of its add-ons. What was running is gone.
    fn boot(&mut self) -> (Store<Fake>, Vec<String>) {
        self.boots += 1;
        self.again()
    }

    /// The helper started again in the same boot.
    fn again(&self) -> (Store<Fake>, Vec<String>) {
        let sys = Fake {
            boot: self.boots.to_string(),
            ..Fake::default()
        };
        let s = store(&self.dir, sys);
        let said = s.boot();
        (s, said)
    }

    /// The boots that end soon after the add-ons start, and the one after them.
    fn after_two_cut_off(&mut self) -> (Store<Fake>, Vec<String>) {
        for _ in 0..2 {
            let (s, said) = self.boot();
            assert_eq!(said, ["robot-keys: started"]);
            // Looked at until a moment before the start counts as good.
            assert_eq!(s.step(secs(1)), None);
            assert_eq!(s.step(secs(60)), None);
        }
        self.boot()
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn running(s: &Store<Fake>) -> bool {
    s.sys.active.borrow().contains(MAIN)
}

#[test]
fn two_boots_cut_off_in_a_row_and_the_next_starts_late() {
    let mut b = Board::new("starts-late");
    let (s, said) = b.after_two_cut_off();
    let why = "the board restarted 2 times within a minute of starting these";
    assert_eq!(said, [format!("robot-keys: starts late: {why}")]);
    assert!(!running(&s));
    let item = s.item("robot-keys");
    assert_eq!(
        (&item["state"], &item["why"]),
        (&json!("starting_late"), &json!(why))
    );
    // Not before the board's OS counts the boot a good one, and then at once.
    assert_eq!(s.step(secs(29)), None);
    assert!(!running(&s));
    s.sys.good.replace(true);
    assert_eq!(s.step(secs(30)).unwrap(), "robot-keys: started");
    assert!(running(&s));
    assert_eq!(s.item("robot-keys")["state"], "running");
    // A minute on it was a good start: the next boot is an ordinary one.
    assert_eq!(s.step(secs(89)), None);
    assert!(s.busy());
    assert_eq!(s.step(secs(90)), None);
    assert!(!s.busy());
    assert_eq!(b.boot().1, ["robot-keys: started"]);
}

#[test]
fn a_late_start_cut_off_is_late_again() {
    let mut b = Board::new("starts-again");
    let (s, _) = b.after_two_cut_off();
    // Cut off while it waited, it counts for nothing: nothing had been started.
    s.step(secs(30));
    let (s, said) = b.boot();
    assert!(said[0].contains("restarted 2 times"), "{said:?}");
    s.sys.good.replace(true);
    s.step(secs(0));
    assert!(running(&s));
    let (_, said) = b.boot();
    assert!(said[0].contains("restarted 3 times"), "{said:?}");
}

#[test]
fn a_good_start_or_a_clean_stop_clears_the_count() {
    let mut b = Board::new("starts-clear");
    b.boot();
    // The second runs its minute.
    let (s, _) = b.boot();
    s.step(secs(0));
    s.step(secs(60));
    for _ in 0..2 {
        assert_eq!(b.boot().1, ["robot-keys: started"]);
    }
    // The last of these two is shut down.
    crate::starts::clear(&b.dir.join("addons")).unwrap();
    assert_eq!(b.boot().1, ["robot-keys: started"]);
}

#[test]
fn the_helper_started_again_is_no_boot() {
    let mut b = Board::new("starts-helper");
    b.boot();
    for _ in 0..5 {
        assert_eq!(b.again().1, ["robot-keys: started"]);
    }
    // Nor in a boot that started late, once its add-ons run.
    crate::starts::clear(&b.dir.join("addons")).unwrap();
    let (s, _) = b.after_two_cut_off();
    s.call("addon.enable", &json!({"name": "robot-keys"}))
        .unwrap();
    assert_eq!(b.again().1, ["robot-keys: started"]);
}

#[test]
fn start_runs_a_late_add_on_at_once_and_stop_ends_its_wait() {
    let mut b = Board::new("starts-asked");
    let (s, _) = b.after_two_cut_off();
    // Settings changed meanwhile are kept, and do not start it.
    s.call(
        "addon.settings.set",
        &json!({"name": "robot-keys", "values": {"json_default": true}}),
    )
    .unwrap();
    assert!(!running(&s));
    let item = s
        .call("addon.enable", &json!({"name": "robot-keys"}))
        .unwrap();
    assert_eq!(item["state"], "running");
    assert!(running(&s));
    // It is not started a second time when its turn would have come, and its minute counts.
    s.sys.good.replace(true);
    for t in [0, 30, 59] {
        assert_eq!(s.step(secs(t)), None);
        assert!(s.busy());
    }
    assert_eq!(s.step(secs(60)), None);
    assert!(!s.busy());

    let (s, _) = b.after_two_cut_off();
    s.call("addon.disable", &json!({"name": "robot-keys"}))
        .unwrap();
    s.sys.good.replace(true);
    for t in [0, 60, 120] {
        assert_eq!(s.step(secs(t)), None);
    }
    assert!(!running(&s) && !s.busy());
}

#[test]
fn a_boot_that_never_finishes_keeps_nothing_off() {
    let mut b = Board::new("starts-stuck");
    let (s, _) = b.after_two_cut_off();
    assert_eq!(s.step(secs(59)), None);
    assert_eq!(s.step(secs(60)).unwrap(), "robot-keys: started");
}

#[test]
fn a_mark_that_cannot_be_read_counts_as_one() {
    let mut b = Board::new("starts-torn");
    fs::write(b.dir.join("addons/.starting"), b"").unwrap();
    assert_eq!(b.boot().1, ["robot-keys: started"]);
    assert!(b.boot().1[0].contains("restarted 2 times"));
}

/// With the switch off any sound package runs, whoever signed it; with it on, only one a trusted key signed.
#[test]
fn the_security_switch_says_whose_packages_run() {
    let d = scratch("signers");
    let mut s = store(&d, Fake::default());
    let theirs = std::mem::take(&mut s.keys);
    let pkg = sample(&d, "0.1.0");
    s.sys.secure.replace(true);
    assert!(install(&s, &pkg).unwrap_err().contains("does not trust"));
    s.sys.secure.replace(false);
    let r = install(&s, &pkg).unwrap();
    assert_eq!((&r["signed_by"], &r["why"]), (&Value::Null, &Value::Null));
    assert!(running(&s));

    // Turned on, it stops what nobody vouches for, and turned off it starts it again.
    assert!(s.look_at_security().is_empty());
    s.sys.secure.replace(true);
    assert_eq!(
        s.look_at_security(),
        [format!("robot-keys: not started: {UNKNOWN}")]
    );
    assert!(!running(&s));
    let item = s.item("robot-keys");
    assert_eq!(
        (&item["state"], &item["why"]),
        (&json!("stopped"), &json!(UNKNOWN))
    );
    s.call("addon.enable", &json!({"name": "robot-keys"}))
        .unwrap();
    assert!(!running(&s));
    s.sys.secure.replace(false);
    assert_eq!(s.look_at_security(), ["robot-keys: started"]);
    s.sys.secure.replace(true);
    s.look_at_security();

    // Its signer's key, added to the board, has it run, and taken back stops it.
    let key = crate::package::hex(&theirs[0].public);
    let add = |key: &str, owner: &str| {
        s.call(
            "addon.keys.add",
            &json!({"public_key": key, "owner": owner}),
        )
    };
    for bad in [add("ab", "Team 1234"), add(&key, " "), add(&key, "a\nb")] {
        assert!(bad.is_err(), "{bad:?}");
    }
    let keys = add(&key, "Team 1234").unwrap();
    assert_eq!(keys["keys"][0]["owner"], "Team 1234");
    assert!(running(&s));
    assert_eq!(s.item("robot-keys")["signed_by"], "Team 1234");
    assert!(add(&key, "again").is_err());
    let gone = s.call("addon.keys.remove", &json!({"public_key": key}));
    assert_eq!(gone.unwrap()["keys"], json!([]));
    assert!(!running(&s));
    let _ = fs::remove_dir_all(&d);
}

/// A package nobody signed runs on an open board, and one that does not match itself on none.
#[test]
fn an_unsigned_package_runs_on_an_open_board() {
    let d = scratch("unsigned");
    let s = store(&d, Fake::default());
    let pkg = sample(&d, "0.1.0");
    let mut bytes = fs::read(&pkg).unwrap();
    // The signature is the last member: a header and one block, before the two that end the package.
    let at = bytes.len() - 4 * 512;
    bytes.drain(at..at + 2 * 512);
    let plain = d.join("plain.addon");
    fs::write(&plain, &bytes).unwrap();
    s.sys.secure.replace(true);
    assert!(install(&s, &plain).is_err());
    s.sys.secure.replace(false);
    let manifest = bytes
        .windows(18)
        .position(|w| w == b"Robot-library keys")
        .unwrap();
    let mut bad = bytes.clone();
    bad[manifest] ^= 1;
    fs::write(d.join("bad.addon"), &bad).unwrap();
    assert!(install(&s, &d.join("bad.addon")).is_err());
    assert_eq!(install(&s, &plain).unwrap()["signed_by"], Value::Null);
    assert!(running(&s));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn stage_file_verifies_sha256_promotes_and_exposes_page_placement() {
    let d = scratch("stage_file");
    let s = store(&d, Fake::default());
    let pkg = sample(&d, "0.1.0");
    let bytes = fs::read(&pkg).unwrap();
    let sha = package::hex(&package::sha256(&bytes));
    let stage_dir = d.join("api-stage");
    fs::create_dir_all(&stage_dir).unwrap();
    let bad_path = stage_dir.join("bad.part");
    fs::write(&bad_path, b"not the addon").unwrap();
    assert!(
        s.call(
            "addon.stage_file",
            &json!({ "sha256": sha, "path": bad_path }),
        )
        .is_err()
    );
    assert!(
        !bad_path.exists(),
        "mismatched stage file should be removed"
    );

    let good_path = stage_dir.join(format!("{sha}.part"));
    fs::write(&good_path, &bytes).unwrap();
    let staged = s
        .call(
            "addon.stage_file",
            &json!({ "sha256": sha, "path": good_path }),
        )
        .unwrap();
    assert_eq!(staged["staged"], true);
    let installed = s.call("addon.install", &json!({ "sha256": sha })).unwrap();
    assert_eq!(installed["name"], "robot-keys");
    assert_eq!(s.item("robot-keys")["page_placement"], "addons");
    let described = s
        .call("addon.describe", &json!({ "name": "robot-keys" }))
        .unwrap();
    assert_eq!(described["page_placement"], "addons");
    let _ = fs::remove_dir_all(&d);
}
