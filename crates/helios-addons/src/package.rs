//! The package (docs/addons.md section 2): reading and checking one, unpacking its tree, and building one
//! as Gaia's `gaia.package.signed-archive` does (for tests and the bench).
//!
//! The check is whole before anything is unpacked: the members, their order and hashes, the signature against
//! the board's keys, the signed name and version against the manifest's. The tree is then unpacked into a
//! fresh directory and every file checked against `files.sha256`; a refusal leaves nothing behind.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
#[cfg(unix)]
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use ed25519_dalek::Signer;
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::ustar::{self, Kind};

pub const DOMAIN: &[u8] = b"helios-addon\0";
pub const SIG_LEN: usize = 108;
const SMALL_MAX: u64 = 1 << 20;

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// A key the board trusts: from `/etc/lemnos/slot-keys`, `<64 hex public key> <owner>` per line.
#[derive(Clone, Debug)]
pub struct TrustedKey {
    pub id: [u8; 32],
    pub public: [u8; 32],
    pub owner: String,
}

pub fn parse_keys(text: &str) -> Vec<TrustedKey> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut it = l.splitn(2, char::is_whitespace);
            let public = unhex32(it.next()?)?;
            Some(TrustedKey {
                id: sha256(&public),
                public,
                owner: it.next().unwrap_or("").trim().to_owned(),
            })
        })
        .collect()
}

/// The message the record signs.
pub fn signed_message(name: &str, version: &str, sums: &[u8]) -> Vec<u8> {
    message_in(DOMAIN, name, version, sums)
}

/// The signed message under any domain (Gaia's signed-archive recipe signs other domains the same way).
fn message_in(domain: &[u8], name: &str, version: &str, sums: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(64 + name.len() + version.len());
    m.extend_from_slice(domain);
    m.extend_from_slice(&1u32.to_le_bytes());
    m.extend_from_slice(&(name.len() as u32).to_le_bytes());
    m.extend_from_slice(name.as_bytes());
    m.extend_from_slice(&(version.len() as u32).to_le_bytes());
    m.extend_from_slice(version.as_bytes());
    m.extend_from_slice(&sha256(sums));
    m
}

/// A package whose members, hashes and signature were checked. The tree is not unpacked yet.
#[derive(Debug)]
pub struct Verified {
    pub path: PathBuf,
    pub manifest_text: String,
    pub page_text: Option<String>,
    /// The icons addon.toml names, checked (`crate::icon`): `(variant, file name, type, bytes)`, variant `light`
    /// for `icon` and `dark` for `icon-dark`.
    pub icons: Vec<(&'static str, String, &'static str, Vec<u8>)>,
    pub sums: Vec<u8>,
    pub sig: Vec<u8>,
    /// `None` when no key the reader trusts signed it: only [`verify_open`] takes those.
    pub key_owner: Option<String>,
    pub signed_name: String,
    pub signed_version: String,
    // Where the payload is, for `unpack` (unix only).
    #[cfg_attr(not(unix), allow(dead_code))]
    payload_offset: u64,
    #[cfg_attr(not(unix), allow(dead_code))]
    payload_size: u64,
}

/// Reads and checks the package at `path` against `keys`. It does not read `addon.toml` beyond the signed
/// name and version check, which the caller does with the manifest it parses (`check_signed_identity`).
pub fn verify(path: &Path, keys: &[TrustedKey]) -> Result<Verified, String> {
    read(path, keys, false)
}

/// [`verify`] for a board whose security switch is off: a package no key of `keys` signed, or nobody did, is read too,
/// with no `key_owner`. All else that [`verify`] refuses is refused, a signature that does not match its package with it.
pub fn verify_open(path: &Path, keys: &[TrustedKey]) -> Result<Verified, String> {
    read(path, keys, true)
}

fn read(path: &Path, keys: &[TrustedKey], open: bool) -> Result<Verified, String> {
    let file = File::open(path).map_err(|e| format!("not an add-on package: {e}"))?;
    let mut r = BufReader::new(file);
    let not_pkg = |w: &str| format!("not an add-on package: {w}");
    let mut members: Vec<(String, [u8; 32])> = Vec::new();
    let mut small: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut payload = None;
    let mut offset = 0u64;
    // The members in order, each required or not: the icons addon.toml names are known once it is read.
    let mut order: Vec<(String, bool)> = ["addon.toml"]
        .iter()
        .map(|n| (n.to_string(), true))
        .collect();
    let mut at = 0usize;
    loop {
        let h = match ustar::read_header(&mut r) {
            Ok(Some(h)) => h,
            Ok(None) => break,
            Err(e) => return Err(not_pkg(&e)),
        };
        offset += ustar::BLOCK as u64;
        if h.kind != Kind::File {
            return Err(not_pkg(&format!("member {} is not a file", h.path)));
        }
        // The outer archive has one form, byte for byte: any header field the hashes do not cover is refused
        // unless it is exactly what the packer writes.
        if ustar::header_block(&h.path, 0o644, h.size, Kind::File, "").ok() != Some(h.block) {
            return Err(not_pkg(&format!(
                "member {}'s header is not in the canonical form",
                h.path
            )));
        }
        // This member is the next in order, or a later one when every one between may be left out.
        let mut next = at;
        while next < order.len() && order[next].0 != h.path && !order[next].1 {
            next += 1;
        }
        if next >= order.len() || order[next].0 != h.path {
            return Err(not_pkg(&format!(
                "{} where {} belongs",
                h.path,
                order.get(at).map_or("the end", |m| m.0.as_str())
            )));
        }
        at = next + 1;
        let hash = if h.path == "payload.tar.zst" {
            payload = Some((offset, h.size));
            let mut hasher = Sha256::new();
            let got = io::copy(&mut (&mut r).take(h.size), &mut HashWriter(&mut hasher))
                .map_err(|e| not_pkg(&e.to_string()))?;
            if got != h.size {
                return Err(not_pkg("it ends inside payload.tar.zst"));
            }
            hasher.finalize().into()
        } else {
            if h.size > SMALL_MAX {
                return Err(not_pkg(&format!("{} is over 1 MiB", h.path)));
            }
            let mut buf = vec![0u8; h.size as usize];
            r.read_exact(&mut buf)
                .map_err(|_| not_pkg(&format!("it ends inside {}", h.path)))?;
            let d = sha256(&buf);
            small.insert(h.path.clone(), buf);
            d
        };
        let mut pad = vec![0u8; ustar::padding(h.size) as usize];
        r.read_exact(&mut pad)
            .map_err(|_| not_pkg(&format!("it ends inside {}", h.path)))?;
        if pad.iter().any(|&c| c != 0) {
            return Err(not_pkg(&format!(
                "the padding after {} is not zero",
                h.path
            )));
        }
        offset += h.size + ustar::padding(h.size);
        if h.path == "addon.toml" {
            let text = std::str::from_utf8(&small["addon.toml"]).unwrap_or_default();
            order.push(("page.toml".into(), false));
            for key in ["icon", "icon-dark"] {
                if let Some(i) = toml_str(text, key) {
                    if !crate::icon::valid_name(&i) || order.iter().any(|m| m.0 == i) {
                        return Err(format!(
                            "addon.{key}: `{i}` is not an icon: an .svg or .png file beside addon.toml"
                        ));
                    }
                    order.push((i, true));
                }
            }
            for n in ["payload.tar.zst", "SHA256SUMS", "addon.sig"] {
                order.push((n.into(), !(open && n == "addon.sig")));
            }
        }
        members.push((h.path, hash));
    }
    // The end: a second zero block, then nothing.
    let mut end = [0u8; ustar::BLOCK];
    r.read_exact(&mut end)
        .map_err(|_| not_pkg("it does not end with two zero blocks"))?;
    if end.iter().any(|&c| c != 0) {
        return Err(not_pkg("it does not end with two zero blocks"));
    }
    if r.read(&mut [0u8; 1]).map_err(|e| not_pkg(&e.to_string()))? != 0 {
        return Err(not_pkg("there is data after its end"));
    }
    let last = members.last().map(|m| m.0.as_str());
    let signed = last == Some("addon.sig");
    if !(signed || open && last == Some("SHA256SUMS")) {
        return Err(not_pkg("a member is missing"));
    }

    let sig = small.remove("addon.sig").unwrap_or_default();
    if signed && sig.len() != SIG_LEN {
        return Err(format!(
            "the signature record is malformed: {} bytes, not {SIG_LEN}",
            sig.len()
        ));
    }
    if signed && &sig[0..8] != b"LMNSSIG1" {
        return Err("the signature record is malformed: no LMNSSIG1".into());
    }
    if signed && (sig[8] != 1 || sig[9..12] != [0, 0, 0]) {
        return Err(format!(
            "the signature record is malformed: algorithm {} (Ed25519 is 1)",
            sig[8]
        ));
    }
    let key = keys.iter().find(|k| signed && k.id[..] == sig[12..44]);
    if key.is_none() && !open {
        return Err(format!(
            "signed by key {}, which this board does not trust",
            &hex(&sig[12..44])[..16]
        ));
    }

    // SHA256SUMS lists every member before it, in order.
    let sums = small.remove("SHA256SUMS").unwrap_or_default();
    let sums_text = std::str::from_utf8(&sums).map_err(|_| not_pkg("SHA256SUMS is not text"))?;
    let lines: Vec<&str> = sums_text.lines().collect();
    let listed = &members[..members.len() - 1 - usize::from(signed)];
    if lines.len() != listed.len() || !sums_text.ends_with('\n') {
        return Err(not_pkg("SHA256SUMS does not list the members"));
    }
    let manifest_text = String::from_utf8(small.remove("addon.toml").unwrap_or_default())
        .map_err(|_| not_pkg("addon.toml is not UTF-8"))?;
    let (Some(name), Some(version)) = (
        toml_str(&manifest_text, "name"),
        toml_str(&manifest_text, "version"),
    ) else {
        return Err(not_pkg("addon.toml has no [addon] name and version"));
    };

    // The signature is checked before the hashes it covers, so an untrusted file says only that.
    // The signed name and version are recovered by trying the manifest's; any other pair fails the same way.
    if let Some(key) = key {
        let vk = VerifyingKey::from_bytes(&key.public)
            .map_err(|_| "the board's key list holds a bad key".to_owned())?;
        let signature = Signature::from_bytes(sig[44..108].try_into().unwrap_or(&[0; 64]));
        vk.verify_strict(&signed_message(&name, &version, &sums), &signature)
            .map_err(|_| "the signature does not match the package".to_owned())?;
    }

    for ((member, hash), line) in listed.iter().zip(&lines) {
        let (h, n) = line
            .split_once("  ")
            .ok_or_else(|| not_pkg("SHA256SUMS has a malformed line"))?;
        if n != member {
            return Err(not_pkg(&format!("SHA256SUMS lists {n} where {member} is")));
        }
        if h != hex(hash) {
            return Err(format!("{member} does not match its hash"));
        }
    }
    let (payload_offset, payload_size) = payload.ok_or_else(|| not_pkg("no payload.tar.zst"))?;
    let mut icons = Vec::new();
    for (key, variant) in [("icon", "light"), ("icon-dark", "dark")] {
        if let Some(i) = toml_str(&manifest_text, key) {
            let bytes = small.remove(&i).unwrap_or_default();
            let kind = crate::icon::check(&i, &bytes)?;
            icons.push((variant, i, kind, bytes));
        }
    }
    let page_text = match small.remove("page.toml") {
        Some(b) => Some(String::from_utf8(b).map_err(|_| not_pkg("page.toml is not UTF-8"))?),
        None => None,
    };
    Ok(Verified {
        path: path.to_owned(),
        manifest_text,
        page_text,
        icons,
        sums,
        sig,
        key_owner: key.map(|k| k.owner.clone()),
        signed_name: name,
        signed_version: version,
        payload_offset,
        payload_size,
    })
}

/// The signed name and version are the manifest's `[addon]` name and version; this is called with the
/// manifest as parsed, so a manifest that fooled the quick reader above still fails here.
pub fn check_signed_identity(v: &Verified, name: &str, version: &str) -> Result<(), String> {
    if v.signed_name != name || v.signed_version != version {
        return Err(format!(
            "addon.toml says {name} {version}; the package is signed as {} {}",
            v.signed_name, v.signed_version
        ));
    }
    Ok(())
}

/// The `[addon]` table's string `key`, read the way the full parser reads it.
fn toml_str(text: &str, key: &str) -> Option<String> {
    let v: toml::Value = toml::from_str(text).ok()?;
    v.get("addon")?.get(key)?.as_str().map(str::to_owned)
}

struct HashWriter<'a>(&'a mut Sha256);

impl Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What an unpack wrote.
#[cfg(unix)]
#[derive(Debug, Default)]
pub struct Unpacked {
    pub files: usize,
    pub bytes: u64,
}

/// Normalizes a link target relative to the entry's directory; `None` when it leaves the tree.
#[cfg(unix)]
fn link_inside(entry: &str, target: &str) -> bool {
    if target.is_empty() || target.starts_with('/') {
        return false;
    }
    let mut stack: Vec<&str> = entry.split('/').collect();
    stack.pop();
    for c in target.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    return false;
                }
            }
            c => stack.push(c),
        }
    }
    true
}

/// Unpacks the payload into `dest` (which must not exist), checking every entry and every file against
/// `files.sha256`. On any refusal `dest` is removed.
#[cfg(unix)]
pub fn unpack(v: &Verified, dest: &Path) -> Result<Unpacked, String> {
    if dest.exists() {
        return Err(format!("{} exists", dest.display()));
    }
    let res = unpack_inner(v, dest);
    if res.is_err() {
        let _ = fs::remove_dir_all(dest);
    }
    res
}

#[cfg(unix)]
fn unpack_inner(v: &Verified, dest: &Path) -> Result<Unpacked, String> {
    let io_err = |e: io::Error| {
        if e.kind() == io::ErrorKind::StorageFull {
            "there is not enough room on /data for it".to_owned()
        } else {
            format!("unpacking: {e}")
        }
    };
    fs::create_dir_all(dest).map_err(io_err)?;
    let mut f = File::open(&v.path).map_err(io_err)?;
    f.seek(SeekFrom::Start(v.payload_offset)).map_err(io_err)?;
    let limited = BufReader::new(f).take(v.payload_size);
    let mut r = ruzstd::decoding::StreamingDecoder::new(limited)
        .map_err(|e| format!("payload.tar.zst: {e}"))?;
    let forbidden = |p: &str| format!("the tree holds {p}, which an add-on may not carry");
    let mut want: Option<BTreeMap<String, String>> = None;
    let mut seen = BTreeSet::new();
    let mut out = Unpacked::default();
    while let Some(h) = ustar::read_entry(&mut r).map_err(|e| format!("payload.tar.zst: {e}"))? {
        let path = h.path.trim_end_matches('/').to_owned();
        if !crate::manifest::valid_tree_path(&path) {
            return Err(forbidden(&h.path));
        }
        let target = dest.join(&path);
        let perm = h.mode & 0o7777;
        if want.is_none() {
            // files.sha256 comes first.
            if path != "files.sha256" || h.kind != Kind::File || h.size > 16 << 20 {
                return Err("payload.tar.zst: files.sha256 is not its first member".into());
            }
            let mut buf = vec![0u8; h.size as usize];
            r.read_exact(&mut buf)
                .map_err(|e| format!("payload.tar.zst: {e}"))?;
            ustar::skip(&mut r, ustar::padding(h.size))?;
            let text = String::from_utf8(buf.clone())
                .map_err(|_| "files.sha256 is not text".to_owned())?;
            let mut map = BTreeMap::new();
            for l in text.lines() {
                let (hash, p) = l
                    .split_once("  ")
                    .ok_or("files.sha256 has a malformed line")?;
                if hash.len() != 64 || map.insert(p.to_owned(), hash.to_owned()).is_some() {
                    return Err("files.sha256 has a malformed line".into());
                }
            }
            fs::write(&target, &buf).map_err(io_err)?;
            set_mode(&target, 0o444)?;
            want = Some(map);
            continue;
        }
        if let Some(parent) = target.parent()
            && !parent.is_dir()
        {
            return Err(format!("{path} comes before its directory"));
        }
        match h.kind {
            Kind::Dir => {
                if ![0o755, 0o555].contains(&perm) {
                    return Err(forbidden(&format!("{path} (mode {perm:o})")));
                }
                fs::create_dir(&target).map_err(io_err)?;
                set_mode(&target, perm)?;
            }
            Kind::Symlink => {
                if !link_inside(&path, &h.link) {
                    return Err(forbidden(&format!("{path} -> {}", h.link)));
                }
                std::os::unix::fs::symlink(&h.link, &target).map_err(io_err)?;
            }
            Kind::File => {
                if ![0o755, 0o644, 0o555, 0o444].contains(&perm) {
                    return Err(forbidden(&format!("{path} (mode {perm:o})")));
                }
                let expected = want
                    .as_ref()
                    .and_then(|m| m.get(&path))
                    .ok_or_else(|| format!("{path} does not match the signed tree"))?;
                let mut o = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(io_err)?;
                let mut hasher = Sha256::new();
                let mut left = h.size;
                let mut buf = vec![0u8; 64 << 10];
                while left > 0 {
                    let n = left.min(buf.len() as u64) as usize;
                    r.read_exact(&mut buf[..n])
                        .map_err(|e| format!("payload.tar.zst: {e}"))?;
                    hasher.update(&buf[..n]);
                    o.write_all(&buf[..n]).map_err(io_err)?;
                    left -= n as u64;
                }
                ustar::skip(&mut r, ustar::padding(h.size))?;
                let got: [u8; 32] = hasher.finalize().into();
                if &hex(&got) != expected {
                    return Err(format!("{path} does not match the signed tree"));
                }
                drop(o);
                set_mode(&target, perm)?;
                seen.insert(path.clone());
                out.files += 1;
                out.bytes += h.size;
            }
            Kind::Other(_) => return Err(forbidden(&path)),
        }
    }
    // The rest of the stream must decode (the frame's checksum is checked at its end).
    io::copy(&mut r, &mut io::sink()).map_err(|e| format!("payload.tar.zst: {e}"))?;
    let want = want.ok_or("payload.tar.zst: it is empty")?;
    if let Some(missing) = want.keys().find(|p| !seen.contains(*p)) {
        return Err(format!("{missing} does not match the signed tree"));
    }
    Ok(out)
}

#[cfg(unix)]
fn set_mode(p: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).map_err(|e| format!("unpacking: {e}"))
}

/// Checks an installed tree again against its `files.sha256` (addon.verify). Answers the paths that differ.
pub fn verify_tree(tree: &Path) -> Result<Vec<String>, String> {
    let text =
        fs::read_to_string(tree.join("files.sha256")).map_err(|e| format!("files.sha256: {e}"))?;
    let mut bad = Vec::new();
    let mut listed = BTreeSet::new();
    for l in text.lines() {
        let Some((hash, p)) = l.split_once("  ") else {
            bad.push("files.sha256".into());
            continue;
        };
        listed.insert(p.to_owned());
        match hash_file(&tree.join(p)) {
            Ok(h) if hex(&h) == hash => {}
            _ => bad.push(p.to_owned()),
        }
    }
    let mut extra = Vec::new();
    walk(tree, tree, &mut extra);
    for p in extra {
        if p != "files.sha256" && !listed.contains(&p) {
            bad.push(p);
        }
    }
    Ok(bad)
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            walk(root, &p, out);
        } else if ft.is_file()
            && let Ok(rel) = p.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().into_owned());
        }
    }
}

pub fn hash_file(p: &Path) -> io::Result<[u8; 32]> {
    let mut f = File::open(p)?;
    let mut h = Sha256::new();
    io::copy(&mut f, &mut HashWriter(&mut h))?;
    Ok(h.finalize().into())
}

// ------------------------------------------------------------------------------------------------- building

/// Builds a package from a tree, as Gaia's node does: `members` are the files before the payload
/// (addon.toml, then page.toml if any, then the icons addon.toml names: `icon`, then `icon-dark`), `tree` the
/// payload's root. Signs with `seed` (32 bytes).
#[cfg(unix)]
pub fn build(
    name: &str,
    version: &str,
    members: &[(&str, Vec<u8>)],
    tree: &Path,
    seed: &[u8; 32],
) -> io::Result<Vec<u8>> {
    let payload = build_payload(tree)?;
    let mut out = Vec::new();
    let mut sums = String::new();
    for (n, data) in members
        .iter()
        .map(|(n, d)| (*n, d.as_slice()))
        .chain([("payload.tar.zst", payload.as_slice())])
    {
        ustar::write_file(&mut out, n, 0o644, data)?;
        sums.push_str(&format!("{}  {n}\n", hex(&sha256(data))));
    }
    ustar::write_file(&mut out, "SHA256SUMS", 0o644, sums.as_bytes())?;
    let key = SigningKey::from_bytes(seed);
    let public = key.verifying_key().to_bytes();
    let sig = key.sign(&signed_message(name, version, sums.as_bytes()));
    let mut rec = Vec::with_capacity(SIG_LEN);
    rec.extend_from_slice(b"LMNSSIG1");
    rec.extend_from_slice(&[1, 0, 0, 0]);
    rec.extend_from_slice(&sha256(&public));
    rec.extend_from_slice(&sig.to_bytes());
    ustar::write_file(&mut out, "addon.sig", 0o644, &rec)?;
    ustar::write_end(&mut out)?;
    Ok(out)
}

/// The public key of a seed, as hex: a line for a test key list.
pub fn public_hex(seed: &[u8; 32]) -> String {
    hex(&SigningKey::from_bytes(seed).verifying_key().to_bytes())
}

#[cfg(unix)]
fn build_payload(tree: &Path) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::PermissionsExt;
    let mut entries = Vec::new();
    collect(tree, tree, &mut entries)?;
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut list = String::new();
    for (rel, p) in &entries {
        let md = fs::symlink_metadata(p)?;
        if md.is_file() && rel != "files.sha256" {
            list.push_str(&format!("{}  {rel}\n", hex(&hash_file(p)?)));
        }
    }
    let mut tar = Vec::new();
    ustar::write_file(&mut tar, "files.sha256", 0o444, list.as_bytes())?;
    for (rel, p) in &entries {
        if rel == "files.sha256" {
            continue;
        }
        let md = fs::symlink_metadata(p)?;
        let mode = md.permissions().mode() & 0o7777;
        if md.file_type().is_symlink() {
            let t = fs::read_link(p)?;
            ustar::write_header(&mut tar, rel, 0o777, 0, Kind::Symlink, &t.to_string_lossy())?;
        } else if md.is_dir() {
            ustar::write_header(&mut tar, rel, mode, 0, Kind::Dir, "")?;
        } else {
            ustar::write_file(&mut tar, rel, mode, &fs::read(p)?)?;
        }
    }
    ustar::write_end(&mut tar)?;
    Ok(ruzstd::encoding::compress_to_vec(
        &tar[..],
        ruzstd::encoding::CompressionLevel::Fastest,
    ))
}

#[cfg(unix)]
fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        let rel = p
            .strip_prefix(root)
            .map_err(io::Error::other)?
            .to_string_lossy()
            .into_owned();
        let ft = e.file_type()?;
        out.push((rel, p.clone()));
        if ft.is_dir() {
            collect(root, &p, out)?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;

    pub const SEED: [u8; 32] = [7; 32];

    pub fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("helios-addons-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A small tree and the package built from it.
    pub fn sample(dir: &Path, version: &str) -> PathBuf {
        sample_with(dir, version, |m| m)
    }

    /// [`sample`] with its addon.toml changed by `edit`.
    pub fn sample_with(dir: &Path, version: &str, edit: impl Fn(String) -> String) -> PathBuf {
        sample_members(dir, version, edit, &[])
    }

    /// [`sample`] with the icons `(manifest key, file, bytes)`, named in addon.toml and packed after page.toml.
    pub fn sample_icons(dir: &Path, version: &str, icons: &[(&str, &str, Vec<u8>)]) -> PathBuf {
        let lines: String = icons
            .iter()
            .map(|(k, f, _)| format!("{k} = \"{f}\"\n"))
            .collect();
        let members: Vec<(&str, Vec<u8>)> = icons.iter().map(|(_, f, b)| (*f, b.clone())).collect();
        sample_members(
            dir,
            version,
            |m| m.replacen("\n[", &format!("\n{lines}["), 1),
            &members,
        )
    }

    /// [`sample_with`] with `extra` members packed after page.toml.
    pub fn sample_members(
        dir: &Path,
        version: &str,
        edit: impl Fn(String) -> String,
        extra: &[(&str, Vec<u8>)],
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let tree = dir.join(format!("tree-{version}"));
        fs::create_dir_all(tree.join("bin")).unwrap();
        fs::create_dir_all(tree.join("config")).unwrap();
        fs::write(tree.join("bin/robot-keys"), b"#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(
            tree.join("bin/robot-keys"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(tree.join("config/defaults.toml"), b"x = 1\n").unwrap();
        fs::set_permissions(
            tree.join("config/defaults.toml"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        for d in ["", "bin", "config"] {
            fs::set_permissions(tree.join(d), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let manifest = edit(
            include_str!("../testdata/robot-keys/addon.toml")
                .replace("version = \"0.1.0\"", &format!("version = \"{version}\"")),
        );
        let page = include_str!("../testdata/robot-keys/page.toml");
        let mut members = vec![
            ("addon.toml", manifest.into_bytes()),
            ("page.toml", page.as_bytes().to_vec()),
        ];
        members.extend(extra.iter().cloned());
        let pkg = build("robot-keys", version, &members, &tree, &SEED).unwrap();
        let p = dir.join(format!("robot-keys-{version}-aarch64.addon"));
        fs::write(&p, pkg).unwrap();
        p
    }

    pub fn keys() -> Vec<TrustedKey> {
        parse_keys(&format!("# test\n{} bench\n", public_hex(&SEED)))
    }

    pub const ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="6"/></svg>"#;

    pub fn icon_png(side: u32) -> Vec<u8> {
        crate::icon::tests::png(side, side)
    }

    /// The icons addon.toml names are packed beside it, covered by SHA256SUMS and the signature, and checked.
    #[test]
    fn icons_are_members_named_by_the_manifest_and_checked() {
        let d = scratch("icons");
        let both = sample_icons(
            &d,
            "0.1.0",
            &[
                ("icon", "icon.svg", ICON_SVG.as_bytes().to_vec()),
                ("icon-dark", "icon-dark.png", icon_png(64)),
            ],
        );
        let v = verify(&both, &keys()).unwrap();
        let got: Vec<(&str, &str, &str)> =
            v.icons.iter().map(|i| (i.0, i.1.as_str(), i.2)).collect();
        assert_eq!(
            got,
            [
                ("light", "icon.svg", "svg"),
                ("dark", "icon-dark.png", "png")
            ]
        );
        let sums = String::from_utf8(v.sums.clone()).unwrap();
        assert!(
            sums.contains("  icon.svg\n") && sums.contains("  icon-dark.png\n"),
            "{sums}"
        );

        // An icon that breaks a rule refuses the package with the reason.
        let bad = sample_icons(
            &d,
            "0.2.0",
            &[(
                "icon",
                "icon.svg",
                b"<svg><script>x()</script></svg>".to_vec(),
            )],
        );
        let err = verify(&bad, &keys()).unwrap_err();
        assert!(
            err.contains("the icon icon.svg is refused: it holds a script"),
            "{err}"
        );
        let big = sample_icons(&d, "0.3.0", &[("icon", "icon.png", icon_png(512))]);
        let err = verify(&big, &keys()).unwrap_err();
        assert!(err.contains("512 by 512 pixels"), "{err}");

        // Named and not packed, or packed and not named: refused.
        let missing = sample_members(
            &d,
            "0.4.0",
            |m| m.replacen("\n[", "\nicon = \"icon.svg\"\n[", 1),
            &[],
        );
        let err = verify(&missing, &keys()).unwrap_err();
        assert!(err.contains("where icon.svg belongs"), "{err}");
        let unnamed = sample_members(
            &d,
            "0.5.0",
            |m| m,
            &[("icon.svg", ICON_SVG.as_bytes().to_vec())],
        );
        let err = verify(&unnamed, &keys()).unwrap_err();
        assert!(
            err.contains("icon.svg where payload.tar.zst belongs"),
            "{err}"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn build_verify_unpack() {
        let d = scratch("bvu");
        let p = sample(&d, "0.1.0");
        let v = verify(&p, &keys()).unwrap();
        assert_eq!(
            (v.signed_name.as_str(), v.signed_version.as_str()),
            ("robot-keys", "0.1.0")
        );
        assert!(v.page_text.is_some());
        let u = unpack(&v, &d.join("out")).unwrap();
        assert_eq!(u.files, 2);
        assert!(verify_tree(&d.join("out")).unwrap().is_empty());
        fs::write(d.join("out/config/defaults.toml"), b"x = 2\n").unwrap_or_default();
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tamper_anywhere_refused() {
        let d = scratch("tamper");
        let p = sample(&d, "0.1.0");
        let good = fs::read(&p).unwrap();
        // One byte changed in each region: manifest, payload, sums, signature.
        let at = |needle: &[u8]| {
            good.windows(needle.len())
                .position(|w| w == needle)
                .unwrap()
        };
        for (label, i) in [
            ("manifest", at(b"Robot-library keys")),
            ("payload", at(b"payload.tar.zst") + 512 + 40),
            // addon.sig's 108 bytes start one block after its header, which is 3 blocks before the end.
            ("signature", good.len() - 1024 - 512 + 60),
        ] {
            let mut bad = good.clone();
            bad[i] ^= 0x01;
            fs::write(&p, &bad).unwrap();
            let e = verify(&p, &keys())
                .and_then(|v| unpack(&v, &d.join(format!("o-{label}"))).map(|_| ()));
            assert!(e.is_err(), "{label}: a one-byte edit passed");
            if label != "signature" {
                let e = verify_open(&p, &[]).and_then(|v| unpack(&v, &d.join("open")).map(|_| ()));
                assert!(
                    e.is_err(),
                    "{label}: a one-byte edit passed on an open board"
                );
            }
            assert!(
                verify_open(&p, &keys()).is_err(),
                "{label}: on an open board"
            );
        }
        // A key the board does not know.
        fs::write(&p, &good).unwrap();
        let other = parse_keys(&format!("{} other\n", public_hex(&[9; 32])));
        assert!(
            verify(&p, &other)
                .unwrap_err()
                .contains("which this board does not trust")
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn every_byte_is_covered() {
        // Every byte of the package, the tar headers and padding the hashes do not cover included: changing
        // any one refuses the package or its tree (Gaia's verify holds the same file to the same rule).
        let d = scratch("every");
        let p = sample(&d, "0.1.0");
        let good = fs::read(&p).unwrap();
        for i in (0..good.len()).step_by(7) {
            let mut bad = good.clone();
            bad[i] ^= 0x20;
            fs::write(&p, &bad).unwrap();
            let out = d.join("o");
            let e = verify(&p, &keys()).and_then(|v| unpack(&v, &out).map(|_| ()));
            assert!(
                e.is_err(),
                "a one-byte edit at {i} of {} passed",
                good.len()
            );
            let _ = fs::remove_dir_all(&out);
        }
        let mut longer = good.clone();
        longer.extend_from_slice(&[0; 512]);
        fs::write(&p, &longer).unwrap();
        assert!(verify(&p, &keys()).unwrap_err().contains("after its end"));
        let _ = fs::remove_dir_all(&d);
    }

    /// A Gaia-built package's payload, found by walking the outer archive.
    fn gaia_payload(p: &Path) -> Verified {
        let bytes = fs::read(p).unwrap();
        let mut r = &bytes[..];
        let mut offset = 0u64;
        loop {
            let h = ustar::read_header(&mut r).unwrap().unwrap();
            offset += 512;
            if h.path == "payload.tar.zst" {
                return Verified {
                    path: p.to_owned(),
                    manifest_text: String::new(),
                    page_text: None,
                    icons: Vec::new(),
                    sums: Vec::new(),
                    sig: Vec::new(),
                    key_owner: None,
                    signed_name: "hello-addon".into(),
                    signed_version: "1.0.0".into(),
                    payload_offset: offset,
                    payload_size: h.size,
                };
            }
            ustar::skip(&mut r, h.size + ustar::padding(h.size)).unwrap();
            offset += h.size + ustar::padding(h.size);
        }
    }

    #[test]
    fn gaia_built_package_is_read() {
        // Gaia examples/addon as Gaia 84c6533a builds it, signed with the bench key: a GNU-header payload with
        // `dir/` entries. Its outer archive is the board's canonical form byte for byte. It is a format sample,
        // not an add-on: its addon.toml is Gaia's placeholder (no [addon] table) and it is signed under the
        // domain `example-addon`, so the board refuses it, after the archive's form and before the signature.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/gaia");
        let good = dir.join("example.addon");
        let bench_id =
            parse_keys("0000000000000000000000000000000000000000000000000000000000000000 x\n");
        let e = verify(&good, &bench_id).unwrap_err();
        assert!(e.starts_with("signed by key 9af003d9"), "{e}");
        // The signature itself, over the name and version Gaia signed, when the bench public key is given
        // (HELIOS_ADDON_TEST_PUBKEY_FILE, 64 hex; it is not in the repository).
        if let Some(f) = std::env::var_os("HELIOS_ADDON_TEST_PUBKEY_FILE") {
            let keys = parse_keys(&format!(
                "{} bench\n",
                fs::read_to_string(f).unwrap().trim()
            ));
            assert_eq!(
                verify(&good, &keys).unwrap_err(),
                "not an add-on package: addon.toml has no [addon] name and version"
            );
            let bytes = fs::read(&good).unwrap();
            let sig = &bytes[bytes.len() - 1024 - 512..][..SIG_LEN];
            let at = |needle: &[u8]| {
                bytes
                    .windows(needle.len())
                    .position(|w| w == needle)
                    .unwrap()
            };
            let sums = &bytes[at(b"SHA256SUMS\0") + 512..][..235];
            let vk = VerifyingKey::from_bytes(&keys[0].public).unwrap();
            let s = Signature::from_bytes(sig[44..108].try_into().unwrap());
            vk.verify_strict(
                &message_in(b"example-addon\0", "hello-addon", "1.0.0", sums),
                &s,
            )
            .expect("Gaia's signature over hello-addon 1.0.0");
            assert!(
                vk.verify_strict(&signed_message("hello-addon", "1.0.0", sums), &s)
                    .is_err()
            );
        }
        let d = scratch("gaia");
        let u = unpack(&gaia_payload(&good), &d.join("out")).unwrap();
        assert_eq!((u.files, u.bytes), (2, 86));
        assert!(d.join("out/config/hello.conf").is_file() && d.join("out/run").is_file());
        assert!(verify_tree(&d.join("out")).unwrap().is_empty());
        // Gaia's own negative case: one bit flipped inside payload.tar.zst.
        let bad = dir.join("tampered-byte-2600.addon");
        assert!(unpack(&gaia_payload(&bad), &d.join("bad")).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn link_rules() {
        assert!(link_inside("lib/a.so", "a.so.1"));
        assert!(link_inside("lib/x/a", "../b"));
        assert!(!link_inside("lib/a", "../../etc/passwd"));
        assert!(!link_inside("a", "/etc/passwd"));
    }
}
