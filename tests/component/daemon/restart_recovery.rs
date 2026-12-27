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
use awman::data::ids::{CommandId, LeaseId};
use awman::data::worker::{
    lease_store::LeaseStore,
    owner_leases::{OwnerLease, OwnerLeaseState},
    LeaseState,
};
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
    Arc::new(SqliteSessionStore::open_from_paths(&paths(host)).unwrap())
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
            expires_at: chrono::Utc::now() + Duration::from_secs(600),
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

fn terminal_events(host: &Host, session: &str, command: &CommandId) -> usize {
    paths(host)
        .read_command_events(session, command.as_str())
        .iter()
        .filter(|event| matches!(event.payload, EventPayload::Done))
        .count()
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
        assert_eq!(terminal_events(&host, session, command), 1, "{case:?}");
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
            &chrono::Utc::now().to_rfc3339(),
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
    assert_eq!(terminal_events(&host, session.as_str(), &command), 1);
    host.accepting().await;
    assert_eq!(host.runs().len(), runs);
    host.finish(|_, _| {}).await;
}

/// An automation run's container has the name of its execution, not of its
/// command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_stops_the_agent_of_a_lost_automation_run() {
    use awman::command::automation::{controller::AutomationHost, launch::HeadlessRun};
    use awman::data::automation::{AutomationState, StatusSource, StatusSupport};
    use awman::data::automation_records::{AutomationSnapshot, ExecutionProfileBinding};
    use awman::data::automation_store::AutomationStore;
    use awman::data::ids::ExecutionId;
    let mut host =
        host("daemon::restart_recovery::a_restart_stops_the_agent_of_a_lost_automation_run").await;
    let session = session(&host).await;
    host.stop().await;
    let args = ["--automation", "headless", "--agent", "claude", "say hello"];
    let command = interrupted(&host, &session, "exec prompt", &args, None, None);
    let execution = ExecutionId::new();
    {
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
                store: AutomationStore::open(store(&host)).unwrap(),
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
    }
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
    assert_eq!(terminal_events(&host, &session, &command), 1);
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
