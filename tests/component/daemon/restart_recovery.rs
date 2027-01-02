//! What a start does with the commands that the last daemon left running, and
//! with containers that the runtime does not confirm gone.
#![cfg(unix)]
use super::lease_exec::{Host, Options};
use super::support::Api;
use awman::command::commands::api_server::owned_runtime::command_container_prefix;
use awman::data::command_cleanups::{CleanupReason, CommandCleanupStore};
use awman::data::command_status::{CancelReason, OnRestart};
use awman::data::daemon_state::{CommandListener, CommandRequestContext};
use awman::data::execution_event::EventPayload;
use awman::data::fs::api_db::{CommandTerms, SqliteSessionStore};
use awman::data::fs::api_labels::Labels;
use awman::data::fs::api_paths::ApiPaths;
use awman::data::ids::{CommandId, ExecutionId, LeaseId};
use awman::data::worker::{
    lease_store::LeaseStore,
    owner_leases::{OwnerLease, OwnerLeaseState},
    LeaseState,
};
use awman::data::workflow_state::StepState;
use awman::data::workflow_state_store::WorkflowStateStore;
use awman_test_support::fakes::FakeCli;
use awman_test_support::wait_for_async;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The old daemon waited 10 s for a container, and then did not start.
const START: Duration = Duration::from_secs(8);
const WORKFLOW: &str = "[[steps]]\nname = \"only\"\nprompt = \"work\"\n";
const PROMPT: [&str; 3] = ["--agent", "claude", "say hello"];

async fn host(id: &'static str) -> Host {
    let host = Host::start(
        id,
        Options {
            pull: false,
            push_sessions: true,
            ..Options::default()
        },
        |_| {},
        |_| {},
    )
    .await;
    std::fs::write(host.seed.join("kept.toml"), WORKFLOW).unwrap();
    host
}

async fn session(host: &Host) -> String {
    let (code, created) = host
        .api()
        .request(
            "POST",
            "/v1/worker/sessions",
            Some(&host.key),
            None,
            Some(json!({"session_type":"local","workdir":host.seed})),
        )
        .await;
    assert!((200..300).contains(&code), "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let path = format!("/v1/worker/sessions/{id}");
    wait_for_async("the session is ready", Duration::from_secs(20), || async {
        let (_, value) = host.api().get(&path, Some(&host.key)).await;
        (value["setup_status"] == "ready").then_some(())
    })
    .await;
    id
}

fn paths(host: &Host) -> ApiPaths {
    ApiPaths::from_env(&crate::support::env_snapshot(&host.s)).unwrap()
}

/// The database of a daemon that does not run.
fn store(host: &Host) -> Arc<SqliteSessionStore> {
    assert!(host.server.is_none());
    database(host)
}

/// The database, also while a daemon uses it.
fn database(host: &Host) -> Arc<SqliteSessionStore> {
    Arc::new(SqliteSessionStore::open_from_paths(&paths(host)).unwrap())
}

fn sql(host: &Host, statements: &str) {
    database(host)
        .with_conn(|conn| Ok(conn.execute_batch(statements)?))
        .unwrap();
}

/// A command as a daemon leaves it that dies while the command runs.
fn interrupted(
    host: &Host,
    session: &str,
    subcommand: &str,
    args: &[&str],
    on_restart: Option<OnRestart>,
    lease_epoch: Option<u64>,
) -> CommandId {
    let (store, id) = (store(host), CommandId::new());
    if let Some(epoch) = lease_epoch {
        let lease = OwnerLease {
            session_id: session.into(),
            owner: "owner".into(),
            epoch,
            ttl_ms: 600_000,
            expires_at: awman_time::Utc::now() + Duration::from_secs(600),
            state: OwnerLeaseState::Held,
        };
        LeaseStore::open(store.clone())
            .unwrap()
            .replace_owner_lease(&lease, CancelReason::LeaseLost)
            .unwrap();
    }
    let log = paths(host).command_log_path(session, id.as_str());
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    store
        .enqueue_command_with_terms(
            id.as_str(),
            session,
            subcommand,
            &serde_json::to_string(args).unwrap(),
            log.to_str().unwrap(),
            &Labels::empty(),
            &CommandRequestContext {
                profile_owner: false,
                direct: false,
                listener_name: None,
                listener: CommandListener::Local,
                trace_parent: None,
            },
            CommandTerms {
                allow_remote_input: false,
                on_restart,
                lease_epoch,
            },
        )
        .unwrap();
    let claimed = store.claim_next_command("worker-dead").unwrap().unwrap();
    assert_eq!(claimed.id, id.as_str());
    id
}

/// The agent execution of an automation command, as a daemon leaves it that
/// dies while its agent runs.
fn lost_automation_run(host: &Host, command: &CommandId, execution: &ExecutionId) {
    automation_run(store(host), command, execution);
}

/// The running agent execution of an automation command.
pub(super) fn automation_run(
    store: Arc<SqliteSessionStore>,
    command: &CommandId,
    execution: &ExecutionId,
) -> awman::command::automation::launch::HeadlessRun {
    use awman::command::automation::{controller::AutomationHost, launch::HeadlessRun};
    use awman::data::automation::{AutomationState, StatusSource, StatusSupport};
    use awman::data::automation_records::{AutomationSnapshot, ExecutionProfileBinding};
    use awman::data::automation_store::AutomationStore;
    let fixture: Value =
        serde_json::from_str(include_str!("../../fixtures/terminal-frames.json")).unwrap();
    let mut snapshot: AutomationSnapshot =
        serde_json::from_value(fixture["automation_examples"]["snapshot"].clone()).unwrap();
    snapshot.execution_id = execution.clone();
    snapshot.state = AutomationState::Starting;
    snapshot.revision = 0;
    snapshot.active_turn_id = None;
    snapshot.native_session_id = None;
    snapshot.status_support = StatusSupport::None;
    snapshot.status_source = StatusSource::None;
    let binding = ExecutionProfileBinding {
        repository_key: "123456789abcdef0".into(),
        root_sha256: "123456789abcdef0".repeat(4),
        provider: snapshot.provider.clone(),
        name: awman::data::settings_profile::SettingsProfileName::parse("fixture").unwrap(),
    };
    let mut run = HeadlessRun::reserve(
        AutomationHost {
            store: AutomationStore::open(store).unwrap(),
            command_id: command.clone(),
            attempt: 1,
            owner_key: "uid:test:restart".into(),
            events: None,
            finished: None,
        },
        snapshot,
        binding,
        "fixture".into(),
        None,
        &Default::default(),
        "say hello",
    )
    .unwrap();
    run.launching().unwrap();
    run.running().unwrap();
    run
}

fn container(command: &CommandId) -> String {
    format!("{}0001", command_container_prefix(command.as_str()))
}

fn list(docker: &FakeCli, command: &CommandId) -> awman_test_support::fakes::Rule {
    docker.on(&[
        "ps",
        "-a",
        "--no-trunc",
        "--filter",
        &format!("name={}", command_container_prefix(command.as_str())),
    ])
}

fn listed(docker: &FakeCli, command: &CommandId) {
    let name = container(command);
    list(docker, command).stdout(&format!(
        "{name}\t{name}\timage\t2026-01-01 00:00:00 +0000 UTC\n"
    ));
}

/// The listing that confirms a stop.
fn exists(docker: &FakeCli) -> awman_test_support::fakes::Rule {
    docker.on(&["ps", "-a", "--no-trunc", "--format"])
}

/// Launches in the foreground of agents, by the command they belong to.
fn launches(host: &Host, command: &CommandId) -> usize {
    host.runs()
        .iter()
        .filter(|run| {
            let prefix = command_container_prefix(command.as_str());
            run.argv.iter().any(|a| a.starts_with(&prefix))
        })
        .count()
}

fn stopped(docker: &FakeCli, command: &CommandId) -> bool {
    let name = container(command);
    docker.calls().iter().any(|call| {
        ["stop", "kill", "rm"].contains(&call.argv[0].as_str()) && call.argv.contains(&name)
    })
}

async fn boot(host: &mut Host) {
    host.server = Some(Api::restart_with_config(&host.s, host.config.clone()).await);
}

async fn view(host: &Host, command: &CommandId) -> Value {
    let path = format!("/v1/worker/commands/{command}");
    host.api().get(&path, Some(&host.key)).await.1
}

async fn until(
    host: &Host,
    command: &CommandId,
    what: &str,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    wait_for_async(what, Duration::from_secs(40), || async {
        Some(view(host, command).await).filter(|value| ready(value))
    })
    .await
}

async fn pending(host: &Host) -> u64 {
    let (code, status) = host.api().get("/v1/status", Some(&host.key)).await;
    assert_eq!(code, 200, "{status}");
    status["cleanups_pending"].as_u64().expect("always present")
}

async fn submit(host: &Host, session: &str) -> (u16, Value) {
    host.api()
        .request(
            "POST",
            "/v1/worker/commands",
            Some(&host.key),
            None,
            Some(json!({"session_id":session,"subcommand":"exec prompt","args":PROMPT})),
        )
        .await
}

async fn assert_one_terminal_event(host: &Host, session: &str, command: &CommandId) {
    // The command row is committed before the terminal event is appended.
    let paths = paths(host);
    let count = wait_for_async(
        "the terminal event is durable",
        Duration::from_secs(5),
        || async {
            let count = paths
                .read_command_events(session, command.as_str())
                .iter()
                .filter(|event| matches!(event.payload, EventPayload::Done))
                .count();
            (count > 0).then_some(count)
        },
    )
    .await;
    assert_eq!(count, 1, "{command}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_ends_or_repeats_each_interrupted_command_by_its_kind() {
    let mut host = host(
        "daemon::restart_recovery::a_restart_ends_or_repeats_each_interrupted_command_by_its_kind",
    )
    .await;
    let workflow = ["kept.toml", "--agent", "claude"];
    let automation = ["--automation", "headless", "--agent", "claude", "say hello"];
    const LOST: (&str, Option<&str>) = ("error", Some("execution_lost"));
    const ENDED: (&str, Option<&str>) = ("cancelled", Some("daemon_restarted"));
    const AGAIN: (&str, Option<&str>) = ("done", None);
    use OnRestart::{End, Rerun};
    type Case<'a> = (
        &'a str,
        &'a [&'a str],
        Option<OnRestart>,
        Option<u64>,
        (&'a str, Option<&'a str>),
    );
    let cases: [Case; 9] = [
        ("exec prompt", &PROMPT, None, None, LOST),
        ("exec prompt", &PROMPT, Some(End), None, LOST),
        ("exec prompt", &PROMPT, Some(Rerun), None, AGAIN),
        ("chat", &["--agent", "claude"], None, None, LOST),
        ("exec workflow", &workflow, None, None, AGAIN),
        ("exec workflow", &workflow, Some(End), None, LOST),
        ("exec prompt", &PROMPT, None, Some(3), ENDED),
        ("exec workflow", &workflow, None, Some(3), ENDED),
        ("exec prompt", &automation, None, None, LOST),
    ];
    let mut sessions = Vec::new();
    for _ in &cases {
        sessions.push(session(&host).await);
    }
    host.stop().await;
    let mut commands = Vec::new();
    for ((subcommand, args, on_restart, epoch, _), session) in cases.iter().zip(&sessions) {
        let id = interrupted(&host, session, subcommand, args, *on_restart, *epoch);
        listed(&host.docker, &id);
        commands.push(id);
    }

    boot(&mut host).await;
    for (command, session) in commands.iter().zip(&sessions) {
        wait_for_async(
            "its container is stopped",
            Duration::from_secs(20),
            || async { stopped(&host.docker, command).then_some(()) },
        )
        .await;
        assert_eq!(
            launches(&host, command),
            0,
            "launched beside its old container"
        );
        assert_eq!(view(&host, command).await["cleanup_status"], "pending");
        list(&host.docker, command);
        let _ = session;
    }
    // The next owner waits for the containers of a leased command, so they are
    // killed at once. Every other agent is asked to stop first.
    for (case, command) in cases.iter().zip(&commands) {
        let name = container(command);
        let asked = |call: &awman_test_support::fakes::Call| {
            call.argv[0] == "stop" && call.argv.contains(&name)
        };
        let graceful = host.docker.calls().iter().any(asked);
        assert_eq!(graceful, case.3.is_none(), "{case:?}");
    }
    for ((case, session), command) in cases.iter().zip(&sessions).zip(&commands) {
        let (status, code) = case.4;
        let value = until(&host, command, "the command ended", |value| {
            value["status"] == status && value.get("cleanup_status").is_none()
        })
        .await;
        assert_eq!(
            value["result"]["failure"]["code"].as_str(),
            code,
            "{case:?}: {value}"
        );
        assert_eq!(
            value.get("on_restart").and_then(Value::as_str),
            case.2.map(OnRestart::as_str)
        );
        let runs = usize::from(status == "done");
        assert_eq!(launches(&host, command), runs, "{case:?}");
        assert_one_terminal_event(&host, session, command).await;
    }
    assert_eq!(pending(&host).await, 0);
    host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_ends_a_pulled_command_with_its_result_and_event() {
    let mut host = Host::start(
        "daemon::restart_recovery::a_restart_ends_a_pulled_command_with_its_result_and_event",
        Options::default(),
        |_| {},
        |_| {},
    )
    .await;
    let lease = host
        .claim(host.workflow("w1", WORKFLOW))
        .await
        .expect("admitted");
    host.terminal(&lease).await;
    let mut record = host
        .leases()
        .get(&LeaseId::parse(&lease.id).unwrap())
        .unwrap()
        .unwrap();
    host.stop().await;
    // The same lease again, as a daemon that dies leaves it.
    let (store, command) = (store(&host), CommandId::new());
    let session = awman::data::ids::WorkerSessionId::new();
    store
        .insert_session(
            session.as_str(),
            host.seed.to_str().unwrap(),
            &awman_time::Utc::now().to_rfc3339(),
        )
        .unwrap();
    store
        .insert_running_lease_command(
            command.as_str(),
            session.as_str(),
            "exec workflow",
            "[]",
            false,
        )
        .unwrap();
    record.id = LeaseId::new();
    record.job_id = Some(command.to_string());
    record.state = LeaseState::Running;
    record.release = None;
    record.ended_at = None;
    awman::data::worker::lease_store::LeaseStore::open(store.clone())
        .unwrap()
        .insert(&record)
        .unwrap();
    drop(store);
    let runs = host.runs().len();

    boot(&mut host).await;
    host.registered().await;
    let value = view(&host, &command).await;
    assert_eq!(value["status"], "cancelled", "{value}");
    assert_eq!(value["exit_code"], 130);
    assert_eq!(value["result"]["failure"]["code"], "daemon_restarted");
    assert_one_terminal_event(&host, session.as_str(), &command).await;
    host.accepting().await;
    assert_eq!(host.runs().len(), runs);
    host.finish(|_, _| {}).await;
}

/// An automation run's container has the name of its execution, not of its
/// command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_stops_the_agent_of_a_lost_automation_run() {
    let mut host =
        host("daemon::restart_recovery::a_restart_stops_the_agent_of_a_lost_automation_run").await;
    let session = session(&host).await;
    host.stop().await;
    let args = ["--automation", "headless", "--agent", "claude", "say hello"];
    let command = interrupted(&host, &session, "exec prompt", &args, None, None);
    let execution = ExecutionId::new();
    lost_automation_run(&host, &command, &execution);
    let name = format!("awman-profile-{}", execution.as_str());
    let filter = format!("name={name}");
    let listing = ["ps", "-a", "--no-trunc", "--filter", &filter];
    host.docker.on(&listing).stdout(&format!(
        "{name}\t{name}\timage\t2026-01-01 00:00:00 +0000 UTC\n"
    ));

    boot(&mut host).await;
    wait_for_async("the agent is stopped", Duration::from_secs(20), || async {
        let calls = host.docker.calls();
        calls
            .iter()
            .any(|call| call.argv[0] != "ps" && call.argv.contains(&name))
            .then_some(())
    })
    .await;
    assert_eq!(view(&host, &command).await["cleanup_status"], "pending");
    host.docker.on(&listing);
    let value = until(&host, &command, "the cleanup is over", |value| {
        value.get("cleanup_status").is_none()
    })
    .await;
    assert_eq!(value["status"], "error", "{value}");
    assert_eq!(value["result"]["failure"]["code"], "execution_lost");
    assert_eq!(launches(&host, &command), 0);
    assert_one_terminal_event(&host, &session, &command).await;
    host.finish(|_, _| {}).await;
}

/// The command was queued again, and awman died before it stopped the
/// container of the first attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crash_during_recovery_starts_nothing_beside_the_old_container() {
    let mut host = host(
        "daemon::restart_recovery::a_crash_during_recovery_starts_nothing_beside_the_old_container",
    )
    .await;
    let session = session(&host).await;
    host.stop().await;
    let command = interrupted(
        &host,
        &session,
        "exec workflow",
        &["kept.toml", "--agent", "claude"],
        None,
        None,
    );
    {
        let store = store(&host);
        assert!(CommandCleanupStore::new(store.clone())
            .insert(&command, CleanupReason::Restart)
            .is_ok());
        let row = store.get_command(command.as_str()).unwrap().unwrap();
        assert!(store.requeue_interrupted(&row).unwrap());
    }
    listed(&host.docker, &command);

    boot(&mut host).await;
    wait_for_async(
        "the old container is stopped",
        Duration::from_secs(20),
        || async { stopped(&host.docker, &command).then_some(()) },
    )
    .await;
    assert_eq!(view(&host, &command).await["status"], "queued");
    assert_eq!(launches(&host, &command), 0);
    list(&host.docker, &command);
    until(&host, &command, "the command ran again", |value| {
        value["status"] == "done"
    })
    .await;
    assert_eq!(launches(&host, &command), 1);
    host.finish(|_, _| {}).await;
}

/// `docker run` can outlive awman and create its container late.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_that_appears_after_the_first_listing_is_stopped_too() {
    let mut host = host(
        "daemon::restart_recovery::a_container_that_appears_after_the_first_listing_is_stopped_too",
    )
    .await;
    let session = session(&host).await;
    host.stop().await;
    let command = interrupted(
        &host,
        &session,
        "exec prompt",
        &PROMPT,
        Some(OnRestart::Rerun),
        None,
    );
    // The first listing shows nothing, every later one the container.
    list(&host.docker, &command).hold_until_released();
    boot(&mut host).await;
    host.docker.wait_until_held(Duration::from_secs(10));
    listed(&host.docker, &command);
    host.docker.release();
    wait_for_async("it is stopped", Duration::from_secs(20), || async {
        stopped(&host.docker, &command).then_some(())
    })
    .await;
    assert_eq!(launches(&host, &command), 0);
    list(&host.docker, &command);
    until(&host, &command, "the command ran again", |value| {
        value["status"] == "done"
    })
    .await;
    assert_eq!(launches(&host, &command), 1);
    host.finish(|_, _| {}).await;
}

/// `trouble` keeps the runtime from confirming that the container is gone.
async fn only_its_session_waits(id: &'static str, trouble: impl FnOnce(&FakeCli, &CommandId)) {
    let mut host = host(id).await;
    let (held, free) = (session(&host).await, session(&host).await);
    host.stop().await;
    let command = interrupted(&host, &held, "exec prompt", &PROMPT, None, None);
    trouble(&host.docker, &command);

    let started = Instant::now();
    boot(&mut host).await;
    assert!(started.elapsed() < START, "{:?}", started.elapsed());
    assert_eq!(pending(&host).await, 1);
    let refused = wait_for_async("the session is held", Duration::from_secs(40), || async {
        let (code, body) = submit(&host, &held).await;
        (code == 409).then_some(body)
    })
    .await;
    assert_eq!(refused["code"], "session_cleanup_pending", "{refused}");
    let value = view(&host, &command).await;
    assert_eq!(value["status"], "error", "{value}");
    assert_eq!(value["cleanup_status"], "pending", "{value}");
    let (code, other) = submit(&host, &free).await;
    assert!((200..300).contains(&code), "{other}");
    let other = CommandId::parse(other["id"].as_str().unwrap()).unwrap();
    until(&host, &other, "another session works", |value| {
        value["status"] == "done"
    })
    .await;

    // The container goes, and no restart is needed.
    list(&host.docker, &command);
    exists(&host.docker);
    until(&host, &command, "the cleanup is over", |value| {
        value.get("cleanup_status").is_none()
    })
    .await;
    assert_eq!(pending(&host).await, 0);
    let (code, next) = submit(&host, &held).await;
    assert!((200..300).contains(&code), "{next}");
    let next = CommandId::parse(next["id"].as_str().unwrap()).unwrap();
    until(&host, &next, "the session works again", |value| {
        value["status"] == "done"
    })
    .await;
    host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_that_ignores_its_stop_holds_only_its_session() {
    only_its_session_waits(
        "daemon::restart_recovery::a_container_that_ignores_its_stop_holds_only_its_session",
        |docker, command| {
            listed(docker, command);
            let name = container(command);
            exists(docker).stdout(&format!("{name}\t{name}\n"));
            for stop in ["stop", "kill", "rm"] {
                docker
                    .on(&[stop])
                    .ending_with(&[&container(command)])
                    .stderr("permission denied\n")
                    .exit(1);
            }
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runtime_that_answers_no_listing_holds_only_the_session() {
    only_its_session_waits(
        "daemon::restart_recovery::a_runtime_that_answers_no_listing_holds_only_the_session",
        |docker, command| {
            list(docker, command)
                .stderr("Cannot connect to the Docker daemon\n")
                .exit(1);
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runtime_that_hangs_does_not_delay_the_start() {
    let mut host =
        host("daemon::restart_recovery::a_runtime_that_hangs_does_not_delay_the_start").await;
    let session = session(&host).await;
    host.stop().await;
    let command = interrupted(
        &host,
        &session,
        "exec prompt",
        &PROMPT,
        Some(OnRestart::Rerun),
        None,
    );
    list(&host.docker, &command).hold_until_released();

    let started = Instant::now();
    boot(&mut host).await;
    assert!(started.elapsed() < START, "{:?}", started.elapsed());
    assert_eq!(pending(&host).await, 1);
    assert_eq!(view(&host, &command).await["status"], "queued");
    assert_eq!(launches(&host, &command), 0);

    host.docker.release();
    until(&host, &command, "the command ran again", |value| {
        value["status"] == "done"
    })
    .await;
    assert_eq!(launches(&host, &command), 1);
    assert_eq!(pending(&host).await, 0);
    host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_restart_is_checked_when_a_command_is_sent() {
    let host = host("daemon::restart_recovery::on_restart_is_checked_when_a_command_is_sent").await;
    let session = session(&host).await;
    let post = |path: &'static str, body: Value| {
        let host = &host;
        async move {
            host.api()
                .request("POST", path, Some(&host.key), None, Some(body))
                .await
        }
    };
    let automation = ["--automation", "headless", "--agent", "claude", "hi"];
    for command in [
        json!({"subcommand":"exec prompt","args":PROMPT,"on_restart":"sometimes"}),
        json!({"subcommand":"exec prompt","args":automation,"on_restart":"rerun"}),
        json!({"subcommand":"exec prompt","args":PROMPT,"on_restart":"rerun","lease_epoch":1}),
    ] {
        let mut sent = command.clone();
        sent["session_id"] = json!(session);
        let (code, body) = post("/v1/worker/commands", sent).await;
        assert_eq!(code, 400, "{command}: {body}");
        let run = json!({"session":{"session_type":"local","workdir":host.seed},"command":command});
        let (code, body) = post("/v1/worker/runs", run).await;
        assert_eq!(code, 400, "{command}: {body}");
    }
    let sent =
        json!({"session_id":session,"subcommand":"exec prompt","args":PROMPT,"on_restart":"rerun"});
    let (code, created) = post("/v1/worker/commands", sent).await;
    assert!((200..300).contains(&code), "{created}");
    let command = CommandId::parse(created["id"].as_str().unwrap()).unwrap();
    let value = until(&host, &command, "the command ended", |value| {
        value["status"] == "done"
    })
    .await;
    assert_eq!(value["on_restart"], "rerun", "{value}");
    host.finish(|_, _| {}).await;
}

fn alive(process: &mut awman_test_support::OwnedChild) -> bool {
    process.try_exit().is_none()
}

/// awman was killed while its `docker run` lived on. That process can still
/// create the container after every listing, whatever ended the command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runtime_client_that_outlived_awman_is_ended_before_its_session_is_free() {
    let mut host = host(
        "daemon::restart_recovery::a_runtime_client_that_outlived_awman_is_ended_before_its_session_is_free",
    )
    .await;
    let (one, two) = (session(&host).await, session(&host).await);
    host.stop().await;
    let restarted = interrupted(&host, &one, "exec prompt", &PROMPT, None, None);
    let leased = interrupted(&host, &two, "exec prompt", &PROMPT, None, Some(1));
    CommandCleanupStore::new(store(&host))
        .insert(&leased, CleanupReason::LeaseEnded)
        .unwrap();
    // One with the same arguments that is not the runtime's CLI.
    let other = host
        .s
        .install_fake(crate::support::fake_cli_exe(), "bystander");
    let run = |cli: &FakeCli, command: &CommandId, held: usize| {
        cli.on(&["run"]).hold_until_released();
        let name = container(command);
        let client = host.s.command(cli.exe());
        let client = client
            .args(["run", "--rm", "--name", &name, "image"])
            .spawn();
        awman_test_support::wait_for("the client runs", Duration::from_secs(20), || {
            let calls = cli.calls();
            (calls.iter().filter(|call| call.held).count() >= held).then_some(())
        });
        client
    };
    let mut clients = [
        run(&host.docker, &restarted, 1),
        run(&host.docker, &leased, 2),
    ];
    let mut bystander = run(&other, &restarted, 1);

    boot(&mut host).await;
    for (command, client) in [&restarted, &leased].into_iter().zip(&mut clients) {
        until(&host, command, "the cleanup is over", |value| {
            value.get("cleanup_status").is_none()
        })
        .await;
        let exit = client.try_exit().expect("the client lives on");
        assert!(!exit.success());
    }
    assert!(alive(&mut bystander), "another program was ended");
    bystander.kill_and_reap();
    host.finish(|_, _| {}).await;
}

/// awman started again with another Docker, which knows nothing of the
/// container.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_endpoint_that_a_command_ran_in_frees_its_session() {
    let mut host =
        host("daemon::restart_recovery::only_the_endpoint_that_a_command_ran_in_frees_its_session")
            .await;
    let identity = ["info", "--format", "{{.ID}}"];
    host.docker.on(&identity).stdout("first\n");
    let session = session(&host).await;
    let (code, sent) = submit(&host, &session).await;
    assert!((200..300).contains(&code), "{sent}");
    let done = CommandId::parse(sent["id"].as_str().unwrap()).unwrap();
    until(&host, &done, "the command ended", |v| v["status"] == "done").await;
    host.stop().await;
    let rows = CommandCleanupStore::new(store(&host));
    let recorded = rows.runtime_of(&done).unwrap().unwrap();
    assert_eq!(
        (recorded.name.as_str(), recorded.endpoint.as_deref()),
        ("docker", Some("docker:first"))
    );
    let command = interrupted(&host, &session, "exec prompt", &PROMPT, None, None);
    rows.record_runtime(&command, &recorded).unwrap();

    // Observe through the connection opened while the daemon was stopped.
    // Reopening on each poll also migrates the schema and needs a writer lock.
    let refused = || {
        let row = rows.get(&command);
        row.unwrap().expect("the row stays").last_error
    };
    host.docker.on(&identity).stdout("second\n");
    boot(&mut host).await;
    let error = wait_for_async("it is not confirmed", Duration::from_secs(20), || async {
        refused()
    })
    .await;
    assert!(
        error.contains("docker:first") && error.contains("docker:second"),
        "{error}"
    );
    let (code, body) = submit(&host, &session).await;
    assert_eq!(
        (code, &body["code"]),
        (409, &json!("session_cleanup_pending"))
    );

    // Neither when it can't be asked for its identity.
    host.docker.on(&identity).stderr("no answer\n").exit(1);
    wait_for_async("it is not confirmed", Duration::from_secs(20), || async {
        refused().filter(|error| error.contains("could not be identified"))
    })
    .await;
    host.docker.on(&identity).stdout("first\n");
    until(&host, &command, "the cleanup is over", |value| {
        value.get("cleanup_status").is_none()
    })
    .await;
    drop(rows);
    host.finish(|_, _| {}).await;
}

/// The profile of a lost run knows where it ran, and says that this isn't it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_profile_that_is_still_held_keeps_its_session_held() {
    use crate::command::settings_profiles::lost_profile_run;
    let mut host = host(
        "daemon::restart_recovery::a_settings_profile_that_is_still_held_keeps_its_session_held",
    )
    .await;
    let identity = ["info", "--format", "{{.ID}}"];
    let session = session(&host).await;
    host.stop().await;
    let args = ["--automation", "headless", "--agent", "claude", "say hello"];
    let command = interrupted(&host, &session, "exec prompt", &args, None, None);
    let execution = lost_profile_run(&host.s, &host.seed, "docker:first").await;
    lost_automation_run(&host, &command, &execution);
    let rows = CommandCleanupStore::new(store(&host));

    host.docker.on(&identity).stdout("second\n");
    boot(&mut host).await;
    wait_for_async("the profile is held", Duration::from_secs(20), || async {
        let row = rows.get(&command);
        let error = row.unwrap().expect("the row stays").last_error;
        error.filter(|error| error.contains("settings profile"))
    })
    .await;
    let (code, body) = submit(&host, &session).await;
    assert_eq!(
        (code, &body["code"]),
        (409, &json!("session_cleanup_pending"))
    );
    host.docker.on(&identity).stdout("first\n");
    until(&host, &command, "the cleanup is over", |value| {
        value.get("cleanup_status").is_none()
    })
    .await;
    drop(rows);
    host.finish(|_, _| {}).await;
}

/// The agent failed by itself, and its container stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_command_holds_its_session_until_its_container_is_gone() {
    let mut host = host(
        "daemon::restart_recovery::a_failed_command_holds_its_session_until_its_container_is_gone",
    )
    .await;
    let observer = database(&host);
    let session = session(&host).await;
    host.docker.on(&["run"]).stderr("lost\n").exit(125);
    host.docker
        .on(&["ps", "-a", "--no-trunc", "--filter"])
        .stderr("Cannot connect to the Docker daemon\n")
        .exit(1);
    let (code, sent) = submit(&host, &session).await;
    assert!((200..300).contains(&code), "{sent}");
    let command = CommandId::parse(sent["id"].as_str().unwrap()).unwrap();
    let value = until(&host, &command, "the command ended", |value| {
        value["status"] == "error"
    })
    .await;
    assert_eq!(value["cleanup_status"], "pending", "{value}");
    // A submit before the first stop has failed is accepted and queued, so
    // wait for that failure in the record and submit once.
    wait_for_async("a stop has failed", Duration::from_secs(20), || async {
        let stuck = observer.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT COALESCE(MAX(stuck), 0) FROM command_cleanups",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        });
        (stuck.unwrap() == 1).then_some(())
    })
    .await;
    let (code, body) = submit(&host, &session).await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["code"], "session_cleanup_pending", "{body}");
    host.docker.on(&["ps", "-a", "--no-trunc", "--filter"]);
    until(&host, &command, "the cleanup is over", |value| {
        value.get("cleanup_status").is_none()
    })
    .await;

    // That it may be left can't be recorded: then the command does not end
    // before a restart has recorded it.
    let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON command_cleanups \
                  BEGIN SELECT RAISE(ABORT, 'refused'); END";
    sql(&host, refuse);
    let (code, sent) = wait_for_async("the session is free", Duration::from_secs(20), || async {
        Some(submit(&host, &session).await).filter(|(code, _)| *code != 409)
    })
    .await;
    assert!((200..300).contains(&code), "{sent}");
    let command = CommandId::parse(sent["id"].as_str().unwrap()).unwrap();
    let completion = paths(&host).command_completion_path(&session, command.as_str());
    wait_for_async("its end is kept", Duration::from_secs(20), || async {
        completion.exists().then_some(())
    })
    .await;
    assert_eq!(view(&host, &command).await["status"], "running");
    host.stop().await;
    sql(&host, "DROP TRIGGER refuse");
    boot(&mut host).await;
    let value = until(&host, &command, "the command ended", |value| {
        value["status"] == "error" && value.get("cleanup_status").is_none()
    })
    .await;
    assert_ne!(value["result"]["failure"]["code"], "execution_lost");
    assert_eq!(launches(&host, &command), 1);
    drop(observer);
    host.finish(|_, _| {}).await;
}

/// What is wrong with one command never keeps the daemon from starting. Here
/// one has two different ends: none of them is guessed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_with_two_ends_is_left_alone_and_the_daemon_starts() {
    let mut host = host(
        "daemon::restart_recovery::a_command_with_two_ends_is_left_alone_and_the_daemon_starts",
    )
    .await;
    let (one, two) = (session(&host).await, session(&host).await);
    host.stop().await;
    let args = ["--automation", "headless", "--agent", "claude", "say hello"];
    let command = interrupted(&host, &one, "exec prompt", &args, None, None);
    let execution = ExecutionId::new();
    lost_automation_run(&host, &command, &execution);
    // Its result does not say the same as its execution.
    let end = |verified: bool| {
        json!({"execution_id": execution, "native_session_id": null, "last_turn_id": null,
            "native_start_mode": "default", "workspace_access": "read_write",
            "status_support": "none", "completion_verified": verified,
            "output_status": "complete", "cleanup_status": "complete"})
    };
    let (ended, saved) = (end(false), json!({"automation": end(true)}));
    sql(
        &host,
        &format!(
            "UPDATE commands SET result = '{saved}' WHERE id = '{command}'; \
             UPDATE agent_executions SET final_assurance_json = '{ended}', \
             launch_phase = 'ended', ended_at = created_at WHERE execution_id = '{execution}'"
        ),
    );
    boot(&mut host).await;
    assert_eq!(launches(&host, &command), 0);
    let (code, sent) = submit(&host, &two).await;
    assert!((200..300).contains(&code), "{sent}");
    let next = CommandId::parse(sent["id"].as_str().unwrap()).unwrap();
    until(&host, &next, "the session works", |v| v["status"] == "done").await;
    assert_eq!(launches(&host, &command), 0);
    host.finish(|_, _| {}).await;
}

/// The files and rows of a command can be damaged too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_records_of_a_command_end_only_that_command() {
    let mut host =
        host("daemon::restart_recovery::damaged_records_of_a_command_end_only_that_command").await;
    let (one, two) = (session(&host).await, session(&host).await);
    host.stop().await;
    // It may have ended before awman stopped, so it is not run again.
    let workflow = ["kept.toml", "--agent", "claude"];
    let unreadable = interrupted(&host, &one, "exec workflow", &workflow, None, None);
    let completion = paths(&host).command_completion_path(&one, unreadable.as_str());
    std::fs::write(&completion, "{ torn").unwrap();
    let args = ["--automation", "headless", "--agent", "claude", "say hello"];
    let missing = interrupted(&host, &two, "exec prompt", &args, None, None);
    lost_automation_run(&host, &missing, &ExecutionId::new());
    sql(
        &host,
        &format!("PRAGMA foreign_keys = OFF; DELETE FROM commands WHERE id = '{missing}'"),
    );

    boot(&mut host).await;
    let value = until(&host, &unreadable, "the command ended", |value| {
        value["status"] == "error" && value.get("cleanup_status").is_none()
    })
    .await;
    assert_eq!(value["result"]["failure"]["code"], "execution_lost");
    assert_eq!(launches(&host, &unreadable), 0);
    assert!(!completion.exists());
    let aside = completion.with_extension("json.unreadable");
    assert_eq!(std::fs::read_to_string(aside).unwrap(), "{ torn");
    for session in [&one, &two] {
        let (code, sent) = submit(&host, session).await;
        assert!((200..300).contains(&code), "{sent}");
        let next = CommandId::parse(sent["id"].as_str().unwrap()).unwrap();
        until(&host, &next, "the session works", |v| v["status"] == "done").await;
    }
    host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_goes_on_after_its_finished_steps() {
    let id = "daemon::restart_recovery::a_workflow_goes_on_after_its_finished_steps";
    goes_on_after_its_finished_steps(id, "resume").await;
}

/// `recreate` was about what was there before the command first ran, never
/// about the command's own work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_sent_with_recreate_keeps_its_own_worktree() {
    let id = "daemon::restart_recovery::a_workflow_sent_with_recreate_keeps_its_own_worktree";
    goes_on_after_its_finished_steps(id, "recreate").await;
}

async fn goes_on_after_its_finished_steps(id: &'static str, on_existing_worktree: &str) {
    let mut host = host(id).await;
    let steps = "[[steps]]\nname = \"one\"\nprompt = \"first part\"\n\n\
                 [[steps]]\nname = \"two\"\ndepends_on = [\"one\"]\nprompt = \"second part\"\n";
    std::fs::write(host.seed.join("steps.toml"), steps).unwrap();
    let args = [
        "steps.toml",
        "--agent",
        "claude",
        "--on-existing-worktree",
        on_existing_worktree,
    ];
    let session = session(&host).await;
    // A run leaves its worktree and its state behind. It is changed to what is
    // saved when awman dies between the two steps.
    let body = json!({"session_id": session, "subcommand": "exec workflow", "args": args});
    host.docker.on(&["run"]).hold_until_released();
    let commands = "/v1/worker/commands";
    let running = &host;
    let ask = |path: String, body| async move {
        let request = running
            .api()
            .request("POST", &path, Some(&running.key), None, body);
        let (code, answer) = request.await;
        assert!((200..300).contains(&code), "{answer}");
        answer
    };
    let sent = ask(commands.into(), Some(body)).await;
    let first = CommandId::parse(sent["id"].as_str().unwrap()).unwrap();
    wait_for_async("the first step runs", Duration::from_secs(20), || async {
        let calls = host.docker.calls();
        calls.iter().any(|call| call.held).then_some(())
    })
    .await;
    ask(format!("{commands}/{first}/cancel"), None).await;
    host.docker.release();
    until(&host, &first, "the command ended", |v| {
        v["status"] == "cancelled" && v.get("cleanup_status").is_none()
    })
    .await;
    host.stop().await;
    let worktrees = host.s.awman_home().join("worktrees");
    let repository = std::fs::read_dir(worktrees).unwrap().next().unwrap();
    let worktree = repository.unwrap().path().join("awman-steps");
    let states = WorkflowStateStore::at_git_root(&worktree);
    let mut saved = states.load_for_key(None, "workflow").unwrap().unwrap();
    saved.set_status("one", StepState::Succeeded);
    saved.set_status("two", StepState::Pending);
    states.save(&saved).unwrap();
    host.docker.on(&["run"]).stdout("done\n");
    let command = interrupted(&host, &session, "exec workflow", &args, None, None);
    let state = paths(&host).command_workflow_state_path(&session, command.as_str());
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    let marker = state.with_file_name("worktree.path");
    std::fs::write(marker, worktree.to_str().unwrap()).unwrap();

    boot(&mut host).await;
    until(&host, &command, "the command ended", |v| {
        v["status"] == "done"
    })
    .await;
    assert_eq!(launches(&host, &command), 1);
    let log = paths(&host).command_log_path(&session, command.as_str());
    let log = std::fs::read_to_string(log).unwrap();
    assert!(log.contains("(1/2 steps completed)"), "{log}");
    assert!(log.contains("two → succeeded"), "{log}");
    assert!(!log.contains("one → running"), "{log}");
    host.finish(|_, _| {}).await;
}
