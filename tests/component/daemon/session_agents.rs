//! `agents` on session creation: which images setup prepares, and which
//! lists are refused before anything is cloned.
#![cfg(unix)]
use super::lease_exec::{Host, Options};
use awman_test_support::fakes::Call;
use awman_test_support::wait_for_async;
use serde_json::{json, Value};
use std::time::Duration;

const SESSIONS: &str = "/v1/worker/sessions";
/// The agent of a session that names none.
const DEFAULT: &str = "claude";
/// Built-in agents a session can name instead. One more name here is all that
/// another built-in agent needs.
const NAMED: &[&str] = &["codex", "opencode"];

/// A daemon whose allowed checkout has a recipe for the default agent and for
/// every agent of [`NAMED`]. `broken`'s image can't be built: its recipe is a
/// link out of the checkout, which no build follows.
async fn host(id: &'static str, broken: Option<&str>) -> Host {
    let options = Options {
        pull: false,
        push_sessions: true,
        ..Options::default()
    };
    let host = Host::start(id, options, |_| {}, |_| {}).await;
    let dir = host.seed.join(".awman");
    std::fs::create_dir_all(&dir).unwrap();
    for agent in NAMED.iter().chain([&DEFAULT]) {
        let recipe = dir.join(format!("Dockerfile.{agent}"));
        let file = if broken == Some(*agent) {
            let outside = host.s.work().join("outside");
            std::os::unix::fs::symlink(&outside, &recipe).unwrap();
            outside
        } else {
            recipe
        };
        std::fs::write(file, "FROM awman-seed:latest\nRUN echo agent\n").unwrap();
    }
    host
}

async fn create(host: &Host, body: Value) -> (u16, Value) {
    host.api()
        .request("POST", SESSIONS, Some(&host.key), None, Some(body))
        .await
}

async fn local(host: &Host, agents: Option<Value>) -> Value {
    let mut body = json!({"session_type": "local", "workdir": host.seed});
    if let Some(agents) = &agents {
        body["agents"] = agents.clone();
    }
    let (status, created) = create(host, body).await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created.get("agents"), agents.as_ref(), "{created}");
    let record = set_up(host, &created).await;
    assert_eq!(record.get("agents"), agents.as_ref(), "{record}");
    record
}

/// The session's record once its setup has ended.
async fn set_up(host: &Host, created: &Value) -> Value {
    let path = format!("{SESSIONS}/{}", created["id"].as_str().unwrap());
    wait_for_async("session setup", Duration::from_secs(30), || async {
        let (_, session) = host.api().get(&path, Some(&host.key)).await;
        matches!(session["setup_status"].as_str(), Some("ready" | "failed")).then_some(session)
    })
    .await
}

/// The Docker calls that have to do with `agent`'s image.
fn calls_for(host: &Host, agent: &str) -> Vec<Call> {
    let mut calls = host.docker.calls();
    calls.retain(|call| {
        let image = |arg: &String| arg.ends_with(&format!("-{agent}:latest"));
        call.argv.iter().any(image)
    });
    calls
}

fn builds(calls: &[Call]) -> usize {
    calls.iter().filter(|call| call.argv[0] == "build").count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_prepares_the_named_agents_and_never_the_default_one() {
    let host = host(
        "daemon::session_agents::setup_prepares_the_named_agents_and_never_the_default_one",
        Some(DEFAULT),
    )
    .await;
    for (index, agent) in NAMED.iter().enumerate() {
        let session = local(&host, Some(json!([agent]))).await;
        assert_eq!(session["setup_status"], "ready", "{agent}: {session}");
        assert_eq!(builds(&calls_for(&host, agent)), 1, "{agent}");
        for other in &NAMED[index + 1..] {
            assert!(calls_for(&host, other).is_empty(), "{agent}: {other}");
        }
    }
    let session = local(&host, Some(json!(NAMED))).await;
    assert_eq!(session["setup_status"], "ready", "{session}");
    assert!(calls_for(&host, DEFAULT).is_empty());

    // Without the field it is the default agent's image, as before.
    let session = local(&host, None).await;
    assert_eq!(session["setup_status"], "failed", "{session}");
    let error = session["setup_error"]["message"].as_str().unwrap();
    assert!(error.contains(&format!("Dockerfile.{DEFAULT}")), "{error}");
    host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn any_named_agent_without_an_image_fails_setup() {
    let last = *NAMED.last().unwrap();
    let host = host(
        "daemon::session_agents::any_named_agent_without_an_image_fails_setup",
        Some(last),
    )
    .await;
    let session = local(&host, Some(json!(NAMED))).await;
    assert_eq!(session["setup_status"], "failed", "{session}");
    let error = &session["setup_error"];
    assert_eq!(error["stage"], "ready", "{session}");
    assert!(error["message"].as_str().unwrap().contains(last), "{error}");
    let session = local(&host, Some(json!([NAMED[0]]))).await;
    assert_eq!(session["setup_status"], "ready", "{session}");
    host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_that_cannot_be_prepared_is_refused_before_the_clone() {
    let host = host(
        "daemon::session_agents::a_list_that_cannot_be_prepared_is_refused_before_the_clone",
        None,
    )
    .await;
    let remote = json!({"session_type": "remote", "repo_url": host.url, "branch": "work/1",
        "merge_refs": ["main"]});
    let local = json!({"session_type": "local", "workdir": host.seed});
    let first = NAMED[0];
    for (session, agents, code) in [
        (&remote, json!([]), "session_agents_invalid"),
        (&local, json!([]), "session_agents_invalid"),
        (&remote, json!([first, first]), "session_agents_invalid"),
        (&remote, json!(["../x"]), "session_agents_invalid"),
        (&remote, json!([""]), "session_agents_invalid"),
        // No definition file can have this name, in any repository.
        (&remote, json!([first, "No-Such"]), "session_agent_unknown"),
        (&local, json!([first, "no-such"]), "session_agent_unknown"),
    ] {
        let mut body = session.clone();
        body["agents"] = agents;
        let (status, answer) = create(&host, body.clone()).await;
        assert_eq!((status, &answer["code"]), (400, &json!(code)), "{body}");
        let run = json!({"session": body, "command": {"subcommand": "exec prompt", "args": ["x"]}});
        let (status, answer) = host
            .api()
            .request("POST", "/v1/worker/runs", Some(&host.key), None, Some(run))
            .await;
        assert_eq!((status, &answer["code"]), (400, &json!(code)), "{body}");
    }
    assert_eq!(host.http.requests().len(), 0, "nothing was fetched");
    let (_, sessions) = host.api().get(SESSIONS, Some(&host.key)).await;
    assert_eq!(sessions["items"], json!([]));
    host.finish(|_, _| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloned_repository_may_define_the_agent_and_otherwise_setup_fails() {
    let host = host(
        "daemon::session_agents::a_cloned_repository_may_define_the_agent_and_otherwise_setup_fails",
        None,
    )
    .await;
    let remote =
        |agents: Value| json!({"session_type": "remote", "repo_url": host.url, "agents": agents});
    let (status, created) = create(&host, remote(json!([NAMED[0], "no-such"]))).await;
    assert_eq!(status, 201, "{created}");
    let session = set_up(&host, &created).await;
    assert_eq!(session["setup_status"], "failed", "{session}");
    let error = &session["setup_error"];
    assert_eq!(error["stage"], "resolve_agent", "{session}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("no-such"), "{message}");
    assert!(
        !host
            .docker
            .calls()
            .iter()
            .any(|call| call.argv[0] == "build"),
        "no image was built"
    );
    let (status, created) = create(&host, remote(json!([NAMED[0]]))).await;
    assert_eq!(status, 201, "{created}");
    let session = set_up(&host, &created).await;
    assert_eq!(session["setup_status"], "ready", "{session}");
    host.finish(|_, _| {}).await;
}
