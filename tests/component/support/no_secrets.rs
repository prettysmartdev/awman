//! No secret value anywhere on disk: reads every file below a folder as
//! bytes, so a database, a log and a sidecar are all covered.
use base64::{engine::general_purpose as b64, Engine as _};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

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

/// One pass over every file below `root`: how many were read and which hold a
/// needle. `NotFound` means an entry went away between being listed and read.
fn scan(root: &Path, needles: &[String]) -> std::io::Result<(usize, Vec<PathBuf>)> {
    let (mut pending, mut read, mut found) = (vec![root.to_path_buf()], 0, vec![]);
    while let Some(path) = pending.pop() {
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else if meta.is_file() {
            read += 1;
            let bytes = std::fs::read(&path)?;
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
    Ok((read, found))
}

/// Every file below `root` that holds one of `values` in any form. Fails when
/// there is nothing to read, so that a wrong path never passes.
///
/// A running daemon replaces files by renaming a temporary one, so an entry
/// can be gone by the time it is read. Its bytes are then under another name
/// that this pass may not have listed, so the pass is not trusted with the
/// entry left out: the whole folder is read again until one pass sees every
/// entry it listed.
pub fn files_with(root: &Path, values: &[&str]) -> Vec<PathBuf> {
    // JSON and percent encoding leave many token strings unchanged, and the
    // two Base64 alphabets can also agree. Search each distinct byte pattern
    // once while retaining every representation and reading every file.
    let needles: Vec<String> = values
        .iter()
        .flat_map(|value| forms(value))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let what = format!(
        "one pass over {} that sees every entry it listed",
        root.display()
    );
    let (read, found) =
        awman_test_support::wait_for(&what, std::time::Duration::from_secs(10), || {
            match scan(root, &needles) {
                Ok(pass) => Some(pass),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("reading {}: {error}", root.display()),
            }
        });
    assert!(read > 0, "{} holds no file", root.display());
    found
}

/// No file below `root` holds any of `values`, also not encoded.
pub fn assert_absent(root: &Path, values: &[&str]) {
    assert_eq!(files_with(root, values), Vec::<PathBuf>::new());
}
