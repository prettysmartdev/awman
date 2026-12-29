//! What becomes of a settings profile whose awman process was lost: its
//! history is published through a proven redaction set, waits for the
//! command's secrets, or is refused with `credentials_changed`.
#![cfg(unix)] // settings profiles are unix-only
use super::{layout, request, run, session, start, transcript, Runtime};
use crate::support::no_secrets;
use awman::{
    command::{
        commands::launch_policy::{
            profile_recovery::{
                ProfileRecovery, ProfileRecoveryOutcome as Outcome, RunCredentials,
            },
            profile_upkeep::ProfileUpkeep,
            settings_profile::{ProfileRequest, ProfileSession},
        },
        error::CommandError,
    },
    data::{
        fs::{agent_profiles::*, DataPaths},
        ids::ExecutionId,
        session::{AgentHandle, AgentName, Session},
        settings_profile::{NativeSessionId, ProfileState},
    },
    engine::{
        agent::{first_party::first_party, first_party::FIRST_PARTY_AGENTS, AgentRunOptions},
        auth::{credential::SecretString, redaction::RedactionSet},
    },
};
use awman_test_support::{wait_for_async, TestSandbox};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

const EARLIER: &str = "11111111-1111-4111-8111-111111111111";
const LOST: &str = "22222222-2222-4222-8222-222222222222";
const OTHER: &str = "33333333-3333-4333-8333-333333333333";
/// Characters that every encoding changes.
const HOST: &str = "host/s3cret+\"one\" ü=";
const ADDED: &str = "rotated/s3cret+\"two\"=";
const SENT: &str = "sent/s3cret+\"three\"=";

/// The credentials that this machine and the current command can offer.
#[derive(Default)]
struct Offered {
    host: Mutex<Vec<&'static str>>,
    sent: Mutex<Vec<&'static str>>,
    /// The Git credential that every command of the session has.
    session: Mutex<Vec<&'static str>>,
    /// The next launch serves a command of the daemon's worker.
    worker: Mutex<bool>,
}
fn set_of(values: &[&str]) -> RedactionSet {
    let set = RedactionSet::new();
    for value in values {
        set.add(SecretString::new(*value));
    }
    set
}
impl RunCredentials for Offered {
    fn host(&self, _: &Session, _: &AgentName) -> RedactionSet {
        set_of(&self.host.lock().unwrap())
    }
    fn caller(&self, _: &Session) -> RedactionSet {
        let set = set_of(&self.sent.lock().unwrap());
        set.absorb(&set_of(&self.session.lock().unwrap()));
        set
    }
    fn command_brought_secrets(&self) -> bool {
        !self.sent.lock().unwrap().is_empty()
    }
    fn for_worker_command(&self) -> bool {
        *self.worker.lock().unwrap()
    }
}

struct World {
    s: TestSandbox,
    session: Session,
    runtime: Arc<Runtime>,
    offered: Arc<Offered>,
    clock: Arc<Mutex<awman_time::DateTime<awman_time::Utc>>>,
}
impl World {
    /// A profile `review` with one complete, earlier conversation.
    async fn new() -> Self {
        Self::within(TestSandbox::new()).await
    }
    async fn within(s: TestSandbox) -> Self {
        let session = session(&s);
        let runtime = Runtime::new();
        let p = start(&session, "review", runtime.clone()).await;
        transcript(&p, EARLIER);
        p.leave(runtime.clone(), TurnStateAtExit::Complete)
            .await
            .unwrap();
        Self {
            s,
            session,
            runtime,
            offered: Default::default(),
            clock: Arc::new(Mutex::new(awman_time::Utc::now())),
        }
    }
    fn offer(&self, host: &[&'static str], sent: &[&'static str]) {
        *self.offered.host.lock().unwrap() = host.to_vec();
        *self.offered.sent.lock().unwrap() = sent.to_vec();
    }
    fn recovery(&self) -> ProfileRecovery {
        let clock = self.clock.clone();
        ProfileRecovery::with(self.runtime.clone(), self.offered.clone())
            .with_clock(move || *clock.lock().unwrap())
    }
    /// A run of the daemon's worker, or in the foreground.
    async fn launch(&self, worker: bool) -> ProfileSession {
        *self.offered.worker.lock().unwrap() = worker;
        let p = self.enter(&request("review", None), &run()).await.unwrap();
        *self.offered.worker.lock().unwrap() = false;
        p
    }
    /// A run of the daemon that was given `values`, of which `sent` came with
    /// the command, wrote them all into its conversation, and was then lost.
    async fn crash(&self, values: &[&str], sent: &[&str], seen: bool) -> ExecutionId {
        let p = self.launch(true).await;
        self.lose(p, values, sent, seen)
    }
    fn lose(
        &self,
        mut p: ProfileSession,
        values: &[&str],
        sent: &[&str],
        seen: bool,
    ) -> ExecutionId {
        self.write_history(&p, values);
        p.bind_run_redaction(set_of(values), &set_of(sent)).unwrap();
        p.launch_attempted().unwrap();
        if seen {
            p.observe_native_session(NativeSessionId::parse(LOST).unwrap())
                .unwrap();
        }
        p.execution_id().clone()
    }
    fn write_history(&self, p: &ProfileSession, values: &[&str]) {
        transcript(p, LOST);
        let file = p
            .run_state()
            .run_dir
            .join(format!(".claude/projects/workspace-tokenizer/{LOST}.jsonl"));
        let mut text = std::fs::read_to_string(&file).unwrap();
        for value in values {
            let line = serde_json::json!({"sessionId": LOST, "type": "user", "text": value});
            text.push_str(&format!("{line}\n"));
        }
        std::fs::write(file, text).unwrap();
    }
    fn upkeep(&self) -> Arc<ProfileUpkeep> {
        Arc::new(ProfileUpkeep::with(self.recovery(), self.session.env()).unwrap())
    }
    /// What every command of the repository does before and after its work.
    async fn reconcile(&self) {
        let recovery = self.recovery();
        recovery.reconcile_repository(&self.session).await.unwrap();
    }
    fn pass(&self, hours: i64) {
        *self.clock.lock().unwrap() = awman_time::Utc::now() + awman_time::Duration::hours(hours);
    }
    async fn recover(&self, id: &ExecutionId) -> Outcome {
        self.recovery()
            .recover_lost_run(&self.session, id)
            .await
            .unwrap()
    }
    async fn enter(
        &self,
        request: &ProfileRequest,
        run: &AgentRunOptions,
    ) -> Result<ProfileSession, CommandError> {
        let agent = AgentName::new("claude").unwrap();
        let definition = first_party("claude").unwrap();
        self.recovery()
            .enter(&self.session, &agent, request, run, &definition)
            .await
            .map(Option::unwrap)
    }
    /// Resume `id` and leave again, with a new line in its conversation.
    async fn resume(&self, id: &str) -> Result<(), CommandError> {
        let p = self.enter(&request("review", Some(id)), &run()).await?;
        p.leave(self.runtime.clone(), TurnStateAtExit::Complete)
            .await?;
        Ok(())
    }
    fn manifest(&self) -> ProfileManifest {
        self.lease().read_manifest().unwrap().unwrap()
    }
    fn lease(&self) -> ProfileLease {
        layout(&self.session, "review")
            .try_lock(Duration::ZERO)
            .unwrap()
            .unwrap()
    }
    fn data(&self) -> PathBuf {
        DataPaths::from_env(self.session.env())
            .unwrap()
            .root()
            .to_path_buf()
    }
    fn key_file(&self) -> PathBuf {
        awman::data::fs::redaction_key::RedactionKeyFile::new(
            DataPaths::from_env(self.session.env()).unwrap().daemon(),
        )
        .path()
    }
    /// The lost conversation as it is published now.
    fn published(&self) -> String {
        let lease = self.lease();
        let generation = lease.read_manifest().unwrap().unwrap().current_generation;
        let file = format!(".claude/projects/workspace-tokenizer/{LOST}.jsonl");
        std::fs::read_to_string(lease.generation_tree(generation).join(file)).unwrap()
    }
    fn assert_no_secret_on_disk(&self) {
        no_secrets::assert_absent(&self.s.awman_home(), &[HOST, ADDED, SENT]);
        no_secrets::assert_absent(&self.data(), &[HOST, ADDED, SENT]);
    }
    /// The run is refused for good, and only it.
    async fn assert_refused(&self) {
        let m = self.manifest();
        assert_eq!(m.state, ProfileState::Inactive);
        assert_eq!(m.history_unavailable, None);
        assert!(m.pending.is_empty());
        let publication = m.last_publication.unwrap();
        assert!(matches!(
            publication.status,
            PublicationStatus::RetainedPrevious
        ));
        assert_eq!(publication.reason.as_deref(), Some("credentials_changed"));
        self.assert_no_secret_on_disk();
        assert_credentials_changed(self.resume(LOST).await);
        self.resume(EARLIER).await.unwrap();
        // Also after a later publication and with the right values.
        self.offer(&[HOST, ADDED], &[SENT]);
        assert_credentials_changed(self.resume(LOST).await);
    }
}
fn assert_credentials_changed(result: Result<(), CommandError>) {
    let error = result.unwrap_err();
    assert_eq!(error.code(), "credentials_changed", "{error}");
    assert_eq!(error.http_status(), 409);
}
fn discarded() -> Outcome {
    Outcome::Discarded {
        reason: "credentials_changed".into(),
    }
}

#[tokio::test]
async fn a_lost_run_is_published_redacted_and_its_conversation_can_be_resumed() {
    let world = World::new().await;
    let id = world.crash(&[HOST, ADDED], &[], true).await;
    world.offer(&[ADDED, "unrelated", HOST], &[]);
    assert_eq!(
        world.recover(&id).await,
        Outcome::Published { generation: 3 }
    );
    assert_eq!(world.recover(&id).await, Outcome::NothingToDo);
    assert_eq!(world.published().matches("***").count(), 2);
    world.assert_no_secret_on_disk();
    let m = world.manifest();
    assert_eq!(m.state, ProfileState::Inactive);
    let record = m.native_sessions.iter().find(|r| r.id.as_str() == LOST);
    assert!(matches!(
        record.unwrap().turn_state,
        TurnStateAtExit::Interrupted
    ));
    // An interrupted turn is continued only with an explicit prompt.
    let silent = AgentRunOptions {
        initial_prompt: None,
        ..run()
    };
    let refused = world.enter(&request("review", Some(LOST)), &silent).await;
    assert!(refused.err().unwrap().to_string().contains("follow-up"));
    world.resume(LOST).await.unwrap();
    world.resume(EARLIER).await.unwrap();
}

#[tokio::test]
async fn a_run_lost_before_its_conversation_was_seen_keeps_the_earlier_ones() {
    let world = World::new().await;
    let id = world.crash(&[HOST], &[], false).await;
    // Any launch recovers first; nobody has to close the profile.
    world.resume(EARLIER).await.unwrap();
    assert_waits_privately(&world, &id);
    // The daemon that ran it knows that its credential changed.
    assert_eq!(world.recover(&id).await, discarded());
    assert!(world.manifest().refused.is_empty());
    world.assert_no_secret_on_disk();
    world.resume(EARLIER).await.unwrap();
}

#[tokio::test]
async fn a_changed_or_missing_credential_refuses_only_that_conversation() {
    for offered in [vec!["another value"], vec![], vec![HOST]] {
        let world = World::new().await;
        let id = world.crash(&[HOST, ADDED], &[], true).await;
        world.offer(&offered, &[]);
        assert_eq!(world.recover(&id).await, discarded(), "{offered:?}");
        world.assert_refused().await;
    }
}

#[tokio::test]
async fn a_missing_or_replaced_key_or_record_refuses() {
    for damage in [
        "no key",
        "other key",
        "short key",
        "no record",
        "bad record",
    ] {
        let world = World::new().await;
        let id = world.crash(&[HOST], &[], true).await;
        world.offer(&[HOST], &[]);
        let record = world.lease().redaction_record_path(&id);
        match damage {
            "no key" => std::fs::remove_file(world.key_file()),
            "other key" => std::fs::write(world.key_file(), [7; 32]),
            "short key" => std::fs::write(world.key_file(), [7; 3]),
            "no record" => std::fs::remove_file(record),
            _ => std::fs::write(record, "{}"),
        }
        .unwrap();
        assert_eq!(world.recover(&id).await, discarded(), "{damage}");
        if damage == "short key" {
            std::fs::remove_file(world.key_file()).unwrap();
        }
        world.assert_refused().await;
    }
}

#[tokio::test]
async fn a_value_added_during_the_run_is_part_of_the_proof() {
    for (offered, published) in [
        (vec![HOST, ADDED], true),
        (vec![HOST], false),
        // A value that replaced the first one during the run does not prove
        // the run on its own.
        (vec![ADDED], false),
    ] {
        let world = World::new().await;
        let mut p = world.launch(true).await;
        let set = set_of(&[HOST]);
        p.bind_run_redaction(set.clone(), &set_of(&[])).unwrap();
        p.launch_attempted().unwrap();
        set.try_add_many([SecretString::new(ADDED)]).unwrap();
        world.write_history(&p, &[HOST, ADDED]);
        p.observe_native_session(NativeSessionId::parse(LOST).unwrap())
            .unwrap();
        let id = p.execution_id().clone();
        drop(p);
        world.offer(&offered, &[]);
        let outcome = world.recover(&id).await;
        assert_eq!(outcome == Outcome::Published { generation: 3 }, published);
        world.assert_no_secret_on_disk();
    }
}

/// The interrupted run's private copy is the one place that may still hold
/// the values: owner-only and outside every generation.
fn assert_waits_privately(world: &World, id: &ExecutionId) {
    use std::os::unix::fs::PermissionsExt;
    let copy = world.lease().run_dir(id);
    let holding = no_secrets::files_with(&world.data(), &[HOST, SENT]);
    assert!(!holding.is_empty());
    assert!(holding.iter().all(|file| file.starts_with(&copy)));
    let mode = std::fs::metadata(&copy).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0);
}

#[tokio::test]
async fn a_lost_run_waits_for_the_secrets_that_its_command_brought() {
    let world = World::new().await;
    let id = world.crash(&[HOST, SENT], &[SENT], true).await;
    world.offer(&[HOST], &[]);
    let Outcome::AwaitingSecrets { until } = world.recover(&id).await else {
        panic!("only the caller has the missing value");
    };
    let wait = until - awman_time::Utc::now();
    assert!(wait > awman_time::Duration::hours(23) && wait <= awman_time::Duration::hours(24));
    assert!(matches!(
        world.recover(&id).await,
        Outcome::AwaitingSecrets { .. }
    ));
    assert_waits_privately(&world, &id);
    // Another conversation uses the profile meanwhile, more than once.
    for _ in 0..3 {
        world.resume(EARLIER).await.unwrap();
    }
    let p = world.enter(&request("review", None), &run()).await.unwrap();
    transcript(&p, OTHER);
    p.leave(world.runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    // Without any secret nothing is wrong yet.
    assert_credentials_changed(world.resume(LOST).await);
    assert_waits_privately(&world, &id);
    world.offer(&[HOST], &[SENT]);
    world.resume(LOST).await.unwrap();
    assert_eq!(world.published().matches("***").count(), 2);
    world.assert_no_secret_on_disk();
    assert!(world.manifest().pending.is_empty());
    assert_eq!(world.recover(&id).await, Outcome::NothingToDo);
    for id in [EARLIER, OTHER, LOST] {
        world.resume(id).await.unwrap();
    }
}

#[tokio::test]
async fn a_wrong_secret_a_day_or_a_close_ends_the_wait() {
    for end in ["wrong secret", "a day", "idle", "clock set back", "close"] {
        let world = World::new().await;
        let id = world.crash(&[HOST, SENT], &[SENT], true).await;
        world.offer(&[HOST], &[]);
        assert!(matches!(
            world.recover(&id).await,
            Outcome::AwaitingSecrets { .. }
        ));
        let almost = awman_time::Utc::now() + awman_time::Duration::minutes(23 * 60 + 58);
        *world.clock.lock().unwrap() = almost;
        world.reconcile().await;
        world.upkeep().end_waits().await;
        assert_waits_privately(&world, &id);
        match end {
            "wrong secret" => {
                world.offer(&[HOST], &["something else"]);
                assert_credentials_changed(world.resume(LOST).await);
            }
            "a day" | "clock set back" => {
                world.pass(if end == "a day" { 25 } else { -2 });
                world.reconcile().await;
            }
            // Nobody uses the repository again. The daemon needs nothing of
            // it: neither a session nor its folder.
            "idle" => {
                world.pass(25);
                let work = world.s.work().to_path_buf();
                let away = work.with_extension("away");
                std::fs::rename(&work, &away).unwrap();
                world.upkeep().end_waits().await;
                std::fs::rename(&away, &work).unwrap();
            }
            _ => {
                let lease = world.lease();
                let m = lease.read_manifest().unwrap().unwrap();
                let spec = first_party("claude").unwrap().profile_state;
                let agent = AgentName::new("claude").unwrap();
                let m = world
                    .recovery()
                    .close(&world.session, &agent, &lease, m, spec)
                    .await
                    .unwrap();
                assert!(m.pending.is_empty());
            }
        }
        assert!(!world.lease().run_dir(&id).exists(), "{end}");
        assert!(!world.lease().redaction_record_path(&id).exists());
        *world.clock.lock().unwrap() = awman_time::Utc::now();
        world.assert_no_secret_on_disk();
        assert_credentials_changed(world.resume(LOST).await);
        world.resume(EARLIER).await.unwrap();
    }
}

/// Only the daemon that ran it can say that a credential changed. Every other
/// process publishes what it can prove, and otherwise destroys nothing.
#[tokio::test]
async fn another_process_never_refuses_a_run_that_it_did_not_own() {
    for proven_by in ["daemon", "launch"] {
        let world = World::new().await;
        let id = world.crash(&[HOST], &[], true).await;
        world.offer(&["another environment"], &[]);
        world.reconcile().await;
        assert_waits_privately(&world, &id);
        world.resume(EARLIER).await.unwrap();
        world.upkeep().release_lost_runs().await;
        assert_waits_privately(&world, &id);
        assert!(world.manifest().refused.is_empty());
        world.offer(&[HOST], &[]);
        if proven_by == "daemon" {
            let outcome = world.recover(&id).await;
            assert!(matches!(outcome, Outcome::Published { .. }), "{outcome:?}");
        } else {
            world.resume(EARLIER).await.unwrap();
        }
        assert_eq!(world.published().matches("***").count(), 1);
        world.assert_no_secret_on_disk();
        world.resume(LOST).await.unwrap();
    }
    // The daemon knows no more about a foreground run than anyone else.
    let world = World::new().await;
    let id = world.lose(world.launch(false).await, &[HOST], &[], true);
    for _ in 0..2 {
        let outcome = world.recover(&id).await;
        assert!(matches!(outcome, Outcome::AwaitingSecrets { .. }));
    }
    assert_waits_privately(&world, &id);
    // Resuming it is the one way to ask for an answer.
    assert_credentials_changed(world.resume(LOST).await);
    world.assert_refused().await;
}

/// awman 0.15 kept no hashes and did not say whose run it was. Nobody can prove
/// such a run, so its unredacted private copy does not wait for anyone.
#[tokio::test]
async fn a_run_that_an_older_awman_lost_is_refused_at_once() {
    let world = World::new().await;
    let id = world.lose(world.launch(false).await, &[HOST], &[], true);
    world.offer(&[HOST], &[]);
    {
        let lease = world.lease();
        std::fs::remove_file(lease.redaction_record_path(&id)).unwrap();
        let file = lease
            .run_dir(&id)
            .ancestors()
            .nth(2)
            .unwrap()
            .join("manifest.json");
        let mut old: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let owner = old["owner"].as_object_mut().unwrap();
        for added in ["launch_attempted", "runtime_endpoint", "worker"] {
            owner.remove(added);
        }
        std::fs::write(&file, old.to_string()).unwrap();
    }
    assert_eq!(world.recover(&id).await, discarded());
    world.assert_refused().await;
}

/// A session's Git credential is there for each of its commands, so it does
/// not count as an attempt to send the secrets.
#[tokio::test]
async fn a_session_credential_is_not_taken_for_the_secrets_of_the_command() {
    let world = World::new().await;
    let id = world.crash(&[HOST, SENT], &[SENT], true).await;
    world.offer(&[HOST], &[]);
    *world.offered.session.lock().unwrap() = vec!["git/t0ken"];
    world.recover(&id).await;
    assert_credentials_changed(world.resume(LOST).await);
    assert_waits_privately(&world, &id);
    world.offer(&[HOST], &[SENT]);
    world.resume(LOST).await.unwrap();
    world.assert_no_secret_on_disk();
}

#[tokio::test]
async fn a_listing_counts_waiting_histories_and_names_none() {
    let world = World::new().await;
    let id = world.crash(&[SENT], &[SENT], true).await;
    world.recover(&id).await;
    let repo = ProfileRepoBinding::from_session(&world.session).unwrap();
    let paths = DataPaths::from_env(world.session.env()).unwrap();
    let listing = list_profiles(&paths, &repo, None).unwrap();
    let listing = serde_json::to_value(&listing).unwrap();
    assert_eq!(listing[0]["waiting_history_count"], 1);
    let text = listing.to_string();
    assert!(!text.contains(LOST) && !text.contains(EARLIER), "{text}");
}

/// Killed while it removed the private copy: neither the rest of the copy nor
/// its hashes stay behind.
#[tokio::test]
async fn an_interrupted_removal_is_finished() {
    let world = World::new().await;
    let id = world.crash(&[HOST], &[], true).await;
    let (copy, record, rest) = {
        let lease = world.lease();
        let copy = lease.run_dir(&id);
        let rest = copy.with_file_name(format!(".{}.removing", id.as_str()));
        (copy, lease.redaction_record_path(&id), rest)
    };
    std::fs::rename(&copy, &rest).unwrap();
    assert!(record.exists());
    world.recover(&id).await;
    assert_eq!(world.manifest().state, ProfileState::Inactive);
    assert!(!rest.exists() && !record.exists());
    world.assert_no_secret_on_disk();
}

/// Other commands only look at a lost run's container. Whoever needs the
/// profile stops it, and so does the daemon in the background.
#[tokio::test]
async fn only_a_launch_of_that_profile_or_the_daemon_stops_a_lost_container() {
    for by in ["launch", "daemon"] {
        let world = World::new().await;
        let id = world.crash(&[HOST], &[], true).await;
        leave_container(&world, &id, true);
        world.reconcile().await;
        let elsewhere = world.enter(&request("other", None), &run()).await.unwrap();
        elsewhere
            .leave(world.runtime.clone(), TurnStateAtExit::Complete)
            .await
            .unwrap();
        assert_eq!(world.manifest().state, ProfileState::Closing);
        assert_eq!(world.runtime.resources.lock().unwrap().stops, 0);
        if by == "launch" {
            world.offer(&[HOST], &[]);
            world.resume(LOST).await.unwrap();
        } else {
            // Without a session there is no credential: the history waits.
            world.upkeep().release_lost_runs().await;
            assert_waits_privately(&world, &id);
        }
        assert_eq!(world.manifest().state, ProfileState::Inactive);
        let r = world.runtime.resources.lock().unwrap();
        assert!(r.handle.is_none() && r.stops == 1);
    }
}

fn held(outcome: Outcome) -> String {
    let Outcome::Held { reason } = outcome else {
        panic!("the profile must stay held: {outcome:?}");
    };
    reason
}

/// Something else that looks at a profile holds its lock for a moment.
#[tokio::test]
async fn a_profile_locked_for_a_moment_fails_neither_a_launch_nor_a_recovery() {
    for recovers in [true, false] {
        let world = World::new().await;
        let id = world.crash(&[], &[], true).await;
        if !recovers {
            world.recover(&id).await;
        }
        let lease = layout(&world.session, "review")
            .try_lock(Duration::ZERO)
            .unwrap()
            .unwrap();
        let release = async {
            let since = std::time::Instant::now();
            wait_for_async("the lock was held", Duration::from_secs(5), || async {
                (since.elapsed() > Duration::from_millis(200)).then_some(())
            })
            .await;
            drop(lease);
        };
        if recovers {
            let (outcome, ()) = tokio::join!(world.recover(&id), release);
            assert!(!matches!(outcome, Outcome::Held { .. }), "{outcome:?}");
        } else {
            let (run, ()) = tokio::join!(world.resume(EARLIER), release);
            assert!(run.is_ok(), "{:?}", run.err());
        }
    }
}

#[tokio::test]
async fn a_profile_is_freed_only_by_the_endpoint_that_ran_it() {
    let world = World::new().await;
    *world.runtime.endpoint.lock().unwrap() = Some("docker:a");
    let id = world.crash(&[], &[], true).await;
    for other in [Some("docker:b"), None] {
        *world.runtime.endpoint.lock().unwrap() = other;
        let reason = held(world.recover(&id).await);
        let busy = world.resume(EARLIER).await.unwrap_err();
        assert!(matches!(busy, CommandError::SettingsProfileBusy(_)));
        // The answer says what to look at; which endpoints they are stays in
        // the owner's record and log.
        for text in [reason, busy.to_string()] {
            assert!(text.contains("now uses another one"), "{text}");
            assert!(!text.contains("docker:"), "{text}");
        }
        let detail = world.manifest().cleanup.unwrap().last_error.unwrap();
        assert!(detail.contains("docker:a") && detail.contains("docker:b"));
    }
    *world.runtime.endpoint.lock().unwrap() = Some("docker:a");
    assert!(matches!(
        world.recover(&id).await,
        Outcome::Published { .. }
    ));
}

/// The container that a lost launch left behind, in its first moments.
fn leave_container(world: &World, id: &ExecutionId, running: bool) {
    let mut r = world.runtime.resources.lock().unwrap();
    r.handle = Some(AgentHandle {
        id: "container".into(),
        name: format!("awman-profile-{}", id.as_str()),
        image_tag: "image".into(),
        started_at: awman_time::Utc::now(),
    });
    r.label = Some(id.as_str().into());
    r.running = running;
    r.unlisted = !running;
}

#[tokio::test]
async fn a_container_that_a_lost_launch_left_is_removed_before_the_profile_is_free() {
    for running in [false, true] {
        let world = World::new().await;
        let id = world.crash(&[], &[], true).await;
        leave_container(&world, &id, running);
        world.runtime.resources.lock().unwrap().stop_uncertain = true;
        held(world.recover(&id).await);
        assert_eq!(world.manifest().state, ProfileState::Closing);
        world.runtime.resources.lock().unwrap().stop_uncertain = false;
        assert!(matches!(
            world.recover(&id).await,
            Outcome::Published { .. }
        ));
        let r = world.runtime.resources.lock().unwrap();
        assert!(r.handle.is_none() && r.stops == 2);
    }
    // A container of that name whose owner cannot be read is not touched.
    let world = World::new().await;
    let id = world.crash(&[], &[], true).await;
    leave_container(&world, &id, false);
    world.runtime.resources.lock().unwrap().label = None;
    held(world.recover(&id).await);
    assert_eq!(world.runtime.resources.lock().unwrap().removes, 0);
}

/// `docker run` outlives awman and may still create its container.
#[tokio::test(flavor = "multi_thread")]
async fn a_runtime_client_that_outlived_awman_is_ended_first() {
    let world = World::within(crate::support::sandbox(
        "command::settings_profiles::recovery::a_runtime_client_that_outlived_awman_is_ended_first",
    ))
    .await;
    let id = world.crash(&[], &[], true).await;
    let run = |fake: &'static str, execution: &ExecutionId| {
        let cli = world.s.install_fake(crate::support::fake_cli_exe(), fake);
        cli.on(&["run"]).hold_until_released();
        let name = format!("awman-profile-{}", execution.as_str());
        let client = world.s.command(cli.exe());
        let client = client
            .args(["run", "--rm", "--name", &name, "image"])
            .spawn();
        cli.wait_until_held(Duration::from_secs(30));
        client
    };
    let mut ours = run("docker", &id);
    let mut theirs = run("container", &ExecutionId::new());
    assert!(matches!(
        world.recover(&id).await,
        Outcome::Published { .. }
    ));
    assert!(ours.try_exit().is_some_and(|exit| !exit.success()));
    assert!(
        theirs.try_exit().is_none(),
        "only this run's client is ended"
    );
    theirs.kill_and_reap();
}

/// A run that never reached its launch has nothing to look for, and nothing
/// was given to an agent.
#[tokio::test]
async fn a_run_lost_before_its_launch_frees_the_profile() {
    let world = World::new().await;
    let p = start(&world.session, "review", world.runtime.clone()).await;
    let id = p.execution_id().clone();
    drop(p);
    assert!(matches!(
        world.recover(&id).await,
        Outcome::Published { .. }
    ));
    world.resume(EARLIER).await.unwrap();
}

/// Only a run that was never launched is proven by having no redaction
/// record. A launched one without it may have been given anything, so nothing
/// of its history is published.
#[tokio::test]
async fn a_launched_run_without_a_redaction_record_is_refused() {
    for launched in [true, false] {
        let world = World::new().await;
        world.offer(&[HOST], &[]);
        let mut p = world.launch(true).await;
        let said = if launched { &[HOST][..] } else { &[] };
        world.write_history(&p, said);
        if launched {
            p.launch_attempted().unwrap();
        }
        p.observe_native_session(NativeSessionId::parse(LOST).unwrap())
            .unwrap();
        let id = p.execution_id().clone();
        drop(p);
        let owner = world.manifest().owner.unwrap();
        assert_eq!(owner.launch_attempted, launched);
        assert!(!owner.redaction_required);
        assert!(!world.lease().redaction_record_path(&id).exists());

        let outcome = world.recover(&id).await;
        if launched {
            assert_eq!(outcome, discarded());
            assert!(!world.lease().run_dir(&id).exists());
            world.assert_refused().await;
        } else {
            assert_eq!(outcome, Outcome::Published { generation: 3 });
            world.resume(LOST).await.unwrap();
        }
    }
}

/// One saved conversation for each built-in agent that can resume one after a
/// headless run. `Err` says why an agent has none.
fn sample(agent: &str) -> Result<(String, String), &'static str> {
    let id = LOST;
    let (path, line) = match agent {
        "claude" => (
            format!(".claude/projects/work/{id}.jsonl"),
            serde_json::json!({"sessionId": id}),
        ),
        "codex" => (
            format!(".codex/sessions/2026/01/01/rollout-2026-01-01T00-00-00-{id}.jsonl"),
            serde_json::json!({"type": "session_meta", "payload": {"id": id}}),
        ),
        "opencode" => (
            format!(".local/share/opencode/storage/session/work/{id}.json"),
            serde_json::json!({"sessionID": id}),
        ),
        "opencode-v2" => return Err("its history is a database, which is never exported"),
        "cursor" => (
            format!(".cursor/chats/0123456789abcdef/{id}/meta.json"),
            serde_json::json!({}),
        ),
        "copilot" => (
            format!(".copilot/session-state/{id}/events.jsonl"),
            serde_json::json!({"sessionId": id}),
        ),
        "cline" => (
            format!(".cline/data/tasks/{id}/task.json"),
            serde_json::json!({"taskId": id}),
        ),
        "antigravity" => (
            format!(".gemini/antigravity-cli/conversations/{id}.jsonl"),
            serde_json::json!({"conversation_id": id}),
        ),
        // Its record is beside it: see `aw_record`.
        "aw" => (
            format!(".local/state/aw/sessions/{id}/conversation.jsonl"),
            serde_json::json!({"version": 1}),
        ),
        other => panic!("add a sample conversation for the new built-in agent `{other}`"),
    };
    Ok((path, format!("{line}\n")))
}

/// The record that makes an aw session directory a conversation.
fn aw_record(dir: &std::path::Path, id: &str) {
    let record = include_str!("../../../fixtures/aw/sessions/state/sessions/0193f3c2-0000-7000-8000-00000000000a/session.json");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("session.json"),
        record.replace("0193f3c2-0000-7000-8000-00000000000a", id),
    )
    .unwrap();
}

/// aw's sessions are judged by the hooks of the manifest that the run was
/// admitted with. A lost run that waits for its secrets is published by a
/// later process, which must still know them: without them every conversation
/// with hook state would be refused, although its hooks are supported.
#[tokio::test]
async fn a_lost_aw_run_that_waits_is_judged_by_the_hooks_it_was_admitted_with() {
    let world = World::new().await;
    world.offer(&[HOST], &[SENT]);
    let agent = AgentName::new("aw").unwrap();
    let definition = first_party("aw").unwrap();
    let enter = |request: ProfileRequest| {
        let (recovery, session) = (world.recovery(), world.session.clone());
        let (agent, definition) = (agent.clone(), definition.clone());
        async move {
            recovery
                .enter(&session, &agent, &request, &run(), &definition)
                .await
                .map(Option::unwrap)
        }
    };
    let lock = || {
        ProfileLayout::new(
            &DataPaths::from_env(world.session.env()).unwrap(),
            &ProfileRepoBinding::from_session(&world.session).unwrap(),
            &agent,
            &awman::data::settings_profile::SettingsProfileName::parse("lost").unwrap(),
        )
        .try_lock(Duration::ZERO)
        .unwrap()
        .unwrap()
    };
    let mut p = enter(request("lost", None)).await.unwrap();
    let sessions = p.run_state().run_dir.join(".local/state/aw/sessions");
    // LOST has state of a supported hook, OTHER of one that is not.
    for (id, key) in [(LOST, "always-by-origin"), (OTHER, "deny-list")] {
        let dir = sessions.join(id);
        aw_record(&dir, id);
        let said = serde_json::json!({"text": [HOST, SENT]});
        std::fs::write(
            dir.join("conversation.jsonl"),
            format!("{{\"version\":1}}\n{said}\n"),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("hooks/gate")).unwrap();
        std::fs::write(dir.join("hooks/gate").join(key), "[]").unwrap();
    }
    p.bind_run_redaction(set_of(&[HOST, SENT]), &set_of(&[SENT]))
        .unwrap();
    p.launch_attempted().unwrap();
    p.observe_native_session(NativeSessionId::parse(LOST).unwrap())
        .unwrap();
    let id = p.execution_id().clone();
    drop(p);
    // What binding the admitted manifest records for the run.
    let hooks: std::collections::BTreeMap<String, String> =
        [("gate".to_owned(), "gate-ask".to_owned())].into();
    {
        let lease = lock();
        let mut m = lease.read_manifest().unwrap().unwrap();
        m.owner.as_mut().unwrap().aw_hooks = hooks.clone();
        lease.write_manifest(&m).unwrap();
    }

    world.offer(&[HOST], &[]);
    assert!(matches!(
        world.recover(&id).await,
        Outcome::AwaitingSecrets { .. }
    ));
    let m = lock().read_manifest().unwrap().unwrap();
    assert_eq!(m.pending.len(), 1);
    assert_eq!(m.pending[0].aw_hooks, hooks);
    assert!(m.refused_sessions[OTHER].starts_with("aw_hook_state_unqualified"));
    assert!(!m.refused_sessions.contains_key(LOST));

    world.offer(&[HOST], &[SENT]);
    let p = enter(request("lost", Some(LOST)))
        .await
        .unwrap_or_else(|error| panic!("the waiting aw conversation was refused: {error}"));
    drop(p);
    let lease = lock();
    let m = lease.read_manifest().unwrap().unwrap();
    assert!(m.pending.is_empty());
    assert!(m.native_sessions.iter().any(|r| r.id.as_str() == LOST));
    let kept = lease
        .generation_tree(m.current_generation)
        .join(format!(".local/state/aw/sessions/{LOST}"));
    let text = std::fs::read_to_string(kept.join("conversation.jsonl")).unwrap();
    assert_eq!(text.matches("***").count(), 2, "{text}");
    // History only: the state that qualified it is not carried over.
    assert!(!kept.join("hooks").exists());
    drop(lease);
    world.assert_no_secret_on_disk();
}

/// The agent can leave a tree that nobody can judge. A lost aw run with one
/// must not wait: it would hold its profile and, in the daemon, its session.
#[tokio::test]
async fn a_lost_aw_run_whose_tree_cannot_be_judged_never_waits() {
    let world = World::new().await;
    world.offer(&[HOST], &[SENT]);
    let agent = AgentName::new("aw").unwrap();
    let definition = first_party("aw").unwrap();
    let enter = || async {
        world
            .recovery()
            .enter(
                &world.session,
                &agent,
                &request("lost", None),
                &run(),
                &definition,
            )
            .await
            .map(Option::unwrap)
    };
    let mut p = enter().await.unwrap();
    let run_dir = p.run_state().run_dir.clone();
    let state = run_dir.join(".local/state/aw");
    aw_record(&state.join("elsewhere").join(LOST), LOST);
    let _ = std::fs::remove_dir_all(state.join("sessions"));
    std::os::unix::fs::symlink("elsewhere", state.join("sessions")).unwrap();
    p.bind_run_redaction(set_of(&[HOST, SENT]), &set_of(&[SENT]))
        .unwrap();
    p.launch_attempted().unwrap();
    p.observe_native_session(NativeSessionId::parse(LOST).unwrap())
        .unwrap();
    let id = p.execution_id().clone();
    drop(p);

    world.offer(&[HOST], &[]);
    assert_eq!(world.recover(&id).await, discarded());
    assert!(!run_dir.exists(), "its approvals stay on disk");
    drop(enter().await.unwrap());
}

#[tokio::test]
async fn every_built_in_agent_resumes_a_headless_conversation_after_a_crash() {
    let mut without_resume = vec![];
    for name in FIRST_PARTY_AGENTS {
        let definition = first_party(name).unwrap();
        if definition.profile_state.is_none() || definition.resume_selector(&run()).is_err() {
            without_resume.push(*name);
            continue;
        }
        let (path, line) = match sample(name) {
            Ok(sample) => sample,
            Err(reason) => {
                assert!(
                    definition.profile_state.unwrap().database_history,
                    "{name}: {reason}"
                );
                without_resume.push(*name);
                continue;
            }
        };
        let world = World::new().await;
        world.offer(&[HOST], &[]);
        let agent = AgentName::new(*name).unwrap();
        let enter = |request: ProfileRequest| {
            let (recovery, session) = (world.recovery(), world.session.clone());
            let (agent, definition) = (agent.clone(), definition.clone());
            async move {
                recovery
                    .enter(&session, &agent, &request, &run(), &definition)
                    .await
                    .map(Option::unwrap)
            }
        };
        let mut p = enter(request("lost", None)).await.unwrap();
        let file = p.run_state().run_dir.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let said = serde_json::json!({"text": HOST});
        std::fs::write(&file, format!("{line}{said}\n")).unwrap();
        if *name == "aw" {
            aw_record(file.parent().unwrap(), LOST);
        }
        p.bind_run_redaction(set_of(&[HOST]), &set_of(&[])).unwrap();
        p.launch_attempted().unwrap();
        p.observe_native_session(NativeSessionId::parse(LOST).unwrap())
            .unwrap();
        drop(p);
        let p = enter(request("lost", Some(LOST)))
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        drop(p);
        world.assert_no_secret_on_disk();
    }
    assert_eq!(without_resume, ["opencode-v2"]);
}

/// The whole path through the real binary: `awman` is killed while its agent
/// runs, and a new command resumes the conversation.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_command_is_resumed_by_a_new_one_with_the_same_credentials() {
    for (value, resumed) in [(HOST, true), (ADDED, false)] {
        let mut world = crate::command::project::journeys::World::new(
            "command::settings_profiles::recovery::a_killed_command_is_resumed_by_a_new_one_with_the_same_credentials",
        );
        std::fs::write(world.api.join(".awman/Dockerfile.claude"), "FROM scratch\n").unwrap();
        world.docker.on(&["info"]).stdout("daemon-a\n");
        world
            .docker
            .on(&["inspect"])
            .stderr("no such object\n")
            .exit(1);
        world.s.env_mut().set("CRASH_TOKEN", HOST);
        world
            .s
            .env_mut()
            .set("ANTHROPIC_API_KEY", "sk-ant-crash-key");
        let session = world.default_session(&world.api);
        let init = format!(r#"{{"type":"system","subtype":"init","session_id":"{LOST}"}}"#);
        world
            .docker
            .on(&["run"])
            .stdout(&format!("{init}\n"))
            .hold_after_output();
        let command = |world: &crate::command::project::journeys::World, extra: &[&str]| {
            crate::support::awman(&world.s)
                .current_dir(&world.api)
                .args(["exec", "prompt", "--headless", "--agent", "claude"])
                .args(["--settings-profile", "review"])
                .args(["--overlay", "env(CRASH_TOKEN)"])
                .args(extra)
        };
        let mut lost = command(&world, &["first task"]).spawn();
        world.docker.wait_until_held(Duration::from_secs(60));
        // The identity is in the record while the agent still runs.
        let file = layout(&session, "review").root().join("manifest.json");
        let manifest = || -> ProfileManifest {
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap()
        };
        awman_test_support::wait_for(
            "the conversation in the profile's record",
            Duration::from_secs(30),
            || {
                manifest()
                    .owner
                    .filter(|owner| !owner.observed_native_sessions.is_empty())
            },
        );
        let owner = manifest().owner.unwrap();
        assert!(owner.launch_attempted && owner.redaction_required);
        let run_dir = file
            .parent()
            .unwrap()
            .join("runs")
            .join(owner.execution_id.as_str());
        let history = run_dir.join(".claude/projects/work");
        std::fs::create_dir_all(&history).unwrap();
        let line = serde_json::json!({"sessionId": LOST, "text": HOST});
        std::fs::write(history.join(format!("{LOST}.jsonl")), format!("{line}\n")).unwrap();
        lost.kill_and_reap();
        world.docker.release();

        let done = r#"{"type":"result","subtype":"success","result":"done"}"#;
        world
            .docker
            .on(&["run"])
            .stdout(&format!("{init}\n{done}\n"));
        world.s.env_mut().set("CRASH_TOKEN", value);
        let output = command(&world, &["--agent-session", LOST, "go on"]).run();
        let launches: Vec<_> = world
            .docker
            .calls()
            .into_iter()
            .filter(|call| call.argv[0] == "run")
            .collect();
        let text = format!("{}{}", output.stdout_text(), output.stderr_text());
        if resumed {
            output.assert_success();
            assert_eq!(launches.len(), 2);
            assert!(launches[1].argv.windows(2).any(|w| w == ["--resume", LOST]));
        } else {
            assert_eq!(launches.len(), 1, "{text}");
            assert!(text.contains("a credential that it used changed"), "{text}");
        }
        no_secrets::assert_absent(&world.s.awman_home(), &[HOST, "sk-ant-crash-key"]);
    }
}

/// Ended while a waiting copy was removed: the next resume says why it is
/// refused, and the rest goes too.
#[tokio::test]
async fn an_interrupted_end_of_a_wait_is_finished_by_the_next_resume() {
    let world = World::new().await;
    let id = world.crash(&[HOST, SENT], &[SENT], true).await;
    world.offer(&[HOST], &[]);
    world.recover(&id).await;
    std::fs::remove_dir_all(world.lease().run_dir(&id)).unwrap();
    world.offer(&[HOST], &[SENT]);
    assert_credentials_changed(world.resume(LOST).await);
    assert!(world.manifest().pending.is_empty());
    assert!(!world.lease().redaction_record_path(&id).exists());
    world.resume(EARLIER).await.unwrap();
}

/// Nothing changed, although not everything can be found where recovery looks
/// first: the Git identity came with a flag, and the login file is being
/// written. The login is a file only on Linux; elsewhere it is kept by the
/// system's own store, which a test does not write to.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn an_identity_flag_or_an_unreadable_login_is_no_changed_credential() {
    const TOKEN: &str = "sk-ant-oat01-lost-run-login";
    let mut world = crate::command::project::journeys::World::new(
        "command::settings_profiles::recovery::an_identity_flag_or_an_unreadable_login_is_no_changed_credential",
    );
    std::fs::write(world.api.join(".awman/Dockerfile.claude"), "FROM scratch\n").unwrap();
    world.docker.on(&["info"]).stdout("daemon-a\n");
    world
        .docker
        .on(&["inspect"])
        .stderr("no such object\n")
        .exit(1);
    world.s.env_mut().set("CRASH_TOKEN", HOST);
    let login = world.s.home().join(".claude/.credentials.json");
    std::fs::create_dir_all(login.parent().unwrap()).unwrap();
    let written = serde_json::json!({"claudeAiOauth": {
        "accessToken": TOKEN, "refreshToken": "never-staged", "expiresAt": 4102444800000u64}});
    std::fs::write(&login, written.to_string()).unwrap();
    let session = world.default_session(&world.api);
    let init = serde_json::json!({"type": "system", "subtype": "init", "session_id": LOST});
    world
        .docker
        .on(&["run"])
        .stdout(&format!("{init}\n"))
        .hold_after_output();
    let command = |extra: &[&str]| {
        crate::support::awman(&world.s)
            .current_dir(&world.api)
            .args(["exec", "prompt", "--headless", "--agent", "claude"])
            .args(["--settings-profile", "review"])
            .args(["--overlay", "env(CRASH_TOKEN)"])
            .args(["--prerequisite-identity", "Bot Person <bot@example.com>"])
            .args(extra)
    };
    let mut lost = command(&["first task"]).spawn();
    world.docker.wait_until_held(Duration::from_secs(60));
    let file = layout(&session, "review").root().join("manifest.json");
    let owner = awman_test_support::wait_for(
        "the conversation in the profile's record",
        Duration::from_secs(30),
        || {
            let manifest: ProfileManifest =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            manifest
                .owner
                .filter(|owner| !owner.observed_native_sessions.is_empty())
        },
    );
    let run_dir = file.parent().unwrap().join("runs");
    let history = run_dir
        .join(owner.execution_id.as_str())
        .join(".claude/projects/work");
    std::fs::create_dir_all(&history).unwrap();
    let line = serde_json::json!({"sessionId": LOST, "text": [HOST, TOKEN]});
    std::fs::write(history.join(format!("{LOST}.jsonl")), format!("{line}\n")).unwrap();
    lost.kill_and_reap();
    world.docker.release();

    let done = serde_json::json!({"type": "result", "subtype": "success",
        "result": format!("the login is {TOKEN}")});
    world
        .docker
        .on(&["run"])
        .stdout(&format!("{init}\n{done}\n"));
    std::fs::write(&login, r#"{"claudeAiOauth": {"acc"#).unwrap();
    let refused = command(&["--agent-session", LOST, "go on"]).run();
    let text = refused.stderr_text();
    assert!(text.contains("cannot be read now"), "{text}");
    std::fs::write(&login, written.to_string()).unwrap();
    let output = command(&["--agent-session", LOST, "go on"]).run();
    output.assert_success();
    let text = format!("{}{}", output.stdout_text(), output.stderr_text());
    assert!(text.contains("the login is ***"), "{text}");
    no_secrets::assert_absent(&world.s.awman_home(), &[HOST, TOKEN]);
}
