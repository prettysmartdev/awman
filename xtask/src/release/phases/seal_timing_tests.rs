//! Seal, confirmation and verification timing through the production driver
//! against the fault world. All times are the world's virtual clock: they
//! check attribution, never latency.

use crate::release::error::Step;
use crate::release::forge_dir::{self, Dir, Fault};
use crate::release::journal::StateRoot;
use crate::release::run::{self, Options};
use crate::release::timing::{
    load_ledgers, sample_report, validate, Edge, Outcome, SampleOutcome, ValidatedSample,
    ValidationOptions,
};
use crate::release::world::World;
use awman_test_support::TestSandbox;
use awman_time::{DateTime, Utc};
use serde_json::Value;
use std::sync::{atomic::AtomicBool, Arc};

pub(super) const VERSION: &str = "v0.15.0";

pub(super) struct Release {
    pub(super) sandbox: TestSandbox,
    pub(super) world: World,
    pub(super) dir: Dir,
    pub(super) decided: DateTime<Utc>,
}

/// One timed interval as the validator paired it, with its end reason.
#[derive(Debug, Clone)]
pub(super) struct Substep {
    span: String,
    parent: Option<String>,
    invocation: String,
    file: Option<String>,
    outcome: Option<Outcome>,
    reason: Option<String>,
    data: serde_json::Map<String, Value>,
}

impl Substep {
    pub(super) fn datum(&self, key: &str) -> Option<&str> {
        self.data.get(key).and_then(Value::as_str)
    }
}

impl Release {
    pub(super) fn new(id: &str) -> Release {
        let sandbox = TestSandbox::named(id);
        let path = sandbox.root().join("world");
        let plan = serde_json::from_str(include_str!(
            "../../../tests/release_contract/fixtures/release-plan.json"
        ))
        .unwrap();
        let seeded = forge_dir::seed(&path, VERSION, plan);
        let world = forge_dir::world(&path, Arc::new(AtomicBool::new(false)));
        let decided = seeded.clock - awman_time::Duration::seconds(600);
        crate::release::timing::decision::record_in_world(
            &world,
            &path.join("state"),
            VERSION,
            "production",
            &decided.to_rfc3339(),
            decided,
        )
        .unwrap();
        Release {
            world,
            dir: Dir { path },
            decided: seeded.clock - awman_time::Duration::seconds(600),
            sandbox,
        }
    }

    pub(super) fn fault(&self, op: &str, nth: u32, effect: &str) {
        self.dir.with(|s| {
            s.faults.push(Fault {
                op: op.into(),
                nth,
                effect: effect.into(),
            })
        });
    }

    pub(super) fn run(&self) -> Step {
        self.run_with(|_| {})
    }

    pub(super) fn run_with(&self, change: impl FnOnce(&mut Options)) -> Step {
        let root = StateRoot::new(self.dir.path.join("state")).unwrap();
        let mut options = Options {
            linux_host: Some("build@kvm1".into()),
            decided_at: Some(self.decided),
            ..Default::default()
        };
        change(&mut options);
        run::run(&self.world, &root, &options)
    }

    /// A later invocation: virtual time has passed since the last one.
    pub(super) fn resume(&self) -> Step {
        self.dir
            .with(|s| s.clock += awman_time::Duration::seconds(60));
        self.run()
    }

    /// Run to the first verification, then script faults for it: preflight
    /// uses the same anonymous download for pinned inputs.
    fn stop_before_verify(&self) {
        self.fault("checkpoint:verify", 1, "error");
        assert_eq!(self.run().unwrap_err().code, "network");
    }

    pub(super) fn state(&self, file: &str) -> std::path::PathBuf {
        self.dir.path.join("state").join(VERSION).join(file)
    }

    pub(super) fn sample(&self) -> ValidatedSample {
        assert!(self.dir.path.starts_with(self.sandbox.root()));
        let ledger = load_ledgers(&[self.state("timings.jsonl")]).unwrap();
        let mut samples = validate(&ledger, &ValidationOptions::default()).samples;
        assert_eq!(samples.len(), 1);
        samples.remove(0)
    }
}

/// Intervals of `event` in the order their invocations ran.
pub(super) fn substeps(sample: &ValidatedSample, event: &str) -> Vec<Substep> {
    let mut begins: Vec<_> = sample
        .events
        .iter()
        .filter(|e| e.name() == event && e.input.edge == Edge::Begin)
        .collect();
    begins.sort_by_key(|e| (e.observed_at, e.sequence));
    begins
        .into_iter()
        .map(|begin| {
            let span = begin.input.span_id.clone().unwrap();
            let interval = sample.intervals.iter().find(|i| i.span_id == span).unwrap();
            let end = sample
                .events
                .iter()
                .find(|e| e.input.edge == Edge::End && e.input.span_id.as_ref() == Some(&span));
            Substep {
                parent: interval.parent.clone(),
                invocation: interval.invocation_id.clone(),
                file: interval.binding.asset.clone(),
                outcome: interval.outcome,
                reason: end.and_then(|e| e.input.reason_code.clone()),
                data: interval.data.clone(),
                span,
            }
        })
        .collect()
}

pub(super) fn of_file<'a>(all: &'a [Substep], file: &str) -> Vec<&'a Substep> {
    all.iter()
        .filter(|s| s.file.as_deref() == Some(file))
        .collect()
}

fn finishes(sample: &ValidatedSample) -> usize {
    sample
        .events
        .iter()
        .filter(|e| e.name() == "receipt.created")
        .count()
}

/// Publication-side events the validator still lacks.
fn missing_publication_events(sample: &ValidatedSample) -> Vec<&str> {
    sample
        .reasons
        .iter()
        .filter(|d| d.code == "required-event-missing")
        .map(|d| d.message.as_str())
        .filter(|m| {
            ["seal.", "confirm", "publish", "verify", "receipt"]
                .iter()
                .any(|name| m.contains(name))
        })
        .collect()
}

#[test]
fn a_lost_upload_response_and_resumed_seal_keep_attributed_substeps() {
    let r = Release::new("release::seal::timing::lost_upload");
    r.fault("upload_asset", 2, "error-after-commit");
    assert_eq!(r.run().unwrap_err().code, "network");

    let stopped = r.sample();
    assert_eq!(finishes(&stopped), 0);
    let first_uploads = substeps(&stopped, "seal.upload");
    assert_eq!(first_uploads.len(), 2);
    assert_eq!(first_uploads[0].outcome, Some(Outcome::Succeeded));
    // The service stored it, but the driver never learned that.
    assert_eq!(first_uploads[1].outcome, Some(Outcome::Unknown));
    assert_eq!(first_uploads[1].reason.as_deref(), Some("network"));
    assert!(first_uploads[1].data["bytes"].as_u64().unwrap() > 0);
    let kept = first_uploads[0].file.clone().unwrap();
    let lost = first_uploads[1].file.clone().unwrap();

    // GitHub may report no digest: that readback must download the bytes.
    r.dir.with(|s| {
        for a in s.releases.iter_mut().flat_map(|r| r.assets.iter_mut()) {
            if a.name == kept {
                a.digest = None;
            }
        }
    });
    r.resume().unwrap();

    let sample = r.sample();
    let uploads = substeps(&sample, "seal.upload");
    assert_eq!(uploads.len(), 6, "one actual upload per sealed file");
    assert_eq!(of_file(&uploads, &lost).len(), 1, "never uploaded twice");
    // The first invocation's records are preserved unchanged.
    for before in &first_uploads {
        assert!(uploads
            .iter()
            .any(|u| u.span == before.span && u.outcome == before.outcome));
    }

    let reconciled = substeps(&sample, "seal.reconcile-file");
    let lost_passes = of_file(&reconciled, &lost);
    assert_eq!(lost_passes.len(), 2);
    assert_eq!(lost_passes[0].outcome, Some(Outcome::Blocked));
    assert_eq!(lost_passes[0].datum("disposition"), None);
    assert_eq!(
        lost_passes[0].span,
        *first_uploads[1].parent.as_ref().unwrap()
    );
    assert_eq!(lost_passes[1].outcome, Some(Outcome::Succeeded));
    assert_eq!(
        lost_passes[1].datum("disposition"),
        Some("recovered-after-lost-response")
    );
    assert_ne!(lost_passes[0].invocation, lost_passes[1].invocation);
    let kept_passes = of_file(&reconciled, &kept);
    assert_eq!(kept_passes[0].datum("disposition"), Some("uploaded"));
    assert_eq!(kept_passes[1].datum("disposition"), Some("retained"));

    let readbacks = substeps(&sample, "seal.readback");
    let downloaded = of_file(&readbacks, &kept);
    assert_eq!(downloaded.len(), 2, "reconciliation and pre-freeze");
    for readback in &downloaded {
        assert_eq!(readback.datum("readback_method"), Some("download-and-hash"));
        assert!(readback.data["bytes"].as_u64().unwrap() > 0);
    }
    for readback in of_file(&readbacks, &lost) {
        assert_eq!(readback.datum("readback_method"), Some("api-digest"));
        assert!(!readback.data.contains_key("bytes"), "nothing transferred");
    }
    let hashes = substeps(&sample, "seal.hash");
    assert_eq!(
        hashes
            .iter()
            .filter(|h| h.datum("reason") == Some("local-file"))
            .count(),
        12,
        "six files, hashed again on resume"
    );
    assert!(hashes
        .iter()
        .filter(|h| h.datum("reason") == Some("readback"))
        .all(|h| downloaded
            .iter()
            .any(|d| Some(&d.span) == h.parent.as_ref())));

    // Every direct substep hangs under its own invocation's phase span;
    // uploads hang under the reconciliation that made them.
    let phases = substeps(&sample, "phase");
    for event in [
        "seal.policy",
        "seal.reauthenticate",
        "seal.generate",
        "seal.reconcile-file",
        "seal.freeze",
        "confirm.prompt",
        "publish.land",
        "publish.tag",
        "publish.promote",
        "verify.identity",
        "verify.public-download",
        "verify.hash",
        "verify.checksums",
        "verify.attestation",
        "verify.receipt-write",
    ] {
        let all = substeps(&sample, event);
        assert!(!all.is_empty(), "{event}");
        for step in all {
            assert!(
                phases
                    .iter()
                    .any(|p| Some(&p.span) == step.parent.as_ref()
                        && p.invocation == step.invocation),
                "{event} has no phase parent"
            );
        }
    }
    for upload in &uploads {
        assert!(reconciled
            .iter()
            .any(|p| Some(&p.span) == upload.parent.as_ref()
                && p.file == upload.file
                && p.invocation == upload.invocation));
    }
    let calls: Vec<String> = substeps(&sample, "seal.draft-api")
        .iter()
        .filter_map(|c| c.datum("method").map(str::to_string))
        .collect();
    assert_eq!(
        calls,
        [
            "list-releases",
            "create-draft",
            "list-releases",
            "relist-before-freeze"
        ]
    );

    assert_eq!(substeps(&sample, "confirm.prompt").len(), 1);
    assert_eq!(finishes(&sample), 1);
    assert_eq!(sample.outcome, SampleOutcome::Verified);
    // The clock still starts at the original decision, across the resume.
    assert_eq!(sample.decision, Some(r.decided));
    let report = sample_report(&sample);
    let elapsed = (sample.finish.as_ref().unwrap().0 - r.decided).num_milliseconds();
    assert_eq!(
        report.durations["decision_to_verified_ms"].ms,
        Some(elapsed as u64)
    );
    assert!(report.durations["confirmation_wait_ms"].ms.is_some());
    assert_eq!(
        missing_publication_events(&sample),
        Vec::<&str>::new(),
        "{:?}",
        sample.reasons
    );
}

#[test]
fn a_failed_verification_yields_no_finish_time() {
    let r = Release::new("release::publish::timing::verify_mismatch");
    r.stop_before_verify();
    r.fault("download_public", 4, "mismatch");
    assert_eq!(r.resume().unwrap_err().code, "verify-mismatch");

    let sample = r.sample();
    assert_eq!(finishes(&sample), 0);
    assert!(sample.finish.is_none());
    assert_eq!(sample.outcome, SampleOutcome::Failed);
    assert_eq!(
        sample_report(&sample).durations["decision_to_verified_ms"].ms,
        None
    );
    let hashes = substeps(&sample, "verify.hash");
    assert_eq!(hashes.len(), 4);
    assert_eq!(hashes[3].outcome, Some(Outcome::Failed));
    assert_eq!(hashes[3].reason.as_deref(), Some("verify-mismatch"));
    assert!(substeps(&sample, "verify.receipt-write").is_empty());
}

#[test]
fn unavailable_verification_leaves_the_sample_unfinished() {
    let r = Release::new("release::publish::timing::verify_resume");
    r.stop_before_verify();
    for nth in 1..=3 {
        r.fault("download_public", nth, "error");
    }
    assert_eq!(r.resume().unwrap_err().code, "verify-unavailable");

    let blocked = r.sample();
    assert_eq!(finishes(&blocked), 0);
    let attempts = substeps(&blocked, "verify.public-download");
    assert_eq!(attempts.len(), 3);
    for (index, attempt) in attempts.iter().enumerate() {
        assert_eq!(attempt.outcome, Some(Outcome::Blocked));
        assert_eq!(attempt.data["retry_index"], index);
        assert!(!attempt.data.contains_key("bytes"));
    }
    assert_eq!(
        substeps(&blocked, "retry.wait")
            .iter()
            .filter(|w| { w.datum("reason") == Some("verify-unavailable") })
            .count(),
        3
    );
}

#[test]
fn successful_verification_finishes_the_sample() {
    let r = Release::new("release::publish::timing::verify_success");
    r.stop_before_verify();
    r.resume().unwrap();
    let verified = r.sample();
    assert_eq!(finishes(&verified), 1);
    assert_eq!(verified.decision, Some(r.decided));
    let finish = verified.finish.clone().unwrap();
    let receipt = verified
        .events
        .iter()
        .find(|e| e.event_id == finish.1)
        .unwrap();
    let binding = &receipt.input.binding;
    assert!(binding.receipt_sha256.is_some() && binding.seal_sha256.is_some());
    assert_eq!(receipt.input.data["inventory"].as_array().unwrap().len(), 6);
}

#[test]
fn re_verification_keeps_the_first_finish() {
    let r = Release::new("release::publish::timing::re_verify");
    r.stop_before_verify();
    r.resume().unwrap();
    let verified = r.sample();
    let finish = verified.finish.clone().unwrap();
    // A lost receipt is verified again; that never moves the finish.
    std::fs::remove_file(r.state("evidence/receipt.json")).unwrap();
    r.resume().unwrap();
    assert!(r.state("evidence/receipt.json").is_file());
    let again = r.sample();
    assert_eq!(finishes(&again), 1);
    assert_eq!(again.finish, Some(finish));
    assert!(substeps(&again, "verify.receipt-write")
        .iter()
        .any(|w| w.datum("reason") == Some("re-verification")));
}

#[test]
fn a_declined_prompt_records_its_wait_and_a_resume_asks_again() {
    let r = Release::new("release::seal::timing::declined");
    r.dir.with(|s| s.script.confirm = false);
    assert_eq!(r.run().unwrap_err().code, "not-confirmed");
    r.dir.with(|s| s.script.confirm = true);
    r.resume().unwrap();

    let sample = r.sample();
    let prompts = substeps(&sample, "confirm.prompt");
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0].datum("answer"), Some("declined"));
    assert_eq!(prompts[0].outcome, Some(Outcome::Blocked));
    assert_eq!(prompts[1].datum("answer"), Some("confirmed"));
    assert_eq!(prompts[1].outcome, Some(Outcome::Succeeded));
    assert_eq!(finishes(&sample), 1);
}

#[test]
fn lost_publication_responses_are_attributed_and_never_repeated() {
    let r = Release::new("release::publish::timing::lost_publication");
    r.fault("create_tag", 1, "error-after-commit");
    r.fault("publish", 1, "error-after-commit");
    r.run().unwrap();

    let sample = r.sample();
    for event in ["publish.tag", "publish.promote"] {
        let steps = substeps(&sample, event);
        assert_eq!(steps.len(), 1, "{event}");
        assert_eq!(steps[0].outcome, Some(Outcome::Succeeded), "{event}");
        assert_eq!(
            steps[0].datum("disposition"),
            Some("recovered-after-lost-response"),
            "{event}"
        );
    }
    assert_eq!(finishes(&sample), 1);
}

#[test]
fn a_recovered_upload_is_only_retained_on_later_resumes() {
    let r = Release::new("release::seal::timing::lost_twice");
    r.fault("upload_asset", 1, "error-after-commit");
    r.fault("upload_asset", 2, "error-after-commit");
    assert_eq!(r.run().unwrap_err().code, "network");
    assert_eq!(r.resume().unwrap_err().code, "network");
    r.resume().unwrap();

    let sample = r.sample();
    let uploads = substeps(&sample, "seal.upload");
    let first = uploads[0].file.clone().unwrap();
    let dispositions: Vec<_> = of_file(&substeps(&sample, "seal.reconcile-file"), &first)
        .iter()
        .map(|s| s.datum("disposition").map(str::to_string))
        .collect();
    assert_eq!(
        dispositions,
        [
            None,
            Some("recovered-after-lost-response".to_string()),
            Some("retained".to_string())
        ]
    );
}

#[test]
fn a_resume_after_confirmation_references_the_original_prompt() {
    let r = Release::new("release::seal::timing::confirmed_resume");
    r.fault("checkpoint:land", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    r.resume().unwrap();

    let sample = r.sample();
    assert_eq!(substeps(&sample, "confirm.prompt").len(), 1, "asked once");
    let original = sample
        .events
        .iter()
        .find(|e| e.name() == "confirm.prompt" && e.input.edge == Edge::End)
        .unwrap();
    let reuse = sample
        .events
        .iter()
        .find(|e| e.name() == "confirm.prompt" && e.input.edge == Edge::Reuse)
        .unwrap();
    assert_eq!(
        reuse.data_str("reused_from_event_id"),
        Some(original.event_id.as_str())
    );
    assert_ne!(reuse.invocation_id, original.invocation_id);
}
