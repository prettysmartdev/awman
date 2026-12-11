//! The creation-time Dockerfile refresh audit (`project setup --audit`):
//! what the agent is asked and given, when it is (not) launched, and how
//! launch/build failures are reported. Two private repositories with distinct
//! toolchains (Rust and Node) are bound; a recording runtime captures the
//! launch instead of starting a container.
use super::setup::{Answers, Recorder, World};
use awman::command::headless::HeadlessDefaults;
use awman::command::project::ops::*;
use awman::command::project::session::BindingAuthorizer;
use awman::command::project::setup::*;
use awman::data::project::*;
use awman::data::step_status::StepStatus;
use awman::engine::git::GitEngine;
use awman::engine::init::{AuditDecision, AuditRunFailure, InitSummary};
use std::path::Path;

fn claude_dockerfile(w: &World) {
    let base = awman::data::image_tags::setup_project_image_tag(&w.session().setup_root());
    std::fs::write(
        w.project_dir().join(".awman/Dockerfile.claude"),
        format!("FROM {base}\nRUN echo agent\n"),
    )
    .unwrap();
}

fn flags(audit: Option<bool>) -> ProjectSetupFlags {
    ProjectSetupFlags {
        audit,
        build: false,
        agent: Some("claude".into()),
    }
}

#[cfg(unix)] // secure session config copying (host settings) is Unix-only
#[tokio::test(flavor = "multi_thread")]
async fn codex_project_audit_reaches_runtime_without_host_thread_history() {
    let w = World::new(
        "command::project::audit::codex_project_audit_reaches_runtime_without_host_thread_history",
        SetupSource::Project,
    );
    super::chat_exec::put_codex_history(&w.s);
    let base = awman::data::image_tags::setup_project_image_tag(&w.session().setup_root());
    std::fs::write(
        w.project_dir().join(".awman/Dockerfile.codex"),
        format!("FROM {base}\nRUN echo agent\n"),
    )
    .unwrap();
    let mut frontend = Answers::default();
    let outcome = w
        .run_setup(
            ProjectSetupFlags {
                agent: Some("codex".into()),
                ..flags(Some(true))
            },
            &mut frontend,
        )
        .await;
    assert!(
        matches!(outcome.audit, AuditOutcome::LaunchFailed(ref error)
        if error.contains("captured by the recording runtime")),
        "{:?}",
        outcome.audit
    );
    let launches = w.runtime.launches.lock().unwrap();
    assert_eq!(launches.len(), 1);
    let mounts = &launches[0].mounts;
    assert!(mounts.iter().any(|(_, guest, _)| guest.ends_with(".codex")));
    // Capture contents while the runtime owns the private settings guard.
    let files = &launches[0].codex_settings_files;
    assert!(files.iter().any(|file| file == "config.toml"));
    assert!(!files.iter().any(|file| file == "thread_history_1.sqlite"));
    assert!(!files.iter().any(|file| file == "sessions"));
}

#[tokio::test(flavor = "multi_thread")]
async fn accepted_audit_gets_every_repo_the_setup_mount_and_the_project_dockerfile_target() {
    for (agent, expected_mode) in [
        ("claude", vec!["--permission-mode", "auto"]),
        (
            "codex",
            vec![
                "--sandbox",
                "workspace-write",
                "--config",
                "approval_policy=\"on-request\"",
            ],
        ),
        ("copilot", vec![]),
        ("antigravity", vec!["--mode", "accept-edits"]),
    ] {
        let w = World::new(
            "command::project::audit::accepted_audit_gets_every_repo_the_setup_mount_and_the_project_dockerfile_target",
            SetupSource::Project,
        );
        let base = awman::data::image_tags::setup_project_image_tag(&w.session().setup_root());
        std::fs::write(
            w.project_dir().join(format!(".awman/Dockerfile.{agent}")),
            format!("FROM {base}\nRUN echo agent\n"),
        )
        .unwrap();
        let template = std::fs::read_to_string(w.project_dir().join("Dockerfile.dev")).unwrap();
        let mut frontend = Answers {
            audit: true,
            ..Default::default()
        };
        let outcome = w
            .run_setup(
                ProjectSetupFlags {
                    agent: Some(agent.into()),
                    ..flags(None)
                },
                &mut frontend,
            )
            .await;
        assert_eq!(
            frontend.audit_questions, 1,
            "the wizard offers the audit once"
        );

        // The bootstrap images were built from the template before the tailored
        // Dockerfile exists, from the project folder only.
        let builds = w.runtime.builds.lock().unwrap().clone();
        assert_eq!(builds.len(), 2, "{builds:?}");
        assert_eq!(template, awman::data::templates::project_dockerfile_dev());
        assert!(builds.iter().all(|b| b.context == w.project_dir()));

        let launches = w.runtime.launches.lock().unwrap().clone();
        assert_eq!(launches.len(), 1, "{:?}", frontend.messages);
        let launch = &launches[0];
        assert_eq!(launch.mode_flags, expected_mode, "{agent}");
        for path in ["/workspace/repos/web", "/awman/project"] {
            assert!(
                launch
                    .additional_dirs
                    .iter()
                    .any(|(flag, dir)| flag == "--add-dir" && dir == Path::new(path)),
                "{agent}: {:?}",
                launch.additional_dirs
            );
        }
        let mount = |guest: &str| {
            launch
                .mounts
                .iter()
                .find(|(_, g, _)| g == Path::new(guest))
                .unwrap_or_else(|| panic!("{guest} not mounted: {:?}", launch.mounts))
                .clone()
        };
        let (api_host, _, api_ro) = mount("/workspace/repos/api");
        let (web_host, _, web_ro) = mount("/workspace/repos/web");
        let (setup_host, _, setup_ro) = mount("/awman/project");
        assert_eq!(api_host, w.api.canonicalize().unwrap());
        assert_eq!(web_host, w.web.canonicalize().unwrap());
        assert_eq!(
            setup_host.canonicalize().unwrap(),
            w.project_dir().canonicalize().unwrap()
        );
        // Security review M12: the audit reads every repository but may write
        // only the project folder; enforcement never depends on the prompt.
        assert!(api_ro && web_ro, "repositories are read-only for the audit");
        assert!(!setup_ro, "/awman/project is writable for the audit");
        for (host, guest, ro) in &launch.mounts {
            if *host != setup_host && !guest.starts_with("/awman") && !guest.starts_with("/tmp") {
                assert!(
                    *ro || !host.starts_with(w.api.parent().unwrap()),
                    "{guest:?} writable"
                );
            }
        }
        assert!(
            !launch
                .mounts
                .iter()
                .any(|(_, g, _)| g == Path::new("/workspace")),
            "no single-repo /workspace mount"
        );
        let parent = w.api.parent().unwrap();
        assert!(
            !launch.mounts.iter().any(|(h, _, _)| h == parent),
            "no common parent"
        );
        assert_eq!(
            launch.working_dir.as_deref(),
            Some(Path::new("/workspace/repos/api"))
        );

        let prompt = launch.prompt.as_deref().expect("seeded audit request");
        for needle in [
            "\"path\":\"/workspace/repos/api\"",
            "\"path\":\"/workspace/repos/web\"",
            "\"dockerfile\":\"/awman/project/Dockerfile.dev\"",
            "incompatible",
            "manifests",
        ] {
            assert!(prompt.contains(needle), "{needle} missing from {prompt}");
        }
        assert!(
            !prompt.contains(&w.api.display().to_string()),
            "no host paths"
        );

        // The recording runtime refused the container: a launch failure, not
        // an audit failure, and the project remains.
        assert!(
            matches!(outcome.audit, AuditOutcome::LaunchFailed(_)),
            "{:?}",
            outcome.audit
        );
        assert!(w.store().find(w.record.metadata.id).is_ok());
        // Bound repositories were never written.
        for repo in [&w.api, &w.web] {
            assert!(World::files(repo).iter().all(|f| !f.starts_with(".awman")));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_refresh_modes_preserve_complete_project_mounts() {
    use awman::data::session::AgentName;
    use awman::engine::agent::registry::AgentRegistry;

    // WI 0142 §3a: `workspace.projects` is the one project switch. An omitted
    // table, an omitted `additional_dirs` and the legacy `"unsupported"` all
    // mount the whole project with no directory argument; only an explicit
    // `projects = false` refuses, whatever directory mode it also declares.
    for directories in [
        "flag",
        "unrestricted",
        "unsupported",
        "omitted",
        "no-table",
        "disabled",
        "disabled-flag",
    ] {
        let w = World::new(
            "command::project::audit::custom_refresh_modes_preserve_complete_project_mounts",
            SetupSource::Project,
        );
        let root = w.project_dir();
        std::fs::create_dir_all(root.join(".awman/agents")).unwrap();
        let flag = "additional_dirs = \"flag\"\nadditional_dirs_flag = \"--include-dir\"";
        let workspace = match directories {
            "flag" => format!("[workspace]\n{flag}"),
            "omitted" => "[workspace]".to_string(),
            "no-table" => String::new(),
            "disabled" => "[workspace]\nprojects = false".to_string(),
            "disabled-flag" => format!("[workspace]\nprojects = false\n{flag}"),
            mode => format!("[workspace]\nadditional_dirs = \"{mode}\""),
        };
        let prompt_delivery = if directories == "no-table" {
            ""
        } else {
            r#"[system_prompt]
delivery = "append-inline"
flag = "--config"
key = "instructions""#
        };
        std::fs::write(
            root.join(".awman/agents/reviewer.toml"),
            format!(
                r#"schema = 1
display_name = "Reviewer"
[run]
command = ["reviewer"]
[modes]
auto = ["--allow-edits"]
yolo = ["--unsafe"]
{workspace}
{prompt_delivery}
[image]
install = ["true"]
"#
            ),
        )
        .unwrap();
        let agent = AgentName::new("reviewer").unwrap();
        let untrusted = AgentRegistry::load_untrusted(&w.env, &agent, Some(root)).unwrap();
        AgentRegistry::record_approval(&w.env, untrusted.definition(), Some(root)).unwrap();
        let base = awman::data::image_tags::setup_project_image_tag(&w.session().setup_root());
        std::fs::write(
            root.join(".awman/Dockerfile.reviewer"),
            format!("FROM {base}\nRUN true\n"),
        )
        .unwrap();
        let result = ProjectSetupCommand::new(
            ProjectSetupFlags {
                agent: Some("reviewer".into()),
                ..flags(Some(true))
            },
            w.engines(),
            w.session(),
        )
        .run_with_frontend(&mut Answers::default())
        .await;
        if directories.starts_with("disabled") {
            assert!(
                matches!(result.unwrap().audit, AuditOutcome::LaunchFailed(ref error)
                if error.contains("workspace.projects = false") && error.contains("reviewer.toml")),
                "{directories}"
            );
            assert!(w.runtime.launches.lock().unwrap().is_empty());
            assert!(w.runtime.builds.lock().unwrap().is_empty());
        } else {
            assert!(
                matches!(result.unwrap().audit, AuditOutcome::LaunchFailed(ref error)
                if error.contains("captured by the recording runtime"))
            );
            let launches = w.runtime.launches.lock().unwrap();
            assert_eq!(launches.len(), 1);
            let launch = &launches[0];
            assert_eq!(launch.mode_flags, ["--allow-edits"]);
            for (guest, read_only) in [
                ("/workspace/repos/api", true),
                ("/workspace/repos/web", true),
                ("/awman/project", false),
            ] {
                assert!(launch
                    .mounts
                    .iter()
                    .any(|(_, path, ro)| path == Path::new(guest) && *ro == read_only));
                assert!(launch.prompt.as_ref().unwrap().contains(guest));
            }
            if directories == "flag" {
                for guest in ["/workspace/repos/web", "/awman/project"] {
                    assert!(launch
                        .additional_dirs
                        .iter()
                        .any(|(flag, path)| flag == "--include-dir" && path == Path::new(guest)));
                }
            } else {
                assert!(launch.additional_dirs.is_empty());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unsupported_refresh_agents_refuse_before_building_or_mounting_a_partial_project() {
    for agent in ["opencode", "opencode-v2", "cursor", "cline"] {
        let w = World::new(
            "command::project::audit::unsupported_refresh_agents_refuse_before_building_or_mounting_a_partial_project",
            SetupSource::Project,
        );
        let outcome = ProjectSetupCommand::new(
            ProjectSetupFlags {
                agent: Some(agent.into()),
                ..flags(Some(true))
            },
            w.engines(),
            w.session(),
        )
        .run_with_frontend(&mut Answers::default())
        .await
        .unwrap();
        assert!(
            matches!(outcome.audit, AuditOutcome::LaunchFailed(ref error)
                if error.contains("project prompt cannot be delivered")
                    || error.contains("cannot access the required project directories")),
            "{agent}: {:?}",
            outcome.audit
        );
        assert!(w.runtime.launches.lock().unwrap().is_empty(), "{agent}");
        assert!(w.runtime.builds.lock().unwrap().is_empty(), "{agent}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn declining_launches_nothing_and_keeps_existing_setup() {
    let w = World::new(
        "command::project::audit::declining_launches_nothing_and_keeps_existing_setup",
        SetupSource::Project,
    );
    claude_dockerfile(&w);
    let custom = "FROM debian:12\nRUN install-my-tools\n";
    std::fs::write(w.project_dir().join("Dockerfile.dev"), custom).unwrap();
    let mut frontend = Answers::default();
    let outcome = w.run_setup(flags(None), &mut frontend).await;
    assert_eq!(
        frontend.audit_questions, 1,
        "offered for an existing Dockerfile too"
    );
    assert_eq!(outcome.audit, AuditOutcome::Declined);
    assert!(w.runtime.launches.lock().unwrap().is_empty());
    assert!(w.runtime.builds.lock().unwrap().is_empty());
    assert_eq!(
        std::fs::read_to_string(w.project_dir().join("Dockerfile.dev")).unwrap(),
        custom,
        "existing project Dockerfile preserved"
    );
    assert!(w.store().find(w.record.metadata.id).is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn unattended_setup_launches_only_with_explicit_opt_in() {
    let w = World::new(
        "command::project::audit::unattended_setup_launches_only_with_explicit_opt_in",
        SetupSource::Project,
    );
    claude_dockerfile(&w);
    let mut frontend = Answers {
        audit: true,
        ..Default::default()
    };
    let outcome = ProjectSetupCommand::new(flags(None), w.engines(), w.session())
        .with_headless(HeadlessDefaults::api())
        .run_with_frontend(&mut frontend)
        .await
        .unwrap();
    assert_eq!(outcome.audit, AuditOutcome::Declined, "never implicit");
    assert_eq!(frontend.audit_questions, 0);
    assert!(w.runtime.launches.lock().unwrap().is_empty());

    let outcome = ProjectSetupCommand::new(flags(Some(true)), w.engines(), w.session())
        .with_headless(HeadlessDefaults::api())
        .run_with_frontend(&mut frontend)
        .await
        .unwrap();
    assert_eq!(frontend.audit_questions, 0, "explicit opt-in does not ask");
    assert_eq!(w.runtime.launches.lock().unwrap().len(), 1);
    assert!(matches!(outcome.audit, AuditOutcome::LaunchFailed(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn bootstrap_build_failure_is_a_launch_failure_and_nothing_is_launched() {
    let w = World::with_runtime(
        "command::project::audit::bootstrap_build_failure_is_a_launch_failure_and_nothing_is_launched",
        SetupSource::Project,
        Recorder::new_for_tests(true, true),
    );
    claude_dockerfile(&w);
    let mut frontend = Answers::default();
    let outcome = w.run_setup(flags(Some(true)), &mut frontend).await;
    let AuditOutcome::LaunchFailed(reason) = &outcome.audit else {
        panic!("{:?}", outcome.audit)
    };
    assert!(reason.contains("project base image"), "{reason}");
    assert!(matches!(outcome.summary.image_build, StepStatus::Failed(_)));
    assert!(w.runtime.launches.lock().unwrap().is_empty());
    assert!(
        w.store().find(w.record.metadata.id).is_ok(),
        "never deletes the project"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn primary_repo_projects_and_unsupported_runtimes_get_no_project_audit() {
    let w = World::new(
        "command::project::audit::primary_repo_projects_and_unsupported_runtimes_get_no_project_audit",
        SetupSource::PrimaryRepo,
    );
    let error = ProjectSetupCommand::new(flags(Some(true)), w.engines(), w.session())
        .run_with_frontend(&mut Answers::default())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "project_setup_not_project_owned");
    assert!(w.runtime.builds.lock().unwrap().is_empty());

    // The creation preview offers the audit only for project-owned setup.
    let store = w.store();
    let git = GitEngine::with_env(w.env.clone());
    let ops = ProjectOperations::new(&store, &git, &w.env, BindingAuthorizer::LocalOwner);
    for (source, offered) in [
        (SetupSource::PrimaryRepo, false),
        (SetupSource::Project, true),
    ] {
        let draft = ProjectDraft {
            name: format!("Preview {offered}"),
            repos: [&w.api, &w.web]
                .iter()
                .map(|p| RepoDraft {
                    slug: None,
                    source: RepoDraftSource::Local {
                        path: p.to_path_buf(),
                    },
                    mount_scope: None,
                })
                .collect(),
            primary: 0,
            setup_source: source,
            default_agent: None,
        };
        let preview = ops.validate(&draft).preview.expect("valid draft");
        assert_eq!(preview.offer_refresh_audit, offered, "{source:?}");
    }

    // A runtime that cannot mount the complete project layout is refused
    // before anything is built.
    let w = World::with_runtime(
        "command::project::audit::primary_repo_projects_and_unsupported_runtimes_get_no_project_audit_sbx",
        SetupSource::Project,
        Recorder::new_for_tests(false, false),
    );
    let error = ProjectSetupCommand::new(flags(Some(true)), w.engines(), w.session())
        .run_with_frontend(&mut Answers::default())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "project_runtime_unsupported");
    assert!(w.runtime.builds.lock().unwrap().is_empty());
}

#[test]
fn audit_outcomes_keep_launch_audit_and_rebuild_failures_apart() {
    let done = InitSummary {
        audit: StepStatus::Done,
        image_rebuild: StepStatus::Done,
        agent_image_build: StepStatus::Done,
        ..Default::default()
    };
    assert_eq!(
        AuditOutcome::from_run(AuditDecision::Declined, &done, None),
        AuditOutcome::Declined
    );
    assert_eq!(
        AuditOutcome::from_run(AuditDecision::Accepted, &done, None),
        AuditOutcome::Completed
    );
    let launch = AuditRunFailure::launch("no image");
    assert_eq!(
        AuditOutcome::from_run(AuditDecision::Accepted, &done, Some(&launch)),
        AuditOutcome::LaunchFailed("no image".into())
    );
    let failed = InitSummary {
        audit: StepStatus::Failed("audit exited with code 3".into()),
        ..Default::default()
    };
    let audit = AuditRunFailure::Exited(3);
    assert_eq!(
        AuditOutcome::from_run(AuditDecision::Accepted, &failed, Some(&audit)),
        AuditOutcome::AuditFailed("exited with code 3".into())
    );
    let rebuild = InitSummary {
        image_rebuild: StepStatus::Failed("toolchain unavailable".into()),
        ..done.clone()
    };
    assert_eq!(
        AuditOutcome::from_run(AuditDecision::Accepted, &rebuild, None),
        AuditOutcome::RebuildFailed("toolchain unavailable".into())
    );
    assert_eq!(
        AuditOutcome::from_run(
            AuditDecision::Accepted,
            &done,
            Some(&AuditRunFailure::Cancelled)
        ),
        AuditOutcome::Cancelled
    );
}
