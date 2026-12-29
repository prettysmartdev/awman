//! No secret value anywhere on disk: reads every file below a folder as
//! bytes, so a database, a log and a sidecar are all covered.
use base64::{engine::general_purpose as b64, Engine as _};
use std::path::{Path, PathBuf};

/// The forms in which `value` could have been written.
fn forms(value: &str) -> Vec<String> {
    let json = serde_json::to_string(value).unwrap();
    let percent: String = value
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    vec![
        value.to_owned(),
        json[1..json.len() - 1].to_owned(),
        percent,
        b64::STANDARD_NO_PAD.encode(value),
        b64::URL_SAFE_NO_PAD.encode(value),
    ]
}

/// Every file below `root` that holds one of `values` in any form. Fails when
/// there is nothing to read, so that a wrong path never passes.
pub fn files_with(root: &Path, values: &[&str]) -> Vec<PathBuf> {
    let needles: Vec<String> = values.iter().flat_map(|value| forms(value)).collect();
    let (mut pending, mut read, mut found) = (vec![root.to_path_buf()], 0, vec![]);
    while let Some(path) = pending.pop() {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            pending.extend(
                std::fs::read_dir(&path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        } else if meta.is_file() {
            read += 1;
            let bytes = std::fs::read(&path).unwrap();
            let holds = |needle: &String| {
                bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes())
            };
            if needles.iter().any(holds) {
                found.push(path);
            }
        }
    }
    assert!(read > 0, "{} holds no file", root.display());
    found
}

/// No file below `root` holds any of `values`, also not encoded.
pub fn assert_absent(root: &Path, values: &[&str]) {
    assert_eq!(files_with(root, values), Vec::<PathBuf>::new());
}
