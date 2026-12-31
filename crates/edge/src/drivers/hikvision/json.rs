//! Case-insensitive access helpers for ISAPI documents. Firmware is
//! inconsistent about casing (`serialNo`/`SerialNo`, `@max`/`@attributes.max`),
//! so every lookup accepts several spellings.

use serde_json::Value;

/// Find a member by case-insensitive name.
pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let map = value.as_object()?;
    if let Some(v) = map.get(key) {
        return Some(v);
    }
    map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
}

/// First present of several spellings.
pub fn get_any<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| get(value, k))
}

/// Nested lookup through objects.
pub fn path<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let mut current = value;
    for key in keys {
        current = get(current, key)?;
    }
    Some(current)
}

/// A scalar as string (strings, numbers, bools).
pub fn s(value: &Value, keys: &[&str]) -> Option<String> {
    match get_any(value, keys)? {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// A scalar as integer.
pub fn i(value: &Value, keys: &[&str]) -> Option<i64> {
    s(value, keys)?.parse().ok()
}

/// A scalar as boolean.
pub fn b(value: &Value, keys: &[&str]) -> Option<bool> {
    match get_any(value, keys)? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        Value::Number(n) => n.as_i64().map(|n| n != 0),
        _ => None,
    }
}

/// ISAPI's loose "this may be an object or a list" — normalize to a vec of
/// objects.
pub fn list(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items.clone(),
        Some(Value::Object(map)) => {
            // An object of numbered children also means a list.
            let mut indexed: Vec<(usize, Value)> = map
                .iter()
                .filter_map(|(k, v)| k.parse::<usize>().ok().map(|n| (n, v.clone())))
                .collect();
            if !indexed.is_empty() {
                indexed.sort_by_key(|(n, _)| *n);
                return indexed.into_iter().map(|(_, v)| v).collect();
            }
            vec![value.cloned().unwrap_or(Value::Null)]
        }
        _ => Vec::new(),
    }
}

/// Option lists: `"a,b,c"`, `{"@opt": "a,b,c"}` or `{"@attributes": {"opt": …}}`.
pub fn options(value: Option<&Value>) -> Vec<String> {
    fn split(s: &str) -> Vec<String> {
        s.split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect()
    }
    match value {
        Some(Value::String(s)) => split(s),
        Some(Value::Array(items)) => items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        Some(Value::Object(_)) => {
            for key in ["@opt", "opt", "@options", "options"] {
                if let Some(v) = get(value.unwrap(), key) {
                    return options(Some(v));
                }
            }
            if let Some(attrs) = get(value.unwrap(), "@attributes") {
                for key in ["opt", "options"] {
                    if let Some(v) = get(attrs, key) {
                        return options(Some(v));
                    }
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}

/// A numeric constraint: `@max` / `@min`, or under `@attributes`.
pub fn limit(value: Option<&Value>, which: &str) -> Option<u32> {
    let value = value?;
    for key in [format!("@{which}"), which.to_string()] {
        if let Some(v) = get(value, &key)
            && let Some(n) = v.as_u64().or_else(|| v.as_str()?.parse().ok())
        {
            return Some(n as u32);
        }
    }
    if let Some(attrs) = get(value, "@attributes")
        && let Some(v) = get(attrs, which)
        && let Some(n) = v.as_u64().or_else(|| v.as_str()?.parse().ok())
    {
        return Some(n as u32);
    }
    None
}

/// The nested object under a key, case-insensitive (returns empty object).
pub fn block<'a>(value: &'a Value, key: &str) -> &'a Value {
    get(value, key).unwrap_or(&Value::Null)
}
