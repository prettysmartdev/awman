//! Discovery and production launch delivery select the same setup source.
//! Repository skill folders are never masked: they are reported (WI 0160).
#[cfg(unix)]
use awman::engine::container::options::OverlayPermission;
use awman::{
    command::project::skills::{discover, preflight},
    data::{
        config::LaunchMode,
        fs::{skill_dirs::repository_inventory, SkillDirs},
        session::AgentName,
        skill_warning::{
            SkillOutcome, SkillResolution, SkillSourceKind, SkillWarning, SkillWarningKind,
        },
        workspace::WorkspaceAccess,
    },
    engine::{
        agent::{
            definition::AgentDefinition, first_party::first_party, AgentEngine, AgentRunOptions,
        },
        container::options::ResolvedContainerOptions,
    },
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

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

fn agent(name: &str) -> AgentDefinition {
    first_party(name).unwrap()
}

/// A definition that declares no repository discovery folders, like a
/// custom agent written before `settings.repo_skill_discovery` existed.
fn undeclared(name: &str) -> AgentDefinition {
    let mut def = agent(name);
    def.repo_skill_discovery = None;
    def
}

/// Every mount beneath `/workspace/repos` is one of the plan's own
/// repository roots, and no mask carrier exists.
fn assert_no_repository_masks(launch: &ResolvedContainerOptions, context: &str) {
    let roots: Vec<_> = launch
        .project_workspace
        .as_ref()
        .expect("project launch")
        .plan()
        .repos()
        .iter()
        .map(|repo| repo.guest_path.clone())
        .collect();
    for mount in &launch.overlays {
        if mount.container_path.starts_with("/workspace/repos") {
            assert!(
                roots.contains(&mount.container_path)
                    || launch
                        .git_plans()
                        .iter()
                        .any(|plan| plan
                            .mounts()
                            .iter()
                            .any(|protected| protected.host() == mount.host_path
                                && protected.guest() == mount.container_path
                                && protected.permission() == mount.permission)),
                "{context}: extra mount inside a repository: {mount:?}"
            );
        }
        assert!(
            !mount
                .host_path
                .to_string_lossy()
                .contains("awman-skill-mask"),
            "{context}: mask carrier {mount:?}"
        );
    }
}

/// The repository discovery warning naming `folder` as the other side.
fn discovery_warning<'a>(warnings: &'a [SkillWarning], folder: &Path) -> &'a SkillWarning {
    warnings
        .iter()
        .find(|w| {
            w.kind == SkillWarningKind::RepositoryDiscovery
                && w.other.as_ref().is_some_and(|o| o.path == folder)
        })
        .unwrap_or_else(|| panic!("no warning for {}: {warnings:#?}", folder.display()))
}

/// Point `skills.setupDir` at `dir` (or clear it) in the private global
/// config, then reload the session's effective configuration.
fn set_setup_dir(f: &mut super::launch_plan::Fixture, dir: Option<&str>) {
    let path = awman::data::config::file::global_config_path(&f.env).unwrap();
    let mut config: serde_json::Value = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    match dir {
        Some(dir) => config["skills"] = serde_json::json!({ "setupDir": dir }),
        None => {
            config.as_object_mut().unwrap().remove("skills");
        }
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    f.session.reload_config().unwrap();
}

fn launch(
    f: &super::launch_plan::Fixture,
    engines: &awman::command::dispatch::Engines,
    agent: &str,
    run: AgentRunOptions,
) -> ResolvedContainerOptions {
    let options = engine_for(engines, WorkspaceAccess::ReadOnly)
        .build_options(
            &f.session,
            &AgentName::new(agent).unwrap(),
            &AgentRunOptions {
                workspace_plan: Some(super::launch_plan::plan(f, WorkspaceAccess::ReadOnly)),
                ..run
            },
        )
        .unwrap_or_else(|e| panic!("{agent}: {e}"));
    let launch = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
    launch
        .validate_project_workspace(launch.project_workspace.as_ref().unwrap())
        .unwrap();
    launch
}

/// An empty selected set masks nothing and fabricates no collision: the
/// repositories' own skill folders stay visible but share no name with a
/// delivered skill, an undeclared adapter passes preflight, and no carrier
/// is staged (WI 0161). The host's native skills still never reach the agent:
/// the private settings copy leaves out the nested skills directory.
#[cfg(unix)]
#[test]
fn an_empty_selected_set_masks_nothing_and_fabricates_no_collision() {
    for owned in [false, true] {
        let s = crate::support::sandbox(if owned {
            "command::project::skills::an_empty_selected_set_masks_nothing_and_fabricates_no_collision::owned"
        } else {
            "command::project::skills::an_empty_selected_set_masks_nothing_and_fabricates_no_collision::primary"
        });
        let f = super::launch_plan::fixture(&s, owned, true);
        let primary = f.pin.primary_binding().host_root.clone();
        let secondary = f.pin.bindings[1].host_root.clone();
        if !owned {
            // The primary setup folder exists but holds no skill.
            std::fs::create_dir_all(primary.join(".codex/skills")).unwrap();
        }
        // A native skill in the host's own codex home.
        put(
            &s.home().join(".codex/skills"),
            "native",
            "NATIVE-HOST-SKILL",
        );
        put(
            &secondary.join(".agents/skills"),
            "unselected",
            "SENTINEL-BODY-0160",
        );
        let codex = agent("codex");
        assert!(discover(&f.session, &codex, false, &[])
            .unwrap()
            .files
            .is_empty());
        preflight(&f.session, &codex).unwrap();
        preflight(&f.session, &undeclared("codex")).unwrap();
        let runtime = Arc::new(super::chat_exec::Runtime::new());
        let engines = super::chat_exec::engines(&s, &f.session, runtime);
        let launch = launch(&f, &engines, "codex", AgentRunOptions::default());
        assert_no_repository_masks(&launch, &format!("owned={owned}"));
        assert!(
            !launch
                .overlays
                .iter()
                .any(|m| m.container_path == Path::new("/home/awman/.codex/skills")),
            "owned={owned}: no carrier for an empty set"
        );
        assert!(
            launch
                .overlays
                .iter()
                .any(|m| m.container_path == Path::new("/home/awman/.codex")),
            "owned={owned}: the private settings copy is mounted"
        );
        for m in launch
            .overlays
            .iter()
            .filter(|m| m.container_path.starts_with("/home/awman/.codex"))
        {
            assert!(
                !m.host_path.join("skills/native/SKILL.md").exists(),
                "owned={owned}: native host skills copied into {}",
                m.container_path.display()
            );
        }
        let folder = secondary.join(".agents/skills");
        assert!(
            launch.skill_warnings.is_empty(),
            "owned={owned}: {:#?}",
            launch.skill_warnings
        );
        // The folder stays visible to the agent: its host source is intact.
        assert!(folder.join("unselected/SKILL.md").is_file());
    }
}

/// The selected setup source wins over a global skill of the same name and
/// warns; the bound repositories' own folders are not delivered and stay
/// visible; only a folder sharing a delivered name is a collision.
#[cfg(unix)] // secure session config copying (host settings) is Unix-only
#[test]
fn project_discovery_and_native_delivery_agree_and_competing_repository_folders_warn() {
    let s = crate::support::sandbox("command::project::skills::project_discovery_and_native_delivery_agree_and_competing_repository_folders_warn");
    let f = super::launch_plan::fixture(&s, true, false);
    let selected = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    let selected_dir = selected.repo_dir().unwrap();
    put(&selected_dir, "guide", "selected project skill");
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
            "repository-only skill",
        );
        put(
            &binding.host_root.join(".claude/skills"),
            "sibling-only",
            "never selected",
        );
    }
    let discovered = discover(&f.session, &agent("codex"), true, &[]).unwrap();
    assert_eq!(discovered.names(), ["global-only", "guide"]);
    assert_eq!(
        discovered.files[Path::new("guide/SKILL.md")],
        b"selected project skill"
    );
    let collision = discovered
        .warnings
        .iter()
        .find(|w| w.kind == SkillWarningKind::DeliveredNameCollision)
        .unwrap_or_else(|| panic!("{:#?}", discovered.warnings));
    assert_eq!(collision.subject.source, SkillSourceKind::SelectedSetup);
    assert_eq!(collision.subject.path, selected_dir.join("guide"));
    let other = collision.other.as_ref().unwrap();
    assert_eq!(other.source, SkillSourceKind::Global);
    assert_eq!(other.path, selected.global_dir().join("guide"));
    assert_eq!(collision.outcome, SkillOutcome::SubjectWins);
    assert!(collision.text().contains("the selected setup wins"));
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
    for agent in ["codex", "claude"] {
        for access in [WorkspaceAccess::ReadWrite, WorkspaceAccess::ReadOnly] {
            let plan = super::launch_plan::plan(&f, access);
            let options = engine_for(&engines, access)
                .build_options(
                    &f.session,
                    &AgentName::new(agent).unwrap(),
                    &AgentRunOptions {
                        workspace_plan: Some(plan),
                        include_all_skills: true,
                        launch_mode: LaunchMode::Stdio,
                        ..Default::default()
                    },
                )
                .unwrap();
            let launch = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
            launch
                .validate_project_workspace(launch.project_workspace.as_ref().unwrap())
                .unwrap();
            assert_no_repository_masks(&launch, agent);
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
            assert!(!skill_mount.host_path.join("repo-only").exists());
            assert!(!skill_mount.host_path.join("host-only").exists());
            let relative = if agent == "codex" {
                ".agents/skills"
            } else {
                ".claude/skills"
            };
            for repo in launch.project_workspace.as_ref().unwrap().plan().repos() {
                let folder = repo.host_path.join(relative);
                // The agent still sees the repository's own folder.
                assert!(std::fs::read_dir(&folder).unwrap().next().is_some());
                if agent == "codex" {
                    // `.agents/skills` holds only `repo-only`: no shared
                    // name, so folder presence alone is not a collision.
                    assert!(
                        !launch
                            .skill_warnings
                            .iter()
                            .any(|w| w.other.as_ref().is_some_and(|o| o.path == folder)),
                        "{:#?}",
                        launch.skill_warnings
                    );
                    continue;
                }
                let warning = discovery_warning(&launch.skill_warnings, &folder);
                assert_eq!(warning.outcome, SkillOutcome::AgentDecides, "{agent}");
                assert!(warning.is_collision());
                {
                    // The same name as a delivered skill: both paths named.
                    assert_eq!(warning.subject.skills, ["guide"]);
                    assert_eq!(warning.other.as_ref().unwrap().skills, ["guide"]);
                    let text = warning.text();
                    assert!(
                        text.contains(&selected_dir.join("guide").display().to_string()),
                        "{text}"
                    );
                    assert!(text.contains(&folder.display().to_string()), "{text}");
                }
            }
            // The selected-vs-global collision reaches the launch once.
            assert_eq!(
                launch
                    .skill_warnings
                    .iter()
                    .filter(|w| w.kind == SkillWarningKind::DeliveredNameCollision)
                    .count(),
                1,
                "{agent}: {:#?}",
                launch.skill_warnings
            );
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
    let launch = launch(&f, &engines, "claude", AgentRunOptions::default());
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

/// A selected skill replaces the same-named skill in the agent's configured
/// home skills directory (the private settings copy never carries it), and
/// the launch says so, naming both paths.
#[cfg(unix)] // secure session config copying (host settings) is Unix-only
#[test]
fn a_selected_skill_replaces_the_agents_home_skill_and_warns() {
    let s = crate::support::sandbox(
        "command::project::skills::a_selected_skill_replaces_the_agents_home_skill_and_warns",
    );
    let f = super::launch_plan::fixture(&s, true, false);
    let dirs = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    put(&dirs.repo_dir().unwrap(), "guide", "selected");
    let home_skill = s.home().join(".claude/skills/guide");
    put(
        &s.home().join(".claude/skills"),
        "guide",
        "SENTINEL-BODY-0160",
    );
    std::fs::write(s.home().join(".claude/settings.json"), "{}").unwrap();
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    let launch = launch(&f, &engines, "claude", AgentRunOptions::default());
    let carrier = launch
        .overlays
        .iter()
        .find(|m| m.host_path.join("guide/SKILL.md").is_file())
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(carrier.host_path.join("guide/SKILL.md")).unwrap(),
        "selected"
    );
    let warning = launch
        .skill_warnings
        .iter()
        .find(|w| w.kind == SkillWarningKind::AgentSettingsReplaced)
        .unwrap_or_else(|| panic!("{:#?}", launch.skill_warnings));
    assert_eq!(warning.subject.source, SkillSourceKind::SelectedSetup);
    let other = warning.other.as_ref().unwrap();
    assert_eq!(other.path, home_skill);
    assert_eq!(
        other.source,
        SkillSourceKind::AgentSettings {
            agent: "claude".into()
        }
    );
    assert_eq!(warning.outcome, SkillOutcome::SubjectWins);
    let text = warning.text();
    assert!(text.contains("agent settings for claude"), "{text}");
    assert!(text.contains(&home_skill.display().to_string()), "{text}");
    assert!(text.contains("To resolve: rename or remove"), "{text}");
    assert!(!text.contains("SENTINEL-BODY-0160"), "{text}");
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

/// Project-owned setup never falls back to a bound repository: the
/// repositories' folders are not delivered, stay visible, and are not
/// collisions while nothing delivered shares their names.
#[cfg(unix)]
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
    let claude = agent("claude");
    assert!(discover(&f.session, &claude, false, &[])
        .unwrap()
        .files
        .is_empty());
    assert!(discover(&f.session, &claude, false, &["sibling".into()]).is_err());
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    let launch = launch(&f, &engines, "claude", AgentRunOptions::default());
    assert_no_repository_masks(&launch, "claude");
    assert!(!launch
        .overlays
        .iter()
        .any(|m| m.host_path.join("sibling/SKILL.md").is_file()
            && !m.container_path.starts_with("/workspace/repos")));
    // Nothing is delivered, so the repositories' folders share no name with
    // a delivered skill: no collision, and no project folder was created.
    assert!(
        launch.skill_warnings.is_empty(),
        "{:#?}",
        launch.skill_warnings
    );
    assert!(!f.pin.setup_root.skills_dir().exists());
    for binding in &f.pin.bindings {
        assert!(binding
            .host_root
            .join(".claude/skills/sibling/SKILL.md")
            .is_file());
    }
}

/// Primary-repository setup: `skills.setupDir`, then the agent's declared
/// folders in order, then `.agents/skills`. The first existing folder wins,
/// even when empty. Other existing candidates are not collisions by
/// presence alone; one that the agent discovers and that shares a delivered
/// name is. The secondary repository is never selected, and with no folder
/// in the primary repository there are no setup skills and no warning.
#[test]
fn setup_source_order_is_setting_then_declared_then_agents_skills_and_never_the_secondary() {
    let s = crate::support::sandbox("command::project::skills::setup_source_order_is_setting_then_declared_then_agents_skills_and_never_the_secondary");
    let mut f = super::launch_plan::fixture(&s, false, false);
    let primary = f.pin.primary_binding().host_root.clone();
    let secondary = f.pin.bindings[1].host_root.clone();
    put(&primary.join(".agents/skills"), "fallback", "fallback");
    put(&primary.join(".codex/skills"), "declared", "declared");
    put(&primary.join("custom/skills"), "configured", "configured");
    put(
        &primary.join(".awman/skills"),
        "wrong-path",
        "unsupported repo path",
    );
    for folder in [".codex/skills", ".agents/skills", "custom/skills"] {
        put(&secondary.join(folder), "sibling-only", "secondary");
    }
    let codex = agent("codex");
    let quiet = |warnings: &[SkillWarning]| {
        assert!(warnings.is_empty(), "{warnings:#?}");
    };

    // 2. The declared folders, in order, before the fallback.
    let declared = discover(&f.session, &codex, false, &[]).unwrap();
    assert_eq!(declared.names(), ["declared"]);
    quiet(&declared.warnings);
    // Existence selects a folder even when it is empty: do not silently
    // replace an empty first candidate with a populated fallback, and do
    // not report the fallback by its presence.
    std::fs::remove_dir_all(primary.join(".codex/skills/declared")).unwrap();
    let empty = discover(&f.session, &codex, false, &[]).unwrap();
    assert!(empty.files.is_empty());
    quiet(&empty.warnings);
    // A helper-only folder is still not a skill.
    std::fs::create_dir_all(primary.join(".codex/skills/helper")).unwrap();
    std::fs::write(primary.join(".codex/skills/helper/notes.md"), "notes").unwrap();
    assert!(discover(&f.session, &codex, false, &[])
        .unwrap()
        .files
        .is_empty());
    std::fs::remove_dir_all(primary.join(".codex/skills/helper")).unwrap();
    put(&primary.join(".codex/skills"), "declared", "declared");
    // 3. `.agents/skills` for an agent that declares nothing.
    let fallback = discover(&f.session, &undeclared("codex"), false, &[]).unwrap();
    assert_eq!(fallback.names(), ["fallback"]);
    // 1. The explicit setting wins over both.
    set_setup_dir(&mut f, Some("custom/skills"));
    let configured = discover(&f.session, &codex, false, &[]).unwrap();
    assert_eq!(configured.names(), ["configured"]);
    quiet(&configured.warnings);
    // A configured folder that does not exist is a diagnostic, not a
    // collision; the order continues.
    set_setup_dir(&mut f, Some("missing/skills"));
    let missing = discover(&f.session, &codex, false, &[]).unwrap();
    assert_eq!(missing.names(), ["declared"]);
    assert_eq!(missing.warnings.len(), 1, "{:#?}", missing.warnings);
    let notice = &missing.warnings[0];
    assert_eq!(notice.kind, SkillWarningKind::SetupDirMissing);
    assert!(!notice.is_collision());
    assert_eq!(notice.subject.path, primary.join("missing/skills"));
    assert!(notice.text().contains("does not exist"));
    // Delivery agrees with discovery, and the secondary is never selected.
    set_setup_dir(&mut f, Some("custom/skills"));
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    let launched = launch(&f, &engines, "codex", AgentRunOptions::default());
    let carrier = launched
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/home/awman/.codex/skills"))
        .unwrap();
    assert!(carrier.host_path.join("configured/SKILL.md").is_file());
    for absent in ["declared", "fallback", "sibling-only", "wrong-path"] {
        assert!(!carrier.host_path.join(absent).exists(), "{absent}");
    }
    quiet(&launched.skill_warnings);
    // An unselected candidate the agent discovers that shares a delivered
    // name is a genuine collision, with the primary-setup remedy.
    put(&primary.join(".agents/skills"), "configured", "shadow");
    let launched = launch(&f, &engines, "codex", AgentRunOptions::default());
    let warning = discovery_warning(&launched.skill_warnings, &primary.join(".agents/skills"));
    assert!(warning.is_collision());
    assert_eq!(warning.subject.source, SkillSourceKind::SelectedSetup);
    assert_eq!(warning.other.as_ref().unwrap().skills, ["configured"]);
    assert_eq!(warning.outcome, SkillOutcome::AgentDecides);
    assert_eq!(warning.resolution, SkillResolution::SetSetupDir);
    assert_eq!(
        launched.skill_warnings.len(),
        1,
        "{:#?}",
        launched.skill_warnings
    );
    std::fs::remove_dir_all(primary.join(".agents/skills/configured")).unwrap();

    // No folder in the primary repository: the populated secondary is
    // discovered, never becomes the selected source, and shares no name
    // with a delivered skill, so nothing is reported.
    set_setup_dir(&mut f, None);
    for folder in [".agents", ".codex", "custom"] {
        std::fs::remove_dir_all(primary.join(folder)).unwrap();
    }
    let none = discover(&f.session, &codex, false, &[]).unwrap();
    assert!(none.files.is_empty());
    quiet(&none.warnings);
    let launched = launch(&f, &engines, "codex", AgentRunOptions::default());
    assert_no_repository_masks(&launched, "no primary source");
    assert!(
        !launched
            .overlays
            .iter()
            .any(|m| m.container_path == Path::new("/home/awman/.codex/skills")),
        "a missing source must not invent a native skill carrier"
    );
    quiet(&launched.skill_warnings);
    // With no discoverable folders either, there is no warning at all.
    for folder in [".agents", ".codex", "custom"] {
        std::fs::remove_dir_all(secondary.join(folder)).unwrap();
    }
    let launched = launch(&f, &engines, "codex", AgentRunOptions::default());
    assert!(
        launched.skill_warnings.is_empty(),
        "{:#?}",
        launched.skill_warnings
    );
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

/// The production preflight every named-project launch runs first passes
/// for every agent, known or undeclared, whatever skill folders a sibling
/// repository holds: nothing is isolated, so nothing can refuse.
#[test]
fn preflight_passes_for_every_agent_whatever_repository_folders_exist() {
    let s = crate::support::sandbox(
        "command::project::skills::preflight_passes_for_every_agent_whatever_repository_folders_exist",
    );
    let f = super::launch_plan::fixture(&s, true, false);
    let sibling = f.pin.bindings[1].host_root.clone();
    let agents: Vec<AgentDefinition> =
        ["opencode", "cursor", "copilot", "cline", "codex", "claude"]
            .into_iter()
            .map(agent)
            .chain([undeclared("codex")])
            .collect();
    for competing in [
        ".claude/skills",
        ".opencode/skill",
        ".github/skills",
        ".agents/skills",
        ".pi/skills",
    ] {
        put(
            &sibling.join(competing),
            "deploy",
            "competing repository skill",
        );
        for def in &agents {
            preflight(&f.session, def)
                .unwrap_or_else(|e| panic!("{} with {competing}: {e}", def.name));
        }
        std::fs::remove_dir_all(sibling.join(competing)).unwrap();
    }
}

/// A CLI also searches the working directory and its ancestors, so a nested
/// skill folder between the repository root and a `subdir` cwd is in the
/// inventory. A declaration narrows it to the declared folders; an
/// undeclared adapter is inventoried against every known convention. The
/// inventory is names only and never an error.
#[test]
fn a_skill_folder_on_the_path_to_the_working_directory_is_inventoried() {
    let s = crate::support::sandbox(
        "command::project::skills::a_skill_folder_on_the_path_to_the_working_directory_is_inventoried",
    );
    let root = s.work().join("repo");
    let cwd = root.join("pkg/app");
    std::fs::create_dir_all(&cwd).unwrap();
    let directories =
        awman::data::fs::skill_dirs::discovery_directories([root.as_path()], Some(cwd.as_path()));
    assert_eq!(directories, [root.clone(), root.join("pkg"), cwd.clone()]);
    put(
        &root.join("pkg/.claude/skills"),
        "nested",
        "SENTINEL-BODY-0160",
    );
    let known = [".claude/skills".to_string()];
    let paths = |declared: Option<&[String]>| -> Vec<(PathBuf, Vec<String>, bool)> {
        repository_inventory(&directories, declared, None, None)
            .into_iter()
            .map(|folder| (folder.path, folder.skills, folder.declared))
            .collect()
    };
    assert_eq!(
        paths(Some(&known)),
        [(root.join("pkg/.claude/skills"), vec!["nested".into()], true)]
    );
    assert_eq!(
        paths(None),
        [(
            root.join("pkg/.claude/skills"),
            vec!["nested".into()],
            false
        )]
    );
    // Another convention: only an undeclared adapter's inventory names it.
    std::fs::remove_dir_all(root.join("pkg/.claude")).unwrap();
    put(&root.join(".gemini/skills"), "other", "other convention");
    assert!(paths(Some(&known)).is_empty());
    assert_eq!(
        paths(None),
        [(root.join(".gemini/skills"), vec!["other".into()], false)]
    );
    // The selected folder itself is not reported as a competitor.
    assert!(
        repository_inventory(&directories, None, None, Some(&root.join(".gemini/skills")))
            .is_empty()
    );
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

/// A linked discovery folder is never followed and never refuses: an
/// undeclared adapter passes preflight, the launch proceeds before and
/// after `.agents` becomes a link, and the link is a diagnostic by path.
#[cfg(unix)]
#[test]
fn linked_and_undeclared_discovery_never_refuses_and_creates_no_masks() {
    let s = crate::support::sandbox("command::project::skills::linked_and_undeclared_discovery_never_refuses_and_creates_no_masks");
    let f = super::launch_plan::fixture(&s, true, false);
    let root = f.pin.bindings[0].host_root.clone();
    put(&root.join(".agents/skills"), "guide", "repository skill");
    preflight(&f.session, &undeclared("codex")).unwrap();
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    let before = launch(&f, &engines, "codex", AgentRunOptions::default());
    assert_no_repository_masks(&before, "real folder");
    // Nothing delivered shares its name: presence alone is no collision.
    assert!(
        before.skill_warnings.is_empty(),
        "{:#?}",
        before.skill_warnings
    );
    std::fs::rename(root.join(".agents"), root.join("saved-agents")).unwrap();
    std::os::unix::fs::symlink(root.join("saved-agents"), root.join(".agents")).unwrap();
    before
        .validate_project_workspace(before.project_workspace.as_ref().unwrap())
        .unwrap();
    preflight(&f.session, &agent("codex")).unwrap();
    let after = launch(&f, &engines, "codex", AgentRunOptions::default());
    assert_no_repository_masks(&after, "linked folder");
    let notice = after
        .skill_warnings
        .iter()
        .find(|w| {
            w.kind == SkillWarningKind::NotARealDirectory
                && w.subject.path == root.join(".agents/skills")
        })
        .unwrap_or_else(|| panic!("{:#?}", after.skill_warnings));
    assert_eq!(notice.resolution, SkillResolution::ReplaceLink);
    assert!(notice.text().contains("not a real directory"));
    assert!(!notice.is_collision());
    assert!(
        !notice.text().contains("skills.setupDir"),
        "{}",
        notice.text()
    );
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

/// Both setup modes: a missing, empty or helper-only selected source
/// delivers nothing and stages no carrier; only a verified `<name>/SKILL.md`
/// activates delivery. Repository folders with disjoint names are visible
/// and never reported, and nothing creates the project skills folder.
#[cfg(unix)]
#[test]
fn only_verified_setup_skills_activate_delivery_in_both_modes() {
    for owned in [false, true] {
        let s = crate::support::sandbox(if owned {
            "command::project::skills::only_verified_setup_skills_activate_delivery_in_both_modes::owned"
        } else {
            "command::project::skills::only_verified_setup_skills_activate_delivery_in_both_modes::primary"
        });
        let f = super::launch_plan::fixture(&s, owned, false);
        let setup = if owned {
            f.pin.setup_root.skills_dir()
        } else {
            f.pin.primary_binding().host_root.join(".codex/skills")
        };
        let secondary = f.pin.bindings[1].host_root.clone();
        put(&secondary.join(".agents/skills"), "repo-only", "repository");
        let runtime = Arc::new(super::chat_exec::Runtime::new());
        let engines = super::chat_exec::engines(&s, &f.session, runtime);
        for state in ["absent", "empty", "helper-only", "populated"] {
            let context = format!("owned={owned}/{state}");
            match state {
                "absent" => {}
                "empty" => std::fs::create_dir_all(&setup).unwrap(),
                "helper-only" => {
                    std::fs::create_dir_all(setup.join("notes")).unwrap();
                    std::fs::write(setup.join("notes/helper.md"), "helper").unwrap();
                    std::fs::write(setup.join("README.md"), "readme").unwrap();
                }
                _ => put(&setup, "guide", "selected"),
            }
            let launch = launch(&f, &engines, "codex", AgentRunOptions::default());
            assert_no_repository_masks(&launch, &context);
            let carrier = launch
                .overlays
                .iter()
                .find(|m| m.container_path == Path::new("/home/awman/.codex/skills"));
            assert_eq!(carrier.is_some(), state == "populated", "{context}");
            if let Some(carrier) = carrier {
                assert!(carrier.host_path.join("guide/SKILL.md").is_file());
                assert!(!carrier.host_path.join("notes").exists(), "{context}");
            }
            assert!(
                launch.skill_warnings.is_empty(),
                "{context}: {:#?}",
                launch.skill_warnings
            );
            assert_eq!(engines.overlay_engine.pending_skill_carriers(), 0);
            if state == "absent" {
                assert!(!setup.exists(), "{context}: a launch created {setup:?}");
            }
        }
        assert!(secondary
            .join(".agents/skills/repo-only/SKILL.md")
            .is_file());
    }
}

/// An explicit global overlay is independent of project setup: with no
/// setup skills at all, a repository skill sharing its name is a genuine
/// collision, in every repository that holds one, and a repository with a
/// disjoint name is not reported. The launch always goes ahead.
#[cfg(unix)]
#[test]
fn explicit_overlays_collide_across_repositories_even_without_setup_skills() {
    let s = crate::support::sandbox(
        "command::project::skills::explicit_overlays_collide_across_repositories_even_without_setup_skills",
    );
    let f = super::launch_plan::fixture_with(&s, true, false, &["ops"]);
    let dirs = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    put(&dirs.global_dir(), "deploy", "global deploy");
    let roots: Vec<_> = f.pin.bindings.iter().map(|b| b.host_root.clone()).collect();
    // api: disjoint; web and ops: overlapping.
    put(&roots[0].join(".agents/skills"), "other", "api");
    put(&roots[1].join(".agents/skills"), "deploy", "web");
    put(&roots[2].join(".agents/skills"), "deploy", "ops");
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    let launch = launch(
        &f,
        &engines,
        "codex",
        AgentRunOptions {
            named_skills: vec!["deploy".into()],
            ..Default::default()
        },
    );
    assert_no_repository_masks(&launch, "explicit");
    let carrier = launch
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/home/awman/.codex/skills"))
        .unwrap();
    assert!(carrier.host_path.join("deploy/SKILL.md").is_file());
    assert!(!f.pin.setup_root.skills_dir().exists());
    for root in &roots[1..] {
        let warning = discovery_warning(&launch.skill_warnings, &root.join(".agents/skills"));
        assert!(warning.is_collision());
        assert_eq!(
            warning.subject.source,
            SkillSourceKind::Overlay {
                reference: "deploy".into()
            }
        );
        assert_eq!(warning.other.as_ref().unwrap().skills, ["deploy"]);
        assert_eq!(
            warning.resolution,
            SkillResolution::ChangeSkillOverlay {
                reference: "deploy".into()
            }
        );
        assert!(!warning.text().contains("skills.setupDir"));
    }
    assert!(!launch.skill_warnings.iter().any(|w| w
        .other
        .as_ref()
        .is_some_and(|o| o.path.starts_with(&roots[0]))));
    assert_eq!(
        launch.skill_warnings.len(),
        2,
        "{:#?}",
        launch.skill_warnings
    );
}

/// A same-named child of the agent's host native skills directory collides
/// only when it is an actual skill: an empty or helper-only directory with
/// that name is not one.
#[cfg(unix)]
#[test]
fn native_children_without_a_skill_file_are_not_collisions() {
    let s = crate::support::sandbox(
        "command::project::skills::native_children_without_a_skill_file_are_not_collisions",
    );
    let f = super::launch_plan::fixture(&s, true, false);
    let dirs = SkillDirs::from_setup_root(&f.env, &f.pin.setup_root).unwrap();
    put(&dirs.repo_dir().unwrap(), "guide", "selected");
    put(&dirs.repo_dir().unwrap(), "review", "selected");
    let native = s.home().join(".claude/skills");
    std::fs::create_dir_all(native.join("guide")).unwrap();
    std::fs::create_dir_all(native.join("review")).unwrap();
    std::fs::write(native.join("review/notes.md"), "helper only").unwrap();
    std::fs::write(s.home().join(".claude/settings.json"), "{}").unwrap();
    let runtime = Arc::new(super::chat_exec::Runtime::new());
    let engines = super::chat_exec::engines(&s, &f.session, runtime);
    let quiet = launch(&f, &engines, "claude", AgentRunOptions::default());
    assert!(
        quiet.skill_warnings.is_empty(),
        "{:#?}",
        quiet.skill_warnings
    );
    std::fs::write(native.join("review/SKILL.md"), "host review").unwrap();
    let loud = launch(&f, &engines, "claude", AgentRunOptions::default());
    assert_eq!(loud.skill_warnings.len(), 1, "{:#?}", loud.skill_warnings);
    let warning = &loud.skill_warnings[0];
    assert_eq!(warning.kind, SkillWarningKind::AgentSettingsReplaced);
    assert!(warning.is_collision());
    assert_eq!(warning.other.as_ref().unwrap().path, native.join("review"));
}
