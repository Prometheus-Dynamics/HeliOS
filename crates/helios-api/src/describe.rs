use std::collections::BTreeMap;

use serde_json::{Value, json};

#[derive(Clone, Debug, Default)]
pub struct DeviceDesc {
    pub label: Option<String>,
    pub kind: Option<String>,
    pub bus: Option<String>,
    pub state: Option<String>,
    pub reason: Option<String>,
    pub contracts: Vec<String>,
    pub methods: Vec<MethodDesc>,
    pub items: BTreeMap<String, ItemDesc>,
}

#[derive(Clone, Debug)]
pub struct MethodDesc {
    pub contract: String,
    pub name: String,
    pub label: Option<String>,
    pub job: Option<bool>,
    pub params_count: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct ItemDesc {
    pub kind: Option<String>,
    pub reading: Option<String>,
    pub unit: Option<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub warn_low: Option<f64>,
    pub warn_high: Option<f64>,
    pub settable: Option<bool>,
}

struct RawMethod {
    contract_idx: usize,
    name: String,
    label: Option<String>,
    job: Option<bool>,
    params_count: Option<usize>,
}

/// Parses Lemnos `describe 1` wire text into structured device/contract/method/item metadata.
pub fn parse_describe(text: &str) -> Option<DeviceDesc> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let mut lines = text.split('\n');
    let first = lines.next()?.trim();
    if first != "describe 1" {
        return None;
    }

    let mut desc = DeviceDesc::default();
    let mut contract_by_idx: BTreeMap<usize, String> = BTreeMap::new();
    let mut raw_methods: Vec<RawMethod> = Vec::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (word, fields) = parse_record(line)?;
        match word.as_str() {
            "device" => {
                desc.label = fields.get("label").cloned().filter(|s| !s.is_empty());
                desc.kind = fields.get("kind").cloned().filter(|s| !s.is_empty());
                desc.bus = fields.get("bus").cloned().filter(|s| !s.is_empty());
                desc.state = fields.get("state").cloned().filter(|s| !s.is_empty());
                desc.reason = fields.get("reason").cloned().filter(|s| !s.is_empty());
            }
            "contract" => {
                let idx = fields.get("index").and_then(|v| v.parse::<usize>().ok())?;
                if let Some(tag) = fields.get("tag").filter(|s| !s.is_empty()) {
                    contract_by_idx.insert(idx, tag.clone());
                }
            }
            "method" => {
                let cidx = fields
                    .get("contract")
                    .and_then(|v| v.parse::<usize>().ok())?;
                let name = fields.get("name").cloned().unwrap_or_default();
                if !name.is_empty() {
                    let label = fields.get("label").cloned().filter(|s| !s.is_empty());
                    let job = fields.get("job").and_then(|v| parse_bool(v));
                    let params_count = fields.get("params").map(|p| {
                        let t = p.trim();
                        if t.is_empty() || t == "none" {
                            0
                        } else {
                            t.split(',').filter(|x| !x.trim().is_empty()).count()
                        }
                    });
                    raw_methods.push(RawMethod {
                        contract_idx: cidx,
                        name,
                        label,
                        job,
                        params_count,
                    });
                }
            }
            "item" => {
                let name = fields.get("name").cloned().unwrap_or_default();
                if name.is_empty() {
                    continue;
                }
                let unit = match fields.get("unit_state").map(String::as_str) {
                    Some("dimensionless") | Some("unknown") => None,
                    _ => fields.get("unit").cloned().filter(|s| !s.is_empty()),
                };
                let item = ItemDesc {
                    kind: fields.get("kind").cloned().filter(|s| !s.is_empty()),
                    reading: fields.get("reading").cloned().filter(|s| !s.is_empty()),
                    unit,
                    min: fields.get("min").and_then(|v| v.parse::<f64>().ok()),
                    max: fields.get("max").and_then(|v| v.parse::<f64>().ok()),
                    warn_low: fields.get("warn_low").and_then(|v| v.parse::<f64>().ok()),
                    warn_high: fields.get("warn_high").and_then(|v| v.parse::<f64>().ok()),
                    settable: fields.get("settable").and_then(|v| parse_bool(v)),
                };
                desc.items.insert(name, item);
            }
            _ => {}
        }
    }

    desc.contracts = contract_by_idx.values().cloned().collect();
    for m in raw_methods {
        if let Some(contract) = contract_by_idx.get(&m.contract_idx) {
            desc.methods.push(MethodDesc {
                contract: contract.clone(),
                name: m.name,
                label: m.label,
                job: m.job,
                params_count: m.params_count,
            });
        }
    }
    Some(desc)
}

fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn parse_record(line: &str) -> Option<(String, BTreeMap<String, String>)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i] != b' ' {
        i += 1;
    }
    let word = line[..i].to_owned();
    if word.is_empty() {
        return None;
    }
    let mut map = BTreeMap::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let kstart = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b' ' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            break;
        }
        let key = line[kstart..i].to_owned();
        i += 1; // skip '='
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut out = String::new();
            while i < bytes.len() {
                match bytes[i] {
                    b'"' => {
                        i += 1;
                        break;
                    }
                    b'\\' if i + 1 < bytes.len() => {
                        i += 1;
                        match bytes[i] {
                            b'\\' => out.push('\\'),
                            b'"' => out.push('"'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            other => out.push(other as char),
                        }
                        i += 1;
                    }
                    other => {
                        // Copy UTF-8 safely by advancing char length from slice.
                        if other < 0x80 {
                            out.push(other as char);
                            i += 1;
                        } else if let Some(ch) = line[i..].chars().next() {
                            out.push(ch);
                            i += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                }
            }
            out
        } else {
            let vstart = i;
            while i < bytes.len() && bytes[i] != b' ' {
                i += 1;
            }
            line[vstart..i].to_owned()
        };
        map.insert(key, val);
    }
    Some((word, map))
}

/// Detects JPEG/PNG/WebP image payloads and unwraps Styx `SPV1` preview envelopes.
pub fn extract_image_payload(bytes: &[u8]) -> Option<(&'static str, &[u8])> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(("image/jpeg", bytes));
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(("image/png", bytes));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("image/webp", bytes));
    }
    if bytes.starts_with(b"SPV1") {
        let search_end = bytes.len().min(64);
        for offset in 4..search_end {
            let tail = &bytes[offset..];
            if tail.starts_with(&[0xFF, 0xD8, 0xFF]) {
                return Some(("image/jpeg", tail));
            }
            if tail.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
                return Some(("image/png", tail));
            }
            if tail.len() >= 12 && &tail[0..4] == b"RIFF" && &tail[8..12] == b"WEBP" {
                return Some(("image/webp", tail));
            }
        }
    }
    None
}

/// Zero-dependency RFC 4648 standard Base64 encoder.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for c in chunks {
        let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | (c[2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
    }
    if rem.len() == 1 {
        let n = (rem[0] as u32) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem.len() == 2 {
        let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

/// Maps Lemnos `system.slots/1:list` JSON into Atlas `SlotList` JSON shape.
pub fn transform_slots_json(raw: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let running = v
        .get("slot_active")
        .or_else(|| v.get("running"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let default = v
        .get("slot_default")
        .or_else(|| v.get("default"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let previous = v
        .get("slot_previous")
        .or_else(|| v.get("previous"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let trial_slot = v
        .get("slot_trial")
        .or_else(|| v.get("trial_slot"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let state = v
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("idle")
        .to_owned();
    let error = v
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let free_bytes = v.get("free_bytes").and_then(Value::as_u64).unwrap_or(0);
    let keep = v.get("keep").and_then(Value::as_u64).unwrap_or(0);

    let slots: Vec<Value> = v
        .get("slots")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|s| {
                    let id = s.get("id").and_then(Value::as_str).unwrap_or("");
                    json!({
                        "id": id,
                        "product": s.get("product").and_then(Value::as_str).unwrap_or(""),
                        "board": s.get("board").and_then(Value::as_str).unwrap_or(""),
                        "version": s.get("version").and_then(Value::as_str).unwrap_or(""),
                        "display_name": s.get("display_name").and_then(Value::as_str).unwrap_or(""),
                        "good": s.get("good").and_then(Value::as_str).unwrap_or(""),
                        "signed": s.get("signed").and_then(Value::as_str).unwrap_or(""),
                        "size": s.get("size").and_then(Value::as_u64).unwrap_or(0),
                        "pinned": s.get("pinned").or_else(|| s.get("starred")).and_then(Value::as_bool).unwrap_or(false),
                        "failed": s.get("failed").and_then(Value::as_bool).unwrap_or(false),
                        "failures": s.get("failures").and_then(Value::as_u64).unwrap_or(0),
                        "running": id == running,
                        "default": id == default,
                        "previous": id == previous,
                        "trial": id == trial_slot,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Some(json!({
        "running": running,
        "default": default,
        "previous": previous,
        "trial_slot": trial_slot,
        "state": state,
        "error": error,
        "free_bytes": free_bytes,
        "keep": keep,
        "slots": slots,
        "trial": v.get("trial").cloned().unwrap_or(Value::Null),
        "resolved": v.get("resolved").cloned().unwrap_or(Value::Null),
    }))
}

/// Parses Lemnos `system.slots/1:boots` lines (`n utc slot outcome reset requested ...`).
pub fn parse_boots_text(raw: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let (Some(n), Some(utc), Some(slot), Some(outcome), Some(reset), Some(requested)) = (
            parts.next().and_then(|s| s.parse::<u64>().ok()),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            continue;
        };
        out.push(json!({
            "n": n,
            "utc": utc,
            "slot": slot,
            "outcome": outcome,
            "reset": reset,
            "requested": requested,
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_describe_v1_records() {
        let text = "describe 1\n\
            device label=\"Power IC\" kind=power bus=i2c-1 state=running\n\
            contract index=0 tag=\"power-monitor/1\"\n\
            contract index=1 tag=\"system.reboot/1\"\n\
            method contract=1 id=1 name=reboot label=\"Restart\" job=false params=none\n\
            item name=voltage kind=value reading=number unit=\"V\" min=0 max=24 warn_high=16 settable=false\n";
        let desc = parse_describe(text).expect("valid describe");
        assert_eq!(desc.label.as_deref(), Some("Power IC"));
        assert_eq!(desc.kind.as_deref(), Some("power"));
        assert_eq!(desc.contracts, vec!["power-monitor/1", "system.reboot/1"]);
        assert_eq!(desc.methods.len(), 1);
        assert_eq!(desc.methods[0].name, "reboot");
        assert_eq!(desc.methods[0].job, Some(false));
        let volt = desc.items.get("voltage").expect("voltage item");
        assert_eq!(volt.unit.as_deref(), Some("V"));
        assert_eq!(volt.warn_high, Some(16.0));
    }

    #[test]
    fn unwraps_spv1_and_encodes_base64() {
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        let mut spv1 = b"SPV1\x00\x00\x02\x80\x01\x90\x00\x00".to_vec();
        spv1.extend_from_slice(&jpeg);
        assert_eq!(
            extract_image_payload(&spv1),
            Some(("image/jpeg", jpeg.as_slice()))
        );
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"HeliOS"), "SGVsaU9T");
    }
}
