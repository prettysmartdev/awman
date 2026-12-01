use awman::data::project::{
    admission::{store::*, *},
    ProjectId, SetupSource,
};
/// A realistic issue time: the journal prunes records by the wall clock, so
/// test records are issued "now" and checked at offsets from it.
fn base() -> u64 {
    static BASE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BASE.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    })
}
fn record(store: &AdmissionStore, token: &AdmissionToken) -> AdmissionRecord {
    AdmissionRecord {
        version: AdmissionSnapshotVersion::CURRENT,
        token_hash: token.hash(),
        binding: AdmissionBinding {
            target: store.target().unwrap(),
            caller: "owner".into(),
            project_id: ProjectId::new(),
            run_id: uuid::Uuid::new_v4(),
            job_id: None,
        },
        identities: AdmissionIdentities {
            revision: "r".into(),
            metadata_digest: "m".into(),
            bindings_digest: "b".into(),
            setup_source: SetupSource::Project,
            setup_identity: "i".into(),
        },
        issued_at: base(),
        queue_deadline: Some(base() + 100),
        state: AdmissionState::Issued,
    }
}
fn reason(error: AdmissionStoreError) -> AdmissionRefusal {
    match error {
        AdmissionStoreError::Refused(r) => r,
        other => panic!("{other}"),
    }
}
#[test]
fn consume_survives_restart_and_never_replays_uncertain_work() {
    let s = crate::support::sandbox(
        "data::project::admission_store::consume_survives_restart_and_never_replays_uncertain_work",
    );
    let env = crate::support::env_snapshot(&s);
    let store = AdmissionStore::from_env(&env).unwrap();
    assert!(store.for_job("ordinary").unwrap().is_none());
    assert!(!s.awman_home().join("project-admissions").exists());
    let token = AdmissionToken::from_entropy([7; 32]);
    let r = record(&store, &token);
    store.issue(r.clone()).unwrap();
    let mut binding = r.binding.clone();
    binding.job_id = Some("one".into());
    store
        .enqueue(&token, &binding, "intent".into(), base() + 1)
        .unwrap();
    let reopened = AdmissionStore::from_env(&env).unwrap();
    assert_eq!(
        reason(
            reopened
                .enqueue(&token, &binding, "intent".into(), base() + 2)
                .unwrap_err()
        ),
        AdmissionRefusal::Replayed
    );
    assert_eq!(
        reason(
            reopened
                .start(&binding, "changed intent", base() + 3)
                .unwrap_err()
        ),
        AdmissionRefusal::JobMismatch
    );
    reopened.start(&binding, "intent", base() + 3).unwrap();
    assert_eq!(
        reason(reopened.start(&binding, "intent", base() + 4).unwrap_err()),
        AdmissionRefusal::Replayed
    );
    reopened.check_started(&binding).unwrap();
    reopened.finish(&binding).unwrap();
    assert_eq!(
        reason(reopened.check_started(&binding).unwrap_err()),
        AdmissionRefusal::Replayed
    );
    let contents =
        std::fs::read_to_string(s.awman_home().join("project-admissions/journal.json")).unwrap();
    assert!(!contents.contains(&token.expose()));
    assert!(contents.contains(token.hash().as_str()));

    // A queue refusal can complete before the first runtime start. Cleanup
    // retires that run too; requeueing its original row must not revive it.
    let token = AdmissionToken::from_entropy([11; 32]);
    let r = record(&reopened, &token);
    reopened.issue(r.clone()).unwrap();
    let mut binding = r.binding;
    binding.job_id = Some("refused-before-start".into());
    reopened
        .enqueue(&token, &binding, "intent".into(), base() + 1)
        .unwrap();
    reopened.finish(&binding).unwrap();
    assert_eq!(
        reason(reopened.start(&binding, "intent", base() + 2).unwrap_err()),
        AdmissionRefusal::Replayed
    );
}
#[test]
fn forged_expired_revoked_wrong_target_and_wrong_caller_fail_closed() {
    let s = crate::support::sandbox("data::project::admission_store::forged_expired_revoked_wrong_target_and_wrong_caller_fail_closed");
    let store = AdmissionStore::from_env(&crate::support::env_snapshot(&s)).unwrap();
    let token = AdmissionToken::from_entropy([8; 32]);
    let r = record(&store, &token);
    store.issue(r.clone()).unwrap();
    let check = |t: &AdmissionToken, target: &str, caller: &str, now| {
        store.presented(t, target, caller, r.binding.project_id, now)
    };
    assert_eq!(
        reason(
            check(
                &AdmissionToken::from_entropy([9; 32]),
                &r.binding.target,
                "owner",
                base() + 1
            )
            .unwrap_err()
        ),
        AdmissionRefusal::Unknown
    );
    assert_eq!(
        reason(check(&token, "other", "owner", base() + 1).unwrap_err()),
        AdmissionRefusal::TargetMismatch
    );
    assert_eq!(
        reason(check(&token, &r.binding.target, "key", base() + 1).unwrap_err()),
        AdmissionRefusal::CallerMismatch
    );
    assert_eq!(
        reason(check(&token, &r.binding.target, "owner", base() + 100).unwrap_err()),
        AdmissionRefusal::Expired
    );
    assert_eq!(
        store.revoke(r.binding.run_id, "owner").unwrap(),
        AdmissionState::Issued
    );
    assert_eq!(
        reason(check(&token, &r.binding.target, "owner", base() + 1).unwrap_err()),
        AdmissionRefusal::Revoked
    );
    let mut invalid = record(&store, &AdmissionToken::from_entropy([10; 32]));
    invalid.version = AdmissionSnapshotVersion(0);
    assert_eq!(
        reason(store.issue(invalid).unwrap_err()),
        AdmissionRefusal::UnsupportedVersion
    );
}

/// Review finding L2: revocation applies only to a usable admission, records
/// who revoked it, and never rewrites finished history.
#[test]
fn revocation_never_rewrites_a_finished_admission() {
    let s = crate::support::sandbox(
        "data::project::admission_store::revocation_never_rewrites_a_finished_admission",
    );
    let env = crate::support::env_snapshot(&s);
    let store = AdmissionStore::from_env(&env).unwrap();
    let token = AdmissionToken::from_entropy([12; 32]);
    let r = record(&store, &token);
    store.issue(r.clone()).unwrap();
    let mut binding = r.binding.clone();
    binding.job_id = Some("job".into());
    store
        .enqueue(&token, &binding, "intent".into(), base() + 1)
        .unwrap();
    store.start(&binding, "intent", base() + 2).unwrap();
    store.finish(&binding).unwrap();
    assert_eq!(
        reason(store.revoke(r.binding.run_id, "owner").unwrap_err()),
        AdmissionRefusal::Replayed
    );
    assert_eq!(
        store
            .for_run(r.binding.run_id)
            .unwrap()
            .unwrap()
            .record
            .state,
        AdmissionState::Terminal
    );
    // A started run is revoked for its next checkpoint, naming the revoker.
    let token = AdmissionToken::from_entropy([13; 32]);
    let r = record(&store, &token);
    store.issue(r.clone()).unwrap();
    let mut binding = r.binding.clone();
    binding.job_id = Some("job-2".into());
    store
        .enqueue(&token, &binding, "intent".into(), base() + 1)
        .unwrap();
    store.start(&binding, "intent", base() + 2).unwrap();
    assert_eq!(
        store.revoke(r.binding.run_id, "owner").unwrap(),
        AdmissionState::Started
    );
    let AdmissionState::Revoked { reason: why } = store
        .for_run(r.binding.run_id)
        .unwrap()
        .unwrap()
        .record
        .state
    else {
        panic!("revoked");
    };
    assert!(why.contains("revoked by owner"), "{why}");
    assert!(store.check_started(&binding).is_err());
}

/// Review finding M6: lookups (every queued job's dequeue, including Default
/// jobs) never rewrite the journal, and an oversized journal is refused
/// rather than read without a bound.
#[test]
fn lookups_never_rewrite_the_journal_and_size_is_bounded() {
    let s = crate::support::sandbox(
        "data::project::admission_store::lookups_never_rewrite_the_journal_and_size_is_bounded",
    );
    let env = crate::support::env_snapshot(&s);
    let store = AdmissionStore::from_env(&env).unwrap();
    let token = AdmissionToken::from_entropy([14; 32]);
    let r = record(&store, &token);
    store.issue(r.clone()).unwrap();
    let journal = s.awman_home().join("project-admissions/journal.json");
    let modified = std::fs::metadata(&journal).unwrap().modified().unwrap();
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&journal).unwrap().ino()
    };
    for _ in 0..3 {
        assert!(store.for_job("ordinary-default-job").unwrap().is_none());
        assert!(store.for_run(r.binding.run_id).unwrap().is_some());
        store.target().unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(&journal).unwrap().ino(), inode);
    }
    assert_eq!(
        std::fs::metadata(&journal).unwrap().modified().unwrap(),
        modified
    );
    // A journal over the limit is refused, never truncated or reset.
    let next = record(&store, &AdmissionToken::from_entropy([15; 32]));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&journal)
        .unwrap();
    file.set_len(MAX_JOURNAL_BYTES + 1).unwrap();
    assert!(store.for_job("ordinary-default-job").is_err());
    assert!(store.issue(next).is_err());
    assert!(store.target().is_err());
}
