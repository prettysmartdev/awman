//! Durable release decision identity, written before release preparation.
//!
//! The decision file is the source of truth for a version's original decision
//! time and lineage ID. It deliberately preserves the operator's raw RFC3339
//! spelling; parsed timestamps are used only for instant comparisons.

use super::recorder::{Recorder, RecorderConfig, INVOCATIONS_DIR, LEDGER_FILE};
use super::schema::*;
use crate::release::error::{Step, Stop};
use crate::release::util::{private_dir, random_id, write_atomic};
use awman_time::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

pub const DECISIONS_DIR: &str = "decisions";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub schema: u32,
    pub version: String,
    pub decided_at_raw: String,
    pub decided_at: DateTime<Utc>,
    pub recorded_at: DateTime<Utc>,
    pub source: String,
    pub sample_id: String,
    pub head: Option<String>,
    pub mode: String,
}

fn path(root: &Path, version: &str, mode: &str) -> PathBuf {
    root.join(DECISIONS_DIR)
        .join(format!("{mode}-{version}.json"))
}

fn validate_version(version: &str) -> Step<()> {
    if version.is_empty()
        || version == "."
        || version == ".."
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(Stop::new(
            "usage",
            format!("invalid release version `{version}`"),
        ));
    }
    Ok(())
}

fn parse_raw(raw: &str) -> Step<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| Stop::new("usage", format!("DECIDED_AT must be RFC3339: {e}")))
}

pub fn load(root: &Path, version: &str, mode: &str) -> Step<Option<Decision>> {
    validate_version(version)?;
    if !matches!(mode, "production" | "rehearsal" | "disposable") {
        return Err(Stop::new("usage", "unknown decision mode"));
    }
    let mut p = path(root, version, mode);
    let legacy = !p.exists();
    if legacy {
        p = root.join(DECISIONS_DIR).join(format!("{version}.json"));
    }
    if !p.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&p).map_err(|e| {
        Stop::new(
            "state-corrupt",
            format!("read decision {}: {e}", p.display()),
        )
    })?;
    let d: Decision = serde_json::from_slice(&bytes).map_err(|e| {
        Stop::new(
            "state-corrupt",
            format!("parse decision {}: {e}", p.display()),
        )
    })?;
    if legacy && d.mode != mode {
        return Ok(None);
    }
    if d.schema != 1 || d.version != version || d.mode != mode {
        return Err(Stop::new(
            "state-corrupt",
            format!("decision identity does not match version `{version}` and mode `{mode}`"),
        ));
    }
    let parsed = parse_raw(&d.decided_at_raw)?;
    if parsed != d.decided_at {
        return Err(Stop::new(
            "state-corrupt",
            "decision raw timestamp and parsed timestamp disagree",
        ));
    }
    Ok(Some(d))
}

pub fn record(
    root: &Path,
    version: &str,
    mode: &str,
    explicit_raw: Option<&str>,
    head: Option<&str>,
    now: DateTime<Utc>,
) -> Step<Decision> {
    record_inner(
        root,
        version,
        mode,
        explicit_raw,
        head,
        now,
        Capture::Preparation,
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Capture {
    Preparation,
    ModelledPreparation,
    Invocation,
}

fn store_lock(root: &Path) -> Step<std::fs::File> {
    private_dir(&root.join(DECISIONS_DIR))?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(root.join(DECISIONS_DIR).join("decision.lock"))
        .map_err(anyhow::Error::from)?;
    lock.try_lock().map_err(|e| {
        Stop::new(
            "attempt-locked",
            format!("another decision writer owns the decision store: {e}"),
        )
        .with_remedy("retry the same decision command when that writer finishes")
    })?;
    Ok(lock)
}

fn record_inner(
    root: &Path,
    version: &str,
    mode: &str,
    explicit_raw: Option<&str>,
    head: Option<&str>,
    now: DateTime<Utc>,
    capture: Capture,
) -> Step<Decision> {
    validate_version(version)?;
    if !matches!(mode, "production" | "rehearsal" | "disposable") {
        return Err(Stop::new(
            "usage",
            format!("unknown release timing mode `{mode}`"),
        ));
    }
    let _lock = store_lock(root)?;
    if let Some(old) = load(root, version, mode)? {
        if let Some(raw) = explicit_raw {
            if parse_raw(raw)? != old.decided_at {
                return Err(Stop::new(
                    "usage",
                    format!(
                        "DECIDED_AT `{raw}` contradicts the recorded `{}`; use DECIDED_AT={}; a release decision is never replaced",
                        old.decided_at_raw, old.decided_at_raw
                    ),
                ));
            }
        }
        return Ok(old);
    }
    let raw = match explicit_raw {
        Some(raw) => raw.to_string(),
        None => now.to_rfc3339_opts(SecondsFormat::Secs, true),
    };
    let decided_at = parse_raw(&raw)?;
    let sample_id = random_id()?;
    let d = Decision {
        schema: 1,
        version: version.to_string(),
        decided_at_raw: raw,
        decided_at,
        recorded_at: now,
        source: if capture == Capture::Invocation {
            "first-invocation"
        } else if explicit_raw.is_some() {
            "operator-supplied"
        } else {
            "helper"
        }
        .into(),
        sample_id,
        head: head.map(str::to_string),
        mode: mode.to_string(),
    };
    private_dir(&root.join(DECISIONS_DIR))
        .map_err(|e| Stop::new("state-corrupt", format!("create decision store: {e:#}")))?;
    let mut bytes = serde_json::to_vec_pretty(&d)
        .map_err(|e| Stop::new("state-corrupt", format!("encode decision: {e}")))?;
    bytes.push(b'\n');
    write_atomic(&path(root, version, mode), &bytes)
        .map_err(|e| Stop::new("state-corrupt", format!("persist decision: {e:#}")))?;
    if capture != Capture::Invocation {
        let kind = match mode {
            "production" => CohortKind::Production,
            "rehearsal" => CohortKind::Prepublication,
            "disposable" => CohortKind::RehearsalRepo,
            _ => CohortKind::Unknown,
        };
        let modelled = capture == Capture::ModelledPreparation;
        write_preparation_start(
            root,
            &d,
            if modelled {
                CohortKind::FaultWorld
            } else {
                kind
            },
            !modelled,
        )?;
    }
    Ok(d)
}

/// The normal preparation helper under the existing World seam. Rehearsals
/// retain modelled preparation, and can never create production timing.
pub(crate) fn record_in_world(
    w: &crate::release::world::World,
    root: &Path,
    version: &str,
    mode: &str,
    raw: &str,
    now: DateTime<Utc>,
) -> Step<Decision> {
    if w.production {
        return record(root, version, mode, Some(raw), None, now);
    }
    record_inner(
        root,
        version,
        mode,
        Some(raw),
        None,
        now,
        Capture::ModelledPreparation,
    )
}

fn write_preparation_start(
    root: &Path,
    d: &Decision,
    kind: CohortKind,
    real_world: bool,
) -> Step<()> {
    let id = format!("prep-{}", d.sample_id);
    let ledger = root.join(INVOCATIONS_DIR).join(&id).join(LEDGER_FILE);
    let recorder = Recorder::open(RecorderConfig {
        ledger,
        identity: Identity {
            sample_id: d.sample_id.clone(),
            invocation_id: id,
            context: CohortKey {
                kind,
                ..Default::default()
            },
            ..Default::default()
        },
        invocation_utc: d.recorded_at,
        invocation_instant: Instant::now(),
        real_world,
    })
    .map_err(|e| {
        Stop::new(
            "state-corrupt",
            format!("open preparation timing ledger: {e:#}"),
        )
    })?;
    recorder.record(
        d.recorded_at,
        EventInput::instant("decision", "decision").with_stamp(Stamp {
            at: Some(d.decided_at),
            monotonic_ns: None,
            clock_id: "operator-decision".into(),
            source: Source::ControllerUtc,
            measurement: Measurement::Measured,
            precision_ms: 1,
            uncertainty_ms: None,
            source_ref: Some(format!("decisions/{}-{}.json", d.mode, d.version)),
        }),
    );
    let mut prep = EventInput::interval(
        "preparation",
        "preparation",
        Binding {
            version: Some(d.version.clone()),
            commit: d.head.clone(),
            ..Default::default()
        },
    );
    prep.span_id = Some(format!("prep-{}", d.sample_id));
    prep.stamp = Some(Stamp {
        at: Some(d.decided_at),
        monotonic_ns: None,
        clock_id: "operator-decision".into(),
        source: Source::ControllerUtc,
        measurement: Measurement::Measured,
        precision_ms: 1,
        uncertainty_ms: None,
        source_ref: Some(format!("decisions/{}-{}.json", d.mode, d.version)),
    });
    recorder.begin(d.recorded_at, prep);
    let _ = recorder.checkpoint(d.recorded_at);
    Ok(())
}

/// Close the preparation interval in the same lineage when its first release
/// invocation starts. The begin event remains in its provisional ledger.
pub fn close_preparation(root: &Path, d: &Decision, now: DateTime<Utc>) -> Step<()> {
    let id = format!("prep-close-{}", d.sample_id);
    let ledger = root
        .join(INVOCATIONS_DIR)
        .join(format!("prep-{}", d.sample_id))
        .join(LEDGER_FILE);
    if !ledger.exists() {
        return Ok(()); // No helper ran before preparation: no interval to claim.
    }
    let _lock = store_lock(root)?;
    let prior = super::load_ledgers(std::slice::from_ref(&ledger))
        .map_err(|e| Stop::new("state-corrupt", format!("read preparation ledger: {e:#}")))?;
    // The old preparation span belongs to its recorded contract. A successor
    // retains it as historical evidence rather than appending a new-schema end.
    // Undecodable lines of another schema (future, or historical with an
    // invalid value) stay for the report's diagnostics. The recorder refuses
    // such a ledger, and a timing gap must never stop the release.
    if !prior.legacy.is_empty()
        || foreign_schema_line(&ledger)
        || prior
            .events
            .iter()
            .any(|event| event.schema != EVENT_SCHEMA)
    {
        return Ok(());
    }
    let span = format!("prep-{}", d.sample_id);
    if prior.events.iter().any(|e| {
        e.name() == "preparation"
            && e.input.edge == Edge::End
            && e.input.span_id.as_deref() == Some(&span)
    }) {
        return Ok(());
    }
    let context = prior
        .events
        .iter()
        .find(|e| e.name() == "preparation" && e.input.edge == Edge::Begin)
        .map(|e| e.context.clone())
        .unwrap_or_default();
    let real_world = context.kind != CohortKind::FaultWorld;
    let recorder = Recorder::open(RecorderConfig {
        ledger,
        identity: Identity {
            sample_id: d.sample_id.clone(),
            invocation_id: id,
            context,
            ..Default::default()
        },
        invocation_utc: now,
        invocation_instant: Instant::now(),
        real_world,
    })
    .map_err(|e| Stop::new("state-corrupt", format!("open preparation ledger: {e:#}")))?;
    let mut end = EventInput::instant("preparation", "preparation");
    end.edge = Edge::End;
    end.span_id = Some(format!("prep-{}", d.sample_id));
    end.outcome = Some(Outcome::Succeeded);
    recorder.record(now, end);
    let _ = recorder.checkpoint(now);
    Ok(())
}

/// Whether a parseable line names a schema other than the current one: the
/// condition under which [`Recorder::open`] treats the ledger as read only.
fn foreign_schema_line(ledger: &Path) -> bool {
    std::fs::read(ledger).is_ok_and(|bytes| {
        bytes.split(|b| *b == b'\n').any(|line| {
            serde_json::from_slice::<serde_json::Value>(line)
                .is_ok_and(|v| v["schema"].as_u64() != Some(u64::from(EVENT_SCHEMA)))
        })
    })
}

/// Resolve invocation identity without ever inferring a missing decision from
/// admission time or filesystem metadata.
pub fn resolve(
    root: &Path,
    version: &str,
    mode: &str,
    flag_raw: Option<&str>,
    journal_raw: Option<&str>,
    now: DateTime<Utc>,
) -> Step<Option<Decision>> {
    let stored = load(root, version, mode)?;
    let journal = journal_raw.map(parse_raw).transpose()?;
    if let (Some(journal_at), Some(flag)) = (journal.as_ref(), flag_raw) {
        if parse_raw(flag)? != *journal_at {
            return Err(Stop::new(
                "usage",
                format!(
                    "DECIDED_AT `{flag}` contradicts the journal decision `{}`; restore the original timing identity",
                    journal_raw.unwrap_or_default()
                ),
            ));
        }
    }
    if let (Some(s), Some(j)) = (&stored, journal.as_ref()) {
        if s.decided_at != *j {
            return Err(Stop::new(
                "usage",
                format!(
                    "journal decision `{}` contradicts durable decision `{}`; restore the original timing identity",
                    journal_raw.unwrap_or_default(),
                    s.decided_at_raw
                ),
            ));
        }
    }
    if let (Some(s), Some(raw)) = (&stored, flag_raw) {
        if parse_raw(raw)? != s.decided_at {
            return Err(Stop::new(
                "usage",
                format!(
                    "DECIDED_AT `{raw}` contradicts the recorded `{}`; use DECIDED_AT={}; a release decision is never replaced",
                    s.decided_at_raw, s.decided_at_raw
                ),
            ));
        }
        return Ok(Some(s.clone()));
    }
    if let Some(s) = stored {
        return Ok(Some(s));
    }
    // If the local decision file was lost, the journal still owns the
    // original spelling. An equivalent flag must not replace those bytes.
    if let Some(raw) = journal_raw.or(flag_raw) {
        let d = record_inner(
            root,
            version,
            mode,
            Some(raw),
            None,
            now,
            Capture::Invocation,
        )?;
        return Ok(Some(d));
    }
    Ok(None)
}

/// `release decide` command implementation. Parsing is intentionally small and
/// local; it takes only the decision-store lock and contacts no service.
pub fn run_cmd(args: &[String], state_root: &Path) -> anyhow::Result<ExitCode> {
    let mut version = None;
    let mut raw = None;
    let mut rehearse = false;
    let mut rehearsal_repo = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                println!(
                    "usage: cargo xtask release decide --version vX.Y.Z [--decided-at RFC3339] [--rehearse | --rehearsal-repo OWNER/REPO]"
                );
                return Ok(ExitCode::SUCCESS);
            }
            "--version" => {
                i += 1;
                anyhow::ensure!(i < args.len(), "--version needs a value");
                version = Some(args[i].clone());
            }
            "--decided-at" => {
                i += 1;
                anyhow::ensure!(i < args.len(), "--decided-at needs a value");
                raw = Some(args[i].clone());
            }
            "--rehearse" => rehearse = true,
            "--rehearsal-repo" => {
                i += 1;
                anyhow::ensure!(i < args.len(), "--rehearsal-repo needs OWNER/REPO");
                rehearsal_repo = Some(args[i].clone());
            }
            arg => anyhow::bail!("unexpected release decide argument `{arg}`"),
        }
        i += 1;
    }
    anyhow::ensure!(
        !(rehearse && rehearsal_repo.is_some()),
        "--rehearse and --rehearsal-repo are separate modes; choose one"
    );
    let mode = if rehearse {
        "rehearsal"
    } else if rehearsal_repo.is_some() {
        "disposable"
    } else {
        "production"
    };
    let version = version.ok_or_else(|| anyhow::anyhow!("release decide requires --version"))?;
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let d = record(
        state_root,
        &version,
        mode,
        raw.as_deref(),
        head.as_deref(),
        Utc::now(),
    )?;
    println!("DECIDED_AT={}", d.decided_at_raw);
    println!(
        "{}",
        crate::release::run::recovery_command(
            &crate::release::run::CommandParts {
                version: &d.version,
                decided_at_raw: Some(&d.decided_at_raw),
                explicit_linux_host: None,
                rehearse,
                rehearsal_repo: rehearsal_repo.as_deref(),
                supersede_pending: false,
            },
            false
        )
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use awman_test_support::TestSandbox;

    #[test]
    fn concurrent_decision_writers_cannot_replace_the_first_identity() {
        let s = TestSandbox::named("release::timing::decision::concurrent");
        let start = std::sync::Barrier::new(8);
        let now = Utc::now();
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let root = s.root();
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        let at = now + awman_time::Duration::seconds(i);
                        record(
                            root,
                            "v1.2.3",
                            "production",
                            Some(&at.to_rfc3339()),
                            None,
                            at,
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        let passed: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
        assert_eq!(passed.len(), 1);
        assert_eq!(
            load(s.root(), "v1.2.3", "production").unwrap().as_ref(),
            passed.first().copied()
        );
        s.finish();
    }

    #[test]
    fn rehearsal_and_production_decisions_are_separate_and_journal_spelling_survives_loss() {
        let s = TestSandbox::named("release::timing::decision::modes");
        let now = Utc::now();
        let raw = "2026-12-10T10:00:00.000+00:00";
        let rehearsal = record(s.root(), "v1.2.3", "rehearsal", Some(raw), None, now).unwrap();
        let production = resolve(
            s.root(),
            "v1.2.3",
            "production",
            Some("2026-12-10T10:00:00Z"),
            Some(raw),
            now,
        )
        .unwrap()
        .unwrap();
        assert_ne!(production.sample_id, rehearsal.sample_id);
        assert_eq!(production.decided_at_raw, raw);
        assert_eq!(
            load(s.root(), "v1.2.3", "rehearsal").unwrap().unwrap(),
            rehearsal
        );
        // Legacy files remain readable only in their original mode.
        std::fs::rename(
            path(s.root(), "v1.2.3", "rehearsal"),
            s.root().join("decisions/v1.2.3.json"),
        )
        .unwrap();
        assert_eq!(
            load(s.root(), "v1.2.3", "rehearsal").unwrap().unwrap(),
            rehearsal
        );
        assert!(load(s.root(), "v1.2.3", "disposable").unwrap().is_none());
        s.finish();
    }

    #[test]
    fn records_raw_identity_idempotently_and_refuses_a_different_instant() {
        let s = TestSandbox::named("release::timing::decision::identity");
        let root = s.root();
        let now = DateTime::parse_from_rfc3339("2026-12-10T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let first = record(
            root,
            "v1.2.3",
            "production",
            Some("2026-12-10T10:00:00+00:00"),
            Some("abc"),
            now,
        )
        .unwrap();
        let again = record(
            root,
            "v1.2.3",
            "production",
            Some("2026-12-10T10:00:00Z"),
            None,
            now,
        )
        .unwrap();
        assert_eq!(first.decided_at_raw, again.decided_at_raw);
        assert!(record(
            root,
            "v1.2.3",
            "production",
            Some("2026-12-10T10:00:01Z"),
            None,
            now
        )
        .is_err());
        assert!(root
            .join(INVOCATIONS_DIR)
            .join(format!("prep-{}", first.sample_id))
            .join(LEDGER_FILE)
            .exists());
    }

    #[test]
    fn missing_decision_stays_missing_and_flag_creates_first_invocation_identity() {
        let s = TestSandbox::named("release::timing::decision::resolve");
        let root = s.root();
        let now = Utc::now();
        assert!(resolve(root, "v1.2.3", "production", None, None, now)
            .unwrap()
            .is_none());
        let resolved = resolve(
            root,
            "v1.2.3",
            "production",
            Some("2026-12-10T10:00:00Z"),
            None,
            now,
        )
        .unwrap()
        .unwrap();
        assert_eq!(resolved.source, "first-invocation");
        assert!(!root
            .join(INVOCATIONS_DIR)
            .join(format!("prep-{}", resolved.sample_id))
            .exists());
    }

    #[test]
    fn helper_preparation_interval_closes_in_the_same_lineage() {
        let s = TestSandbox::named("release::timing::decision::preparation");
        let root = s.root();
        let decided = DateTime::parse_from_rfc3339("2026-12-10T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let d = record(root, "v1.2.3", "production", None, Some("abc"), decided).unwrap();
        let finish = decided + awman_time::Duration::minutes(7);
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let close = || {
                start.wait();
                close_preparation(root, &d, finish)
            };
            let one = scope.spawn(close);
            let two = scope.spawn(close);
            let results = [one.join().unwrap(), two.join().unwrap()];
            assert!(results.iter().any(Result::is_ok));
            for e in results.into_iter().filter_map(Result::err) {
                assert_eq!(e.code, "attempt-locked");
            }
        });
        close_preparation(root, &d, finish + awman_time::Duration::seconds(30)).unwrap();
        let ledger = super::super::load_ledgers(&[root.to_path_buf()]).unwrap();
        let endpoints: Vec<_> = ledger
            .events
            .iter()
            .filter(|e| e.name() == "preparation")
            .map(|e| e.input.edge)
            .collect();
        assert_eq!(endpoints, vec![Edge::Begin, Edge::End]);
        assert_eq!(
            ledger
                .events
                .iter()
                .filter(|e| e.sample_id == d.sample_id && e.name() == "decision")
                .count(),
            1
        );
    }
}
