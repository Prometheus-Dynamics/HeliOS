//! helios-addon-pack: builds a package as Gaia's `gaia.package.signed-archive` node does, for tests and the
//! bench. Shipped add-ons are built by Gaia.
//!
//! usage: `helios-addon-pack SRC TREE OUT_DIR`
//!   SRC      a directory holding addon.toml and, for a described page, page.toml, and the icons addon.toml names
//!   TREE     the add-on's tree (its payload)
//!   OUT_DIR  where `<name>-<version>-<arch>.addon` is written
//! The signing seed is read from the file named by `ATLAS_BENCH_SEED_FILE` (32 raw bytes or 64 hex).

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use helios_addons::package;

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("helios-addon-pack: {msg}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [src, tree, out] = a.as_slice() else {
        return fail("usage: helios-addon-pack SRC TREE OUT_DIR");
    };
    let Ok(seed_file) = std::env::var("ATLAS_BENCH_SEED_FILE") else {
        return fail("ATLAS_BENCH_SEED_FILE is not set");
    };
    let raw = match fs::read(&seed_file) {
        Ok(r) => r,
        Err(e) => return fail(format!("the seed file: {e}")),
    };
    let seed: [u8; 32] = match raw.len() {
        32 => raw.try_into().unwrap_or([0; 32]),
        _ => match std::str::from_utf8(&raw)
            .ok()
            .and_then(|s| package::unhex32(s.trim()))
        {
            Some(s) => s,
            None => return fail("the seed file is neither 32 bytes nor 64 hex digits"),
        },
    };
    let src = Path::new(src);
    let manifest = match fs::read_to_string(src.join("addon.toml")) {
        Ok(m) => m,
        Err(e) => return fail(format!("addon.toml: {e}")),
    };
    let v: toml::Value = match toml::from_str(&manifest) {
        Ok(v) => v,
        Err(e) => return fail(format!("addon.toml: {e}")),
    };
    let field = |k: &str| {
        v.get("addon")
            .and_then(|a| a.get(k))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned()
    };
    let (name, version, arch) = (field("name"), field("version"), field("arch"));
    let mut members = vec![("addon.toml", manifest.clone().into_bytes())];
    if let Ok(p) = fs::read(src.join("page.toml")) {
        members.push(("page.toml", p));
    }
    // The icons addon.toml names, from SRC beside it, checked as the board checks them.
    let icons: Vec<(String, Vec<u8>)> = match ["icon", "icon-dark"]
        .iter()
        .filter_map(|k| {
            let f = field(k);
            (!f.is_empty()).then_some(f)
        })
        .map(|f| {
            let bytes = fs::read(src.join(&f)).map_err(|e| format!("{f}: {e}"))?;
            helios_addons::icon::check(&f, &bytes)?;
            Ok((f, bytes))
        })
        .collect::<Result<_, String>>()
    {
        Ok(i) => i,
        Err(e) => return fail(e),
    };
    for (f, bytes) in &icons {
        members.push((f.as_str(), bytes.clone()));
    }
    let pkg = match package::build(&name, &version, &members, Path::new(tree), &seed) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let path = Path::new(out).join(format!("{name}-{version}-{arch}.addon"));
    if let Err(e) = fs::write(&path, &pkg) {
        return fail(format!("{}: {e}", path.display()));
    }
    println!(
        "{}  {}",
        package::hex(&package::sha256(&pkg)),
        path.display()
    );
    ExitCode::SUCCESS
}
