fn main() {
    println!("cargo:rerun-if-changed=hot_rwtext.x");
    println!(
        "cargo:rustc-link-search={}",
        std::env::var("CARGO_MANIFEST_DIR").unwrap()
    );
    println!("cargo:rustc-link-arg=-Thot_rwtext.x");
    println!("cargo:rustc-link-arg=-Wl,--no-warn-rwx-segments");
}
