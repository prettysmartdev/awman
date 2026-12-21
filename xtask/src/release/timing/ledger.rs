//! Loading timing ledgers (design 1.1, 3.1): JSONL files, attempt
//! directories or a whole state root, read-only. Legacy pre-schema lines
//! (`{at, phase, event, detail}`) are kept verbatim and classified as
//! historical/incomplete, never upgraded into apparently complete schema-2
//! records. Malformed lines become diagnostics; the rest still loads.

use super::recorder::{read_health, LEDGER_FILE};
use super::schema::*;
use crate::release::util::sha256;
use anyhow::Result;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Directories never searched for ledgers (a source checkout can be large).
const SKIP_DIRS: &[&str] = &["src", ".git", "assets", "kits", "fixtures"];
const MAX_DEPTH: usize = 4;

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyLine {
    pub path: PathBuf,
    pub line: u64,
    pub value: Value,
}

#[derive(Debug, Clone, Default)]
pub struct Ledger {
    pub paths: Vec<PathBuf>,
    pub events: Vec<Event>,
    pub legacy_lines: Vec<Value>,
    pub diagnostics: Vec<Diagnostic>,
    pub input_digest: String,
    // ── extensions used by validation (see timing-core-api.md) ──
    /// Legacy lines with their origin.
    pub legacy: Vec<LegacyLine>,
    /// Every place each deduplicated event was read from, in load order.
    pub origins: BTreeMap<EventId, Vec<(PathBuf, u64)>>,
    /// `ledger.checkpoint` event IDs whose `{event_count, prefix_sha256}`
    /// match the bytes before them in at least one file.
    pub verified_checkpoints: BTreeSet<EventId>,
    /// Event IDs seen with conflicting content (all copies invalid).
    pub conflicts: BTreeSet<EventId>,
    /// Invocation ID -> latched loss count from `timing-health.json`.
    pub lossy_invocations: BTreeMap<String, u64>,
    /// Files with a structural problem (truncated, malformed, unknown schema).
    pub damaged_files: BTreeMap<PathBuf, Vec<String>>,
    /// Files containing legacy lines.
    pub legacy_files: BTreeSet<PathBuf>,
    /// True when every supplied path and discovered file was readable.
    pub complete: bool,
}

/// Explicit read-only dispatch. No failed current parse falls back to history.
/// The original JSON and file bytes are never rewritten.
pub fn decode_event(value: Value) -> Result<Event> {
    match value.get("schema").and_then(Value::as_u64) {
        Some(2) => super::legacy::read_event(value),
        Some(3) => {
            anyhow::ensure!(
                value["context"].get("selection").is_none(),
                "schema-3 context carries retired selection"
            );
            let event: Event = serde_json::from_value(value)?;
            anyhow::ensure!(
                event.context.requirement_set == REQUIREMENT_SET,
                "schema-3 requirement set is not {REQUIREMENT_SET}"
            );
            anyhow::ensure!(
                shape(event.name()).is_some(),
                "unknown schema-3 event {}",
                event.name()
            );
            anyhow::ensure!(
                event
                    .input
                    .binding
                    .check_id
                    .as_deref()
                    .is_none_or(|id| !id.starts_with("sbx."))
                    && !event.input.data.contains_key("selected_sbx_hosts")
                    && event.data_str("reason") != Some("sbx-raw-results"),
                "schema-3 event carries retired SBX identity"
            );
            if let Some(inventory) = event
                .input
                .data
                .get("inventory")
                .filter(|_| event.name() == "attempt.pinned")
            {
                anyhow::ensure!(
                    inventory.get("selection").is_none(),
                    "schema-3 inventory carries retired selection"
                );
                let inventory: super::validate::ExpectedPath =
                    serde_json::from_value(inventory.clone())?;
                anyhow::ensure!(
                    inventory.requirement_set == REQUIREMENT_SET,
                    "schema-3 inventory requirement set mismatch"
                );
            }
            Ok(event)
        }
        _ => anyhow::bail!("unsupported timing schema {}", value["schema"]),
    }
}

/// Load and merge ledgers. Fails only when no supplied path is readable.
pub fn load_ledgers(paths: &[PathBuf]) -> Result<Ledger> {
    let mut ledger = Ledger {
        complete: true,
        ..Default::default()
    };
    let mut files = Vec::new();
    let mut readable = 0usize;
    for p in paths {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => {
                readable += 1;
                discover(p, p, 0, &mut files, &mut ledger);
            }
            Ok(m) if m.is_file() => {
                readable += 1;
                files.push(p.clone());
            }
            Ok(_) => {
                ledger.complete = false;
                ledger.diagnostics.push(
                    Diagnostic::new(
                        reason::SOURCE_EVIDENCE_MISSING,
                        "not a regular file or directory",
                    )
                    .at(p, None),
                );
            }
            Err(e) => {
                ledger.complete = false;
                ledger.diagnostics.push(
                    Diagnostic::new(reason::SOURCE_EVIDENCE_MISSING, format!("unreadable: {e}"))
                        .at(p, None),
                );
            }
        }
    }
    anyhow::ensure!(
        readable > 0 || paths.is_empty(),
        "no readable timing ledger among {} path(s)",
        paths.len()
    );
    files.sort();
    files.dedup();
    let mut digest_input = String::new();
    let mut by_id: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut health_dirs = BTreeSet::new();
    for file in &files {
        match std::fs::read(file) {
            Ok(bytes) => {
                digest_input.push_str(&format!("{}\0{}\n", file.display(), sha256(&bytes)));
                load_file(file, &bytes, &mut ledger, &mut by_id);
                if let Some(dir) = file.parent() {
                    health_dirs.insert(dir.to_path_buf());
                }
            }
            Err(e) => {
                ledger.complete = false;
                ledger.diagnostics.push(
                    Diagnostic::new(reason::SOURCE_EVIDENCE_MISSING, format!("unreadable: {e}"))
                        .at(file, None),
                );
            }
        }
    }
    for dir in health_dirs {
        match read_health(&dir) {
            None => {}
            Some(Ok(h)) => {
                for (id, inv) in h.invocations {
                    if inv.loss_count > 0 {
                        *ledger.lossy_invocations.entry(id).or_default() += inv.loss_count;
                    }
                }
            }
            Some(Err(e)) => {
                let path = dir.join(LEDGER_FILE);
                ledger
                    .damaged_files
                    .entry(path.clone())
                    .or_default()
                    .push(reason::LEDGER_WRITE_FAILED.into());
                ledger.diagnostics.push(
                    Diagnostic::new(
                        reason::LEDGER_WRITE_FAILED,
                        format!("timing health unreadable: {e:#}"),
                    )
                    .at(&path, None),
                );
            }
        }
    }
    ledger.paths = files;
    ledger.input_digest = sha256(digest_input.as_bytes());
    Ok(ledger)
}

/// Deterministic, symlink-free discovery of `timings.jsonl` below `root`.
fn discover(root: &Path, dir: &Path, depth: usize, out: &mut Vec<PathBuf>, ledger: &mut Ledger) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            ledger.complete = false;
            ledger.diagnostics.push(
                Diagnostic::new(reason::SOURCE_EVIDENCE_MISSING, format!("unreadable: {e}"))
                    .at(dir, None),
            );
            return;
        }
    };
    let mut names: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    names.sort();
    for path in names {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if meta.is_dir() {
            if depth < MAX_DEPTH && !SKIP_DIRS.contains(&name.as_str()) && path.starts_with(root) {
                discover(root, &path, depth + 1, out, ledger);
            }
        } else if meta.is_file() && name == LEDGER_FILE {
            out.push(path);
        }
    }
}

fn damaged(ledger: &mut Ledger, file: &Path, code: &str, line: u64, message: String) {
    ledger
        .damaged_files
        .entry(file.to_path_buf())
        .or_default()
        .push(code.into());
    ledger
        .diagnostics
        .push(Diagnostic::new(code, message).at(file, Some(line)));
}

fn load_file(file: &Path, bytes: &[u8], ledger: &mut Ledger, by_id: &mut BTreeMap<EventId, usize>) {
    let mut offset = 0usize;
    let mut line_no = 0u64;
    let mut complete_lines = 0u64;
    // Records (schema-2 or legacy) this file contributed.
    let mut yielded = 0u64;
    while offset < bytes.len() {
        line_no += 1;
        let rest = &bytes[offset..];
        let (raw, terminated) = match rest.iter().position(|b| *b == b'\n') {
            Some(i) => (&rest[..i], true),
            None => (rest, false),
        };
        let start = offset;
        offset += raw.len() + usize::from(terminated);
        if !terminated {
            damaged(
                ledger,
                file,
                reason::LEDGER_TRUNCATED,
                line_no,
                "final line is not newline-terminated (torn write)".into(),
            );
            break;
        }
        let lines_before = complete_lines;
        complete_lines += 1;
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let value: Value = match serde_json::from_slice(raw) {
            Ok(v) => v,
            Err(e) => {
                damaged(
                    ledger,
                    file,
                    reason::LEDGER_TRUNCATED,
                    line_no,
                    format!("malformed line: {e}"),
                );
                continue;
            }
        };
        let Some(obj) = value.as_object() else {
            damaged(
                ledger,
                file,
                reason::LEDGER_TRUNCATED,
                line_no,
                "line is not an object".into(),
            );
            continue;
        };
        // Legacy lines are recognized by an absent schema, not by a failed
        // schema-2 parse.
        if !obj.contains_key("schema") {
            if !["phase", "event", "detail"]
                .iter()
                .all(|key| obj.get(*key).is_some_and(Value::is_string))
                || obj
                    .get("at")
                    .and_then(Value::as_str)
                    .is_none_or(|at| awman_time::DateTime::parse_from_rfc3339(at).is_err())
            {
                damaged(
                    ledger,
                    file,
                    reason::UNKNOWN_SCHEMA,
                    line_no,
                    "malformed pre-schema timing line".into(),
                );
                continue;
            }
            yielded += 1;
            ledger.legacy_files.insert(file.to_path_buf());
            ledger.legacy_lines.push(value.clone());
            ledger.legacy.push(LegacyLine {
                path: file.to_path_buf(),
                line: line_no,
                value,
            });
            continue;
        }
        let event = match decode_event(value) {
            Ok(event) => event,
            Err(error) => {
                damaged(
                    ledger,
                    file,
                    reason::UNKNOWN_SCHEMA,
                    line_no,
                    format!("{error:#}"),
                );
                continue;
            }
        };
        yielded += 1;
        if event.input.event == "ledger.checkpoint" {
            let count_ok = event.data_u64("event_count") == Some(lines_before);
            let digest_ok =
                event.data_str("prefix_sha256") == Some(sha256(&bytes[..start]).as_str());
            if count_ok && digest_ok {
                ledger.verified_checkpoints.insert(event.event_id.clone());
            } else {
                ledger.diagnostics.push(
                    Diagnostic::new(
                        reason::LEDGER_TRUNCATED,
                        "checkpoint does not match the preceding ledger bytes",
                    )
                    .at(file, Some(line_no))
                    .events([event.event_id.clone()]),
                );
            }
        }
        ledger
            .origins
            .entry(event.event_id.clone())
            .or_default()
            .push((file.to_path_buf(), line_no));
        match by_id.get(&event.event_id) {
            Some(&i) if ledger.events[i] == event => {} // exact duplicate (copy)
            Some(_) => {
                if ledger.conflicts.insert(event.event_id.clone()) {
                    ledger.diagnostics.push(
                        Diagnostic::new(reason::SPAN_CONFLICT, "conflicting duplicate event ID")
                            .at(file, Some(line_no))
                            .events([event.event_id.clone()]),
                    );
                }
            }
            None => {
                by_id.insert(event.event_id.clone(), ledger.events.len());
                ledger.events.push(event);
            }
        }
    }
    // A damaged ledger that yields no record cannot be classified into any
    // lineage: the lineage it held is an unknown gap in the denominator,
    // never silently absent. The dataset is then not complete.
    if yielded == 0 && ledger.damaged_files.contains_key(file) {
        ledger.complete = false;
        ledger.diagnostics.push(
            Diagnostic::new(
                reason::LEDGER_HISTORY_LOST,
                "damaged ledger yielded no lineage; acceptance denominator is unknown",
            )
            .at(file, None),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awman_test_support::TestSandbox;

    const V014: &str = r#"{"at":"2026-10-01T10:00:00+00:00","phase":"preflight","event":"start","detail":"new attempt"}
{"at":"2026-10-01T10:00:20+00:00","phase":"preflight","event":"finish","detail":"new attempt"}
{"at":"2026-10-01T11:02:00+00:00","phase":"verify","event":"finish","detail":""}
"#;

    #[test]
    fn a_damaged_ledger_with_no_lineage_makes_the_dataset_incomplete() {
        let s = TestSandbox::named("release::timing::ledger::no-lineage");
        let dir = s.root().join("broken-attempt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LEDGER_FILE), "{\"schema\":2,\"event_id\":\"torn\n").unwrap();
        let l = load_ledgers(&[s.root().to_path_buf()]).unwrap();
        assert!(!l.complete);
        assert!(l
            .diagnostics
            .iter()
            .any(|d| d.code == reason::LEDGER_HISTORY_LOST));
    }

    #[test]
    fn legacy_lines_load_verbatim_and_a_damaged_tail_is_reported_not_fatal() {
        let s = TestSandbox::named("release::timing::ledger::legacy");
        let dir = s.root().join("v0.14.0");
        std::fs::create_dir_all(&dir).unwrap();
        let mut text = V014.to_string();
        text.push_str("{\"schema\":7,\"x\":1}\nnot json\n{\"schema\":2,\"event_id\":\"torn");
        std::fs::write(dir.join(LEDGER_FILE), text).unwrap();
        let l = load_ledgers(&[s.root().to_path_buf()]).unwrap();
        assert_eq!(l.legacy_lines.len(), 3);
        assert_eq!(l.legacy_lines[0]["detail"], "new attempt");
        assert!(l.events.is_empty());
        let codes: Vec<_> = l.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(
            codes,
            ["unknown-schema", "ledger-truncated", "ledger-truncated"]
        );
        assert!(l.legacy_files.contains(&dir.join(LEDGER_FILE)));
    }

    #[test]
    fn duplicates_are_deduplicated_conflicts_invalidate_and_symlinks_are_not_followed() {
        let s = TestSandbox::named("release::timing::ledger::dedupe");
        let line = |detail: &str| {
            let e = Event {
                schema: EVENT_SCHEMA,
                event_id: "i-000000".into(),
                sequence: 0,
                sample_id: "S".into(),
                attempt_id: "A".into(),
                invocation_id: "i".into(),
                supersedes_attempt_id: None,
                context: CohortKey::default(),
                observed_at: "2026-11-28T10:00:00Z".parse().unwrap(),
                observed_monotonic_ns: 0,
                input: EventInput::instant("x", "decision").datum("d", detail),
            };
            format!("{}\n", serde_json::to_string(&e).unwrap())
        };
        for (d, detail) in [("a", "1"), ("b", "1")] {
            std::fs::create_dir_all(s.root().join(d)).unwrap();
            std::fs::write(s.root().join(d).join(LEDGER_FILE), line(detail)).unwrap();
        }
        let l = load_ledgers(&[s.root().to_path_buf()]).unwrap();
        assert_eq!(l.events.len(), 1);
        assert!(l.conflicts.is_empty());
        assert_eq!(l.origins["i-000000"].len(), 2);
        std::fs::create_dir_all(s.root().join("c")).unwrap();
        std::fs::write(s.root().join("c").join(LEDGER_FILE), line("2")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(s.root().join("c"), s.root().join("link")).unwrap();
        let l = load_ledgers(&[s.root().to_path_buf()]).unwrap();
        assert!(l.conflicts.contains("i-000000"));
        assert_eq!(
            l.paths.len(),
            3,
            "the symlinked directory is not followed: {:?}",
            l.paths
        );
        assert!(load_ledgers(&[s.root().join("missing")]).is_err());
    }
}
