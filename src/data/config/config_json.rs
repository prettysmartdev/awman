//! Reading and writing a dot-notation path inside a config JSON document.
//!
//! `awman config get|set` addresses fields by dotted name — `workItems.dir`,
//! `workflows.dynamic.guidance.2` — and these four navigate, create and remove
//! the corresponding JSON. Layer 0 (WI 0114 F-51): they know nothing about
//! which fields exist or what their values mean, only how a path maps onto a
//! `serde_json::Value`.

/// Look up a JSON field value, supporting dot-notation (e.g. "workItems.dir").
pub fn config_field_value(json: &serde_json::Value, field: &str) -> Option<String> {
    let owned = crate::data::config::fields::path_segments(field);
    let parts: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut current = json;
    for part in &parts {
        // A numeric segment indexes into an array (e.g. the
        // workflows.dynamic.guidance.<n> entries); everything else is an
        // object key.
        current = match current {
            serde_json::Value::Array(arr) => arr.get(part.parse::<usize>().ok()?)?,
            _ => current.get(*part)?,
        };
    }
    Some(match current {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Null => return None,
        // Arrays of strings are joined for display only; editors use the
        // typed value because commas can also occur within an entry.
        serde_json::Value::Array(arr) if arr.iter().all(|x| x.is_string()) => arr
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    })
}

/// The typed JSON value at a dotted path, exactly as the document holds it
/// (WI 0166). Unlike [`config_field_value`] this is not display text: arrays
/// keep their item boundaries and nothing is joined, so an editor can send
/// the value back unchanged. `null` and a missing path are both `None`.
///
/// The caller decides whether the value may be shown: never call this for a
/// sensitive key (see `show::ConfigScopeValues::for_key`).
pub fn config_field_json<'a>(
    json: &'a serde_json::Value,
    field: &str,
) -> Option<&'a serde_json::Value> {
    let mut current = json;
    for part in crate::data::config::fields::path_segments(field) {
        current = match current {
            serde_json::Value::Array(arr) => arr.get(part.parse::<usize>().ok()?)?,
            _ => current.get(&part)?,
        };
    }
    (!current.is_null()).then_some(current)
}

/// Write a coerced value into the config JSON: `Null` removes the field
/// (used for `agentsToModels` entry deletion), anything else is set.
pub fn apply_config_field(json: &mut serde_json::Value, field: &str, value: serde_json::Value) {
    if value.is_null() {
        remove_config_field(json, field);
    } else {
        set_config_field(json, field, value);
    }
}

/// Remove a JSON field, supporting dot-notation for nested objects and a
/// trailing numeric segment that indexes into an array-of-strings field
/// (e.g. `workflows.dynamic.guidance.1`). Removing an array element via
/// `Vec::remove` compacts the remaining elements, so subsequent entries are
/// automatically re-indexed (WI-0099). Missing intermediate objects make this
/// a no-op.
pub fn remove_config_field(json: &mut serde_json::Value, field: &str) {
    let owned = crate::data::config::fields::path_segments(field);
    let parts: Vec<&str> = owned.iter().map(String::as_str).collect();
    let last = *parts.last().expect("split never yields an empty vec");
    // Trailing numeric segment: remove the element from the parent array.
    if let Ok(index) = last.parse::<usize>() {
        if parts.len() >= 2 {
            let mut current = &mut *json;
            for part in &parts[..parts.len() - 1] {
                match current.get_mut(*part) {
                    Some(v) => current = v,
                    None => return,
                }
            }
            if let serde_json::Value::Array(arr) = current {
                if index < arr.len() {
                    arr.remove(index);
                }
                return;
            }
            // Not an array: an all-digit map key (such as a work server
            // named `42`) is removed like any other key, below.
        }
    }
    let mut current = json;
    for part in &parts[..parts.len() - 1] {
        match current.get_mut(*part) {
            Some(v) => current = v,
            None => return,
        }
    }
    if let serde_json::Value::Object(obj) = current {
        obj.remove(last);
    }
}

/// Set a JSON field, supporting dot-notation for nested objects.
/// E.g. "workItems.dir" sets `json["workItems"]["dir"]`.
pub fn set_config_field(json: &mut serde_json::Value, field: &str, value: serde_json::Value) {
    let owned = crate::data::config::fields::path_segments(field);
    let parts: Vec<&str> = owned.iter().map(String::as_str).collect();
    // Trailing numeric segment: set (or append) an element in the parent
    // array-of-strings field (e.g. `workflows.dynamic.guidance.<n>`). An index
    // at or past the current length appends, which is how the TUI Ctrl+N flow
    // adds a new entry (WI-0099). Intermediate objects and the array itself
    // are created on demand so guidance can be added to a config that has no
    // `workflows.dynamic` block yet.
    //
    // A path the key table resolves is a key, not an array position: an
    // all-digit map member (`agents.flags.42`) is an object key, and treating
    // it as an index would replace the whole map with an array (WI 0166).
    let is_catalogue_key = crate::data::config::fields::resolve(field).is_ok();
    if let Some(index) = parts.last().and_then(|p| p.parse::<usize>().ok()) {
        if parts.len() >= 2 && !is_catalogue_key {
            set_array_element(json, &parts[..parts.len() - 1], index, value);
            return;
        }
    }
    if parts.len() == 1 {
        // Top-level field
        if let serde_json::Value::Object(obj) = json {
            obj.insert(field.to_string(), value);
        }
    } else {
        // Navigate into nested objects, creating intermediate objects as needed.
        let mut current = json;
        for (i, part) in parts.iter().enumerate() {
            if i == parts.len() - 1 {
                // Last segment: insert the value.
                if let serde_json::Value::Object(obj) = current {
                    obj.insert(part.to_string(), value);
                }
                return;
            }
            // Intermediate segment: ensure a nested object exists.
            if !current.get(*part).map(|v| v.is_object()).unwrap_or(false) {
                if let serde_json::Value::Object(obj) = current {
                    obj.insert(
                        part.to_string(),
                        serde_json::Value::Object(serde_json::Map::new()),
                    );
                }
            }
            current = current.get_mut(*part).expect("just inserted nested object");
        }
    }
}

/// Set or append an element in an array-of-strings field addressed by
/// `array_path` (the dot-path segments up to and including the array field,
/// e.g. `["workflows", "dynamic", "guidance"]`). Intermediate objects and the
/// array are created on demand. `index >= len` appends; `index < len`
/// overwrites in place. Used for the `workflows.dynamic.guidance` array
/// (WI-0099).
pub fn set_array_element(
    json: &mut serde_json::Value,
    array_path: &[&str],
    index: usize,
    value: serde_json::Value,
) {
    let Some((array_field, obj_path)) = array_path.split_last() else {
        return;
    };
    // Navigate (creating as needed) the object path that holds the array.
    let mut current = json;
    for part in obj_path {
        if !current.get(*part).map(|v| v.is_object()).unwrap_or(false) {
            if let serde_json::Value::Object(obj) = current {
                obj.insert(
                    part.to_string(),
                    serde_json::Value::Object(serde_json::Map::new()),
                );
            } else {
                return;
            }
        }
        current = current.get_mut(*part).expect("just inserted nested object");
    }
    // Ensure the array field exists and is an array.
    if !current
        .get(*array_field)
        .map(|v| v.is_array())
        .unwrap_or(false)
    {
        if let serde_json::Value::Object(obj) = current {
            obj.insert(
                array_field.to_string(),
                serde_json::Value::Array(Vec::new()),
            );
        } else {
            return;
        }
    }
    if let Some(serde_json::Value::Array(arr)) = current.get_mut(*array_field) {
        if index < arr.len() {
            arr[index] = value;
        } else {
            arr.push(value);
        }
    }
}

#[cfg(test)]
mod typed_value_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_lookup_keeps_item_boundaries_that_display_text_loses() {
        let doc = json!({
            "workflows": {"dynamic": {"guidance": ["Plan first, then implement", "null"]}},
            "agents": {"flags": {"codex": ["--add-dir", "a,b"]}, "default": null},
            "runtime": {"builtin": {"registries": {"ghcr.io": {"insecure": false}}}},
        });
        assert_eq!(
            config_field_json(&doc, "workflows.dynamic.guidance"),
            Some(&json!(["Plan first, then implement", "null"]))
        );
        assert_eq!(
            config_field_value(&doc, "workflows.dynamic.guidance").as_deref(),
            Some("Plan first, then implement, null")
        );
        assert_eq!(
            config_field_json(&doc, "workflows.dynamic.guidance.1"),
            Some(&json!("null"))
        );
        assert_eq!(
            config_field_json(&doc, "agents.flags.codex"),
            Some(&json!(["--add-dir", "a,b"]))
        );
        assert_eq!(
            config_field_json(&doc, "runtime.builtin.registries.ghcr.io"),
            Some(&json!({"insecure": false}))
        );
        assert_eq!(config_field_json(&doc, "agents.default"), None);
        assert_eq!(config_field_json(&doc, "agents.flags.claude"), None);
        assert_eq!(
            config_field_json(&doc, "workflows.dynamic.guidance.9"),
            None
        );
    }

    #[test]
    fn an_all_digit_map_member_is_an_object_key_and_never_an_array_index() {
        let mut doc = json!({"agents": {"flags": {"codex": ["--x"]}}});
        set_config_field(&mut doc, "agents.flags.42", json!(["--y"]));
        assert_eq!(
            doc,
            json!({"agents": {"flags": {"codex": ["--x"], "42": ["--y"]}}})
        );
        let mut empty = json!({});
        set_config_field(
            &mut empty,
            "workflows.dynamic.agentsToModels.7",
            json!(["m"]),
        );
        assert_eq!(
            empty,
            json!({"workflows": {"dynamic": {"agentsToModels": {"7": ["m"]}}}})
        );
        remove_config_field(&mut doc, "agents.flags.42");
        assert_eq!(doc, json!({"agents": {"flags": {"codex": ["--x"]}}}));
        // The positional list form is unchanged.
        let mut list = json!({});
        set_config_field(&mut list, "workflows.dynamic.guidance.0", json!("a, b"));
        assert_eq!(
            list,
            json!({"workflows": {"dynamic": {"guidance": ["a, b"]}}})
        );
    }

    #[test]
    fn a_typed_array_is_written_at_the_parent_list_key_unchanged() {
        let mut doc = json!({"workflows": {"dynamic": {"guidance": ["old"]}}});
        let entries = json!(["Plan first, then implement", "null", "a\nb", "\\ \" é"]);
        set_config_field(&mut doc, "workflows.dynamic.guidance", entries.clone());
        assert_eq!(
            config_field_json(&doc, "workflows.dynamic.guidance"),
            Some(&entries)
        );
        set_config_field(&mut doc, "workflows.dynamic.guidance", json!([]));
        assert_eq!(
            config_field_json(&doc, "workflows.dynamic.guidance"),
            Some(&json!([]))
        );
        remove_config_field(&mut doc, "workflows.dynamic.guidance");
        assert_eq!(config_field_json(&doc, "workflows.dynamic.guidance"), None);
    }
}
