//! A previous command's outcome write may overlap the next command's build.
use super::*;
use crate::command::instance::feeds::TabCommandFeeds;
use crate::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
use crate::data::config::env::EnvSnapshot;
use crate::data::session::SessionOpenOptions;
use crate::engine::agent_runtime::frontend::AgentIo;
use awman_test_support::{TestCase, TestSandbox};
use std::future::Future;
use std::task::{Context, Poll, Waker};

#[tokio::test]
async fn command_build_waits_for_the_previous_session_write_and_remains_cancellable() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "command::dispatch::session_snapshot_tests::command_build_waits_for_the_previous_session_write_and_remains_cancellable",
    ));
    let env = EnvSnapshot::from_full_env(
        sandbox
            .env()
            .iter()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    let session = Arc::new(RwLock::new(
        Session::open_at_directory_root(
            sandbox.work(),
            SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap(),
    ));
    let (request, _) = std::sync::mpsc::channel();
    let (_, response) = std::sync::mpsc::channel();
    let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let frontend = InstanceCommandFrontend::new(
        Dispatch::<InstanceCommandFrontend>::parse_command_box_input("ready").unwrap(),
        DialogChannels::new(request, response),
        AgentIo {
            stdout: stdout.clone(),
            stderr: stdout,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        },
        TabCommandFeeds::new(),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let dispatch = Dispatch::new(frontend, session.clone(), Engines::for_env(env).unwrap())
        .with_cancellation(cancel.clone());
    let mut context = Context::from_waker(Waker::noop());
    {
        let mut previous = session.write().await;
        assert!(
            dispatch.build_command(&["ready"]).is_err(),
            "the synchronous preflight cannot read a write-locked session"
        );
        let mut build = std::pin::pin!(dispatch.build_command_for_run(&["ready"]));
        assert!(matches!(build.as_mut().poll(&mut context), Poll::Pending));
        previous.state_mut().finish_command(0);
        drop(previous);
        assert!(matches!(build.await.unwrap(), BuiltCommand::Ready(_)));
    }

    {
        let previous = session.write().await;
        let mut build = std::pin::pin!(dispatch.build_command_for_run(&["ready"]));
        assert!(matches!(build.as_mut().poll(&mut context), Poll::Pending));
        cancel.cancel();
        assert!(matches!(build.await, Err(CommandError::Aborted)));
        drop(previous);
    }
    drop(dispatch);
    drop(session);
    sandbox.finish();
}
