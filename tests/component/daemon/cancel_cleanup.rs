//! A cancelled run whose agent could not be stopped: what the daemon reports,
//! what it keeps for the next start, and that the next start works.
#![cfg(unix)]
use super::lease_exec::{Host, Options, Terminal};
use super::support::Api;
use awman::command::commands::api_server::owned_runtime::command_container_prefix;
use awman::data::command_cleanups::CommandCleanupStore;
use awman::data::ids::CommandId;
use awman_test_support::fakes::FakeCli;
use awman_test_support::wait_for_async;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const STEP: &str = r#"
[[steps]]
name = "only"
prompt = "work"
"#;

const TEARDOWN: &str = r#"
[[teardown]]
type = "run_shell"
command = "echo kept-teardown-marker"
"#;

/// Agents run until their stop; phase containers and their steps succeed.
fn held_agent(docker: &FakeCli) {
    docker.on(&["run"]).hold_until_released();
    docker.on(&["run", "-d"]).stdout("feedfacefeedface\n");
    docker.on(&["exec"]).stdout("phase step finished\n");
}

/// The runtime refuses to stop the held agent and still lists it as running.
/// Its `run` process ends, so the stop is not repeated until its deadline.
fn refuse_stops(docker: &FakeCli) {
    let run = docker.wait_until_held(Duration::from_secs(10));
    let name = run.argv.iter().position(|arg| arg == "--name").unwrap() + 1;
    let name = &run.argv[name];
    docker
        .on(&["stop"])
        .stderr("permission denied\n")
        .exit(1)
        .touch(&docker.dir().join("release"));
    docker.on(&["rm"]).stderr("container is running\n").exit(1);
    docker.on(&["ps"]).stdout(&format!(
        "0123456789abcdef\t{name}\timage\t2026-01-01 00:00:00 +0000 UTC\n"
    ));
}

/// The agent is gone and the runtime works again.
fn recover(docker: &FakeCli) {
    docker.on(&["stop"]);
    docker.on(&["rm"]);
    docker.on(&["ps"]);
}

/// Every cleanup recipe saved under `dir`.
fn recipes(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .flat_map(|entry| match entry.file_type().unwrap() {
            kind if kind.is_dir() => recipes(&entry.path()),
            _ if entry.file_name() == "cleanup.json" => vec![entry.path()],
            _ => vec![],
        })
        .collect()
}

fn teardowns(docker: &FakeCli) -> usize {
    let calls = docker.calls();
    calls
        .iter()
        .filter(|call| call.argv[0] == "exec")
        .filter(|call| call.argv.iter().any(|a| a.contains("kept-teardown-marker")))
        .count()
}

async fn restart(host: &mut Host) {
    host.stop().await;
    host.server = Some(Api::restart_with_config(&host.s, host.config.clone()).await);
}

async fn post(host: &Host, path: &str, body: Value) -> Value {
    let (code, value) = host
        .api()
        .request("POST", path, Some(&host.key), None, Some(body))
        .await;
    assert!((200..300).contains(&code), "{path}: {code} {value}");
    value
}

async fn until(host: &Host, path: &str, field: &str, wanted: &str) -> Value {
    wait_for_async(
        &format!("{field} is {wanted}"),
        Duration::from_secs(12),
        || async {
            let (_, value) = host.api().get(path, Some(&host.key)).await;
            (value[field] == wanted).then_some(value)
        },
    )
    .await
}

/// A workflow cancelled beside an agent that can't be stopped, its session
/// asked to close. Returns the session's path.
async fn cancelled_beside_a_live_agent(id: &'static str) -> (Host, String) {
    let (host, session_path, ()) = cancelled_beside(id, |_, _| ()).await;
    (host, session_path)
}

/// [`cancelled_beside_a_live_agent`]; `before_cancel` gets the command's id
/// while the command runs.
async fn cancelled_beside<T>(
    id: &'static str,
    before_cancel: impl FnOnce(&Host, &str) -> T,
) -> (Host, String, T) {
    let host = Host::start(
        id,
        Options {
            pull: false,
            push_sessions: true,
            ..Options::default()
        },
        |_| {},
        held_agent,
    )
    .await;
    std::fs::write(host.seed.join("kept.toml"), format!("{STEP}{TEARDOWN}")).unwrap();
    let created = post(
        &host,
        "/v1/worker/sessions",
        json!({"session_type":"local","workdir":host.seed}),
    )
    .await;
    let session = created["id"].as_str().unwrap().to_owned();
    let session_path = format!("/v1/worker/sessions/{session}");
    until(&host, &session_path, "setup_status", "ready").await;
    let created = post(
        &host,
        "/v1/worker/commands",
        json!({"session_id":session,"subcommand":"exec workflow",
            "args":["kept.toml","--agent","claude"]}),
    )
    .await;
    let command = format!("/v1/worker/commands/{}", created["id"].as_str().unwrap());
    let kept = before_cancel(&host, created["id"].as_str().unwrap());

    refuse_stops(&host.docker);
    post(&host, &format!("{command}/cancel"), json!({})).await;
    let cancelled = until(&host, &command, "status", "cancelled").await;
    assert_eq!(cancelled["cleanup_status"], "pending", "{cancelled}");
    assert_eq!(teardowns(&host.docker), 0, "teardown ran beside the agent");
    assert_eq!(recipes(host.s.root()).len(), 1);
    // The session stays until the kept teardown has used its workspace.
    let (_, closing) = host
        .api()
        .request("DELETE", &session_path, Some(&host.key), None, None)
        .await;
    assert_eq!(closing["status"], "closing", "{closing}");
    (host, session_path, kept)
}

async fn teardown_ran_and_the_session_closed(host: Host, session_path: &str) {
    until(&host, session_path, "status", "closed").await;
    assert_eq!(teardowns(&host.docker), 1);
    assert_eq!(recipes(host.s.root()), Vec::<PathBuf>::new());
    host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_teardown_a_cancel_skipped_runs_once_its_agent_is_gone() {
    let (host, session_path) = cancelled_beside_a_live_agent(
        "daemon::cancel_cleanup::the_teardown_a_cancel_skipped_runs_once_its_agent_is_gone",
    )
    .await;
    recover(&host.docker);
    teardown_ran_and_the_session_closed(host, &session_path).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_start_runs_the_teardown_a_cancel_skipped_beside_a_live_agent() {
    let (mut host, session_path) = cancelled_beside_a_live_agent(
        "daemon::cancel_cleanup::the_next_start_runs_the_teardown_a_cancel_skipped_beside_a_live_agent",
    )
    .await;
    restart(&mut host).await;
    assert_eq!(teardowns(&host.docker), 0, "teardown ran beside the agent");
    recover(&host.docker);
    teardown_ran_and_the_session_closed(host, &session_path).await;
}

/// How often the runtime was asked for the containers of `command`.
fn listings(docker: &FakeCli, command: &CommandId) -> usize {
    let filter = format!("name={}", command_container_prefix(command.as_str()));
    let calls = docker.calls();
    calls
        .iter()
        .filter(|call| call.argv[0] == "ps" && call.argv.contains(&filter))
        .count()
}

/// While a command's own code runs, it can launch another container after any
/// listing. An empty one then ends neither the cleanup nor the wait of the
/// teardown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cleanup_waits_for_the_commands_own_code_and_not_only_for_its_containers() {
    // What the command's thread holds for as long as it runs. Held from
    // before the cancel, so that no try of the cleanup is ever without it.
    let (host, session_path, running) = cancelled_beside(
        "daemon::cancel_cleanup::a_cleanup_waits_for_the_commands_own_code_and_not_only_for_its_containers",
        |host, command| host.api().api.runtime.worker().command_cancels.enter(command),
    )
    .await;
    let worker = host.api().api.runtime.worker();
    let rows = CommandCleanupStore::new(worker.store.clone());
    let command = rows.list().unwrap().remove(0).command_id;
    recover(&host.docker);

    let before = listings(&host.docker, &command);
    wait_for_async(
        "the cleanup is over or was tried again",
        Duration::from_secs(20),
        || async {
            let over = rows.get(&command).unwrap().is_none();
            (over || listings(&host.docker, &command) >= before + 4).then_some(())
        },
    )
    .await;
    assert!(
        rows.get(&command).unwrap().is_some(),
        "the cleanup ended while the command's code could still launch"
    );
    assert_eq!(teardowns(&host.docker), 0, "teardown ran beside the code");
    let (_, session) = host.api().get(&session_path, Some(&host.key)).await;
    assert_eq!(session["status"], "closing", "{session}");

    drop(running);
    teardown_ran_and_the_session_closed(host, &session_path).await;
    assert!(rows.get(&command).unwrap().is_none());
}

/// Turn the worker feature off or on in the running daemon.
async fn switch_worker(host: &Host, enabled: bool) {
    let env = crate::support::env_snapshot(&host.s);
    let file = awman::data::config::file::global_config_path(&env).unwrap();
    let mut config: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    config["daemon"]["features"]["worker"]["enabled"] = json!(enabled);
    std::fs::write(&file, serde_json::to_vec(&config).unwrap()).unwrap();
    let owner = host.api().serve_owner_on_private_address(&host.s).await;
    let (code, body) = host
        .api()
        .request_at(
            &owner.base,
            "POST",
            "/v1/config/reload",
            None,
            None,
            Some(json!({})),
        )
        .await;
    assert_eq!(code, 200, "{body}");
    let wanted = if enabled { "on" } else { "off" };
    wait_for_async("the worker switched", Duration::from_secs(20), || async {
        let (_, status) = host
            .api()
            .request_at(&owner.base, "GET", "/v1/status", None, None, None)
            .await;
        (status["features"]["worker"]["state"] == wanted).then_some(())
    })
    .await;
    owner.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_of_the_worker_keeps_the_skipped_teardown_waiting() {
    let (host, session_path) = cancelled_beside_a_live_agent(
        "daemon::cancel_cleanup::a_restart_of_the_worker_keeps_the_skipped_teardown_waiting",
    )
    .await;
    switch_worker(&host, false).await;
    switch_worker(&host, true).await;
    assert_eq!(teardowns(&host.docker), 0, "teardown ran beside the agent");
    recover(&host.docker);
    teardown_ran_and_the_session_closed(host, &session_path).await;
}

/// Claim a lease and cancel it while its agent runs, as its owner through the
/// daemon or as the work server.
async fn cancel_lease(host: &Host, by_owner: bool, stop: impl FnOnce(&FakeCli)) -> Terminal {
    let lease = host
        .claim(host.workflow("w1", STEP))
        .await
        .expect("admitted");
    host.docker.wait_until_held(Duration::from_secs(10));
    stop(&host.docker);
    if by_owner {
        let id = awman::data::ids::LeaseId::parse(&lease.id).unwrap();
        let record = host.leases().get(&id).unwrap().unwrap();
        let job = record.job_id.unwrap();
        post(
            host,
            &format!("/v1/worker/commands/{job}/cancel"),
            json!({}),
        )
        .await;
    } else {
        host.wsp
            .server()
            .request_cancel(&lease.server_lease_id, "stop this work");
    }
    host.terminal(&lease).await
}

/// The failed stop is in the release, and nothing is kept that the next start
/// can't use: a lease has no teardown and its session is closed.
async fn a_stuck_lease_is_reported_and_the_worker_starts_again(id: &'static str, by_owner: bool) {
    let mut host = Host::start(id, Options::default(), |_| {}, held_agent).await;
    let terminal = cancel_lease(&host, by_owner, refuse_stops).await;
    let release = terminal.release.expect("released");
    let message = release["message"].as_str().unwrap();
    assert!(
        message.contains("the job's containers could not be stopped"),
        "{release}"
    );
    assert_eq!(
        message.contains("cancelled by its owner"),
        by_owner,
        "{release}"
    );

    assert_eq!(recipes(host.s.root()), Vec::<PathBuf>::new());

    recover(&host.docker);
    restart(&mut host).await;
    host.registered().await;
    host.accepting().await;
    host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_lease_cancelled_by_its_owner_is_reported_and_the_worker_starts_again() {
    a_stuck_lease_is_reported_and_the_worker_starts_again(
        "daemon::cancel_cleanup::a_stuck_lease_cancelled_by_its_owner_is_reported_and_the_worker_starts_again",
        true,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_lease_cancelled_by_the_server_is_reported_and_the_worker_starts_again() {
    a_stuck_lease_is_reported_and_the_worker_starts_again(
        "daemon::cancel_cleanup::a_stuck_lease_cancelled_by_the_server_is_reported_and_the_worker_starts_again",
        false,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_whose_agent_stops_reports_no_failed_stop() {
    let host = Host::start(
        "daemon::cancel_cleanup::a_lease_whose_agent_stops_reports_no_failed_stop",
        Options::default(),
        |_| {},
        held_agent,
    )
    .await;
    let terminal = cancel_lease(&host, true, |docker| {
        docker.on(&["stop"]).touch(&docker.dir().join("release"));
    })
    .await;
    let release = terminal.release.expect("released");
    assert_eq!(
        release["message"], "worker job cancelled by its owner",
        "{release}"
    );
    assert_eq!(recipes(host.s.root()), Vec::<PathBuf>::new());
    host.finish(|_, _| {}).await;
}
