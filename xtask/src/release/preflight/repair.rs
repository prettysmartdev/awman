//! Targeted, bounded SBX kit-builder recovery (WI 0140 §2.4).
//!
//! Only a `*.sbx.kit-build` readiness exercise that failed with a storage
//! signature is ever a candidate. At most one builder-only stop per invocation
//! and builder, under an exclusive lock, after two inspections; the failed
//! minimal operation is then repeated exactly once. Login is never automated;
//! nothing is pruned, deleted, recreated, switched or substituted. Product
//! (exact-asset) checks never reach this module.
use super::record::{CheckRecord, Cleanup, HostRef, Mode, RepairRecord};
use crate::release::{
    error::Step,
    runtime_smoke::sbx::Target,
    util::{private_dir, read_json, sha256, write_json},
    world::{BuilderFacts, ExerciseOps, ExerciseOutcome, ExerciseReq, StorageState},
};
use awman_time::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};

pub const ACTION: &str = "sbx-builder-restart";
/// A repair that ended still-failing or unverified blocks another automatic
/// repair of the same builder identity for this long.
pub const HISTORY_HOURS: i64 = 24;

pub fn classify_storage(error_text: &str) -> StorageState {
    use crate::sbx_validation::release::kit_build::{storage_signature, StorageSignature};
    match storage_signature(error_text) {
        Some(StorageSignature::ReadOnly) => StorageState::ReadOnly,
        Some(StorageSignature::IoError) => StorageState::IoError,
        None => StorageState::Unknown,
    }
}

/// What the repair needs from the surrounding preflight run.
pub struct RepairInput<'a> {
    pub mode: Mode,
    /// `<state root>`: holds `builder-repair.lock` and `builder-repairs/`.
    pub state_root: Option<&'a Path>,
    pub host: &'a HostRef,
    /// `(cli_sha256, cli_version)` of this host's identity row, passed live in
    /// this same report. `None` refuses: the account is not authenticated.
    pub identity: Option<(String, String)>,
    /// Sandbox names this release owns by retained intent.
    pub owned: BTreeSet<String>,
    pub now: DateTime<Utc>,
}
pub struct RepairOutcome {
    pub record: RepairRecord,
    /// The single repeated operation, when the restart ran.
    pub retry: Option<ExerciseOutcome>,
    /// The refusal is "builder busy" (`sbx-builder-busy`), not storage.
    pub busy: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryEntry {
    at: DateTime<Utc>,
    result: String,
    check: String,
}
#[derive(Serialize)]
struct Intent<'a> {
    schema: u32,
    target: &'a Target,
    account: &'a str,
    builder: &'a str,
    cli_sha256: &'a str,
    facts_before: &'a BuilderFacts,
    started: DateTime<Utc>,
    deadline_seconds: u64,
    result: Option<String>,
    original_error: Option<String>,
}

fn refused(reason: impl Into<String>, busy: bool) -> RepairOutcome {
    RepairOutcome {
        record: RepairRecord {
            action: ACTION.into(),
            attempted: false,
            refused: Some(reason.into()),
            result: "refused".into(),
            evidence: None,
        },
        retry: None,
        busy,
    }
}

/// Every precondition of §2.4 step 3 that depends on the listing.
fn preconditions(f: &BuilderFacts, input: &RepairInput) -> Result<(), (String, bool)> {
    match &input.identity {
        Some((sha, version)) if *sha == f.cli_sha256 && *version == f.cli_version => {}
        Some(_) => {
            return Err((
                "SBX CLI identity differs from this report's identity check".into(),
                false,
            ))
        }
        None => {
            return Err((
                "account identity was not established live in this run".into(),
                false,
            ))
        }
    }
    if !f.coordinated {
        return Err(("service-supported builder coordination unavailable; cannot exclude a newly starting unrelated build".into(), false));
    }
    if f.builder.is_none() {
        return Err((
            "SBX kit builder not identifiable in the listing".into(),
            false,
        ));
    }
    if !f.active.is_empty() {
        return Err((format!("builder busy: {}", f.active.join(", ")), true));
    }
    if f.unknown_rows != 0 {
        return Err((
            format!("{} listing row(s) with an unknown state", f.unknown_rows),
            false,
        ));
    }
    if let Some(other) = f.unrelated.iter().find(|n| !input.owned.contains(*n)) {
        return Err((format!("unrelated sandbox {other} is listed"), false));
    }
    Ok(())
}

fn history_path(root: &Path, target: &Target, f: &BuilderFacts) -> std::path::PathBuf {
    let label = match target {
        Target::Local => "local".to_owned(),
        Target::Ssh { destination } => destination.clone(),
    };
    let id = sha256(
        serde_json::json!({
            "target": label, "account": f.account,
            "builder": f.builder, "cli_sha256": f.cli_sha256,
        })
        .to_string()
        .as_bytes(),
    );
    root.join("builder-repairs").join(format!("{id}.json"))
}
fn history_entries(path: &Path) -> Step<Vec<HistoryEntry>> {
    if !path.try_exists().map_err(anyhow::Error::from)? {
        return Ok(Vec::new());
    }
    Ok(read_json(path)?)
}
fn append(path: &Path, entry: HistoryEntry) -> Step {
    private_dir(path.parent().unwrap())?;
    let mut all = history_entries(path)?;
    all.push(entry);
    Ok(write_json(path, &all)?)
}

/// Run the protocol for `failed`. Returns `None` when the failure has no
/// storage signature: it is reported as is, with no repair.
pub fn repair_builder(
    ops: &dyn ExerciseOps,
    target: &Target,
    failed: &CheckRecord,
    req: &ExerciseReq,
    input: &RepairInput,
    retry: &mut dyn FnMut() -> ExerciseOutcome,
) -> Option<RepairOutcome> {
    // 1. Classify.
    let text = failed.original_error.clone().unwrap_or_default();
    if !matches!(
        classify_storage(&text),
        StorageState::ReadOnly | StorageState::IoError
    ) {
        return None;
    }
    Some(protocol(ops, target, failed, req, input, retry, &text))
}

fn protocol(
    ops: &dyn ExerciseOps,
    target: &Target,
    failed: &CheckRecord,
    req: &ExerciseReq,
    input: &RepairInput,
    retry: &mut dyn FnMut() -> ExerciseOutcome,
    original: &str,
) -> RepairOutcome {
    if !input.mode.repairs() {
        return refused(
            "repair not requested (run make release-doctor EXERCISE=1 REPAIR=1, or make release)",
            false,
        );
    }
    let Some(root) = input.state_root else {
        return refused("no repair state directory for this run", false);
    };
    if failed.cleanup != Cleanup::Verified && failed.cleanup != Cleanup::NotNeeded {
        return refused("the failed exercise's cleanup is not verified", false);
    }
    if input.host.destination.is_some() != matches!(target, Target::Ssh { .. }) {
        return refused("repair target does not match the selected host", false);
    }
    // 2. Inspect, authenticated by the live identity row.
    let before = match ops.sbx_builder_inspect(target) {
        Ok(f) => f,
        Err(e) => return refused(format!("builder inspection failed: {}", e.message), false),
    };
    // 3. Preconditions.
    if let Err((why, busy)) = preconditions(&before, input) {
        return refused(why, busy);
    }
    let history = history_path(root, target, &before);
    if let Err(e) = private_dir(root) {
        return refused(format!("repair state unavailable: {e}"), false);
    }
    let lock = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("builder-repair.lock"))
    {
        Ok(f) => f,
        Err(e) => return refused(format!("repair lock unavailable: {e}"), false),
    };
    if lock.try_lock().is_err() {
        return refused("another builder repair holds the lock", true);
    }
    // Check the durable budget while holding the same lock used to reserve it.
    let recent = match history_entries(&history) {
        Ok(entries) => entries,
        Err(e) => {
            return refused(
                format!(
                    "repair history is unreadable; inspect {}: {e}",
                    history.display()
                ),
                false,
            )
        }
    };
    if let Some(h) = recent.last().filter(|h| {
        h.result == "pending"
            || (matches!(h.result.as_str(), "still-failing" | "unverified")
                && input.now - h.at < Duration::hours(HISTORY_HOURS))
    }) {
        return refused(format!("an automatic repair of this builder ended {} at {}; another is refused until the retained repair is reconciled (failed repairs: {HISTORY_HOURS} h)", h.result, h.at), false);
    }
    // 4. Persist intent before acting.
    let evidence = req.dir.with_file_name(format!(
        "{}.repair.json",
        req.dir
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    ));
    let builder = before.builder.clone().unwrap_or_default();
    let mut intent = Intent {
        schema: 1,
        target,
        account: &before.account,
        builder: &builder,
        cli_sha256: &before.cli_sha256,
        facts_before: &before,
        started: input.now,
        deadline_seconds: req.deadline.as_secs(),
        result: None,
        original_error: Some(original.to_owned()),
    };
    if let Err(e) = write_json(&evidence, &intent) {
        return refused(format!("cannot persist repair intent: {e}"), false);
    }
    let evidence_name = evidence
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    let finish = |result: &str, refusal: Option<String>, attempted: bool, intent: &mut Intent| {
        intent.result = Some(result.into());
        let _ = write_json(&evidence, &*intent);
        if attempted {
            let _ = append(
                &history,
                HistoryEntry {
                    at: input.now,
                    result: result.into(),
                    check: failed.id.clone(),
                },
            );
        }
        RepairRecord {
            action: ACTION.into(),
            attempted,
            refused: refusal,
            result: result.into(),
            evidence: evidence_name.clone(),
        }
    };
    // 5. Re-inspect immediately before stopping.
    let again = match ops.sbx_builder_inspect(target) {
        Ok(f) => f,
        Err(e) => {
            let why = format!("builder re-inspection failed: {}", e.message);
            let record = finish("refused", Some(why), false, &mut intent);
            return RepairOutcome {
                record,
                retry: None,
                busy: false,
            };
        }
    };
    if again.builder != before.builder || again.cli_sha256 != before.cli_sha256 {
        let record = finish(
            "refused",
            Some("builder identity changed between inspections".into()),
            false,
            &mut intent,
        );
        return RepairOutcome {
            record,
            retry: None,
            busy: false,
        };
    }
    if let Err((why, busy)) = preconditions(&again, input) {
        let why = if busy {
            format!("builder became busy ({why})")
        } else {
            why
        };
        let record = finish("refused", Some(why), false, &mut intent);
        return RepairOutcome {
            record,
            retry: None,
            busy,
        };
    }
    // Consume the single restart budget before the remote mutation. A crash
    // or lost response leaves a pending reservation, never a fresh budget.
    if let Err(e) = append(
        &history,
        HistoryEntry {
            at: input.now,
            result: "pending".into(),
            check: failed.id.clone(),
        },
    ) {
        return refused(format!("cannot reserve the repair budget: {e}"), false);
    }
    let after = ops.sbx_builder_restart(target, &again, req);
    let after = match after {
        Ok(f) if f.builder == again.builder && f.cli_sha256 == again.cli_sha256 => f,
        _ => {
            let record = finish("unverified", None, true, &mut intent);
            return RepairOutcome {
                record,
                retry: None,
                busy: false,
            };
        }
    };
    let _ = after;
    // 6. Repeat the failed minimal operation exactly once.
    let out = retry();
    let passed = out.result.is_ok()
        && out.not_exercised.is_none()
        && !matches!(out.cleanup, Cleanup::Unverified { .. });
    let record = finish(
        if passed { "restored" } else { "still-failing" },
        None,
        true,
        &mut intent,
    );
    // 7. The lock is released when `lock` drops.
    drop(lock);
    RepairOutcome {
        record,
        retry: Some(out),
        busy: false,
    }
}
