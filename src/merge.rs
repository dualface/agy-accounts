//! Merge rules for agy's shared top-level files.
//!
//! `base` is the content the writing instance last saw; `new` is what it wrote;
//! `current` is the shared file right now. Only what the instance actually
//! changed relative to `base` is applied to `current`, so edits made meanwhile
//! by other instances survive. Without a base the instance is assumed to have
//! seen `current`.

use std::collections::HashSet;

use serde_json::{Map, Value};

#[derive(Debug, PartialEq, Eq)]
pub enum MergeError {
    CurrentInvalid(String),
    NewInvalid(String),
}

impl std::error::Error for MergeError {}

impl std::fmt::Display for MergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MergeError::CurrentInvalid(e) => write!(f, "shared file is not a JSON object: {e}"),
            MergeError::NewInvalid(e) => write!(f, "written content is not a JSON object: {e}"),
        }
    }
}

fn parse_object(bytes: &[u8]) -> Result<Map<String, Value>, String> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err("top-level value is not an object".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Returns the new shared content, or `None` when nothing changes.
pub fn merge_json(
    current: &[u8],
    base: Option<&[u8]>,
    new: &[u8],
) -> Result<Option<Vec<u8>>, MergeError> {
    let current_map = parse_object(current).map_err(MergeError::CurrentInvalid)?;
    let new_map = parse_object(new).map_err(MergeError::NewInvalid)?;
    let base_map = base
        .and_then(|b| parse_object(b).ok())
        .unwrap_or_else(|| current_map.clone());

    let mut merged = current_map.clone();
    let keys: Vec<String> = new_map
        .keys()
        .chain(base_map.keys().filter(|k| !new_map.contains_key(*k)))
        .cloned()
        .collect();
    for k in keys {
        let before = base_map.get(&k);
        let after = new_map.get(&k);
        if before == after {
            continue;
        }
        match after {
            Some(v) => {
                merged.insert(k, v.clone());
            }
            None => {
                merged.shift_remove(&k);
            }
        }
    }
    if merged == current_map {
        return Ok(None);
    }
    let mut out = serde_json::to_vec_pretty(&Value::Object(merged)).expect("serializable");
    out.push(b'\n');
    Ok(Some(out))
}

fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty())
}

/// Appends lines the instance added (relative to `base`) that `current` lacks.
pub fn merge_lines(current: &[u8], base: Option<&[u8]>, new: &[u8]) -> Option<Vec<u8>> {
    let base_set: HashSet<&[u8]> = lines(base.unwrap_or(current)).collect();
    let mut seen: HashSet<&[u8]> = lines(current).collect();
    let mut out = current.to_vec();
    let mut changed = false;
    for line in lines(new) {
        if base_set.contains(line) || !seen.insert(line) {
            continue;
        }
        if !changed && !out.is_empty() && !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
        out.push(b'\n');
        changed = true;
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).unwrap()
    }

    #[test]
    fn applies_only_changed_keys() {
        let base = br#"{"model":"a","theme":"dark","old":1}"#;
        let current = br#"{"model":"a","theme":"light","old":1}"#;
        let new = br#"{"model":"b","theme":"dark"}"#;
        let out = merge_json(current, Some(base), new).unwrap().unwrap();
        assert_eq!(obj(&out), obj(br#"{"model":"b","theme":"light"}"#));
    }

    #[test]
    fn stale_values_do_not_revert_others() {
        let base = br#"{"model":"a"}"#;
        let current = br#"{"model":"z"}"#;
        let new = br#"{"model":"a","trust":["/x"]}"#;
        let out = merge_json(current, Some(base), new).unwrap().unwrap();
        assert_eq!(obj(&out), obj(br#"{"model":"z","trust":["/x"]}"#));
    }

    #[test]
    fn toggling_back_is_applied() {
        let base = br#"{"model":"b"}"#;
        let current = br#"{"model":"b"}"#;
        let new = br#"{"model":"a"}"#;
        let out = merge_json(current, Some(base), new).unwrap().unwrap();
        assert_eq!(obj(&out), obj(br#"{"model":"a"}"#));
    }

    #[test]
    fn no_base_means_written_view_wins() {
        let current = br#"{"a":1,"b":2}"#;
        let new = br#"{"a":1,"b":3}"#;
        let out = merge_json(current, None, new).unwrap().unwrap();
        assert_eq!(obj(&out), obj(br#"{"a":1,"b":3}"#));
    }

    #[test]
    fn unchanged_returns_none() {
        let current = br#"{"a":1}"#;
        assert_eq!(merge_json(current, Some(current), current).unwrap(), None);
    }

    #[test]
    fn invalid_new_is_rejected() {
        let err = merge_json(b"{}", None, b"{oops").unwrap_err();
        assert!(matches!(err, MergeError::NewInvalid(_)));
    }

    #[test]
    fn empty_current_is_empty_object() {
        let out = merge_json(b"", None, br#"{"a":1}"#).unwrap().unwrap();
        assert_eq!(obj(&out), obj(br#"{"a":1}"#));
    }

    #[test]
    fn key_order_is_preserved() {
        let current = br#"{"z":1,"a":2,"m":3}"#;
        let new = br#"{"z":1,"a":9,"m":3}"#;
        let out = merge_json(current, Some(current), new).unwrap().unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.find("\"z\"").unwrap() < s.find("\"a\"").unwrap());
        assert!(s.find("\"a\"").unwrap() < s.find("\"m\"").unwrap());
    }

    #[test]
    fn lines_append_only_new_ones() {
        let base = b"h1\nh2\n";
        let current = b"h1\nh2\nother\n";
        let new = b"h1\nh2\nmine\n";
        let out = merge_lines(current, Some(base), new).unwrap();
        assert_eq!(out, b"h1\nh2\nother\nmine\n");
    }

    #[test]
    fn lines_noop_when_nothing_new() {
        assert_eq!(merge_lines(b"h1\n", Some(b"h1\n"), b"h1\n"), None);
    }

    #[test]
    fn lines_fix_missing_trailing_newline() {
        let out = merge_lines(b"h1", Some(b"h1"), b"h1\nh2").unwrap();
        assert_eq!(out, b"h1\nh2\n");
    }
}
