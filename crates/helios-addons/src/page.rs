//! The page description, `page.toml` (docs/addons.md section 7). The board reads only its calls, which it
//! offers and checks; the page itself is Atlas's to draw and goes to Atlas as JSON, as it is.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize)]
struct PageFile {
    format: String,
    version: u32,
    #[serde(default)]
    call: Vec<Call>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Arg {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Call {
    pub name: String,
    #[serde(default)]
    pub args: Vec<Arg>,
    pub ok: String,
    pub policy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// A checked page: its calls, and the whole file as JSON for Atlas.
#[derive(Clone, Debug)]
pub struct Checked {
    pub version: u32,
    pub calls: Vec<Call>,
    pub json: serde_json::Value,
}

fn valid_call_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 48
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'.')
        && !s.ends_with('.')
        && !s.contains("..")
}

pub fn check(text: &str) -> Result<Checked, String> {
    let p: PageFile = toml::from_str(text).map_err(|e| format!("page.toml: {}", e.message()))?;
    if p.format != "addon-page" {
        return Err(format!(
            "page.toml: format: `{}` (this board reads `addon-page`)",
            p.format
        ));
    }
    if p.version == 0 {
        return Err("page.toml: version: from 1".into());
    }
    let mut names = BTreeSet::new();
    for c in &p.call {
        if !valid_call_name(&c.name) || !names.insert(c.name.as_str()) {
            return Err(format!(
                "page.toml: call `{}`: [a-z][a-z0-9_.], unique",
                c.name
            ));
        }
        if !["read", "write", "destructive"].contains(&c.policy.as_str()) {
            return Err(format!(
                "page.toml: call `{}`: policy `{}` (read, write, destructive)",
                c.name, c.policy
            ));
        }
        let mut args = BTreeSet::new();
        for a in &c.args {
            if a.name.is_empty() || !args.insert(a.name.as_str()) {
                return Err(format!(
                    "page.toml: call `{}`: argument `{}` listed twice",
                    c.name, a.name
                ));
            }
        }
    }
    let value: toml::Value =
        toml::from_str(text).map_err(|e| format!("page.toml: {}", e.message()))?;
    let json = serde_json::to_value(value).map_err(|e| format!("page.toml: {e}"))?;
    Ok(Checked {
        version: p.version,
        calls: p.call,
        json,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn worked_example_page() {
        let c = super::check(include_str!("../testdata/robot-keys/page.toml")).unwrap();
        assert!(
            c.calls
                .iter()
                .any(|c| c.name == "slot.clear" && c.policy == "destructive")
        );
        assert_eq!(c.json["section"][1]["parts"][0]["kind"], "table");
    }
}
