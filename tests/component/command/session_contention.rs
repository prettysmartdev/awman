//! A tab replaces its running command, so two commands can use one session at
//! the same moment.
use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::dispatch::{catalogue::FrontendKind, Dispatch, Engines};
use awman::data::session::{Session, SessionOpenOptions};
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use awman_test_support::fixtures::{ConfigTree, RepoBuilder};
use futures_util::poll;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Detach then reattach used to fail with "session is write-locked" when the
/// old command recorded its outcome while the new one was being built.
#[tokio::test]
async fn a_command_waits_while_the_one_it_replaced_records_its_outcome() {
    let s = crate::support::sandbox("command::session_contention::a_command_waits_while_the_one_it_replaced_records_its_outcome");
    ConfigTree::new()
        .global(serde_json::json!({"runtime":{"kind":"docker"}}))
        .write(&s, None);
    let repo = RepoBuilder::new(&s, "repo")
        .file("README.md", "repo")
        .init();
    s.install_fake(crate::support::fake_cli_exe(), "docker");
    let env = crate::support::env_snapshot(&s);
    let session = Session::open_at_git_root(
        repo.path().into(),
        repo.path().into(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let session = Arc::new(RwLock::new(session));
    let bus = EventBus::new(16);
    let frontend =
        ApiDispatchFrontend::for_frontend("config show", &[], bus.sender(), FrontendKind::Tui);
    let dispatch = Dispatch::new(frontend, session.clone(), Engines::for_env(env).unwrap());

    // The lock is first in, first out. The new command queues for its config
    // refresh, then the old command queues to record its outcome, so the old
    // command owns the session exactly when the new one is built.
    let held = session.write().await;
    let mut command = Box::pin(dispatch.run_command(&["config", "show"]));
    assert!(poll!(&mut command).is_pending());
    let mut outcome = Box::pin(session.write());
    assert!(poll!(&mut outcome).is_pending());
    drop(held);
    if let std::task::Poll::Ready(result) = poll!(&mut command) {
        panic!("the command must wait for the session: {:?}", result.err());
    }
    drop(outcome.await);
    command.await.unwrap();
    s.finish();
}

/// A submission used to be refused with "session is write-locked" when an
/// earlier queued command of its session was starting at that moment.
#[tokio::test]
async fn an_admission_waits_while_an_earlier_command_of_its_session_starts() {
    let s = crate::support::sandbox("command::session_contention::an_admission_waits_while_an_earlier_command_of_its_session_starts");
    ConfigTree::new()
        .global(serde_json::json!({"runtime":{"kind":"docker"}}))
        .write(&s, None);
    let repo = RepoBuilder::new(&s, "repo")
        .file("README.md", "repo")
        .init();
    let env = crate::support::env_snapshot(&s);
    let session = Session::open_at_git_root(
        repo.path().into(),
        repo.path().into(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let session = Arc::new(RwLock::new(session));
    let bus = EventBus::new(16);
    let args = ["say hello".to_string()];
    let frontend =
        ApiDispatchFrontend::for_frontend("exec prompt", &args, bus.sender(), FrontendKind::Cli);
    let dispatch = Dispatch::new(frontend, session.clone(), Engines::for_env(env).unwrap());

    let held = session.write().await;
    let mut admission = Box::pin(dispatch.prerequisite_admission(&["exec", "prompt"]));
    assert!(
        poll!(&mut admission).is_pending(),
        "the admission must wait for the session"
    );
    drop(held);
    admission.await.unwrap();
    s.finish();
}
