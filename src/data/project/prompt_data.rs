//! Bounded data escaping shared by project/context/audit prompts. This is not an authorization boundary.
use crate::data::error::DataError;
pub fn prompt_literal(raw: &str) -> Result<String, DataError> {
    if raw.len() > 4096 || raw.chars().any(super::id::unsafe_character) {
        return Err(DataError::Other(
            "project prompt data is too long or contains control/format characters".into(),
        ));
    }
    let encoded = serde_json::to_string(raw).expect("string serializes");
    Ok(encoded
        .replace('`', "\\u0060")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029"))
}
