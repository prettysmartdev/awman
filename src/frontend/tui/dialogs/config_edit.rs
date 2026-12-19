//! Presentation helpers shared by the global/repo config dialog and the
//! project editor's settings screen (WI 0166).
//!
//! Only encoding lives here: how a typed value is put into a one-line input
//! and read back. Schema rules (value types, map-name syntax and collisions,
//! per-entry guidance limits) are Layer 0's (`data::config::fields`), and
//! capabilities, applicability and authority are Layer 2's — they arrive in
//! each row's `meta` and are rechecked by the command on save.
use crate::data::config::fields::{self, ParsedEdit, MAP_NAME};
use crate::data::config::show::ConfigRowMeta;
use serde_json::Value;

/// How one list entry is typed. Entries are single strings kept verbatim;
/// the only escapes are `\n` (a line break) and `\\` (a backslash), so an
/// existing multi-line entry opens in a one-line input without loss.
pub const ENTRY_FORMAT: &str = "one entry, kept as typed (commas, quotes and Unicode included); \
     type \\n for a line break and \\\\ for a backslash";

/// The name rule for a new map member, quoted from the config schema.
pub fn member_name_format() -> String {
    format!("name: lowercase letters, digits, '-' and '_', starting with a letter or digit ({MAP_NAME})")
}

/// The input text for one list entry: backslashes and line breaks escaped,
/// everything else unchanged. [`unescape_entry`] reverses it exactly.
pub fn escape_entry(entry: &str) -> String {
    let mut out = String::with_capacity(entry.len());
    for ch in entry.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

/// The entry typed into a one-line input. `\n` and `\\` are the only
/// escapes; any other backslash is kept literally, so a typed Windows path
/// such as `C:\work` survives. Nothing is trimmed and `null` stays text.
pub fn unescape_entry(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            _ => {
                out.push('\\');
                continue;
            }
        }
        chars.next();
    }
    out
}

/// Text to preload when editing the whole value of `field`. Uses the typed
/// value only — never a display cell, which may be joined or masked — and
/// opens empty for a sensitive key or a key with no typed value.
pub fn seed_text(field: &str, value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    match fields::resolve(field) {
        Ok(resolved) if resolved.key.sensitive => String::new(),
        Ok(resolved) => fields::editor_text(resolved.key, value),
        Err(_) => match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        },
    }
}

/// Parse a whole-value edit of `field` with the shared editor encoding
/// (`fields::parse_editor_input`): a JSON array keeps item boundaries, other
/// text is parsed like `config set`, and `null` means remove the override.
/// The error says how to correct the input.
pub fn parse_value(field: &str, text: &str) -> Result<ParsedEdit, String> {
    let resolved = fields::resolve(field).map_err(|error| error.to_string())?;
    fields::parse_editor_input(resolved.key, text).map_err(|error| error.to_string())
}

/// Check one list's complete items against the schema's per-entry rules
/// (`fields::string_list_value`). Effective, merged limits are checked by the
/// command when the whole candidate is validated.
pub fn check_list(list: &str, items: &[String]) -> Result<(), String> {
    let resolved = fields::resolve(list).map_err(|error| error.to_string())?;
    fields::string_list_value(resolved.key, items)
        .map(drop)
        .map_err(|error| error.to_string())
}

/// What a member value or list entry is called in prompts ("models",
/// "flags", "instruction", "overlay"), as Layer 2 named it.
pub fn noun(meta: &ConfigRowMeta) -> &str {
    meta.member_noun.as_deref().unwrap_or("value")
}

/// The format line for a map member's value.
pub fn member_value_format(meta: &ConfigRowMeta) -> String {
    meta.format_help.clone().unwrap_or_else(|| {
        format!(
            "{}: comma-separated, or a JSON array such as [\"--flag\", \"a,b\"] to keep commas inside an item",
            noun(meta)
        )
    })
}

/// A value for a table cell: line breaks and other control characters are
/// shown as visible marks. Display only; inputs and the inspector keep the
/// full text.
pub fn cell_text(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\n' => '⏎',
            c if c.is_control() => '·',
            c => c,
        })
        .collect()
}

/// The inspector lines Layer 2's row metadata asks for: why the row is
/// restricted, ignored or file-only, the exact file to edit, and contextual
/// help. `pending` marks context-dependent help as awaiting a refresh after
/// the draft changed the setup source or primary repository.
pub fn meta_lines(meta: &ConfigRowMeta, pending: bool) -> Vec<String> {
    let mut lines = vec![];
    if pending && meta.context_dependent {
        lines.push(
            "! Pending validation: the setup source or primary repository changed. \
             Press v to check the draft; the help below describes the saved project."
                .to_string(),
        );
    }
    if let Some(reason) = &meta.reason {
        lines.push(format!("! {reason}"));
    }
    if let Some(target) = &meta.file_target {
        lines.push(format!(
            "Edit `{}` in {} (not editable inline).",
            target.json_key, target.path
        ));
    }
    if let Some(help) = &meta.help {
        lines.push(help.clone());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_escape_round_trips_hard_text() {
        for entry in [
            "Plan first, then implement",
            "say \"hi\", then 'bye'",
            "C:\\work\\new",
            "line one\nline two\n",
            "tab\there\r\n",
            "null",
            "  padded  ",
            "ünïcödé — 日本語 ✓",
            "\\n is not a newline here",
            "trailing backslash \\",
            "",
        ] {
            let typed = escape_entry(entry);
            assert!(!typed.contains('\n'), "{typed:?} must fit one line");
            assert_eq!(unescape_entry(&typed), entry, "{entry:?}");
        }
    }

    #[test]
    fn unescape_keeps_unknown_escapes_literally() {
        assert_eq!(unescape_entry("C:\\path\\x"), "C:\\path\\x");
        assert_eq!(unescape_entry("a\\nb"), "a\nb");
        assert_eq!(unescape_entry("end\\"), "end\\");
        assert_eq!(unescape_entry("a,b, c"), "a,b, c");
    }

    #[test]
    fn seeds_come_from_typed_values_in_a_round_trippable_form() {
        use serde_json::json;
        let flags = json!(["--dir", "a,b"]);
        let seed = seed_text("agents.flags.codex", Some(&flags));
        assert_eq!(
            parse_value("agents.flags.codex", &seed).unwrap(),
            ParsedEdit::Set(flags)
        );
        let plain = json!(["gpt-5", "o3"]);
        assert_eq!(
            seed_text("workflows.dynamic.agentsToModels.codex", Some(&plain)),
            "gpt-5, o3"
        );
        assert_eq!(seed_text("agents.default", None), "");
        assert_eq!(
            parse_value("agents.flags.codex", "null").unwrap(),
            ParsedEdit::Unset
        );
        assert!(parse_value("agents.flags.codex", "[1]").is_err());
        assert_eq!(cell_text("a\nb"), "a⏎b");
    }
}
