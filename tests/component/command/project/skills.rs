//! Discovery and production launch delivery must select the same setup.
#[cfg(unix)]
use awman::engine::container::options::OverlayPermission;
use awman::{
    command::project::skills::discover,
    data::{config::LaunchMode, fs::SkillDirs, session::AgentName, workspace::WorkspaceAccess},
    engine::{
        agent::{AgentEngine, AgentRunOptions},
        container::options::ResolvedContainerOptions,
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

#[cfg(unix)]
#[test]
fn an_empty_selected_set_masks_repository_discovery_without_an_overlay() {
    for owned in [false, true] {
        let s = crate::support::sandbox(if owned {
            "command::project::skills::an_empty_selected_set_masks_repository_discovery_without_an_overlay::owned"
        } else {
            "command::project::skills::an_empty_selected_set_masks_repository_discovery_without_an_overlay::primary"
        });
        let f = super::launch_plan::fixture(&s, owned, true);
        let dirs = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
        assert!(dirs.resolve(false, &[]).unwrap().files.is_empty());
        for binding in &f.pin.bindings {
            put(
                &binding.host_root.join(".agents/skills"),
                "unselected",
                "unselected",
            );
        }
        let runtime = Arc::new(super::chat_exec::Runtime::new());
        let engines = super::chat_exec::engines(&s, &f.session, runtime);
        let options = engines
            .agent_engine
            .build_options(
                &f.session,
                &AgentName::new("codex").unwrap(),
                &AgentRunOptions {
                    workspace_plan: Some(super::launch_plan::plan(&f, WorkspaceAccess::ReadWrite)),
                    ..Default::default()
                },
            )
            .unwrap();
        let launch = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
        launch
            .validate_project_workspace(launch.project_workspace.as_ref().unwrap())
            .unwrap();
        let carrier = launch
            .overlays
            .iter()
            .find(|m| m.container_path == Path::new("/home/awman/.codex/skills"))
            .unwrap();
        assert_eq!(std::fs::read_dir(&carrier.host_path).unwrap().count(), 0);
        assert_eq!(carrier.permission, OverlayPermission::ReadOnly);
        assert_eq!(launch.project_skill_masks.len(), 2);
        let root = &f.pin.bindings[0].host_root;
        assert!(dirs
            .repository_discovery_for(std::slice::from_ref(root), None, None)
            .unwrap_err()
            .to_string()
            .contains("skill_delivery_unsupported"));
        for unsafe_path in ["", "/absolute", "../skills", ".agents/../skills"] {
            assert!(
                dirs.repository_discovery_for(
                    std::slice::from_ref(root),
                    Some(&[unsafe_path.into()]),
                    None
                )
                .is_err(),
                "{unsafe_path}"
            );
        }
    }
}

#[cfg(unix)] // secure session config copying (host settings) is Unix-only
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
            &binding.host_root.join(".agents/skills"),
            "repo-only",
            "must be hidden",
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
        for agent in ["codex", "claude"] {
            let mode = LaunchMode::Stdio;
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
                launch
                    .validate_project_workspace(launch.project_workspace.as_ref().unwrap())
                    .unwrap();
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
                let relative = if agent == "codex" {
                    ".agents/skills"
                } else {
                    ".claude/skills"
                };
                for repo in launch.project_workspace.as_ref().unwrap().plan().repos() {
                    let mask = launch
                        .overlays
                        .iter()
                        .find(|m| m.container_path == repo.guest_path.join(relative))
                        .unwrap();
                    assert_eq!(mask.permission, OverlayPermission::ReadOnly);
                    assert_eq!(std::fs::read_dir(&mask.host_path).unwrap().count(), 0);
                    // The native source stays intact on the host.
                    assert!(std::fs::read_dir(repo.host_path.join(relative))
                        .unwrap()
                        .next()
                        .is_some());
                }
                let mut forged = launch.clone();
                let mask = forged
                    .overlays
                    .iter_mut()
                    .find(|m| {
                        m.container_path.starts_with("/workspace/repos")
                            && m.container_path.ends_with(relative)
                    })
                    .unwrap();
                mask.permission = OverlayPermission::ReadWrite;
                assert!(forged
                    .validate_project_workspace(forged.project_workspace.as_ref().unwrap())
                    .is_err());
            }
        }
    }
}

#[cfg(unix)] // secure session config copying (host settings) is Unix-only
#[test]
fn claude_settings_remain_writable_beneath_selected_read_only_skills() {
    let s = crate::support::sandbox(
        "command::project::skills::claude_settings_remain_writable_beneath_selected_read_only_skills",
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
    let settings = launch
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with(".claude"))
        .unwrap();
    assert_eq!(settings.permission, OverlayPermission::ReadWrite);
    assert!(settings.host_path.join("settings.json").is_file());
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
/// is isolated for those agents; an unrelated native convention is left alone.
#[test]
fn known_repository_discovery_paths_are_isolated() {
    let s = crate::support::sandbox(
        "command::project::skills::known_repository_discovery_paths_are_isolated",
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
            build(agent).unwrap();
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
    let known = [".claude/skills".to_string()];
    // A known adapter masks the nested directory; an unknown one is refused.
    assert_eq!(
        dirs.repository_discovery(&directories, Some(&known), Path::new(".claude/skills"))
            .unwrap(),
        [root.join("pkg/.claude/skills")]
    );
    assert!(dirs
        .repository_discovery(&directories, None, Path::new(".custom/skills"))
        .is_err());
    // An unknown (custom) agent is checked against every known convention.
    std::fs::remove_dir_all(root.join("pkg/.claude")).unwrap();
    put(&root.join(".gemini/skills"), "other", "other convention");
    assert!(dirs
        .repository_discovery(&directories, None, Path::new(".custom/skills"))
        .is_err());
    assert!(dirs
        .repository_discovery(&directories, Some(&known), Path::new(".claude/skills"))
        .unwrap()
        .is_empty());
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

#[cfg(unix)]
#[test]
fn skill_masks_refuse_symlinks_and_unknown_discovery_and_recheck_before_launch() {
    let s = crate::support::sandbox("command::project::skills::skill_masks_refuse_symlinks_and_unknown_discovery_and_recheck_before_launch");
    let f = super::launch_plan::fixture(&s, true, false);
    let root = &f.pin.bindings[0].host_root;
    put(&root.join(".agents/skills"), "guide", "repository skill");
    let mut unknown = awman::engine::agent::first_party::first_party("codex").unwrap();
    unknown.repo_skill_discovery = None;
    assert!(awman::command::project::skills::preflight(&f.session, &unknown).is_err());
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    let options = engine_for(&engines, WorkspaceAccess::ReadOnly)
        .build_options(
            &f.session,
            &AgentName::new("codex").unwrap(),
            &AgentRunOptions {
                workspace_plan: Some(super::launch_plan::plan(&f, WorkspaceAccess::ReadOnly)),
                ..Default::default()
            },
        )
        .unwrap();
    let launch = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
    launch
        .validate_project_workspace(launch.project_workspace.as_ref().unwrap())
        .unwrap();
    let carriers: Vec<_> = launch
        .overlays
        .iter()
        .filter(|mount| mount.container_path.ends_with(".agents/skills"))
        .map(|mount| mount.host_path.clone())
        .collect();
    std::fs::rename(root.join(".agents"), root.join("saved-agents")).unwrap();
    std::os::unix::fs::symlink(root.join("saved-agents"), root.join(".agents")).unwrap();
    assert!(launch
        .validate_project_workspace(launch.project_workspace.as_ref().unwrap())
        .is_err());
    assert!(awman::command::project::skills::preflight(
        &f.session,
        &awman::engine::agent::first_party::first_party("codex").unwrap()
    )
    .is_err());
    drop(launch);
    assert!(carriers.iter().all(|path| !path.exists()));
}

#[cfg(unix)]
#[test]
fn project_profile_history_is_mounted_without_a_settings_snapshot() {
    use awman::engine::agent::profile_state::ProfileRunState;
    let s = crate::support::sandbox(
        "command::project::skills::project_profile_history_is_mounted_without_a_settings_snapshot",
    );
    let f = super::launch_plan::fixture(&s, true, false);
    let run_dir = s.work().join("profile-run");
    std::fs::create_dir_all(run_dir.join(".codex/sessions")).unwrap();
    std::fs::create_dir_all(run_dir.join(".codex-sqlite")).unwrap();
    let history = run_dir.join(".codex/sessions/large.jsonl");
    std::fs::File::create(&history)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    let selected = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    put(&selected.repo_dir().unwrap(), "guide", "project skill");
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    let options = engine_for(&engines, WorkspaceAccess::ReadWrite)
        .build_options(
            &f.session,
            &AgentName::new("codex").unwrap(),
            &AgentRunOptions {
                workspace_plan: Some(super::launch_plan::plan(&f, WorkspaceAccess::ReadWrite)),
                profile_state: Some(ProfileRunState {
                    run_dir: run_dir.clone(),
                    execution_id: awman::data::ids::ExecutionId::new(),
                }),
                ..Default::default()
            },
        )
        .unwrap();
    let launch = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
    let mount = launch
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with(".codex"))
        .unwrap();
    assert_eq!(mount.host_path, run_dir.join(".codex"));
    assert_eq!(
        std::fs::metadata(mount.host_path.join("sessions/large.jsonl"))
            .unwrap()
            .len(),
        64 * 1024 * 1024
    );
    let skill = launch
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with(".codex/skills"))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(skill.host_path.join("guide/SKILL.md")).unwrap(),
        "project skill"
    );
}
