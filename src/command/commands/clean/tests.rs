//! The opt-in squad environment through the production command. It is here
//! and not in `tests/component` because the keychain is always the in-memory
//! one in this crate's own tests. The other journeys are in
//! `tests/component/command/clean.rs`.

use std::sync::{Arc, Mutex};

use awman_test_support::{TestCase, TestSandbox};

use super::*;
use crate::data::config::env::{DaemonEnvMap, EnvSnapshot};
use crate::data::fs::daemon_env::DaemonEnvStore;
use crate::data::session::SessionOpenOptions;
use crate::engine::squad::env_store::KeychainStore;

/// Answers yes when asked, and keeps every line it is shown.
#[derive(Clone, Default)]
struct Yes {
    replace: Arc<std::sync::atomic::AtomicBool>,
    asked: Arc<Mutex<usize>>,
    log: Arc<Mutex<Vec<String>>>,
}

impl UserMessageSink for Yes {
    fn write_message(&mut self, message: UserMessage) {
        self.log.lock().unwrap().push(message.text);
    }
    fn replay_queued(&mut self) {}
}

impl CleanCommandFrontend for Yes {
    fn confirm_deletion(&mut self, _plan: &CleanupReport) -> Result<bool, CommandError> {
        *self.asked.lock().unwrap() += 1;
        if self
            .replace
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            KeychainStore::new()
                .store(&DaemonEnvMap::from_pairs([("TOKEN", "replacement-value")]))
                .unwrap();
        }
        Ok(true)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn the_squad_environment_is_offered_only_with_its_flag() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "command::commands::clean::tests::the_squad_environment_is_offered_only_with_its_flag",
    ));
    let root = sandbox.work().join("app");
    std::fs::create_dir_all(&root).unwrap();
    let env = EnvSnapshot::from_full_env(
        sandbox
            .env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    let options = SessionOpenOptions {
        env: Some(env.clone()),
        ..Default::default()
    };
    let session = Session::open_at_git_root(root.clone(), root, options).unwrap();
    let engines =
        Engines::from_detected(Arc::new(ContainerRuntime::docker_in(env.clone())), &session)
            .unwrap();
    let keychain = KeychainStore::new().with_root(
        crate::data::fs::SquadPaths::from_env(&env)
            .unwrap()
            .root()
            .to_path_buf(),
    );
    keychain
        .store(&DaemonEnvMap::from_pairs([("TOKEN", "private-value")]))
        .unwrap();
    let shown = Yes::default();
    let run = |yes, dry_run, squad_env| {
        let flags = CleanFlags {
            yes,
            dry_run,
            squad_env,
        };
        CleanCommand::new(flags, engines.clone(), session.clone())
            .run_with_frontend(Box::new(shown.clone()))
    };
    let listed = |outcome: &CleanOutcome| {
        let items = &outcome.report.as_ref().unwrap().items;
        items
            .iter()
            .any(|i| i.category == CleanupCategory::SquadEnvironment)
    };

    for (yes, dry_run) in [(false, true), (true, false), (false, false)] {
        let outcome = run(yes, dry_run, false).await.unwrap();
        assert!(outcome.nothing_to_clean && !listed(&outcome));
        assert!(keychain.item_present().unwrap());
    }
    let preview = run(false, true, true).await.unwrap();
    assert!(listed(&preview) && keychain.item_present().unwrap());
    assert_eq!(*shown.asked.lock().unwrap(), 0);

    shown
        .replace
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(run(false, false, true).await.unwrap().deleted, 0);
    assert!(keychain.item_present().unwrap());
    let guard = keychain.mutation_lock().unwrap();
    assert_eq!(run(true, false, true).await.unwrap().deleted, 0);
    assert!(keychain.item_present().unwrap());
    drop(guard);
    let removed = run(false, false, true).await.unwrap();
    assert_eq!((removed.deleted, removed.errors), (1, 0));
    assert_eq!(*shown.asked.lock().unwrap(), 2);
    assert!(!keychain.item_present().unwrap());
    let text = shown.log.lock().unwrap().join("\n");
    assert!(text.contains("a restart loses the stored copy"), "{text}");
    assert!(
        !text.contains("private-value")
            && !text.contains("TOKEN")
            && !text.contains("replacement-value")
    );
}
