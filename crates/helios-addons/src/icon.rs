//! An add-on's icon (docs/addons.md section 4.1): an SVG or PNG file beside addon.toml, at most 64 KiB, a PNG at
//! most 256 by 256 with nothing after its end (IEND), an SVG with no scripts, no external references and no embedded foreign content. A file that
//! breaks a rule is refused with the reason, never cleaned: the pack tool and the board say the same words.

/// The most bytes an icon may have.
pub const MAX_BYTES: usize = 64 * 1024;
/// The most pixels a PNG icon may have on a side.
pub const MAX_SIDE: u32 = 256;

/// Whether `name` may name an icon in `[addon] icon` or `icon-dark`: a plain file name beside addon.toml
/// ([a-z0-9._-], not starting with a dot, 1 to 40 characters) ending in `.svg` or `.png`.
pub fn valid_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
        && (name.ends_with(".svg") || name.ends_with(".png"))
        && !matches!(
            name,
            "addon.toml" | "page.toml" | "payload.tar.zst" | "SHA256SUMS" | "addon.sig"
        )
}

/// Checks the icon `name` holding `bytes`: its type (`svg` or `png`) or the reason it is refused.
pub fn check(name: &str, bytes: &[u8]) -> Result<&'static str, String> {
    let refuse = |why: String| Err(format!("the icon {name} is refused: {why}"));
    if !valid_name(name) {
        return refuse("an icon is an .svg or .png file beside addon.toml".into());
    }
    if bytes.len() > MAX_BYTES {
        return refuse(format!(
            "{} bytes, over the {MAX_BYTES}-byte limit",
            bytes.len()
        ));
    }
    if name.ends_with(".png") {
        let (w, h) = png_size(bytes).map_err(|why| format!("the icon {name} is refused: {why}"))?;
        if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
            return refuse(format!(
                "{w} by {h} pixels; a PNG icon is at most {MAX_SIDE} by {MAX_SIDE}"
            ));
        }
        Ok("png")
    } else {
        svg_refusal(bytes).map_or(Ok("svg"), refuse)
    }
}

/// A PNG's width and height, from its signature and IHDR chunk, after walking its chunks to IEND: anything after
/// the end is refused (a file can carry a script past it). CRCs are not checked. The same rule as Gaia's
/// `icon_check`, and the same words.
fn png_size(b: &[u8]) -> Result<(u32, u32), &'static str> {
    const NOT: &str = "not a PNG file";
    let be = |i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    if b.len() < 33 || &b[..8] != b"\x89PNG\r\n\x1a\n" || be(8) != 13 || &b[12..16] != b"IHDR" {
        return Err(NOT);
    }
    let mut at = 8usize;
    loop {
        let Some(head) = b.get(at..at + 8) else {
            return Err(NOT);
        };
        let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let next = at
            .checked_add(12)
            .and_then(|n| n.checked_add(len))
            .filter(|n| *n <= b.len())
            .ok_or(NOT)?;
        if &head[4..8] == b"IEND" {
            if next != b.len() {
                return Err("data after the PNG's end (IEND)");
            }
            return Ok((be(16), be(20)));
        }
        at = next;
    }
}

/// Why an SVG is refused, or `None`. The check is on the text, case ignored: anything that runs, loads from
/// elsewhere or embeds another kind of content is refused, references inside the file (`#id`) are fine.
fn svg_refusal(bytes: &[u8]) -> Option<String> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Some("an SVG icon is UTF-8 text".into());
    };
    let t = text.to_ascii_lowercase();
    if !t.contains("<svg") {
        return Some("not an SVG file (no <svg> element)".into());
    }
    for (needle, why) in [
        ("<script", "it holds a script"),
        ("javascript:", "it holds a script (javascript:)"),
        (
            "<foreignobject",
            "it embeds foreign content (foreignObject)",
        ),
        ("<iframe", "it embeds foreign content (iframe)"),
        ("<embed", "it embeds foreign content (embed)"),
        ("<object", "it embeds foreign content (object)"),
        (
            "<!doctype",
            "it has a DOCTYPE, which can load from elsewhere",
        ),
        (
            "<!entity",
            "it declares an entity, which can load from elsewhere",
        ),
        ("<?xml-stylesheet", "it loads a stylesheet from elsewhere"),
        ("@import", "it imports a stylesheet"),
        ("data:", "it embeds content as a data: URL"),
    ] {
        if t.contains(needle) {
            return Some(why.into());
        }
    }
    // An event handler attribute: `on<letters>=` after whitespace.
    let b = t.as_bytes();
    for (i, w) in t.match_indices("on") {
        let before = i.checked_sub(1).map(|j| b[j]);
        if !before.is_some_and(|c| c.is_ascii_whitespace()) {
            continue;
        }
        let rest = &t[i + w.len()..];
        let letters = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        if letters > 0 && rest[letters..].trim_start().starts_with('=') {
            return Some(format!("it has an event handler (on{})", &rest[..letters]));
        }
    }
    // A reference is to something inside the file (`#id`) or refused: href, xlink:href, src and url().
    for key in ["href", "src"] {
        for (i, _) in t.match_indices(key) {
            let rest = t[i + key.len()..].trim_start();
            let Some(rest) = rest.strip_prefix('=') else {
                continue;
            };
            let value = rest.trim_start().trim_start_matches(['"', '\'']);
            if !value.starts_with('#') {
                return Some(format!("it refers outside itself ({key})"));
            }
        }
    }
    for (i, _) in t.match_indices("url(") {
        let value = t[i + 4..].trim_start().trim_start_matches(['"', '\'']);
        if !value.starts_with('#') {
            return Some("it refers outside itself (url())".into());
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const PLAIN: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><defs><linearGradient id="g"/></defs><circle cx="8" cy="8" r="6" fill="url(#g)"/><use href="#g"/></svg>"##;

    /// A PNG of `w` by `h` as far as the rule reads one: signature, IHDR, IEND (CRCs left zero).
    pub fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        b.extend_from_slice(b"\0\0\0\0IEND\0\0\0\0");
        b
    }

    #[test]
    fn a_plain_svg_and_a_small_png_are_taken() {
        assert_eq!(check("icon.svg", PLAIN.as_bytes()), Ok("svg"));
        assert_eq!(check("icon-dark.png", &png(256, 64)), Ok("png"));
    }

    /// Each rule refuses with its reason; nothing is cleaned.
    #[test]
    fn each_refusal_says_why() {
        let svg = |body: &str| PLAIN.replace("</svg>", &format!("{body}</svg>"));
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            ("icon.gif", b"GIF89a".to_vec(), ".svg or .png"),
            ("../icon.svg", PLAIN.as_bytes().to_vec(), ".svg or .png"),
            (
                "icon.svg",
                vec![b' '; MAX_BYTES + 1],
                "over the 65536-byte limit",
            ),
            ("icon.png", png(257, 16), "257 by 16 pixels"),
            (
                "icon.png",
                b"not a png at all, really".to_vec(),
                "not a PNG",
            ),
            ("icon.png", png(16, 16)[..40].to_vec(), "not a PNG"),
            (
                "icon.png",
                [png(16, 16), b"<script>x()</script>".to_vec()].concat(),
                "data after the PNG's end (IEND)",
            ),
            ("icon.svg", b"<html/>".to_vec(), "no <svg> element"),
            (
                "icon.svg",
                svg("<script>alert(1)</script>").into_bytes(),
                "script",
            ),
            (
                "icon.svg",
                svg(r#"<a href="javascript:x()"/>"#).into_bytes(),
                "javascript:",
            ),
            (
                "icon.svg",
                svg(r#"<rect onclick="x()"/>"#).into_bytes(),
                "event handler (onclick)",
            ),
            (
                "icon.svg",
                svg("<foreignObject><div/></foreignObject>").into_bytes(),
                "foreignObject",
            ),
            (
                "icon.svg",
                svg(r#"<image href="https://example.com/a.png"/>"#).into_bytes(),
                "refers outside itself (href)",
            ),
            (
                "icon.svg",
                svg(r#"<use xlink:href="other.svg#a"/>"#).into_bytes(),
                "refers outside itself (href)",
            ),
            (
                "icon.svg",
                svg(r#"<rect fill="url(https://x/y)"/>"#).into_bytes(),
                "url()",
            ),
            (
                "icon.svg",
                svg(r#"<image href="data:image/png;base64,AAAA"/>"#).into_bytes(),
                "data: URL",
            ),
            (
                "icon.svg",
                format!("<!DOCTYPE svg [<!ENTITY x SYSTEM \"file:///etc/passwd\">]>{PLAIN}")
                    .into_bytes(),
                "DOCTYPE",
            ),
            (
                "icon.svg",
                svg("<style>@import 'https://x/y.css';</style>").into_bytes(),
                "imports",
            ),
        ];
        for (name, bytes, want) in cases {
            let err = check(name, &bytes).expect_err(name);
            assert!(err.contains(want), "{name}: {err} (wanted {want:?})");
        }
    }

    /// The icon corpus shared with Gaia (tests/icons, Gaia's crates/core/types/tests/icons byte for byte; the devices
    /// lane holds VERDICTS to Gaia's at the pin): each file has its SHA-256 and gets its verdict, with the words, and
    /// every file has a line.
    #[test]
    fn the_shared_corpus_gets_its_verdicts() {
        use sha2::{Digest, Sha256};
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/icons");
        let verdicts = std::fs::read_to_string(dir.join("VERDICTS")).unwrap();
        let mut named = std::collections::BTreeSet::new();
        for line in verdicts
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            let [name, sha, verdict, words] = line.split('\t').collect::<Vec<_>>()[..] else {
                panic!("VERDICTS: not four tab-separated fields: {line:?}");
            };
            let bytes = std::fs::read(dir.join(name)).unwrap();
            let got: String = Sha256::digest(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(got, sha, "{name}: not the corpus's bytes");
            match (check(name, &bytes), verdict) {
                (Ok(kind), "svg" | "png") => assert_eq!(kind, verdict, "{name}"),
                (Err(err), "refused") => {
                    assert!(err.contains(words), "{name}: {err} (wanted {words:?})")
                }
                (got, _) => panic!("{name}: {got:?}, the corpus says {verdict}"),
            }
            named.insert(name.to_string());
        }
        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(
                name == "VERDICTS" || named.contains(&name),
                "{name} has no line in VERDICTS"
            );
        }
    }
}
