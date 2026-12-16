//! Reads the slot back out of an OS image a build made, the way an install reads it (Atlas's
//! `atlas-image` and `atlas-bundle`, at the Atlas rev this crate pins), and compares it with the
//! build's own slot file: member for member (name, length, SHA-256), then the whole file.
//!
//! `scripts/build-product.sh` runs it on every `.flash` and `.disk` a build makes and fails the
//! build unless the last line, the comparison's own, is printed. Atlas could not read the first
//! MBR image a board was given (2026-11-23): no build read its own image back.
//!
//! usage: `helios-image-readback IMAGE SLOT_FILE`. The image's file name says what it is: a
//! `.flash` (or `.xz`) is also read with the Flash page's reader.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;

use sha2::{Digest, Sha256};

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A tar's members that carry bytes: name to length and SHA-256.
fn members(tar: &[u8]) -> Result<BTreeMap<String, (u64, String)>, String> {
    let mut found = BTreeMap::new();
    let mut archive = tar::Archive::new(tar);
    for entry in archive.entries().map_err(|e| format!("not a tar: {e}"))? {
        let mut entry = entry.map_err(|e| format!("a tar member: {e}"))?;
        // A directory entry (the build's tar has `boot/`) carries no bytes.
        if entry.header().entry_type().is_dir() {
            continue;
        }
        let name = entry
            .path()
            .map_err(|e| format!("a tar member's name: {e}"))?
            .to_string_lossy()
            .into_owned();
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| format!("{name}: {e}"))?;
        found.insert(name, (bytes.len() as u64, sha256_hex(&bytes)));
    }
    Ok(found)
}

fn read_back(image: &Path, slot_file: &Path) -> Result<(), String> {
    let scratch = tempfile::tempdir().map_err(|e| format!("no scratch directory: {e}"))?;
    let probe = atlas_image::probe_board(image, scratch.path())
        .map_err(|e| format!("{}: the image is not read: {e}", image.display()))?;
    println!("board {:?}, slots {:?}", probe.board, probe.slots);
    let [slot] = probe.slots.as_slice() else {
        return Err(format!(
            "one slot is expected in an image, this one has {:?}",
            probe.slots
        ));
    };
    // The one OS image a person downloads (`.flash`, xz) is also what the Flash page reads, with
    // its own reader: it must name the same board. (Not for the emulator's raw `.disk`: that
    // reader digests every byte of the declared disk.)
    let named = image.to_string_lossy();
    if named.ends_with(".flash") || named.ends_with(".xz") {
        let flash = atlas_image::flash_manifest(image, scratch.path(), None)
            .map_err(|e| format!("the Flash page's reader does not read the image: {e}"))?;
        if flash.manifest.board() != probe.board {
            return Err(format!(
                "the two readers name two boards: {} and {}",
                flash.manifest.board(),
                probe.board
            ));
        }
        println!(
            "the Flash page reads it: board {}, {} bytes written, sha256 {}, {}",
            flash.manifest.board(),
            flash.manifest.image_size(),
            flash.manifest.image_sha256(),
            match &flash.signature {
                atlas_image::SignatureState::Unsigned => "unsigned".to_string(),
                atlas_image::SignatureState::Signed { key_id, .. } => format!(
                    "signed, key id {}",
                    key_id
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                ),
            }
        );
    }
    let mut out = Vec::new();
    let made = atlas_bundle::bundle_from_image(image, scratch.path(), slot, &mut out)
        .map_err(|e| format!("the slot is not read out of the image: {e}"))?;
    println!(
        "slot {} signed {} bundle {} bytes sha256 {}",
        made.manifest.id,
        made.signed,
        out.len(),
        sha256_hex(&out)
    );
    // What a board reads is the members, each name with its bytes: compared first, so a
    // difference is named. Then the whole file: the framing is Lemnos's, so the slot read out of
    // the image is the build's own file byte for byte.
    let built = std::fs::read(slot_file).map_err(|e| format!("{}: {e}", slot_file.display()))?;
    let (mine, theirs) = (members(&out)?, members(&built)?);
    if mine != theirs {
        let mut lines = vec!["the members differ (name: image / build):".to_string()];
        for name in mine
            .keys()
            .chain(theirs.keys())
            .collect::<std::collections::BTreeSet<_>>()
        {
            let (a, b) = (mine.get(name), theirs.get(name));
            if a != b {
                lines.push(format!("  {name}: {a:?} / {b:?}"));
            }
        }
        return Err(lines.join("\n"));
    }
    let (a, b) = (sha256_hex(&out), sha256_hex(&built));
    if (out.len(), &a) != (built.len(), &b) {
        return Err(format!(
            "the members are equal, the whole file is not: {} bytes sha256 {a} read back, {} bytes sha256 {b} built",
            out.len(),
            built.len()
        ));
    }
    println!(
        "equal to the build's own slot file, member for member ({} members) and whole ({} bytes, sha256 {a})",
        mine.len(),
        out.len()
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [image, slot_file] = args.as_slice() else {
        eprintln!("usage: helios-image-readback IMAGE SLOT_FILE");
        return ExitCode::from(2);
    };
    match read_back(Path::new(image), Path::new(slot_file)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(said) => {
            eprintln!("helios-image-readback: {said}");
            ExitCode::FAILURE
        }
    }
}
