//! Discovery and production launch delivery must select the same setup.
use awman::{
    command::project::skills::discover,
    data::{config::LaunchMode, fs::SkillDirs, session::AgentName, workspace::WorkspaceAccess},
    engine::{
        agent::{AgentEngine, AgentRunOptions},
        container::options::{OverlayPermission, ResolvedContainerOptions},
    },
};
use std::{path::Path, sync::Arc};

/// Commands launch a read-only plan through a read-only engine.
fn engine_for(engines: &awman::command::dispatch::Engines, access: WorkspaceAccess) -> AgentEngine {
    (*engines.agent_engine)
        .clone()
        .with_read_only_workspace(access.is_read_only())
}

fn put(root: &Path, name: &str, body: &str) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), body).unwrap();
}
#[test]
fn project_discovery_and_native_delivery_agree_despite_competing_repositories() {
    let s = crate::support::sandbox("command::project::skills::project_discovery_and_native_delivery_agree_despite_competing_repositories");
    let f = super::launch_plan::fixture(&s, true, false);
    let selected = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    put(
        &selected.repo_dir().unwrap(),
        "guide",
        "selected project skill",
    );
    put(&selected.global_dir(), "guide", "global shadow");
    put(&selected.global_dir(), "global-only", "global addition");
    for binding in &f.pin.bindings {
        put(
            &binding.host_root.join(".claude/skills"),
            "guide",
            "competing repository skill",
        );
        put(
            &binding.host_root.join(".claude/skills"),
            "sibling-only",
            "never selected",
        );
    }
    let discovered = discover(&f.session, true, &[]).unwrap();
    assert_eq!(discovered.names(), ["global-only", "guide"]);
    assert_eq!(
        discovered.files[Path::new("guide/SKILL.md")],
        b"selected project skill"
    );
    // Provider settings must not reintroduce host skills or hide the carrier.
    for provider in [".claude", ".codex"] {
        put(
            &s.home().join(provider).join("skills"),
            "host-only",
            "unrequested host skill",
        );
        std::fs::write(s.home().join(provider).join("settings.json"), "{}").unwrap();
    }
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    {
        let (agent, mode) = ("codex", LaunchMode::Stdio);
        for access in [WorkspaceAccess::ReadWrite, WorkspaceAccess::ReadOnly] {
            let plan = super::launch_plan::plan(&f, access);
            let options = engine_for(&engines, access)
                .build_options(
                    &f.session,
                    &AgentName::new(agent).unwrap(),
                    &AgentRunOptions {
                        workspace_plan: Some(plan),
                        include_all_skills: true,
                        launch_mode: mode,
                        ..Default::default()
                    },
                )
                .unwrap();
            let launch = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
            let skill_mount = launch
                .overlays
                .iter()
                .find(|m| m.host_path.join("guide/SKILL.md").is_file())
                .unwrap();
            assert_eq!(skill_mount.permission, OverlayPermission::ReadOnly);
            assert!(launch
                .prompt_files
                .iter()
                .any(|guard| guard.host_path() == skill_mount.host_path));
            for (relative, bytes) in &discovered.files {
                assert_eq!(
                    std::fs::read(skill_mount.host_path.join(relative)).unwrap(),
                    *bytes
                );
            }
            assert!(!skill_mount.host_path.join("sibling-only").exists());
            assert!(!skill_mount.host_path.join("host-only").exists());
        }
    }
    // Claude also discovers repository-native .claude/skills. A home carrier
    // cannot override that precedence safely; refusal is required and visible.
    let error = engine_for(&engines, WorkspaceAccess::ReadOnly)
        .build_options(
            &f.session,
            &AgentName::new("claude").unwrap(),
            &AgentRunOptions {
                workspace_plan: Some(super::launch_plan::plan(&f, WorkspaceAccess::ReadOnly)),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("skill_delivery_unsupported"),
        "{error}"
    );
}

#[test]
fn claude_settings_and_selected_skills_use_disjoint_mounts() {
    let s = crate::support::sandbox(
        "command::project::skills::claude_settings_and_selected_skills_use_disjoint_mounts",
    );
    let f = super::launch_plan::fixture(&s, true, false);
    let dirs = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    put(&dirs.repo_dir().unwrap(), "guide", "selected");
    put(&s.home().join(".claude/skills"), "host-only", "unrequested");
    std::fs::write(s.home().join(".claude/settings.json"), "{}").unwrap();
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    let options = engine_for(&engines, WorkspaceAccess::ReadOnly)
        .build_options(
            &f.session,
            &AgentName::new("claude").unwrap(),
            &AgentRunOptions {
                workspace_plan: Some(super::launch_plan::plan(&f, WorkspaceAccess::ReadOnly)),
                ..Default::default()
            },
        )
        .unwrap();
    let launch = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
    let carrier = launch
        .overlays
        .iter()
        .find(|m| m.host_path.join("guide/SKILL.md").is_file())
        .unwrap();
    assert_eq!(carrier.permission, OverlayPermission::ReadOnly);
    assert!(!carrier.host_path.join("host-only").exists());
    assert!(launch
        .overlays
        .iter()
        .any(|m| m.container_path.ends_with(".claude/settings.json")));
}

#[test]
fn named_project_acp_refuses_its_unsupported_prompt_and_directory_delivery() {
    let s = crate::support::sandbox("command::project::skills::named_project_acp_refuses_its_unsupported_prompt_and_directory_delivery");
    let f = super::launch_plan::fixture(&s, true, false);
    let dirs = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    put(&dirs.repo_dir().unwrap(), "guide", "selected");
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime.clone());
    let error = engine_for(&engines, WorkspaceAccess::ReadOnly)
        .build_options(
            &f.session,
            &AgentName::new("cline").unwrap(),
            &AgentRunOptions {
                workspace_plan: Some(super::launch_plan::plan(&f, WorkspaceAccess::ReadOnly)),
                launch_mode: LaunchMode::Acp,
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(
            error,
            awman::engine::error::EngineError::ProjectPromptUndeliverable { .. }
                | awman::engine::error::EngineError::ProjectAgentDirsUnsupported { .. }
        ),
        "{error}"
    );
    assert!(runtime.launches.lock().unwrap().is_empty());
}

#[test]
fn missing_selected_source_never_falls_back_to_a_bound_repository() {
    let s = crate::support::sandbox(
        "command::project::skills::missing_selected_source_never_falls_back_to_a_bound_repository",
    );
    let f = super::launch_plan::fixture(&s, true, false);
    for binding in &f.pin.bindings {
        put(
            &binding.host_root.join(".claude/skills"),
            "sibling",
            "not selected",
        );
    }
    assert!(discover(&f.session, false, &[]).unwrap().files.is_empty());
    assert!(discover(&f.session, false, &["sibling".into()]).is_err());
}

#[test]
fn primary_repo_setup_uses_its_supported_path_and_never_the_secondary() {
    let s = crate::support::sandbox("command::project::skills::primary_repo_setup_uses_its_supported_path_and_never_the_secondary");
    let f = super::launch_plan::fixture(&s, false, false);
    let primary = &f.pin.primary_binding().host_root;
    put(&primary.join(".claude/skills"), "guide", "primary");
    put(
        &primary.join(".awman/skills"),
        "wrong-path",
        "unsupported repo path",
    );
    put(
        &f.pin.bindings[1].host_root.join(".claude/skills"),
        "sibling-only",
        "secondary",
    );
    let discovered = discover(&f.session, false, &[]).unwrap();
    assert_eq!(discovered.names(), ["guide"]);
    assert_eq!(discovered.files[Path::new("guide/SKILL.md")], b"primary");
}

#[test]
fn sandbox_project_skills_are_refused_before_allocation() {
    use awman::command::project::launch_plan::{resolve_launch_plan, LaunchPlanRequest};
    let s = crate::support::sandbox(
        "command::project::skills::sandbox_project_skills_are_refused_before_allocation",
    );
    let f = super::launch_plan::fixture(&s, true, false);
    let dirs = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    put(&dirs.repo_dir().unwrap(), "guide", "selected");
    let runtime = super::launch_plan::Runtime::new(false);
    let err = resolve_launch_plan(
        &f.session,
        &runtime,
        &f.git,
        LaunchPlanRequest {
            access: WorkspaceAccess::ReadOnly,
            agent: None,
            other_guest_paths: vec![],
            checkouts: &[],
        },
    )
    .unwrap_err();
    assert_eq!(err.code(), "project_runtime_unsupported");
    assert_eq!(runtime.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Review finding H1: the isolation check uses each agent's *repository*
/// discovery paths, not its home delivery path. A sibling's `.claude/skills`
/// (which OpenCode, Cursor, Copilot and Cline also read) or `.opencode/skill`
/// refuses those agents, while an agent that does not read it still launches.
#[test]
fn repository_discovery_paths_not_home_paths_decide_refusal() {
    let s = crate::support::sandbox(
        "command::project::skills::repository_discovery_paths_not_home_paths_decide_refusal",
    );
    let f = super::launch_plan::fixture(&s, true, false);
    // The production preflight every named-project launch runs first.
    let build = |agent: &str| {
        awman::command::project::skills::preflight(
            &f.session,
            &awman::engine::agent::first_party::first_party(agent).unwrap(),
        )
    };
    let sibling = f.pin.bindings[1].host_root.clone();
    for (competing, refused, accepted) in [
        (
            ".claude/skills",
            &["opencode", "cursor", "copilot", "cline"][..],
            "codex",
        ),
        (".opencode/skill", &["opencode"][..], "claude"),
        (".github/skills", &["copilot"][..], "codex"),
        (".agents/skills", &["codex", "opencode"][..], "claude"),
    ] {
        put(
            &sibling.join(competing),
            "deploy",
            "competing repository skill",
        );
        for agent in refused {
            let error = build(agent)
                .err()
                .unwrap_or_else(|| panic!("{agent} must be refused with a sibling {competing}"));
            assert!(
                error.to_string().contains("skill_delivery_unsupported"),
                "{agent} {competing}: {error}"
            );
        }
        assert!(
            build(accepted).is_ok(),
            "{accepted} does not read {competing}"
        );
        std::fs::remove_dir_all(sibling.join(competing)).unwrap();
    }
}

/// Review finding H1: a CLI also searches the working directory and its
/// ancestors, so a nested skill directory between the repository root and a
/// `subdir` cwd counts too.
#[test]
fn a_skill_directory_on_the_path_to_the_working_directory_is_checked() {
    let s = crate::support::sandbox(
        "command::project::skills::a_skill_directory_on_the_path_to_the_working_directory_is_checked",
    );
    let root = s.work().join("repo");
    let cwd = root.join("pkg/app");
    std::fs::create_dir_all(&cwd).unwrap();
    let directories =
        awman::data::fs::skill_dirs::discovery_directories([root.as_path()], Some(cwd.as_path()));
    assert_eq!(directories, [root.clone(), root.join("pkg"), cwd.clone()]);
    put(&root.join("pkg/.claude/skills"), "nested", "nested skill");
    let selected = s.work().join("project/.awman/skills");
    let env = crate::support::env_snapshot(&s);
    let dirs = SkillDirs::from_env(&env, None).unwrap();
    let _ = selected;
    let refused = dirs.check_repository_discovery(
        &directories,
        Some(&[".claude/skills".to_string()]),
        Path::new(".claude/skills"),
    );
    assert!(refused.is_err());
    // An unknown (custom) agent is checked against every known convention.
    std::fs::remove_dir_all(root.join("pkg/.claude")).unwrap();
    put(&root.join(".gemini/skills"), "other", "other convention");
    assert!(dirs
        .check_repository_discovery(&directories, None, Path::new(".custom/skills"))
        .is_err());
    assert!(dirs
        .check_repository_discovery(
            &directories,
            Some(&[".claude/skills".to_string()]),
            Path::new(".claude/skills"),
        )
        .is_ok());
}

/// Review finding M5: the engine keeps no copy of a staged skill carrier.
/// The launch owns it, and the copied skill bytes disappear when the launch
/// releases it, however many launches a long-running process makes.
#[test]
fn a_skill_carrier_is_removed_when_its_launch_releases_it() {
    let s = crate::support::sandbox(
        "command::project::skills::a_skill_carrier_is_removed_when_its_launch_releases_it",
    );
    let f = super::launch_plan::fixture(&s, true, false);
    let selected = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    put(
        &selected.repo_dir().unwrap(),
        "guide",
        "selected project skill",
    );
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    for _ in 0..3 {
        let options = engine_for(&engines, WorkspaceAccess::ReadOnly)
            .build_options(
                &f.session,
                &AgentName::new("codex").unwrap(),
                &AgentRunOptions {
                    workspace_plan: Some(super::launch_plan::plan(&f, WorkspaceAccess::ReadOnly)),
                    include_all_skills: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(engines.overlay_engine.pending_skill_carriers(), 0);
        let launch = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
        let carrier = launch
            .overlays
            .iter()
            .find(|m| m.host_path.join("guide/SKILL.md").is_file())
            .unwrap()
            .host_path
            .clone();
        drop(launch);
        assert!(!carrier.exists(), "{} was not removed", carrier.display());
    }
}
