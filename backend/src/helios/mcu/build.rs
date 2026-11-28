use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

fn main() {
    let want_full = env::var_os("CARGO_FEATURE_BUNDLED_UI_FULL").is_some();
    let want_core = env::var_os("CARGO_FEATURE_BUNDLED_UI_CORE").is_some();
    if !want_full && !want_core {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ui_dir = match env::var_os("HELIOS_UI_BUILD_DIR") {
        Some(p) => PathBuf::from(p),
        None => manifest_dir.join("../../../../ui/build"),
    };
    println!("cargo:rerun-if-env-changed=HELIOS_UI_BUILD_DIR");
    println!("cargo:rerun-if-changed={}", ui_dir.display());

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let out_file = out_dir.join("bundled_ui.rs");

    let mut files = Vec::new();
    if ui_dir.is_dir() {
        collect_files(&ui_dir, &ui_dir, &mut files);
    }
    files.sort();

    // Group by canonical route path (stripping `.gz` / `.br`), preferring `.gz` over identity
    // (never picking `.br` since HTTP-only loopback/LAN browsers restrict Brotli to HTTPS).
    let mut routes: BTreeMap<String, (PathBuf, bool)> = BTreeMap::new();
    for rel in &files {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.ends_with(".br") {
            continue;
        }
        let (route_rel, is_gz) = match rel_str.strip_suffix(".gz") {
            Some(base) => (base.to_string(), true),
            None => (rel_str, false),
        };
        if !want_full && is_heavy_optional_asset(&route_rel) {
            continue;
        }
        let route = format!("/{route_rel}");
        let full_path = ui_dir.join(rel);
        match routes.get(&route) {
            Some((_, true)) => {} // already have gzip twin
            _ => {
                routes.insert(route, (full_path, is_gz));
            }
        }
    }

    let mut code = String::new();
    let mut total_bytes: usize = 0;
    code.push_str("use crate::ui::{ContentEncoding, StaticUiBundle, UiAsset};\n\n");
    code.push_str("pub const BUNDLED_ASSETS: &[UiAsset<'static>] = &[\n");
    for (route, (abs_path, is_gz)) in &routes {
        let meta = fs::metadata(abs_path).expect("stat ui asset");
        total_bytes += meta.len() as usize;
        println!("cargo:rerun-if-changed={}", abs_path.display());
        let mime = content_type_for_path(route);
        let enc = if *is_gz { "ContentEncoding::Gzip" } else { "ContentEncoding::Identity" };
        let immutable = route.starts_with("/_app/immutable/");
        let abs_str = abs_path.canonicalize().unwrap_or_else(|_| abs_path.clone());
        code.push_str(&format!("    UiAsset {{ path: {:?}, content_type: {:?}, encoding: {enc}, immutable: {immutable}, body: include_bytes!({:?}) }},\n", route, mime, abs_str.to_string_lossy()));
    }
    code.push_str("];\n\n");
    code.push_str(&format!("pub const BUNDLED_UI_BYTES: usize = {total_bytes};\n"));
    code.push_str("pub const BUNDLED_UI: StaticUiBundle<'static> = StaticUiBundle::new(BUNDLED_ASSETS);\n");

    fs::write(&out_file, code).expect("write bundled_ui.rs");
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_path_buf());
        }
    }
}

fn is_heavy_optional_asset(rel: &str) -> bool {
    let ext = rel.rsplit('.').next().unwrap_or("");
    ext.eq_ignore_ascii_case("glb")
        || ext.eq_ignore_ascii_case("gltf")
        || ext.eq_ignore_ascii_case("woff2")
        || ext.eq_ignore_ascii_case("woff")
        || ext.eq_ignore_ascii_case("ttf")
        || ext.eq_ignore_ascii_case("otf")
}

fn content_type_for_path(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    if ext.eq_ignore_ascii_case("html") {
        "text/html; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs") {
        "text/javascript; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("css") {
        "text/css; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("map") {
        "application/json"
    } else if ext.eq_ignore_ascii_case("webmanifest") {
        "application/manifest+json"
    } else if ext.eq_ignore_ascii_case("svg") {
        "image/svg+xml"
    } else if ext.eq_ignore_ascii_case("png") {
        "image/png"
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        "image/jpeg"
    } else if ext.eq_ignore_ascii_case("webp") {
        "image/webp"
    } else if ext.eq_ignore_ascii_case("ico") {
        "image/x-icon"
    } else if ext.eq_ignore_ascii_case("woff2") {
        "font/woff2"
    } else if ext.eq_ignore_ascii_case("woff") {
        "font/woff"
    } else if ext.eq_ignore_ascii_case("ttf") {
        "font/ttf"
    } else if ext.eq_ignore_ascii_case("glb") {
        "model/gltf-binary"
    } else if ext.eq_ignore_ascii_case("wasm") {
        "application/wasm"
    } else if ext.eq_ignore_ascii_case("txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}
