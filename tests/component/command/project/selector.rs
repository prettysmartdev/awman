//! The shared `--project` selector on chat, exec, ready and init (WI 0118).
//!
//! Sandboxes are named `command::project::selector::<test name>`.
//!
//! Every case runs through `Dispatch` as a CLI invocation against the
//! production Docker backend with an owned fake `docker`.
use super::journeys::{shared, World};
use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::dispatch::catalogue::{CommandCatalogue, FrontendKind};
use awman::command::dispatch::{Dispatch, Engines};
use awman::command::error::CommandError;
use awman::command::project::selector::{PROJECT_SELECTOR_FLAG, PROJECT_SELECTOR_ROUTES};
use awman::data::project::*;
use awman::frontend::api::command_frontend::ApiDispatchFrontend;

fn code(result: &Result<i32, CommandError>) -> &str {
    match result {
        Err(e) => e.code(),
        Ok(_) => "ok",
    }
}

#[test]
fn every_selector_route_declares_the_cli_only_flag_and_remote_exec_does_not() {
    let catalogue = CommandCatalogue::get();
    for route in PROJECT_SELECTOR_ROUTES {
        let spec = catalogue.lookup(route).unwrap();
        assert!(
            spec.flags.iter().any(|f| f.long == PROJECT_SELECTOR_FLAG),
            "{route:?}"
        );
    }
    for route in [
        &["remote", "exec", "prompt"][..],
        &["remote", "exec", "workflow"],
    ] {
        let spec = catalogue.lookup(route).unwrap();
        assert!(
            !spec.flags.iter().any(|f| f.long == PROJECT_SELECTOR_FLAG),
            "{route:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_default_cli_invocation_runs_in_the_selected_project_by_name_or_id() {
    let w = World::new(
        "command::project::selector::a_default_cli_invocation_runs_in_the_selected_project_by_name_or_id",
    );
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    // Started from inside the `web` binding: that binding is the primary.
    let session = shared(w.default_session(&w.web));
    let ran = w
        .run(
            &session,
            "exec prompt",
            &["--project", "Shop", "--agent", "codex", "change it"],
        )
        .await;
    ran.succeeded();
    assert_eq!(ran.only().cwd, "/workspace/repos/web");
    assert_eq!(
        session
            .read()
            .await
            .project_membership()
            .map(|m| m.project_id),
        Some(record.metadata.id)
    );

    let by_id = shared(w.default_session(&w.api));
    let id = record.metadata.id.to_string();
    let ran = w
        .run(
            &by_id,
            "exec prompt",
            &["--project", &id, "--agent", "codex", "change it"],
        )
        .await;
    ran.succeeded();
    assert_eq!(ran.only().cwd, "/workspace/repos/api");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_selector_is_an_error_and_never_falls_back_to_default() {
    let w = World::new(
        "command::project::selector::a_bad_selector_is_an_error_and_never_falls_back_to_default",
    );
    let record = w.create("Shop", SetupSource::PrimaryRepo);
    let args = |project: &'static str| ["--project", project, "--agent", "codex", "change it"];

    let session = shared(w.default_session(&w.api));
    let ran = w.run(&session, "exec prompt", &args("Nope")).await;
    assert_eq!(code(&ran.result), "project_not_found");
    assert!(ran.launches.is_empty());
    assert!(session.read().await.project_membership().is_none());

    // An unapproved project is refused, not run as Default.
    super::management::edit_out_of_band(&record, |p| {
        p["name"] = "Changed".into();
    });
    let ran = w.run(&session, "exec prompt", &args("Changed")).await;
    assert_eq!(code(&ran.result), "project_needs_approval");
    assert!(ran.launches.is_empty());
    assert!(session.read().await.project_membership().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_selector_honours_membership_and_local_owner_authority() {
    let w = World::new(
        "command::project::selector::the_selector_honours_membership_and_local_owner_authority",
    );
    let shop = w.create("Shop", SetupSource::PrimaryRepo);
    let args = ["--project", "Other", "--agent", "codex", "change it"];
    // A second project over a plain directory.
    let plain = w.s.work().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    super::management::project(
        &w,
        "create",
        &[
            "Other",
            "--directory",
            plain.canonicalize().unwrap().to_str().unwrap(),
        ],
    )
    .await
    .unwrap();

    // A session that belongs to Shop is never moved to Other.
    let tab = shared(w.tab(shop.metadata.id, None, None));
    let ran = w.run(&tab, "exec prompt", &args).await;
    assert_eq!(code(&ran.result), "project_selector_conflict");
    assert!(ran.launches.is_empty());
    assert_eq!(
        tab.read().await.project_membership().map(|m| m.project_id),
        Some(shop.metadata.id)
    );

    // A dispatcher with a browser's launch-context roots is not the local
    // owner, even when the roots cover every binding.
    let session = shared(w.default_session(&w.api));
    let engines = Engines::for_env(w.env.clone()).unwrap();
    let bus = EventBus::new(256);
    let argv: Vec<String> = ["--project", "Shop", "--agent", "codex", "x"]
        .iter()
        .map(|a| a.to_string())
        .collect();
    let frontend =
        ApiDispatchFrontend::for_frontend("exec prompt", &argv, bus.sender(), FrontendKind::Cli)
            .deferring_done();
    let error = Dispatch::new(frontend, session.clone(), engines)
        .with_project_roots(Some(vec![w.api.clone(), w.web.clone()]))
        .run_command(&["exec", "prompt"])
        .await
        .unwrap_err();
    assert_eq!(error.code(), "project_binding_unauthorized");
    assert!(session.read().await.project_membership().is_none());
}
