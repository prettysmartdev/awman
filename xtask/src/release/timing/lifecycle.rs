//! Controller lifecycle recording for `release::run` (design 1.1, 2.1):
//! the provisional per-invocation ledger opened at entry, identity
//! derivation from the journal and world, the operator context snapshot,
//! and invocation closure. Kept here so `run.rs` only calls small helpers.

use super::recorder::{Recorder, RecorderConfig, INVOCATIONS_DIR, LEDGER_FILE};
use super::schema::*;
use crate::release::error::{Kind, Step};
use crate::release::journal::{Journal, StateRoot, Store, TimingMeta};
use crate::release::world::World;
use awman_time::{DateTime, Utc};
use std::time::Instant;

/// The private operator context file (design 1.3), selected by git config.
pub const CONTEXT_CONFIG: &str = "awman.release.timingContext";
pub const CONTEXT_SNAPSHOT: &str = "timing-context.json";

/// One open controller invocation.
pub struct Invocation {
    pub recorder: Recorder,
    pub span: SpanId,
}

/// Real/fault classification comes from the world and mode, never from an
/// input label.
pub fn cohort_kind(w: &World, mode: &str) -> CohortKind {
    if !w.production {
        return CohortKind::FaultWorld;
    }
    match mode {
        "rehearsal" => CohortKind::Prepublication,
        "disposable" => CohortKind::RehearsalRepo,
        "production" => CohortKind::Production,
        _ => CohortKind::Unknown,
    }
}

/// Start the provisional invocation ledger under the state root before any
/// repository or admission operation. Failure is reported on stderr; the
/// release continues and no complete sample can be claimed.
pub fn open_invocation(
    w: &World,
    root: &StateRoot,
    mode: &str,
    entry: DateTime<Utc>,
    invoked: Instant,
) -> Option<Invocation> {
    let id = match crate::release::util::random_id() {
        Ok(id) => id,
        Err(e) => {
            eprintln!("release: warning: timing disabled ({e:#}); timing is INCOMPLETE");
            return None;
        }
    };
    let identity = Identity {
        invocation_id: id.clone(),
        context: CohortKey {
            kind: cohort_kind(w, mode),
            ..Default::default()
        },
        ..Default::default()
    };
    let config = RecorderConfig {
        ledger: root.root.join(INVOCATIONS_DIR).join(&id).join(LEDGER_FILE),
        identity,
        invocation_utc: entry,
        invocation_instant: invoked,
        real_world: w.production,
    };
    match Recorder::open(config) {
        Ok(recorder) => {
            let span = recorder.begin(
                entry,
                EventInput::interval("invocation", "invocation", Binding::default()),
            );
            Some(Invocation { recorder, span })
        }
        Err(e) => {
            eprintln!("release: warning: timing ledger unavailable ({e:#}); timing is INCOMPLETE");
            None
        }
    }
}

pub fn outcome_of(kind: Kind) -> Outcome {
    match kind {
        Kind::Failed => Outcome::Failed,
        Kind::Blocked => Outcome::Blocked,
        Kind::Interrupted | Kind::Killed => Outcome::Interrupted,
    }
}

/// Close the invocation on every ordinary exit. A simulated SIGKILL
/// (`Kind::Killed`) records nothing, exactly like a real kill.
pub fn close_invocation(w: &World, inv: &Invocation, result: &Step) {
    if matches!(result, Err(s) if s.kind == Kind::Killed) {
        return;
    }
    let r = &inv.recorder;
    let now = w.clock.now();
    let attached = !r.identity().attempt_id.is_empty();
    let (outcome, code) = match result {
        Ok(()) => (Outcome::Succeeded, None),
        Err(s) => (outcome_of(s.kind), Some(s.code.as_str())),
    };
    if let Err(stop) = result {
        if stop.kind == Kind::Interrupted {
            r.record(
                now,
                EventInput::instant("invocation", "invocation.interrupted")
                    .with_outcome(Outcome::Interrupted)
                    .with_reason(&stop.code),
            );
        }
        if attached {
            r.record(
                now,
                EventInput::instant("invocation", "attempt.stop")
                    .with_outcome(outcome)
                    .with_reason(&stop.code)
                    .datum("recovery", stop.remedy.clone()),
            );
        }
    }
    for span in r.open_spans() {
        if span != inv.span {
            // An operation still open at an ordinary exit ended with it.
            r.end(now, &span, outcome, Data::new());
        }
    }
    r.end_with_reason(now, &inv.span, outcome, code, Data::new());
    // A checkpoint failure leaves health dirty; it never changes the result.
    let _ = r.checkpoint(now);
}

pub fn selection_of(j: &Journal) -> SbxSelection {
    match &j.sbx_selection {
        Some(s) if s.hosts.iter().any(|h| h.host == "ssh") => SbxSelection::LinuxSelected,
        Some(_) => SbxSelection::MacOnly,
        None => SbxSelection::Unknown,
    }
}

pub fn binding_of(j: &Journal, controller_sha256: Option<&str>) -> Binding {
    Binding {
        repository: Some(j.repo.clone()),
        repository_id: Some(j.repository_id),
        version: Some(j.version.clone()),
        operation: Some(j.operation.clone()),
        generation: Some(j.generation),
        commit: Some(j.commit.clone()),
        tree: Some(j.tree.clone()),
        plan_sha256: Some(j.plan_sha256.clone()),
        policy_sha256: Some(j.policy_sha256.clone()),
        manifest_sha256: Some(j.manifest_sha256.clone()),
        controller_sha256: controller_sha256
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        ..Default::default()
    }
}

pub fn identity_of(meta: &TimingMeta, invocation_id: &str, binding: Binding) -> Identity {
    Identity {
        sample_id: meta.sample_id.clone(),
        attempt_id: meta.attempt_id.clone(),
        invocation_id: invocation_id.into(),
        supersedes_attempt_id: meta.supersedes_attempt_id.clone(),
        context: meta.context.clone(),
        binding,
    }
}

/// A new lineage/attempt identity (or a successor attempt of `previous`).
pub fn new_meta(kind: CohortKind, previous: Option<&TimingMeta>) -> Step<TimingMeta> {
    let attempt_id = crate::release::util::random_id()?;
    Ok(match previous {
        Some(p) => TimingMeta {
            sample_id: p.sample_id.clone(),
            attempt_id,
            supersedes_attempt_id: Some(p.attempt_id.clone()),
            invocation_ids: Vec::new(),
            context: CohortKey {
                kind,
                selection: SbxSelection::Unknown,
                ..p.context.clone()
            },
            context_sha256: p.context_sha256.clone(),
        },
        None => TimingMeta {
            sample_id: crate::release::util::random_id()?,
            attempt_id,
            context: CohortKey {
                kind,
                ..Default::default()
            },
            ..Default::default()
        },
    })
}

/// New first-attempt metadata bound to a previously persisted decision
/// lineage. A successor always keeps the prior sample identity.
pub fn new_meta_for_decision(
    kind: CohortKind,
    previous: Option<&TimingMeta>,
    decision_sample_id: Option<&str>,
) -> Step<TimingMeta> {
    let mut meta = new_meta(kind, previous)?;
    if previous.is_none() {
        if let Some(sample_id) = decision_sample_id.filter(|id| !id.is_empty()) {
            meta.sample_id = sample_id.to_string();
        }
    }
    Ok(meta)
}

/// Close the helper-created decision-to-first-invocation preparation span.
/// `None` means the decision was first observed during invocation and no
/// preparation duration may be claimed.
pub fn close_preparation(
    root: &std::path::Path,
    decision: Option<&super::decision::Decision>,
    now: DateTime<Utc>,
) -> Step<()> {
    if let Some(decision) = decision {
        super::decision::close_preparation(root, decision, now)?;
    }
    Ok(())
}

/// Snapshot the operator-declared context (design 1.3) beside the ledger
/// and return the `sample.context` event. It may declare the environment
/// and cold/warm condition with evidence; it can never set the cohort
/// kind, SBX selection, outcome, digests or completeness. Missing or
/// unproven context is `unknown`, never warm.
pub fn snapshot_context(w: &World, store: &Store, meta: &mut TimingMeta) -> EventInput {
    let mut input = EventInput::instant("admission", "sample.context");
    let Some(path) = w.source.config_get(CONTEXT_CONFIG) else {
        meta.context.condition = Condition::Unknown;
        return input
            .with_reason(reason::CONTEXT_UNKNOWN)
            .datum("reason", "no timing context declared");
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            meta.context.condition = Condition::Unknown;
            return input
                .with_reason(reason::CONTEXT_UNKNOWN)
                .datum("reason", format!("context unreadable: {}", e.kind()));
        }
    };
    let digest = crate::release::util::sha256(&bytes);
    if let Err(e) = crate::release::util::write_atomic(&store.path(CONTEXT_SNAPSHOT), &bytes) {
        input = input.datum("snapshot_error", format!("{e:#}"));
    }
    meta.context_sha256 = Some(digest.clone());
    input = input
        .datum("raw_path", CONTEXT_SNAPSHOT)
        .datum("raw_sha256", digest);
    let v: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            meta.context.condition = Condition::Unknown;
            return input
                .with_reason(reason::CONTEXT_UNKNOWN)
                .datum("reason", "context is not JSON");
        }
    };
    if let Some(env) = v["environment_id"].as_str().filter(|s| valid_label(s)) {
        meta.context.environment_id = env.to_string();
    }
    let evidence = v.get("evidence").is_some_and(|e| match e {
        serde_json::Value::Object(m) => !m.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::String(s) => !s.is_empty(),
        _ => false,
    });
    meta.context.condition = match (v["condition"].as_str(), evidence) {
        (Some("cold"), true) => Condition::Cold,
        (Some("warm"), true) => Condition::Warm,
        (Some("mixed"), _) => Condition::Mixed,
        _ => Condition::Unknown,
    };
    let ignored: Vec<&str> = [
        "kind",
        "selection",
        "outcome",
        "complete",
        "events",
        "cohort",
    ]
    .into_iter()
    .filter(|k| v.get(*k).is_some())
    .collect();
    if !ignored.is_empty() {
        input = input.datum("ignored_keys", ignored.join(","));
    }
    if meta.context.condition == Condition::Unknown {
        input = input.with_reason(reason::CONTEXT_UNKNOWN);
    }
    input
        .datum("condition", meta.context.condition.kebab())
        .datum("environment_id", meta.context.environment_id.clone())
}

/// The timing identity of `operation` from a surviving attempt ledger
/// whose journal was lost (rebuilt from the claim). Read-only.
pub fn recover_meta(store: &Store, operation: &str) -> Option<TimingMeta> {
    let text = std::fs::read_to_string(store.timing_path()).ok()?;
    let mut found: Option<Event> = None;
    for line in text.lines() {
        let Ok(e) = serde_json::from_str::<Event>(line) else {
            continue;
        };
        if !e.sample_id.is_empty()
            && !e.attempt_id.is_empty()
            && e.input.binding.operation.as_deref() == Some(operation)
        {
            found = Some(e);
        }
    }
    let e = found?;
    Some(TimingMeta {
        sample_id: e.sample_id,
        attempt_id: e.attempt_id,
        supersedes_attempt_id: e.supersedes_attempt_id,
        invocation_ids: Vec::new(),
        context: e.context,
        context_sha256: None,
    })
}

fn valid_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// The operator-declared release decision (`DECIDED_AT`).
pub fn decision(decided_at: DateTime<Utc>) -> EventInput {
    EventInput::instant("admission", "decision")
        .with_stamp(Stamp {
            at: Some(decided_at),
            monotonic_ns: None,
            clock_id: "operator-declared".into(),
            source: Source::ControllerUtc,
            measurement: Measurement::SourceObserved,
            precision_ms: 1_000,
            uncertainty_ms: None,
            source_ref: None,
        })
        .datum("decision_source", "DECIDED_AT")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_successor_keeps_the_lineage_and_links_back() {
        let first = new_meta(CohortKind::Production, None).unwrap();
        let next = new_meta(CohortKind::Production, Some(&first)).unwrap();
        assert_eq!(next.sample_id, first.sample_id);
        assert_ne!(next.attempt_id, first.attempt_id);
        assert_eq!(
            next.supersedes_attempt_id.as_deref(),
            Some(first.attempt_id.as_str())
        );
        assert_eq!(
            next.context.selection,
            SbxSelection::Unknown,
            "selection is re-frozen at pin"
        );
    }

    #[test]
    fn the_decision_keeps_the_declared_time_as_source_observed() {
        let at: DateTime<Utc> = "2026-11-28T08:00:00Z".parse().unwrap();
        let d = decision(at);
        let s = d.stamp.unwrap();
        assert_eq!(s.at, Some(at));
        assert_eq!(s.measurement, Measurement::SourceObserved);
    }
}
