//! Writes the HeliOS board API's Rust table from `api/board.toml` into both programs that serve it:
//! `crates/helios-api/src/api.rs` (Linux boards) and `boards/helios-mcu/src/api.rs` (microcontrollers).
//! The two files are the same text: plain `const` data that builds with or without `std`.
//!
//! usage: `helios-api-gen [--check]`, run from anywhere inside the repository. `--check` writes nothing and fails,
//! naming the file, when a generated file is not what the description gives (scripts/check.sh runs it so).
//!
//! Before writing, the description is checked: names are unique, every module, type and shape it uses exists, an
//! argument's default is of the argument's type.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde::Deserialize;

const DESCRIPTION: &str = "api/board.toml";
const OUTPUTS: [&str; 2] = [
    "crates/helios-api/src/api.rs",
    "boards/helios-mcu/src/api.rs",
];
/// For an output whose program serves only some modules: the file beside it naming them (`modules = [...]`). The
/// output then holds only those modules' calls and topics (every module stays in `Module`, and every shape).
const SERVED: [(&str, &str); 1] = [(
    "boards/helios-mcu/src/api.rs",
    "boards/helios-mcu/api-modules.toml",
)];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Served {
    modules: Vec<String>,
}

/// The modules `out` serves: all of them, or the list its `SERVED` file names (each one the description's).
fn served(root: &Path, out: &str, d: &Description) -> Result<Option<BTreeSet<String>>, String> {
    let Some((_, file)) = SERVED.iter().find(|(o, _)| *o == out) else {
        return Ok(None);
    };
    let path = root.join(file);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let s: Served = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(m) = s.modules.iter().find(|m| !d.modules.contains(m)) {
        return Err(format!("{file}: `{m}` is not a module of {DESCRIPTION}"));
    }
    Ok(Some(s.modules.into_iter().collect()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Description {
    version: u32,
    /// The board API's interface version, `major.minor` (docs/addons.md section 3).
    interface: String,
    modules: Vec<String>,
    call: Vec<Call>,
    topic: Vec<Topic>,
    shape: BTreeMap<String, Shape>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    name: String,
    module: String,
    summary: String,
    args: Vec<Arg>,
    ok: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arg {
    name: String,
    #[serde(rename = "type")]
    ty: String,
    default: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Topic {
    name: String,
    module: String,
    data: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Shape {
    fields: Vec<Field>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Field {
    name: String,
    #[serde(rename = "type")]
    ty: String,
}

const SCALARS: [&str; 8] = ["string", "bool", "u8", "u32", "u64", "f64", "json", "null"];

/// Checks a type expression: a scalar, a shape's name, `?T`, `[T]` or `T|U`.
fn check_type(ty: &str, shapes: &BTreeSet<&str>) -> Result<(), String> {
    let ty = ty.trim();
    if let Some(inner) = ty.strip_prefix('?') {
        return check_type(inner, shapes);
    }
    if ty.contains('|') {
        return ty.split('|').try_for_each(|t| check_type(t, shapes));
    }
    if let Some(inner) = ty.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        return check_type(inner, shapes);
    }
    if SCALARS.contains(&ty) || shapes.contains(ty) {
        Ok(())
    } else {
        Err(format!("unknown type `{ty}`"))
    }
}

/// Checks that a default (written as JSON text) is of the argument's type.
fn check_default(ty: &str, default: &str) -> Result<(), String> {
    let ok = match ty {
        "string" => true,
        "bool" => default == "true" || default == "false",
        "u8" => default.parse::<u8>().is_ok(),
        "u32" => default.parse::<u32>().is_ok(),
        "u64" => default.parse::<u64>().is_ok(),
        "f64" => default.parse::<f64>().is_ok_and(f64::is_finite),
        "json" => true,
        t if t.starts_with('[') => default == "[]",
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("default `{default}` is not a {ty}"))
    }
}

fn check(d: &Description) -> Result<(), Vec<String>> {
    let mut faults = Vec::new();
    if d.version != 1 {
        faults.push(format!("version {} (this generator reads 1)", d.version));
    }
    let modules: BTreeSet<&str> = d.modules.iter().map(String::as_str).collect();
    if modules.len() != d.modules.len() {
        faults.push("a module is listed twice".into());
    }
    let shapes: BTreeSet<&str> = d.shape.keys().map(String::as_str).collect();
    let mut names = BTreeSet::new();
    for call in &d.call {
        let at = format!("call `{}`", call.name);
        if !names.insert(call.name.as_str()) {
            faults.push(format!("{at}: listed twice"));
        }
        if !modules.contains(call.module.as_str()) {
            faults.push(format!("{at}: unknown module `{}`", call.module));
        }
        if let Err(e) = check_type(&call.ok, &shapes) {
            faults.push(format!("{at}: ok: {e}"));
        }
        let mut args = BTreeSet::new();
        for arg in &call.args {
            if !args.insert(arg.name.as_str()) {
                faults.push(format!("{at}: argument `{}` listed twice", arg.name));
            }
            if let Err(e) = check_type(&arg.ty, &shapes) {
                faults.push(format!("{at}: argument `{}`: {e}", arg.name));
            }
            if let Some(default) = &arg.default
                && let Err(e) = check_default(&arg.ty, default)
            {
                faults.push(format!("{at}: argument `{}`: {e}", arg.name));
            }
        }
    }
    let mut topics = BTreeSet::new();
    for topic in &d.topic {
        if !topics.insert(topic.name.as_str()) {
            faults.push(format!("topic `{}`: listed twice", topic.name));
        }
        if !modules.contains(topic.module.as_str()) {
            faults.push(format!(
                "topic `{}`: unknown module `{}`",
                topic.name, topic.module
            ));
        }
        if let Err(e) = check_type(&topic.data, &shapes) {
            faults.push(format!("topic `{}`: data: {e}", topic.name));
        }
    }
    for (name, shape) in &d.shape {
        let mut fields = BTreeSet::new();
        for field in &shape.fields {
            if !fields.insert(field.name.as_str()) {
                faults.push(format!(
                    "shape `{name}`: field `{}` listed twice",
                    field.name
                ));
            }
            if let Err(e) = check_type(&field.ty, &shapes) {
                faults.push(format!("shape `{name}`: field `{}`: {e}", field.name));
            }
        }
    }
    if faults.is_empty() {
        Ok(())
    } else {
        Err(faults)
    }
}

/// `major.minor` of an interface version.
fn interface_version(s: &str) -> Result<(u32, u32), String> {
    let (a, b) = s
        .split_once('.')
        .ok_or_else(|| format!("interface `{s}` is not major.minor"))?;
    Ok((
        a.parse()
            .map_err(|_| format!("interface `{s}` is not major.minor"))?,
        b.parse()
            .map_err(|_| format!("interface `{s}` is not major.minor"))?,
    ))
}

/// What `new` breaks of `old`: a call, argument, topic, shape or field removed or retyped, an argument made
/// required, a call moved to another module, a new argument without a default, a new shape field that is not
/// optional. Summaries may change.
fn breaks(old: &Description, new: &Description) -> Vec<String> {
    let mut out = Vec::new();
    for oc in &old.call {
        let Some(nc) = new.call.iter().find(|c| c.name == oc.name) else {
            out.push(format!("call `{}` was removed", oc.name));
            continue;
        };
        if nc.module != oc.module || nc.ok != oc.ok {
            out.push(format!("call `{}`: module or answer type changed", oc.name));
        }
        for oa in &oc.args {
            match nc.args.iter().find(|a| a.name == oa.name) {
                None => out.push(format!(
                    "call `{}`: argument `{}` was removed",
                    oc.name, oa.name
                )),
                Some(na) if na.ty != oa.ty => out.push(format!(
                    "call `{}`: argument `{}` changed type",
                    oc.name, oa.name
                )),
                Some(na) if oa.default.is_some() && na.default.is_none() => out.push(format!(
                    "call `{}`: argument `{}` became required",
                    oc.name, oa.name
                )),
                Some(_) => {}
            }
        }
        for na in &nc.args {
            if na.default.is_none() && !oc.args.iter().any(|a| a.name == na.name) {
                out.push(format!(
                    "call `{}`: new argument `{}` is required",
                    oc.name, na.name
                ));
            }
        }
    }
    for ot in &old.topic {
        match new.topic.iter().find(|t| t.name == ot.name) {
            None => out.push(format!("topic `{}` was removed", ot.name)),
            Some(nt) if nt.data != ot.data || nt.module != ot.module => {
                out.push(format!("topic `{}` changed", ot.name))
            }
            Some(_) => {}
        }
    }
    for (name, os) in &old.shape {
        let Some(ns) = new.shape.get(name) else {
            out.push(format!("shape `{name}` was removed"));
            continue;
        };
        for of in &os.fields {
            match ns.fields.iter().find(|f| f.name == of.name) {
                None => out.push(format!("shape `{name}`: field `{}` was removed", of.name)),
                Some(nf) if nf.ty != of.ty => {
                    out.push(format!("shape `{name}`: field `{}` changed type", of.name))
                }
                Some(_) => {}
            }
        }
        for nf in &ns.fields {
            if !nf.ty.starts_with('?') && !os.fields.iter().any(|f| f.name == nf.name) {
                out.push(format!(
                    "shape `{name}`: new field `{}` is not optional",
                    nf.name
                ));
            }
        }
    }
    out
}

/// Whether `new` adds anything to `old` (a call, argument, topic, shape or field).
fn adds(old: &Description, new: &Description) -> bool {
    !breaks(new, old).is_empty()
}

/// A released description and its interface version.
type Snapshot = ((u32, u32), Description);

/// The released snapshots (`api/released/board-api-<major>.<minor>.toml`), oldest first.
fn snapshots(root: &Path) -> Result<Vec<Snapshot>, String> {
    let dir = root.join("api/released");
    let mut out = Vec::new();
    // Nothing released yet: no snapshots, and nothing to hold the file to.
    if !dir.exists() {
        return Ok(out);
    }
    for e in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let p = e.map_err(|e| e.to_string())?.path();
        let Some(v) = p
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("board-api-"))
            .and_then(|n| n.strip_suffix(".toml"))
        else {
            continue;
        };
        let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        let d: Description = toml::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
        let version = interface_version(v)?;
        if interface_version(&d.interface)? != version {
            return Err(format!("{}: says interface {}", p.display(), d.interface));
        }
        out.push((version, d));
    }
    out.sort_by_key(|(v, _)| *v);
    Ok(out)
}

/// The promise of docs/addons.md section 3.2, held: the description equals its own version's snapshot, and each
/// snapshot only adds to the one before it within a major version.
fn check_compat(current: &Description, snaps: &[Snapshot]) -> Result<(), Vec<String>> {
    // The check arms at the first release, with its snapshot; until then the interface changes freely.
    if snaps.is_empty() {
        return Ok(());
    }
    let mut faults = Vec::new();
    let version = match interface_version(&current.interface) {
        Ok(v) => v,
        Err(e) => return Err(vec![e]),
    };
    match snaps.iter().find(|(v, _)| *v == version) {
        None => faults.push(format!(
            "no api/released/board-api-{}.toml: a new interface version ships with its snapshot (a copy of this file)",
            current.interface
        )),
        Some((_, snap)) => {
            let mut diff = breaks(snap, current);
            if adds(snap, current) {
                diff.push("calls, arguments, topics or fields were added".into());
            }
            for d in diff {
                faults.push(format!(
                    "{d} without a new interface version (this file differs from the {} snapshot): a minor bump adds, a major bump breaks",
                    current.interface
                ));
            }
        }
    }
    if let Some(((maj, min), _)) = snaps.last()
        && (*maj, *min) > version
    {
        faults.push(format!(
            "interface {} is older than the newest snapshot {maj}.{min}",
            current.interface
        ));
    }
    for pair in snaps.windows(2) {
        let ((a, old), (b, new)) = (&pair[0], &pair[1]);
        if a.0 == b.0 {
            for d in breaks(old, new) {
                faults.push(format!(
                    "{}.{} -> {}.{}: {d}, which only a major version may do",
                    a.0, a.1, b.0, b.1
                ));
            }
        }
    }
    if faults.is_empty() {
        Ok(())
    } else {
        Err(faults)
    }
}

/// `core` -> `Core`, `pipeline_list` -> `PipelineList`.
fn camel(name: &str) -> String {
    name.split(['_', '-', '.'])
        .map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
                .unwrap_or_default()
        })
        .collect()
}

fn generate(d: &Description, only: Option<&BTreeSet<String>>) -> String {
    let kept = |module: &str| only.is_none_or(|m| m.contains(module));
    let mut out = String::new();
    let w = &mut out;
    let _ = writeln!(
        w,
        "//! The HeliOS board API, as `api/board.toml` describes it: the calls, update topics and result shapes."
    );
    let _ = writeln!(
        w,
        "//! Written by scripts/api-gen; do not edit. Change api/board.toml and run scripts/api-gen. The same file is"
    );
    let _ = writeln!(
        w,
        "//! crates/helios-api/src/api.rs and boards/helios-mcu/src/api.rs: plain data, with or without `std`."
    );
    let _ = writeln!(w, "#![allow(dead_code)]\n");
    let _ = writeln!(w, "/// The description's format version.");
    let _ = writeln!(w, "pub const API_VERSION: u32 = {};\n", d.version);
    let _ = writeln!(
        w,
        "/// The board API's interface version (`major.minor`), as add-ons name it."
    );
    let _ = writeln!(w, "pub const INTERFACE: &str = {:?};\n", d.interface);
    let _ = writeln!(w, "/// What a board must have to serve a call or a topic.");
    let _ = writeln!(w, "#[derive(Clone, Copy, Debug, PartialEq, Eq)]");
    let _ = writeln!(w, "pub enum Module {{");
    for m in &d.modules {
        let _ = writeln!(w, "    {},", camel(m));
    }
    let _ = writeln!(w, "}}\n");
    let _ = writeln!(w, "impl Module {{");
    let _ = writeln!(w, "    /// Every module, in the description's order.");
    let _ = write!(w, "    pub const ALL: &'static [Module] = &[");
    for m in &d.modules {
        let _ = write!(w, "Module::{}, ", camel(m));
    }
    let _ = writeln!(w, "];\n");
    let _ = writeln!(
        w,
        "    /// The module's name, as `/v1/info` and `board.toml` spell it."
    );
    let _ = writeln!(w, "    pub const fn name(self) -> &'static str {{");
    let _ = writeln!(w, "        match self {{");
    for m in &d.modules {
        let _ = writeln!(w, "            Module::{} => {m:?},", camel(m));
    }
    let _ = writeln!(w, "        }}\n    }}\n}}\n");
    let _ = writeln!(
        w,
        "/// An argument of a call. `default` is JSON text; an argument with none is required."
    );
    let _ = writeln!(w, "#[derive(Clone, Copy, Debug)]");
    let _ = writeln!(
        w,
        "pub struct Arg {{\n    pub name: &'static str,\n    pub ty: &'static str,\n    pub default: Option<&'static str>,\n}}\n"
    );
    let _ = writeln!(w, "/// A call `POST /call` takes.");
    let _ = writeln!(w, "#[derive(Clone, Copy, Debug)]");
    let _ = writeln!(
        w,
        "pub struct Call {{\n    pub name: &'static str,\n    pub module: Module,\n    pub summary: &'static str,\n    pub args: &'static [Arg],\n    pub ok: &'static str,\n}}\n"
    );
    let _ = writeln!(w, "impl Call {{");
    let _ = writeln!(w, "    /// The arguments the caller must give.");
    let _ = writeln!(
        w,
        "    pub fn required(&self) -> impl Iterator<Item = &'static Arg> {{\n        self.args.iter().filter(|a| a.default.is_none())\n    }}\n}}\n"
    );
    let _ = writeln!(
        w,
        "/// An update topic (`GET /updates`); a `*` in the name is the board id."
    );
    let _ = writeln!(w, "#[derive(Clone, Copy, Debug)]");
    let _ = writeln!(
        w,
        "pub struct Topic {{\n    pub name: &'static str,\n    pub module: Module,\n    pub data: &'static str,\n}}\n"
    );
    let _ = writeln!(
        w,
        "/// A field of a result shape; a type `?T` may be null or absent."
    );
    let _ = writeln!(w, "#[derive(Clone, Copy, Debug)]");
    let _ = writeln!(
        w,
        "pub struct Field {{\n    pub name: &'static str,\n    pub ty: &'static str,\n}}\n"
    );
    let _ = writeln!(w, "/// A named result object.");
    let _ = writeln!(w, "#[derive(Clone, Copy, Debug)]");
    let _ = writeln!(
        w,
        "pub struct Shape {{\n    pub name: &'static str,\n    pub fields: &'static [Field],\n}}\n"
    );
    let _ = writeln!(
        w,
        "/// Every call{}, in the description's order.",
        if only.is_some() {
            " of the modules this program serves"
        } else {
            ""
        }
    );
    let _ = writeln!(w, "pub const CALLS: &[Call] = &[");
    for c in d.call.iter().filter(|c| kept(&c.module)) {
        let _ = writeln!(w, "    Call {{");
        let _ = writeln!(w, "        name: {:?},", c.name);
        let _ = writeln!(w, "        module: Module::{},", camel(&c.module));
        let _ = writeln!(w, "        summary: {:?},", c.summary);
        let _ = write!(w, "        args: &[");
        for a in &c.args {
            let default = a
                .default
                .as_ref()
                .map_or_else(|| "None".to_string(), |d| format!("Some({d:?})"));
            let _ = write!(
                w,
                "Arg {{ name: {:?}, ty: {:?}, default: {default} }}, ",
                a.name, a.ty
            );
        }
        let _ = writeln!(w, "],");
        let _ = writeln!(w, "        ok: {:?},", c.ok);
        let _ = writeln!(w, "    }},");
    }
    let _ = writeln!(w, "];\n");
    let _ = writeln!(
        w,
        "/// Every update topic{}.",
        if only.is_some() {
            " of the modules this program serves"
        } else {
            ""
        }
    );
    let _ = writeln!(w, "pub const TOPICS: &[Topic] = &[");
    for t in d.topic.iter().filter(|t| kept(&t.module)) {
        let _ = writeln!(
            w,
            "    Topic {{ name: {:?}, module: Module::{}, data: {:?} }},",
            t.name,
            camel(&t.module),
            t.data
        );
    }
    let _ = writeln!(w, "];\n");
    let _ = writeln!(w, "/// Every result shape, by name.");
    let _ = writeln!(w, "pub const SHAPES: &[Shape] = &[");
    for (name, s) in &d.shape {
        let _ = write!(w, "    Shape {{ name: {name:?}, fields: &[");
        for f in &s.fields {
            let _ = write!(w, "Field {{ name: {:?}, ty: {:?} }}, ", f.name, f.ty);
        }
        let _ = writeln!(w, "] }},");
    }
    let _ = writeln!(w, "];\n");
    let _ = writeln!(w, "/// The call of this name, if the API has one.");
    let _ = writeln!(
        w,
        "pub fn call(name: &str) -> Option<&'static Call> {{\n    CALLS.iter().find(|c| c.name == name)\n}}\n"
    );
    let _ = writeln!(w, "/// The shape of this name, if the API has one.");
    let _ = writeln!(
        w,
        "pub fn shape(name: &str) -> Option<&'static Shape> {{\n    SHAPES.iter().find(|s| s.name == name)\n}}"
    );
    out
}

/// The text through rustfmt (edition 2024), as the crates' format check reads it.
fn rustfmt(text: &str) -> Result<String, String> {
    let mut child = Command::new("rustfmt")
        .args(["--edition", "2024", "--emit", "stdout"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("rustfmt: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("rustfmt: no stdin")?
        .write_all(text.as_bytes())
        .map_err(|e| format!("rustfmt: {e}"))?;
    let out = child
        .wait_with_output()
        .map_err(|e| format!("rustfmt: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "rustfmt refused the generated text: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("rustfmt: {e}"))
}

/// The repository's root: the nearest directory up from here that holds the description.
fn repo_root() -> Result<PathBuf, String> {
    let here = std::env::current_dir().map_err(|e| e.to_string())?;
    here.ancestors()
        .find(|dir| dir.join(DESCRIPTION).is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| format!("no {DESCRIPTION} in {} or above it", here.display()))
}

fn run(check_only: bool) -> Result<(), String> {
    let root = repo_root()?;
    let path = root.join(DESCRIPTION);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let description: Description =
        toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    check(&description).map_err(|faults| format!("{DESCRIPTION}:\n  {}", faults.join("\n  ")))?;
    check_compat(&description, &snapshots(&root)?)
        .map_err(|faults| format!("{DESCRIPTION}, as an interface:\n  {}", faults.join("\n  ")))?;
    let mut stale = Vec::new();
    for out in OUTPUTS {
        let only = served(&root, out, &description)?;
        let generated = rustfmt(&generate(&description, only.as_ref()))?;
        let target = root.join(out);
        let now = std::fs::read_to_string(&target).unwrap_or_default();
        if now == generated {
            continue;
        }
        if check_only {
            stale.push(out);
        } else {
            std::fs::write(&target, &generated)
                .map_err(|e| format!("{}: {e}", target.display()))?;
            println!("api-gen: wrote {out}");
        }
    }
    if !stale.is_empty() {
        return Err(format!(
            "{} not what {DESCRIPTION} gives: run scripts/api-gen (cargo run --manifest-path scripts/api-gen/Cargo.toml)",
            stale.join(" and ")
        ));
    }
    println!(
        "api-gen: {} calls, {} topics, {} shapes; {} {}",
        description.call.len(),
        description.topic.len(),
        description.shape.len(),
        OUTPUTS.join(" and "),
        if check_only { "match" } else { "written" }
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let check_only = match args.as_slice() {
        [] => false,
        [flag] if flag == "--check" => true,
        _ => {
            eprintln!("usage: helios-api-gen [--check]");
            return ExitCode::from(2);
        }
    };
    match run(check_only) {
        Ok(()) => ExitCode::SUCCESS,
        Err(said) => {
            eprintln!("api-gen: {said}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_are_checked() {
        let shapes: BTreeSet<&str> = ["nt4"].into();
        assert!(check_type("?[nt4]", &shapes).is_ok());
        assert!(check_type("string|null", &shapes).is_ok());
        assert!(check_type("[[u8]]", &shapes).is_ok());
        assert!(check_type("frame", &shapes).is_err());
    }

    #[test]
    fn defaults_are_checked() {
        assert!(check_default("u8", "1").is_ok());
        assert!(check_default("u8", "300").is_err());
        assert!(check_default("bool", "yes").is_err());
        assert!(check_default("[string]", "[]").is_ok());
        assert!(check_default("f64", "0.1651").is_ok());
    }

    fn desc(extra: &str) -> Description {
        toml::from_str(&format!(
            "version = 1\ninterface = \"1.0\"\nmodules = [\"core\"]\n\
             [[call]]\nname = \"a\"\nmodule = \"core\"\nsummary = \"\"\nargs = [{{ name = \"x\", type = \"u32\", default = \"0\" }}]\nok = \"null\"\n\
             [[topic]]\nname = \"t\"\nmodule = \"core\"\ndata = \"json\"\n[shape.s]\nfields = [{{ name = \"f\", type = \"u8\" }}]\n{extra}"
        ))
        .unwrap()
    }

    #[test]
    fn compat_minor_adds_major_breaks() {
        let old = desc("");
        let added = desc(
            "[[call]]\nname = \"b\"\nmodule = \"core\"\nsummary = \"\"\nargs = []\nok = \"null\"\n",
        );
        assert!(breaks(&old, &added).is_empty() && adds(&old, &added));
        // A required argument made of an optional one, a field retyped, a call removed.
        let mut worse = desc("");
        worse.call[0].args[0].default = None;
        assert_eq!(
            breaks(&old, &worse),
            vec!["call `a`: argument `x` became required"]
        );
        worse = desc("");
        worse.shape.get_mut("s").unwrap().fields[0].ty = "u32".into();
        assert_eq!(
            breaks(&old, &worse),
            vec!["shape `s`: field `f` changed type"]
        );
        worse = desc("");
        worse.call.clear();
        assert_eq!(breaks(&old, &worse), vec!["call `a` was removed"]);
    }

    #[test]
    fn compat_unreleased_passes_any_change() {
        let mut grown = desc(
            "[[call]]\nname = \"b\"\nmodule = \"core\"\nsummary = \"\"\nargs = []\nok = \"null\"\n",
        );
        grown.interface = "1.0".into();
        assert!(check_compat(&grown, &[]).is_ok());
    }

    #[test]
    fn compat_against_snapshots() {
        let v10 = desc("");
        let mut v11 = desc(
            "[[call]]\nname = \"b\"\nmodule = \"core\"\nsummary = \"\"\nargs = []\nok = \"null\"\n",
        );
        v11.interface = "1.1".into();
        let snaps = vec![
            ((1, 0), desc("")),
            (
                (1, 1),
                desc(
                    "[[call]]\nname = \"b\"\nmodule = \"core\"\nsummary = \"\"\nargs = []\nok = \"null\"\n",
                ),
            ),
        ];
        assert!(check_compat(&v11, &snaps).is_ok());
        // Changed without a bump: the 1.1 file gains a call but still says 1.1.
        let mut grown = desc(
            "[[call]]\nname = \"b\"\nmodule = \"core\"\nsummary = \"\"\nargs = []\nok = \"null\"\n[[call]]\nname = \"c\"\nmodule = \"core\"\nsummary = \"\"\nargs = []\nok = \"null\"\n",
        );
        grown.interface = "1.1".into();
        assert!(
            check_compat(&grown, &snaps).unwrap_err()[0]
                .contains("without a new interface version")
        );
        // A break inside major 1 between snapshots.
        let bad = vec![
            ((1, 0), v10),
            ((1, 1), {
                let mut d = desc("");
                d.call.clear();
                d
            }),
        ];
        assert!(
            check_compat(&desc(""), &bad)
                .unwrap_err()
                .iter()
                .any(|f| f.contains("which only a major version may do"))
        );
    }

    #[test]
    fn names_become_rust_names() {
        assert_eq!(camel("core"), "Core");
        assert_eq!(camel("pipeline_list"), "PipelineList");
    }
}
