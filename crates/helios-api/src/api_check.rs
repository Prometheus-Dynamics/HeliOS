//! Checks a JSON value against a type of `api/board.toml` (as `api.rs` carries it), for tests: what a
//! board sends is what the description says, field for field. A field the shape does not name is an
//! error too, so what is sent cannot grow past the contract.

use serde_json::Value;

use crate::api;

/// Whether `value` is of type `ty` (`string`, `u64`, `?T`, `[T]`, `T|U`, a shape's name, ...).
pub fn conforms(value: &Value, ty: &str) -> Result<(), String> {
    check(Some(value), ty, "$")
}

fn check(value: Option<&Value>, ty: &str, at: &str) -> Result<(), String> {
    if let Some(inner) = ty.strip_prefix('?') {
        return match value {
            None | Some(Value::Null) => Ok(()),
            some => check(some, inner, at),
        };
    }
    let Some(value) = value else {
        return Err(format!("{at}: missing, a {ty}"));
    };
    let alternatives = split_alternatives(ty);
    if alternatives.len() > 1 {
        let mut why = Vec::new();
        for alt in alternatives {
            match check(Some(value), alt, at) {
                Ok(()) => return Ok(()),
                Err(err) => why.push(err),
            }
        }
        return Err(why.join("; "));
    }
    let wrong = || format!("{at}: {value} is not a {ty}");
    let fits = match ty {
        "json" => true,
        "null" => value.is_null(),
        "string" => value.is_string(),
        "bool" => value.is_boolean(),
        "u8" => value.as_u64().is_some_and(|n| n <= u64::from(u8::MAX)),
        "u32" => value.as_u64().is_some_and(|n| n <= u64::from(u32::MAX)),
        "u64" => value.as_u64().is_some(),
        "f64" => value.is_number(),
        _ => {
            if let Some(item) = ty.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
                let items = value.as_array().ok_or_else(wrong)?;
                for (i, v) in items.iter().enumerate() {
                    check(Some(v), item, &format!("{at}[{i}]"))?;
                }
                return Ok(());
            }
            let shape = api::SHAPES
                .iter()
                .find(|s| s.name == ty)
                .ok_or_else(|| format!("{at}: no type {ty} in the description"))?;
            let object = value.as_object().ok_or_else(wrong)?;
            for field in shape.fields {
                check(
                    object.get(field.name),
                    field.ty,
                    &format!("{at}.{}", field.name),
                )?;
            }
            if let Some(extra) = object
                .keys()
                .find(|k| !shape.fields.iter().any(|f| f.name == k.as_str()))
            {
                return Err(format!("{at}.{extra}: not a field of {ty}"));
            }
            return Ok(());
        }
    };
    if fits { Ok(()) } else { Err(wrong()) }
}

/// `T|U` at the top level, not inside `[...]`.
fn split_alternatives(ty: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0_i32, 0);
    for (i, c) in ty.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            '|' if depth == 0 => {
                out.push(&ty[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&ty[start..]);
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The topic's data type, as the description names it.
    fn topic_data(name: &str) -> &'static str {
        api::TOPICS.iter().find(|t| t.name == name).unwrap().data
    }

    #[test]
    fn the_checker_reads_the_description_types() {
        assert!(conforms(&json!(3), "u8").is_ok());
        assert!(conforms(&json!(300), "u8").is_err());
        assert!(conforms(&json!(null), "?string").is_ok());
        assert!(conforms(&json!(["a", 1]), "[string|u64]").is_ok());
        assert!(conforms(&json!(["a", true]), "[string|u64]").is_err());
        assert!(
            conforms(
                &json!({ "path": "p", "lines": [], "text": "" }),
                "support_logs"
            )
            .is_ok()
        );
        let extra = conforms(
            &json!({ "path": "p", "lines": [], "text": "", "more": 1 }),
            "support_logs",
        );
        assert!(extra.unwrap_err().contains("not a field"));
    }

    /// The board entry an MCU board sends (`helios_mcu::orion`'s `board_json`, in its form) is a `board`.
    #[test]
    fn an_mcu_board_entry_is_a_board() {
        let entry = json!({
            "id": "helios-esp32-c5-147-001122334455",
            "board": "esp32-c5-lcd-147",
            "shown": "ESP32-C5-LCD-1.47",
            "chip": "esp32c5",
            "version": "2026.1.0-dev.1136+f22e3dbf",
            "api": api::API_VERSION,
            "modules": ["core", "board"],
        });
        assert_eq!(topic_data("board:*"), "board");
        conforms(&entry, "board").unwrap();
    }
}
