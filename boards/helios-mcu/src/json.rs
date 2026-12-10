//! The little JSON the board's calls need, without a JSON library: reading a top-level member of an object
//! (a call's arguments) and writing strings. Values are read as the text they are and turned into a string,
//! number or flag on demand.

use alloc::string::String;
use core::fmt::Write;

fn skip_ws(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

/// The end (exclusive) of the string starting at `s[i] == b'"'`.
fn string_end(s: &[u8], mut i: usize) -> Option<usize> {
    i += 1;
    while i < s.len() {
        match s[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// The end (exclusive) of the value starting at `s[i]`.
fn value_end(s: &[u8], i: usize) -> Option<usize> {
    match *s.get(i)? {
        b'"' => string_end(s, i),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut j = i;
            while j < s.len() {
                match s[j] {
                    b'"' => {
                        j = string_end(s, j)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            None
        }
        _ => {
            let mut j = i;
            while j < s.len() && !matches!(s[j], b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
            {
                j += 1;
            }
            (j > i).then_some(j)
        }
    }
}

/// Calls `f` with each member of the object `text` (key unescaped, value as its JSON text). `false` if `text`
/// is not an object.
pub fn for_each_member<'a>(text: &'a str, mut f: impl FnMut(&str, &'a str)) -> bool {
    let s = text.as_bytes();
    let mut i = skip_ws(s, 0);
    if s.get(i) != Some(&b'{') {
        return false;
    }
    i = skip_ws(s, i + 1);
    if s.get(i) == Some(&b'}') {
        return true;
    }
    loop {
        if s.get(i) != Some(&b'"') {
            return false;
        }
        let Some(key_end) = string_end(s, i) else {
            return false;
        };
        let Some(key) = as_str(&text[i..key_end]) else {
            return false;
        };
        i = skip_ws(s, key_end);
        if s.get(i) != Some(&b':') {
            return false;
        }
        i = skip_ws(s, i + 1);
        let Some(end) = value_end(s, i) else {
            return false;
        };
        f(&key, &text[i..end]);
        i = skip_ws(s, end);
        match s.get(i) {
            Some(b',') => i = skip_ws(s, i + 1),
            Some(b'}') => return true,
            _ => return false,
        }
    }
}

/// Calls `f` with each element of the array `text`, as its JSON text. `false` if `text` is not an array.
pub fn for_each_element<'a>(text: &'a str, mut f: impl FnMut(&'a str)) -> bool {
    let s = text.as_bytes();
    let mut i = skip_ws(s, 0);
    if s.get(i) != Some(&b'[') {
        return false;
    }
    i = skip_ws(s, i + 1);
    if s.get(i) == Some(&b']') {
        return true;
    }
    loop {
        let Some(end) = value_end(s, i) else {
            return false;
        };
        f(&text[i..end]);
        i = skip_ws(s, end);
        match s.get(i) {
            Some(b',') => i = skip_ws(s, i + 1),
            Some(b']') => return true,
            _ => return false,
        }
    }
}

/// The value of member `key` of the object `text`, as JSON text; `None` if absent or `text` is not an object.
pub fn member<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let mut found = None;
    for_each_member(text, |k, v| {
        if found.is_none() && k == key {
            found = Some(v);
        }
    });
    found
}

/// A JSON string's text, unescaped (`\uXXXX` included, surrogate pairs joined).
pub fn as_str(value: &str) -> Option<String> {
    let inner = value.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' => {
                let hex = |chars: &mut core::str::Chars<'_>| -> Option<u32> {
                    let h: String = chars.by_ref().take(4).collect();
                    (h.len() == 4).then(|| u32::from_str_radix(&h, 16).ok())?
                };
                let hi = hex(&mut chars)?;
                let code = if (0xD800..0xDC00).contains(&hi) {
                    if chars.next()? != '\\' || chars.next()? != 'u' {
                        return None;
                    }
                    let lo = hex(&mut chars)?;
                    0x10000 + ((hi - 0xD800) << 10) + (lo.checked_sub(0xDC00)? & 0x3FF)
                } else {
                    hi
                };
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// A non-negative integer.
pub fn as_u64(value: &str) -> Option<u64> {
    value.trim().parse().ok()
}

/// A JSON number, as an `f64` (an integer too). `None` for anything else, a string holding digits included.
pub fn as_f64(value: &str) -> Option<f64> {
    let v = value.trim();
    let first = v.bytes().next()?;
    (first == b'-' || first.is_ascii_digit())
        .then(|| v.parse::<f64>().ok())
        .flatten()
        .filter(|n| n.is_finite())
}

/// `true` or `false`.
pub fn as_bool(value: &str) -> Option<bool> {
    match value.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Whether the value is `null`.
pub fn is_null(value: &str) -> bool {
    value.trim() == "null"
}

/// Writes `s` as a JSON string.
pub fn push_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_are_read_whatever_their_kind_and_nesting() {
        let text =
            r#" { "place" : "ui \"x\"", "n": 42, "on":true, "o": {"a": [1, "}"]}, "z": null } "#;
        assert_eq!(
            member(text, "place").and_then(as_str).as_deref(),
            Some("ui \"x\"")
        );
        assert_eq!(member(text, "n").and_then(as_u64), Some(42));
        assert_eq!(member(text, "on").and_then(as_bool), Some(true));
        assert_eq!(member(text, "o"), Some(r#"{"a": [1, "}"]}"#));
        assert!(member(text, "z").is_some_and(is_null));
        assert_eq!(member(text, "missing"), None);
        assert_eq!(member("[1]", "n"), None);
        assert!(for_each_member("{}", |_, _| panic!("no members")));
        assert!(!for_each_member("{\"a\" 1}", |_, _| {}));
    }

    #[test]
    fn strings_unescape_and_escape_back() {
        assert_eq!(
            as_str(r#""a\nbé😀""#).as_deref(),
            Some("a\nb\u{e9}\u{1F600}")
        );
        assert_eq!(as_str(r#""bad\q""#), None);
        let mut out = String::new();
        push_str(&mut out, "q\"\\\n\u{1}é");
        assert_eq!(out, r#""q\"\\\n\u0001é""#);
    }
}
