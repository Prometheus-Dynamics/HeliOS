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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Description {
    version: u32,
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

fn generate(d: &Description) -> String {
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
    let _ = writeln!(w, "/// Every call, in the description's order.");
    let _ = writeln!(w, "pub const CALLS: &[Call] = &[");
    for c in &d.call {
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
    let _ = writeln!(w, "/// Every update topic.");
    let _ = writeln!(w, "pub const TOPICS: &[Topic] = &[");
    for t in &d.topic {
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
    let generated = rustfmt(&generate(&description))?;
    let mut stale = Vec::new();
    for out in OUTPUTS {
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

    #[test]
    fn names_become_rust_names() {
        assert_eq!(camel("core"), "Core");
        assert_eq!(camel("pipeline_list"), "PipelineList");
    }
}
