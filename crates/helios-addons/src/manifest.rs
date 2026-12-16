//! The manifest, `addon.toml` (docs/addons.md section 4). Unknown keys are kept as warnings, not refusals
//! (section 3.4); a feature in `must_understand` this board does not know refuses the install.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use toml::Value;

use crate::version::{Range, Semver};

/// The features this board knows, for `must_understand`.
pub const FEATURES: &[&str] = &[
    "run",
    "claim.port",
    "claim.mdns",
    "claim.nt-table",
    "claim.hardware",
    "setting",
    "content.graph",
    "content.model",
    "content.field-map",
    "content.calibration-target",
    "page.described",
    "page.web",
    "policy",
    "nt4.fragment",
    "requires.addons",
];

/// Groups an add-on may ask for (section 4.3).
pub const ALLOWED_GROUPS: &[&str] = &["orion", "styx"];

/// Hardware an add-on may claim (section 4.5).
pub const CLAIMABLE_HARDWARE: &[&str] = &["led-ring"];

type Extra = BTreeMap<String, Value>;

#[derive(Clone, Debug, Deserialize)]
pub struct Manifest {
    pub addon: Addon,
    #[serde(default)]
    pub requires: BTreeMap<String, Value>,
    #[serde(default)]
    pub account: Account,
    #[serde(default)]
    pub run: Vec<Run>,
    #[serde(default)]
    pub claim: Vec<Claim>,
    #[serde(default)]
    pub setting: Vec<Setting>,
    #[serde(default)]
    pub content: Vec<Content>,
    #[serde(default)]
    pub page: Page,
    #[serde(default)]
    pub policy: Policy,
    #[serde(default)]
    pub nt4: Nt4,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Addon {
    pub format: String,
    pub name: String,
    pub title: String,
    pub version: String,
    pub arch: String,
    #[serde(default)]
    pub boards: Option<Vec<String>>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub must_understand: Vec<String>,
    /// The add-on's icon: an .svg or .png file beside addon.toml (`crate::icon`).
    #[serde(default)]
    pub icon: Option<String>,
    /// Its icon for a dark theme, the same rules.
    #[serde(default, rename = "icon-dark")]
    pub icon_dark: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Account {
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Run {
    pub instance: String,
    pub exec: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub restart: Option<String>,
    #[serde(default)]
    pub reload: Option<String>,
    #[serde(default)]
    pub memory_max: Option<String>,
    /// `notify`: it runs once its main process tells systemd `READY=1`, within `start_seconds`.
    #[serde(default)]
    pub ready: Option<String>,
    #[serde(default)]
    pub start_seconds: Option<u32>,
    #[serde(default)]
    pub network: bool,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Claim {
    pub name: String,
    pub kind: String,
    pub prefer: Value,
    #[serde(default)]
    pub exact: bool,
    #[serde(default = "yes")]
    pub needed: bool,
    #[serde(default)]
    pub per: Option<String>,
    #[serde(default)]
    pub proto: Option<String>,
    #[serde(default)]
    pub purpose: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Setting {
    pub key: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub default: Value,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub step: Option<f64>,
    #[serde(default)]
    pub choices: Option<Vec<String>>,
    pub label: String,
    #[serde(default)]
    pub help: Option<String>,
    #[serde(default)]
    pub restart: bool,
    #[serde(flatten, skip_serializing)]
    extra: Extra,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Content {
    pub kind: String,
    pub path: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Page {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub claim: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub placement: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

impl Page {
    pub fn kind(&self) -> &str {
        self.kind.as_deref().unwrap_or("none")
    }

    pub fn placement(&self) -> &str {
        self.placement.as_deref().unwrap_or("addons")
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Policy {
    #[serde(default)]
    pub read: Option<Vec<String>>,
    #[serde(default)]
    pub write: Option<Vec<String>>,
    #[serde(default)]
    pub destructive: Option<Vec<String>>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Nt4 {
    #[serde(default)]
    pub fragment: bool,
    #[serde(flatten)]
    extra: Extra,
}

/// A manifest that passed its checks, with the warnings for keys this board does not know.
#[derive(Clone, Debug)]
pub struct Checked {
    pub manifest: Manifest,
    pub version: Semver,
    /// `[requires]` interface ranges, by interface name.
    pub interfaces: BTreeMap<String, Range>,
    /// `[requires.addons]`, by add-on name.
    pub addons: BTreeMap<String, Range>,
    pub warnings: Vec<String>,
}

fn err(key: &str, what: impl std::fmt::Display) -> String {
    format!("addon.toml: {key}: {what}")
}

/// `[a-z][a-z0-9-]{1,39}`: an add-on's name.
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    (2..=40).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && !name.ends_with('-')
}

fn valid_ident(s: &str, max: usize, extra: &[u8]) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= max
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || extra.contains(c))
}

/// A path inside the add-on's tree: relative, no `..`, no empty parts.
pub fn valid_tree_path(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && p.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
        && !p.bytes().any(|c| c == 0 || c == b'\\')
}

fn warn_extra(out: &mut Vec<String>, at: &str, extra: &Extra) {
    for k in extra.keys() {
        let key = if at.is_empty() {
            k.clone()
        } else {
            format!("{at}.{k}")
        };
        out.push(format!(
            "addon.toml: `{key}` is not known to this board; ignored"
        ));
    }
}

/// Parses and checks a manifest. `arch` and `family` are the board's, for `[addon] arch` and `boards`.
pub fn check(text: &str, arch: &str, family: &str) -> Result<Checked, String> {
    let manifest: Manifest =
        toml::from_str(text).map_err(|e| format!("addon.toml: {}", e.message()))?;
    let mut warnings = Vec::new();
    let a = &manifest.addon;
    if a.format != "helios-addon" {
        return Err(err(
            "addon.format",
            format!("`{}` (this board reads `helios-addon`)", a.format),
        ));
    }
    for f in &a.must_understand {
        if !FEATURES.contains(&f.as_str()) {
            return Err(format!("needs {f}, which this board does not know"));
        }
    }
    if !valid_name(&a.name) {
        return Err(err(
            "addon.name",
            format!("`{}` is not a name ([a-z][a-z0-9-], 2 to 40)", a.name),
        ));
    }
    if a.title.is_empty() || a.title.chars().count() > 48 {
        return Err(err("addon.title", "1 to 48 characters"));
    }
    let version = Semver::parse(&a.version).map_err(|e| err("addon.version", e))?;
    let boards = a.boards.clone().unwrap_or_default();
    if a.arch != arch || (a.boards.is_some() && !boards.iter().any(|b| b == family)) {
        let made = if boards.is_empty() {
            a.arch.clone()
        } else {
            format!("{}/{}", a.arch, boards.join(","))
        };
        return Err(format!("made for {made}; this board is {arch}/{family}"));
    }
    for (key, icon) in [("addon.icon", &a.icon), ("addon.icon-dark", &a.icon_dark)] {
        if let Some(i) = icon
            && !crate::icon::valid_name(i)
        {
            return Err(err(
                key,
                format!("`{i}` is not an icon: an .svg or .png file beside addon.toml"),
            ));
        }
    }
    if a.icon.is_some() && a.icon == a.icon_dark {
        return Err(err("addon.icon-dark", "names the same file as addon.icon"));
    }
    warn_extra(&mut warnings, "", &manifest.extra);
    warn_extra(&mut warnings, "addon", &a.extra);

    let mut interfaces = BTreeMap::new();
    let mut addons = BTreeMap::new();
    for (k, v) in &manifest.requires {
        match v {
            Value::String(s) => {
                interfaces.insert(
                    k.clone(),
                    Range::parse(s).map_err(|e| err(&format!("requires.{k}"), e))?,
                );
            }
            Value::Table(t) if k == "addons" => {
                for (n, r) in t {
                    let r = r
                        .as_str()
                        .ok_or_else(|| err(&format!("requires.addons.{n}"), "a range string"))?;
                    if !valid_name(n) {
                        return Err(err(&format!("requires.addons.{n}"), "not an add-on name"));
                    }
                    addons.insert(
                        n.clone(),
                        Range::parse(r).map_err(|e| err(&format!("requires.addons.{n}"), e))?,
                    );
                }
            }
            _ => return Err(err(&format!("requires.{k}"), "a range string")),
        }
    }

    warn_extra(&mut warnings, "account", &manifest.account.extra);
    for g in &manifest.account.groups {
        if !ALLOWED_GROUPS.contains(&g.as_str()) {
            return Err(format!("asks for group {g}, which add-ons may not have"));
        }
    }

    let mut instances = BTreeSet::new();
    for (i, r) in manifest.run.iter().enumerate() {
        let at = format!("run[{i}]");
        if !valid_ident(&r.instance, 16, b"-") || !instances.insert(r.instance.as_str()) {
            return Err(err(
                &format!("{at}.instance"),
                format!("`{}`: [a-z][a-z0-9-], at most 16, unique", r.instance),
            ));
        }
        if !valid_tree_path(&r.exec) {
            return Err(err(
                &format!("{at}.exec"),
                "a path inside the add-on's tree",
            ));
        }
        for k in r.env.keys() {
            if k == "PATH"
                || k == "HOME"
                || k.starts_with("LD_")
                || k.starts_with("HELIOS_")
                || k.is_empty()
                || k.contains('=')
            {
                return Err(err(
                    &format!("{at}.env.{k}"),
                    "set by the board; an add-on may not set it",
                ));
            }
        }
        for a in r.args.iter().chain(r.env.values()) {
            if a.contains('\n') || a.contains('\0') {
                return Err(err(&at, "an argument or value holds a line break"));
            }
        }
        if let Some(x) = &r.restart
            && x != "always"
            && x != "on-failure"
        {
            return Err(err(&format!("{at}.restart"), "`always` or `on-failure`"));
        }
        if let Some(x) = &r.reload
            && x != "sighup"
            && x != "watch"
        {
            return Err(err(&format!("{at}.reload"), "`sighup` or `watch`"));
        }
        if let Some(m) = &r.memory_max {
            parse_bytes(m).ok_or_else(|| err(&format!("{at}.memory_max"), "a size like 64M"))?;
        }
        if r.ready.as_deref().is_some_and(|x| x != "notify") {
            return Err(err(&format!("{at}.ready"), "`notify`"));
        }
        if let Some(x) = r.start_seconds
            && (r.ready.is_none() || !(1..=600).contains(&x))
        {
            return Err(err(
                &format!("{at}.start_seconds"),
                "1 to 600, with ready = \"notify\"",
            ));
        }
        warn_extra(&mut warnings, &at, &r.extra);
    }

    let mut claim_names = BTreeSet::new();
    for (i, c) in manifest.claim.iter().enumerate() {
        let at = format!("claim[{i}]");
        if !valid_ident(&c.name, 32, b"-_") || !claim_names.insert(c.name.as_str()) {
            return Err(err(
                &format!("{at}.name"),
                format!("`{}`: [a-z][a-z0-9_-], unique", c.name),
            ));
        }
        match c.kind.as_str() {
            "port" => {
                let p = c
                    .prefer
                    .as_integer()
                    .ok_or_else(|| err(&format!("{at}.prefer"), "a port number"))?;
                if !(1024..=65535).contains(&p) {
                    return Err(err(&format!("{at}.prefer"), "a port from 1024 to 65535"));
                }
                match c.proto.as_deref() {
                    None | Some("tcp") | Some("udp") => {}
                    Some(_) => return Err(err(&format!("{at}.proto"), "`tcp` or `udp`")),
                }
                if c.per.is_some() {
                    return Err(err(&format!("{at}.per"), "a port claim is one per add-on"));
                }
            }
            "mdns" | "nt-table" => {
                let s = c
                    .prefer
                    .as_str()
                    .ok_or_else(|| err(&format!("{at}.prefer"), "a name"))?;
                let probe = s.replace("${camera}", "cam0");
                let ok = if c.kind == "mdns" {
                    valid_ident(&probe, 63, b"-")
                } else {
                    !probe.is_empty()
                        && probe.len() <= 63
                        && probe
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                };
                if !ok {
                    return Err(err(
                        &format!("{at}.prefer"),
                        format!("`{s}` is not a valid {} name", c.kind),
                    ));
                }
            }
            "hardware" => {
                let s = c.prefer.as_str().unwrap_or("");
                if !CLAIMABLE_HARDWARE.contains(&s) {
                    return Err(err(
                        &format!("{at}.prefer"),
                        format!("`{s}` is not hardware an add-on may claim"),
                    ));
                }
            }
            k => {
                return Err(err(
                    &format!("{at}.kind"),
                    format!("`{k}` (port, mdns, nt-table, hardware)"),
                ));
            }
        }
        if let Some(p) = &c.per
            && p != "camera"
        {
            return Err(err(&format!("{at}.per"), "`camera`"));
        }
        warn_extra(&mut warnings, &at, &c.extra);
    }

    let mut keys = BTreeSet::new();
    for (i, s) in manifest.setting.iter().enumerate() {
        let at = format!("setting[{i}]");
        if !valid_ident(&s.key, 40, b"_") || !keys.insert(s.key.as_str()) {
            return Err(err(
                &format!("{at}.key"),
                format!("`{}`: [a-z][a-z0-9_], unique", s.key),
            ));
        }
        if !["bool", "int", "float", "string", "choice"].contains(&s.ty.as_str()) {
            return Err(err(
                &format!("{at}.type"),
                "bool, int, float, string or choice",
            ));
        }
        if s.ty == "choice" && s.choices.as_ref().is_none_or(Vec::is_empty) {
            return Err(err(&format!("{at}.choices"), "a choice needs its choices"));
        }
        let dv = serde_json::to_value(&s.default).map_err(|e| err(&format!("{at}.default"), e))?;
        check_setting_value(s, &dv).map_err(|e| err(&format!("{at}.default"), e))?;
        warn_extra(&mut warnings, &at, &s.extra);
    }

    for (i, c) in manifest.content.iter().enumerate() {
        let at = format!("content[{i}]");
        if !["graph", "model", "field-map", "calibration-target"].contains(&c.kind.as_str()) {
            return Err(err(
                &format!("{at}.kind"),
                "graph, model, field-map or calibration-target",
            ));
        }
        if !valid_tree_path(&c.path) {
            return Err(err(
                &format!("{at}.path"),
                "a path inside the add-on's tree",
            ));
        }
        warn_extra(&mut warnings, &at, &c.extra);
    }

    match manifest.page.kind() {
        "none" | "described" => {}
        "web" => {
            let claim = manifest.page.claim.as_deref().unwrap_or("");
            if !manifest
                .claim
                .iter()
                .any(|c| c.name == claim && c.kind == "port")
            {
                return Err(err("page.claim", "a web page names one of its port claims"));
            }
        }
        k => return Err(err("page.kind", format!("`{k}` (described, web, none)"))),
    }
    if let Some(p) = &manifest.page.placement
        && !["top", "pipelines", "system", "addons"].contains(&p.as_str())
    {
        return Err(err(
            "page.placement",
            format!("`{p}` (top, pipelines, system, addons)"),
        ));
    }
    warn_extra(&mut warnings, "page", &manifest.page.extra);

    for (key, list) in [
        ("read", &manifest.policy.read),
        ("write", &manifest.policy.write),
        ("destructive", &manifest.policy.destructive),
    ] {
        for v in list.iter().flatten() {
            if !["local", "operator", "peer"].contains(&v.as_str()) {
                return Err(err(
                    &format!("policy.{key}"),
                    format!("`{v}` (local, operator, peer)"),
                ));
            }
        }
    }
    warn_extra(&mut warnings, "policy", &manifest.policy.extra);
    warn_extra(&mut warnings, "nt4", &manifest.nt4.extra);

    Ok(Checked {
        manifest,
        version,
        interfaces,
        addons,
        warnings,
    })
}

/// Checks one setting value (JSON) against its declaration.
pub fn check_setting_value(s: &Setting, v: &serde_json::Value) -> Result<(), String> {
    let range = |x: f64| -> Result<(), String> {
        if s.min.is_some_and(|m| x < m) || s.max.is_some_and(|m| x > m) {
            Err(format!(
                "{x} is outside {}..{}",
                fmt_opt(s.min),
                fmt_opt(s.max)
            ))
        } else {
            Ok(())
        }
    };
    match s.ty.as_str() {
        "bool" => v
            .as_bool()
            .map(|_| ())
            .ok_or_else(|| "true or false".into()),
        "int" => range(v.as_i64().ok_or("a whole number")? as f64),
        "float" => {
            let x = v.as_f64().filter(|x| x.is_finite()).ok_or("a number")?;
            range(x)
        }
        "string" => {
            let t = v.as_str().ok_or("text")?;
            if t.len() > 4096 || t.contains('\0') {
                Err("at most 4096 bytes of text".into())
            } else {
                Ok(())
            }
        }
        "choice" => {
            let t = v.as_str().ok_or("one of the choices")?;
            if s.choices.iter().flatten().any(|c| c == t) {
                Ok(())
            } else {
                Err(format!(
                    "`{t}` is not one of {}",
                    s.choices.clone().unwrap_or_default().join(", ")
                ))
            }
        }
        _ => Err("an unknown type".into()),
    }
}

fn fmt_opt(x: Option<f64>) -> String {
    x.map(|v| v.to_string()).unwrap_or_default()
}

/// `64M`, `1G`, `512K`, or plain bytes.
pub fn parse_bytes(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mul) = match s.as_bytes().last()? {
        b'K' | b'k' => (&s[..s.len() - 1], 1u64 << 10),
        b'M' | b'm' => (&s[..s.len() - 1], 1 << 20),
        b'G' | b'g' => (&s[..s.len() - 1], 1 << 30),
        _ => (s, 1),
    };
    num.parse::<u64>().ok()?.checked_mul(mul).filter(|&b| b > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &str = include_str!("../testdata/robot-keys/addon.toml");

    #[test]
    fn worked_example_checks() {
        let c = check(KEYS, "aarch64", "raze").unwrap();
        assert_eq!(c.manifest.addon.name, "robot-keys");
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        assert!(c.interfaces.contains_key("board-api"));
        assert_eq!(c.manifest.claim.len(), 2);
    }

    #[test]
    fn unknown_keys_warn_must_understand_refuses() {
        let t = KEYS.replace("[addon]\n", "[addon]\nsparkle = 3\n");
        let c = check(&t, "aarch64", "raze").unwrap();
        assert_eq!(
            c.warnings,
            vec!["addon.toml: `addon.sparkle` is not known to this board; ignored"]
        );
        let t = KEYS.replace(
            "[addon]\n",
            "[addon]\nmust_understand = [\"claim.teleport\"]\n",
        );
        assert_eq!(
            check(&t, "aarch64", "raze").unwrap_err(),
            "needs claim.teleport, which this board does not know"
        );
    }

    #[test]
    fn refusals_name_the_key() {
        let t = KEYS.replace("groups = [\"orion\"]", "groups = [\"wheel\"]");
        assert_eq!(
            check(&t, "aarch64", "raze").unwrap_err(),
            "asks for group wheel, which add-ons may not have"
        );
        assert_eq!(
            check(KEYS, "x86_64", "raze").unwrap_err(),
            "made for aarch64/raze; this board is x86_64/raze"
        );
        let t = KEYS.replace("exec = \"bin/robot-keys\"", "exec = \"../bin/sh\"");
        assert!(
            check(&t, "aarch64", "raze")
                .unwrap_err()
                .starts_with("addon.toml: run[0].exec")
        );
        let t = KEYS.replace("[[run]]", "[[run]]\nenv = { LD_PRELOAD = \"x\" }");
        assert!(
            check(&t, "aarch64", "raze")
                .unwrap_err()
                .contains("run[0].env.LD_PRELOAD")
        );
        for (line, key) in [
            ("ready = \"soon\"", "run[0].ready"),
            ("start_seconds = 200", "run[0].start_seconds"),
            (
                "ready = \"notify\"\nstart_seconds = 0",
                "run[0].start_seconds",
            ),
        ] {
            let t = KEYS.replace("[[run]]", &format!("[[run]]\n{line}"));
            let e = check(&t, "aarch64", "raze").unwrap_err();
            assert!(e.contains(key), "{line}: {e}");
        }
        let bad_place = KEYS.replace("[page]", "[page]\nplacement = \"floating\"");
        assert!(
            check(&bad_place, "aarch64", "raze")
                .unwrap_err()
                .contains("page.placement")
        );
        let good_place = KEYS.replace("[page]", "[page]\nplacement = \"top\"");
        let parsed = check(&good_place, "aarch64", "raze").unwrap();
        assert_eq!(parsed.manifest.page.placement(), "top");
        assert!(parsed.warnings.is_empty());
        let t = KEYS.replace(
            "[[run]]",
            "[[run]]\nready = \"notify\"\nstart_seconds = 200",
        );
        assert!(check(&t, "aarch64", "raze").unwrap().warnings.is_empty());
    }

    #[test]
    fn minimal_content_addon() {
        let t = "[addon]\nformat = \"helios-addon\"\nname = \"field-maps\"\ntitle = \"Field maps\"\nversion = \"1.0.0\"\narch = \"aarch64\"\n\n[[content]]\nkind = \"field-map\"\npath = \"maps/2027.json\"\n";
        let c = check(t, "aarch64", "raze").unwrap();
        assert!(c.manifest.run.is_empty() && c.manifest.page.kind() == "none");
    }

    #[test]
    fn board_proof_addon_checks() {
        for v in ["0.1.0", "0.2.0"] {
            let text = std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("testdata/board-proof/{v}/addon.toml")),
            )
            .unwrap();
            let c = check(&text, "aarch64", "raze").unwrap();
            assert_eq!(c.manifest.addon.version, v);
            assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        }
    }
}
