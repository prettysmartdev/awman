// These contracts combine session loading, configuration and workflow preflight.
// Keep them in the component suite for both default and builtin feature builds.
use super::*;
use awman_test_support::{fixtures::ConfigTree, TestCase, TestSandbox};
use serde_json::json;

fn sandbox(id: &'static str) -> TestSandbox {
    TestSandbox::for_test(TestCase::component(id))
}

fn session(s: &TestSandbox) -> Session {
    Session::open_at_directory_root(
        s.work(),
        crate::data::session::SessionOpenOptions {
            env: Some(crate::data::config::env::EnvSnapshot::from_full_env(
                s.env()
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.to_string_lossy().into_owned(),
                        )
                    })
                    .collect(),
            )),
            ..Default::default()
        },
    )
    .unwrap()
}

fn flags() -> ExecWorkflowCommandFlags {
    ExecWorkflowCommandFlags {
        workflow: None,
        work_item: Some("7".into()),
        non_interactive: true,
        plan: false,
        allow_docker: false,
        worktree: false,
        yolo: false,
        yolo_authorized: false,
        auto: false,
        auto_explicit: false,
        agent: Some("claude".into()),
        model: None,
        launch_mode: None,
        overlay: vec![],
        agent_flags: None,
        max_concurrent: None,
        dynamic: true,
        leader: None,
        on_dirty_merge_target: None,
        on_merge_failure: None,
        on_existing_worktree: None,
        prerequisites: Default::default(),
        stored_prerequisite_policy: None,
        overlay_source: crate::data::config::overlays::OverlaySource::Cli,
    }
}

#[test]
fn missing_project_dockerfiles_list_every_agent_and_init_action_without_writes() {
    let s = sandbox("command::commands::exec_workflow::dockerfile_preflight_contracts::missing_project_dockerfiles_list_every_agent_and_init_action_without_writes");
    ConfigTree::new()
        .repo(json!({"workflows":{"dynamic":{"agentsToModels":{
            "codex":["model"], "claude":["model"]
        }}}}))
        .write(&s, Some(&s.work()));
    let session = session(&s);
    let flags = flags();
    let dynamic = resolve_dynamic_workflows(&session, &flags).unwrap();
    let config_path = s.work().join(".awman/config.json");
    let before = std::fs::read(&config_path).unwrap();
    let leader = resolve_leader_model(&flags, &session, &dynamic).unwrap();
    let error = validate_dynamic_agent_dockerfiles(&session, &dynamic, &leader)
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        concat!(
            "dynamic workflow references agents with no Dockerfile in the project:\n",
            "  - \"claude\" (expected .awman/Dockerfile.claude)\n",
            "  - \"codex\" (expected .awman/Dockerfile.codex)\n",
            "Run init for each missing agent before retrying:\n",
            "  awman init --agent claude\n",
            "  awman init --agent codex"
        )
    );
    assert_eq!(std::fs::read(config_path).unwrap(), before);
    assert_eq!(
        std::fs::read_dir(s.work().join(".awman")).unwrap().count(),
        1
    );
    for agent in ["claude", "codex"] {
        std::fs::write(
            s.work().join(format!(".awman/Dockerfile.{agent}")),
            "FROM scratch\n",
        )
        .unwrap();
    }
    validate_dynamic_agent_dockerfiles(&session, &dynamic, &leader).unwrap();
    s.finish();
}

#[test]
fn prepared_agents_pass_and_global_model_maps_still_skip_missing_agents() {
    let s = sandbox("command::commands::exec_workflow::dockerfile_preflight_contracts::prepared_agents_pass_and_global_model_maps_still_skip_missing_agents");
    ConfigTree::new()
        .global(json!({"workflows":{"dynamic":{"agentsToModels":{
            "codex":["model"]
        }}}}))
        .write(&s, None);
    std::fs::create_dir_all(s.work().join(".awman")).unwrap();
    // Even an empty existing recipe is project-owned, never replaced here.
    std::fs::write(s.work().join(".awman/Dockerfile.claude"), "").unwrap();
    let session = session(&s);
    let flags = flags();
    let dynamic = resolve_dynamic_workflows(&session, &flags).unwrap();
    let leader = resolve_leader_model(&flags, &session, &dynamic).unwrap();
    validate_dynamic_agent_dockerfiles(&session, &dynamic, &leader).unwrap();
    let paths = crate::data::RepoDockerfilePaths::new(s.work());
    let warnings = agents_section_for_leader(&dynamic, &paths.discover_agent_dockerfiles())
        .unwrap()
        .warnings;
    assert!(warnings.iter().any(|w| w.contains("skipping 'codex'")));
    assert!(!paths.agent_dockerfile("codex").exists());
    let mut flags = flags;
    flags.leader = Some("codex::model".into());
    let leader = resolve_leader_model(&flags, &session, &dynamic).unwrap();
    assert!(validate_dynamic_agent_dockerfiles(&session, &dynamic, &leader).is_err());
    std::fs::write(paths.agent_dockerfile("codex"), "FROM scratch\n").unwrap();
    validate_dynamic_agent_dockerfiles(&session, &dynamic, &leader).unwrap();
    s.finish();
}

#[test]
fn a_configured_leaders_refusal_keeps_its_code_and_names_where_the_leader_came_from() {
    let s = sandbox("command::commands::exec_workflow::dockerfile_preflight_contracts::a_configured_leaders_refusal_keeps_its_code_and_names_where_the_leader_came_from");
    ConfigTree::new()
        .global(json!({"workflows":{"dynamic":{"defaultLeader":"codex::model"}}}))
        .write(&s, None);
    let session = session(&s);
    let flags = flags();
    let dynamic = resolve_dynamic_workflows(&session, &flags).unwrap();
    let leader = resolve_leader_model(&flags, &session, &dynamic).unwrap();
    assert_eq!(leader.agent.as_str(), "codex");
    let error = validate_dynamic_agent_dockerfiles(&session, &dynamic, &leader).unwrap_err();
    assert!(
        matches!(&error, CommandError::LeaderConfigured { error, .. }
            if matches!(**error, CommandError::AgentDockerfilesMissing { .. })),
        "{error:?}"
    );
    assert_eq!(error.code(), "agent_dockerfiles_missing");
    assert_eq!(
        error.stage(),
        crate::command::error::failure_stages::PREFLIGHT
    );
    assert_eq!(error.exit_code(), 1);
    let text = error.to_string();
    assert!(text.contains("awman init --agent codex"), "{text}");
    assert!(
        text.contains("workflows.dynamic.defaultLeader in")
            && text.contains("`awman exec workflow --dynamic --leader <agent::model>`"),
        "{text}"
    );
    s.finish();
}

#[test]
fn a_leader_is_offered_the_configured_agents_case_folded_or_every_discovered_one() {
    use crate::command::commands::workflow_preflight::{offered_agents, MissingDockerfilePolicy};
    let discovered: Vec<(String, std::path::PathBuf)> = ["claude", "codex"]
        .iter()
        .map(|a| (a.to_string(), format!(".awman/Dockerfile.{a}").into()))
        .collect();
    // A squad pool spelled with another case is the discovered agent: the
    // listing the leader sees and the pool admitted for it agree.
    let pool = std::collections::HashMap::from([("Codex".to_string(), vec!["m".to_string()])]);
    let offered = offered_agents(
        Some(&pool),
        "squad.agentsToModels",
        MissingDockerfilePolicy::Fail,
        &discovered,
    )
    .unwrap();
    assert_eq!(offered.agents, ["codex"]);
    assert_eq!(offered.section, "  - codex: m");
    assert!(offered.warnings[0].contains("case folding"), "{offered:?}");
    // No pool (or an empty one): every discovered agent.
    for pool in [None, Some(&std::collections::HashMap::new())] {
        let offered = offered_agents(
            pool,
            "squad.agentsToModels",
            MissingDockerfilePolicy::Fail,
            &discovered,
        )
        .unwrap();
        assert_eq!(offered.agents, ["claude", "codex"]);
        assert!(offered.warnings.is_empty());
    }
    // A squad pool keeps the hard missing-Dockerfile error.
    let pool = std::collections::HashMap::from([("cline".to_string(), vec!["m".to_string()])]);
    assert!(offered_agents(
        Some(&pool),
        "squad.agentsToModels",
        MissingDockerfilePolicy::Fail,
        &discovered,
    )
    .is_err());
}

fn admission<'a>(
    session: &'a Session,
    flags: &'a ExecWorkflowCommandFlags,
    engines: &'a crate::command::dispatch::Engines,
    profile: Option<&'a crate::data::settings_profile::SettingsProfileName>,
) -> crate::command::commands::workflow_admission::WorkflowAdmission<'a> {
    crate::command::commands::workflow_admission::WorkflowAdmission::new(
        session,
        flags,
        engines,
        crate::command::commands::workflow_admission::ProfileScope::Owner(profile),
        crate::data::workspace::WorkspaceAccess::ReadWrite,
    )
    .unwrap()
}

struct Quiet;
impl crate::data::message::UserMessageSink for Quiet {
    fn write_message(&mut self, _: crate::data::message::UserMessage) {}
    fn replay_queued(&mut self) {}
}

#[tokio::test]
async fn generated_workflow_missing_dockerfiles_do_not_consume_leader_repairs() {
    let s = sandbox("command::commands::exec_workflow::dockerfile_preflight_contracts::generated_workflow_missing_dockerfiles_do_not_consume_leader_repairs");
    let session = session(&s);
    let path = s.work().join("workflow.toml");
    let content = "[[step]]\nname = 'work'\nagent = 'claude'\nprompt = 'work'\n";
    std::fs::write(&path, content).unwrap();
    let paths = crate::data::RepoDockerfilePaths::new(s.work());
    let mut repair = WorkflowRepairLoop::new(&path, "design");
    let engines = crate::command::dispatch::Engines::for_env(session.env().clone()).unwrap();
    let flags = flags();
    let scope = admission(&session, &flags, &engines, None);
    let RepairDecision::Accepted(workflow) = repair.record(
        validate_generated_workflow(&path, &scope, &mut Quiet)
            .await
            .map(|(w, _)| w),
    ) else {
        panic!("project setup must not be sent to the leader for repair");
    };
    let error = validate_workflow_agent_dockerfiles(&scope.launched(&workflow).unwrap(), &paths)
        .unwrap_err();
    assert!(
        matches!(&error, CommandError::AgentDockerfilesMissing { agents, .. } if agents == &["claude"]),
        "{error:?}"
    );
    let error = error.to_string();
    assert!(error.starts_with("workflow.toml references agents with no Dockerfile in the project:"));
    assert!(error.contains("awman init --agent claude"));
    assert_eq!(repair.attempt(), 0);
    assert_eq!(repair.prompt(), "design");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    assert!(!s.work().join(".awman").exists());
    // Invalid leader output still consumes a repair, preserving the budget.
    std::fs::write(&path, "invalid TOML").unwrap();
    assert!(matches!(
        repair.record(
            validate_generated_workflow(&path, &scope, &mut Quiet)
                .await
                .map(|(w, _)| w)
        ),
        RepairDecision::Retry { attempt: 1, .. }
    ));
    s.finish();
}

#[tokio::test]
async fn a_leader_that_shares_a_settings_profile_across_parallel_steps_repairs_from_the_error() {
    let s = sandbox("command::commands::exec_workflow::dockerfile_preflight_contracts::a_leader_that_shares_a_settings_profile_across_parallel_steps_repairs_from_the_error");
    let session = session(&s);
    let path = s.work().join("workflow.toml");
    let parallel = "[[step]]\nname = 'parser'\nagent = 'claude'\nprompt = 'p'\n\n\
                    [[step]]\nname = 'writer'\nagent = 'claude'\nprompt = 'w'\n";
    std::fs::write(&path, parallel).unwrap();
    let profile = crate::data::settings_profile::SettingsProfileName::parse("work").unwrap();
    let engines = crate::command::dispatch::Engines::for_env(session.env().clone()).unwrap();
    let flags = flags();
    let scope = admission(&session, &flags, &engines, Some(&profile));
    let mut repair = WorkflowRepairLoop::new(&path, "design");
    let RepairDecision::Retry { attempt: 1, error } = repair.record(
        validate_generated_workflow(&path, &scope, &mut Quiet)
            .await
            .map(|(w, _)| w),
    ) else {
        panic!("a shared profile across parallel steps must go back to the leader");
    };
    let error = error.to_string();
    assert!(error.contains("'parser' and 'writer'"), "{error}");
    assert!(error.contains("depends_on = [\"parser\"]"), "{error}");
    // The repair agent is told exactly what to change.
    assert!(repair.prompt().contains(&error), "{}", repair.prompt());
    // The repaired workflow orders the two steps and is accepted.
    std::fs::write(&path, format!("{parallel}depends_on = ['parser']\n")).unwrap();
    assert!(matches!(
        repair.record(
            validate_generated_workflow(&path, &scope, &mut Quiet)
                .await
                .map(|(w, _)| w)
        ),
        RepairDecision::Accepted(_)
    ));
    s.finish();
}
