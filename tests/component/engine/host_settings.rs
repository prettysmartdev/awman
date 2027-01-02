//! Host configuration selection through production launch options.
use crate::command::project::journeys::World;
use awman::data::config::host_settings::HostCopyPolicy;
use awman::{
    command::dispatch::Engines,
    data::session::{AgentName, Session, SessionOpenOptions},
    engine::{agent::AgentRunOptions, container::options::ResolvedContainerOptions},
};
use std::{fs, path::Path, sync::atomic::AtomicBool};

#[test]
fn settings_launch_resolves_temporary_parent_aliases() {
    let mut world =
        World::new("engine::host_settings::settings_launch_resolves_temporary_parent_aliases");
    // Model macOS /var -> /private/var without depending on the host layout.
    let alias = world.s.work().join("tmp-alias");
    std::os::unix::fs::symlink(world.s.tmp(), &alias).unwrap();
    world.s.env_mut().set("TMPDIR", alias.to_str().unwrap());
    let session = Session::open_at_git_root(
        world.api.clone(),
        world.api.clone(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&world.s)),
            ..Default::default()
        },
    )
    .unwrap();
    let engines = Engines::build(&session).unwrap();
    for (name, relative, config) in [
        ("claude", ".claude", ".claude.json"),
        ("codex", ".codex", "config.toml"),
        ("antigravity", ".gemini", "antigravity-cli/settings.json"),
    ] {
        let agent = AgentName::new(name).unwrap();
        let options = engines
            .agent_engine
            .build_options(&session, &agent, &AgentRunOptions::default())
            .unwrap();
        let launch = ResolvedContainerOptions::resolve_in(options, session.env()).unwrap();
        let mount = launch
            .overlays
            .iter()
            .find(|mount| mount.container_path.ends_with(relative))
            .unwrap();
        let root = mount.host_path.clone();
        assert!(root.starts_with(fs::canonicalize(world.s.tmp()).unwrap()));
        assert_eq!(root, fs::canonicalize(&root).unwrap());
        let trust = fs::read_to_string(root.join(config)).unwrap();
        assert!(trust.contains("/workspace"), "{name}: {trust}");
        assert!(!world.s.home().join(relative).join(config).exists());
        drop(launch);
        assert!(
            !root.exists(),
            "{name}: settings outlived execution options"
        );
    }
}

#[test]
fn claude_host_state_is_not_configuration() {
    check(
        "engine::host_settings::claude_host_state_is_not_configuration",
        "claude",
        ".claude",
        "settings.json",
    );
}

#[test]
fn codex_host_state_is_not_configuration() {
    check(
        "engine::host_settings::codex_host_state_is_not_configuration",
        "codex",
        ".codex",
        "config.toml",
    );
}

#[test]
fn opencode_host_state_is_not_configuration() {
    check(
        "engine::host_settings::opencode_host_state_is_not_configuration",
        "opencode",
        ".config/opencode",
        "opencode.json",
    );
}

#[test]
fn opencode_v2_host_state_is_not_configuration() {
    check(
        "engine::host_settings::opencode_v2_host_state_is_not_configuration",
        "opencode-v2",
        ".config/opencode",
        "opencode.json",
    );
}

#[test]
fn cursor_host_state_is_not_configuration() {
    check(
        "engine::host_settings::cursor_host_state_is_not_configuration",
        "cursor",
        ".cursor",
        "cli-config.json",
    );
}

#[test]
fn copilot_host_state_is_not_configuration() {
    check(
        "engine::host_settings::copilot_host_state_is_not_configuration",
        "copilot",
        ".copilot",
        "config.json",
    );
}

#[test]
fn cline_host_state_is_not_configuration() {
    check(
        "engine::host_settings::cline_host_state_is_not_configuration",
        "cline",
        ".cline/data",
        "globalState.json",
    );
}

#[test]
fn antigravity_host_state_is_not_configuration() {
    check(
        "engine::host_settings::antigravity_host_state_is_not_configuration",
        "antigravity",
        ".gemini",
        "antigravity-cli/settings.json",
    );
}

fn check(id: &'static str, name: &str, relative: &str, config: &str) {
    let world = World::new(id);
    let home = world.s.home();
    let source = home.join(relative);
    fs::create_dir_all(source.join(config).parent().unwrap()).unwrap();
    let content = if config.ends_with("toml") {
        "model = 'test-model'\n"
    } else {
        "{}"
    };
    fs::write(source.join(config), content).unwrap();
    fs::create_dir_all(source.join("unknown-future-state")).unwrap();
    fs::File::create(source.join("unknown-future-state/huge.data"))
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    std::os::unix::fs::symlink(world.s.work(), source.join("unknown-future-link")).unwrap();
    plant_socket(&world.s, &source.join("unknown-future.sock"));
    let session = Session::open_at_git_root(
        world.api.as_path().into(),
        world.api.as_path().into(),
        SessionOpenOptions {
            env: Some(world.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let engines = Engines::build(&session).unwrap();
    let agent = AgentName::new(name).unwrap();
    let options = engines
        .agent_engine
        .build_options(&session, &agent, &AgentRunOptions::default())
        .unwrap();
    let resolved = ResolvedContainerOptions::resolve_in(options, session.env()).unwrap();
    let mount = resolved
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with(relative))
        .unwrap();
    assert!(
        !mount.host_path.starts_with(&home),
        "{name}: live host mount"
    );
    for entry in [
        "unknown-future-state",
        "unknown-future-link",
        "unknown-future.sock",
    ] {
        assert!(
            !mount.host_path.join(entry).exists(),
            "{name}: copied {entry}"
        );
    }
    let staged = mount.host_path.join(config);
    if name == "cursor" {
        assert!(!staged.exists());
        fs::write(&staged, "initial guest config").unwrap();
    } else {
        assert!(staged.is_file(), "{name}: missing configuration");
    }
    // Atomic replacement, as used by provider config writers. The config
    // must be inside this directory mount, never itself a bind mount.
    assert!(!resolved
        .overlays
        .iter()
        .any(|m| m.container_path == mount.container_path.join(config)));
    let replacement = source.file_name().unwrap().to_string_lossy();
    let scratch = mount.host_path.join(format!(".replacement-{replacement}"));
    fs::write(&scratch, "changed in guest").unwrap();
    fs::rename(&scratch, &staged).unwrap();
    assert_eq!(fs::read_to_string(&staged).unwrap(), "changed in guest");
    assert_eq!(fs::read_to_string(source.join(config)).unwrap(), content);
    let staged_root = mount.host_path.clone();
    drop(resolved);
    assert!(
        !staged_root.exists(),
        "{name}: settings outlived execution options"
    );
    if matches!(name, "opencode" | "opencode-v2") {
        let plan = engines
            .agent_engine
            .build_options(
                &session,
                &agent,
                &AgentRunOptions {
                    plan: Some(awman::engine::container::options::PlanMode::Enabled),
                    ..Default::default()
                },
            )
            .unwrap();
        let plan = ResolvedContainerOptions::resolve_in(plan, session.env()).unwrap();
        let config_mount = plan
            .overlays
            .iter()
            .find(|m| m.container_path.ends_with(relative))
            .unwrap();
        assert!(config_mount.host_path.join(config).is_file());
        assert!(!config_mount.host_path.starts_with(&home));
    }
    // Unsupported/special files in selected configuration must still refuse,
    // while Cursor continues to ignore every host setting and credential.
    fs::remove_file(source.join(config)).unwrap();
    plant_socket(&world.s, &source.join(config));
    let result = engines
        .agent_engine
        .build_options(&session, &agent, &AgentRunOptions::default());
    if name == "cursor" {
        assert!(result.is_ok());
    } else {
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("host settings") && error.contains("special file"),
            "{name}: {error}"
        );
    }
}

/// hygiene-allow(H4): Ports owns the bind path and the listener closes before relocation into the private fixture tree.
fn plant_socket(sandbox: &awman_test_support::TestSandbox, destination: &Path) {
    let socket = sandbox.ports().unix_socket("settings.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    drop(listener);
    fs::rename(socket, destination).unwrap();
}

#[test]
fn custom_settings_are_explicit_private_inputs_with_no_runtime_guessing() {
    use awman::data::fs::agent_dirs::AgentDirs;
    let world = World::new(
        "engine::host_settings::custom_settings_are_explicit_private_inputs_with_no_runtime_guessing",
    );
    let definitions = AgentDirs::from_env(&world.env, None).unwrap().global_dir();
    fs::create_dir_all(&definitions).unwrap();
    fs::write(definitions.join("custom.toml"), "schema = 1\ndisplay_name = 'Custom'\n[run]\ncommand = ['custom-agent']\n[settings]\nhost_dir = '.custom-settings'\n[system_prompt]\ndelivery = 'none'\n[image]\nneeds_node = false\ninstall = ['true']\n").unwrap();
    let source = world.s.home().join(".custom-settings");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("unusual-policy"), "deny").unwrap();
    let session = Session::open_at_git_root(
        world.api.clone(),
        world.api.clone(),
        SessionOpenOptions {
            env: Some(world.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let engines = Engines::build(&session).unwrap();
    let agent = AgentName::new("custom").unwrap();
    let options = engines
        .agent_engine
        .build_options(&session, &agent, &AgentRunOptions::default())
        .unwrap();
    let launch = ResolvedContainerOptions::resolve_in(options, session.env()).unwrap();
    let mount = launch
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with(".custom-settings"))
        .unwrap();
    assert!(!mount.host_path.starts_with(&source));
    assert_eq!(
        fs::read_to_string(mount.host_path.join("unusual-policy")).unwrap(),
        "deny"
    );
    plant_socket(&world.s, &source.join("unknown.sock"));
    let error = engines
        .agent_engine
        .build_options(&session, &agent, &AgentRunOptions::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("unknown.sock") && error.contains("host settings"),
        "{error}"
    );
}

#[test]
fn claude_keeps_policy_and_executable_hooks_but_never_host_credentials() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new(
        "engine::host_settings::claude_keeps_policy_and_executable_hooks_but_never_host_credentials",
    );
    let source = world.s.home().join(".claude");
    fs::create_dir_all(source.join("hooks")).unwrap();
    fs::write(
        source.join("settings.json"),
        r#"{"permissions":{"deny":["Bash(rm *)"]}}"#,
    )
    .unwrap();
    fs::write(source.join("hooks/check.sh"), "exit 0\n").unwrap();
    fs::set_permissions(
        source.join("hooks/check.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    for path in [".credentials.json", "hooks/.CREDENTIALS.JSON"] {
        fs::write(source.join(path), "test-secret-refresh-token").unwrap();
    }
    let session = Session::open_at_git_root(
        world.api.clone(),
        world.api.clone(),
        SessionOpenOptions {
            env: Some(world.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let engine = awman::engine::overlay::OverlayEngine::new(&session).unwrap();
    let request = awman::engine::overlay::OverlayRequest {
        agent: Some(AgentName::new("claude").unwrap()),
        ..Default::default()
    };
    let mounts = engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .unwrap();
    let mount = mounts
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with(".claude"))
        .unwrap();
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(mount.host_path.join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings["permissions"]["deny"][0], "Bash(rm *)");
    assert_eq!(
        fs::metadata(mount.host_path.join("hooks/check.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(!mount.host_path.join(".credentials.json").exists());
    assert!(!mount.host_path.join("hooks/.CREDENTIALS.JSON").exists());
    fs::write(source.join("settings.json"), "broken JSON").unwrap();
    assert!(
        engine
            .build_scoped_profile_overlays(&session, &request, None, &[], None)
            .is_err(),
        "must not discard unreadable policy"
    );
    fs::remove_file(source.join("settings.json")).unwrap();
    std::os::unix::fs::symlink(world.s.work(), source.join("settings.json")).unwrap();
    assert!(engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .is_err());
    fs::remove_file(source.join("settings.json")).unwrap();
    fs::hard_link(source.join("hooks/check.sh"), source.join("settings.json")).unwrap();
    assert!(engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .is_err());
}

#[test]
fn claude_atomic_config_updates_round_trip_through_the_canonical_profile_layout() {
    use awman::engine::agent::{first_party::first_party, profile_state::ProfileRunState};
    let world = World::new(
        "engine::host_settings::claude_atomic_config_updates_round_trip_through_the_canonical_profile_layout",
    );
    let spec = first_party("claude").unwrap().profile_state.unwrap();
    let run = world.s.work().join("profile-run");
    spec.ensure_roots(&run).unwrap();
    fs::write(run.join(".claude.json"), r#"{"theme":"dark"}"#).unwrap();
    let session = Session::open_at_git_root(
        world.api.clone(),
        world.api.clone(),
        SessionOpenOptions {
            env: Some(world.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let engines = Engines::build(&session).unwrap();
    let run_options = AgentRunOptions {
        profile_state: Some(ProfileRunState {
            run_dir: run.clone(),
            execution_id: awman::data::ids::ExecutionId::new(),
        }),
        ..Default::default()
    };
    let options = engines
        .agent_engine
        .build_options(&session, &AgentName::new("claude").unwrap(), &run_options)
        .unwrap();
    let launch = ResolvedContainerOptions::resolve_in(options, session.env()).unwrap();
    assert!(!launch
        .overlays
        .iter()
        .any(|m| m.container_path.ends_with(".claude.json")));
    let mount = launch
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with(".claude"))
        .unwrap();
    let runtime = mount.host_path.join(".claude.json");
    let replacement = mount.host_path.join(".claude.replacement");
    fs::write(&replacement, r#"{"theme":"light","oauthAccount":{"secret":"guest-secret"},"projects":{"/":{"hasTrustDialogAccepted":true}}}"#).unwrap();
    fs::rename(replacement, &runtime).unwrap();
    let replacement_launch = engines
        .agent_engine
        .build_options(&session, &AgentName::new("claude").unwrap(), &run_options)
        .unwrap();
    let updated: serde_json::Value = serde_json::from_slice(&fs::read(&runtime).unwrap()).unwrap();
    assert_eq!(updated["theme"], "light");
    drop(replacement_launch);
    let staging = world.s.work().join("export");
    fs::create_dir_all(staging.join("tree")).unwrap();
    spec.export(&run, &staging).unwrap();
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(staging.join("tree/.claude.json")).unwrap()).unwrap();
    assert_eq!(
        saved,
        serde_json::json!({"theme":"light", "projects":{"/workspace":{"hasTrustDialogAccepted":true}}})
    );
    assert!(!staging.join("tree/.claude/.claude.json").exists());
    assert!(!world.s.home().join(".claude.json").exists());
    fs::remove_file(&runtime).unwrap();
    std::os::unix::fs::symlink(world.s.work(), &runtime).unwrap();
    assert!(engines
        .agent_engine
        .build_options(&session, &AgentName::new("claude").unwrap(), &run_options,)
        .is_err());
    let unsafe_export = world.s.work().join("unsafe-export");
    fs::create_dir_all(unsafe_export.join("tree")).unwrap();
    assert!(spec
        .export(&run, &unsafe_export)
        .unwrap_err()
        .to_string()
        .contains("symlink or special file"));
}

/// Project admission's query inspects the same selection a launch copies,
/// with nothing staged: a named project's own skills replace the agent's
/// native skill directory, so skills alone are not host settings to deliver.
#[test]
fn delivery_query_matches_the_project_selection_and_stages_nothing() {
    let world = World::new(
        "engine::host_settings::delivery_query_matches_the_project_selection_and_stages_nothing",
    );
    let codex = world.s.home().join(".codex");
    fs::create_dir_all(codex.join("skills/guide")).unwrap();
    fs::write(codex.join("skills/guide/SKILL.md"), "guide").unwrap();
    let session = Session::open_at_git_root(
        world.api.as_path().into(),
        world.api.as_path().into(),
        SessionOpenOptions {
            env: Some(world.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let engine = awman::engine::overlay::OverlayEngine::new(&session).unwrap();
    let agent = AgentName::new("codex").unwrap();
    let definition = awman::engine::agent::first_party::first_party("codex").unwrap();
    let temp = session.env().temp_dir();
    let entries = || {
        let mut names: Vec<_> = fs::read_dir(&*temp)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = entries();
    assert!(!engine
        .delivers_project_host_settings(
            &agent,
            &definition,
            &HostCopyPolicy::builtin_default(agent.as_str()),
            &AtomicBool::new(false)
        )
        .unwrap());
    fs::write(codex.join("config.toml"), "model = 'test-model'\n").unwrap();
    assert!(engine
        .delivers_project_host_settings(
            &agent,
            &definition,
            &HostCopyPolicy::builtin_default(agent.as_str()),
            &AtomicBool::new(false)
        )
        .unwrap());
    assert_eq!(entries(), before, "the query staged files");
}

#[test]
fn custom_selection_precedes_traversal_and_selected_unsafe_entries_still_refuse() {
    use awman::data::{
        config::agent_definition::load_agent_definition, fs::agent_dirs::DefinitionScope,
    };
    use awman::engine::{
        agent::custom::convert,
        overlay::{OverlayEngine, OverlayRequest},
    };
    use std::{os::unix::fs::PermissionsExt, sync::Arc};
    let world = World::new("engine::host_settings::custom_selection_precedes_traversal_and_selected_unsafe_entries_still_refuse");
    let source = world.s.home().join(".pi/agent");
    fs::create_dir_all(source.join("history")).unwrap();
    fs::write(source.join("settings.json"), "SEEDED-SETTINGS").unwrap();
    fs::File::create(source.join("oversized"))
        .unwrap()
        .set_len(129 * 1024 * 1024)
        .unwrap();
    for index in 0..5001 {
        fs::write(source.join(format!("history/{index}")), "").unwrap();
    }
    std::os::unix::fs::symlink(world.s.work(), source.join("link")).unwrap();
    fs::write(source.join("original"), "hardlinked").unwrap();
    fs::hard_link(source.join("original"), source.join("hardlink")).unwrap();
    plant_socket(&world.s, &source.join("socket"));
    let session = Session::open_at_git_root(
        world.api.clone(),
        world.api.clone(),
        SessionOpenOptions {
            env: Some(world.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let engine = OverlayEngine::new(&session).unwrap();
    let agent = AgentName::new("pi").unwrap();
    let path = world.s.work().join("pi.toml");
    let definition = |paths: Option<&str>| {
        let selection = paths.map_or(String::new(), |paths| format!("host_paths = {paths}\n"));
        fs::write(&path, format!("schema = 1\ndisplay_name = 'Pi'\n[run]\ncommand = ['pi']\n[image]\ninstall = ['true']\n[settings]\nhost_dir = '.pi/agent'\nskills_dir = '.pi/agent/skills'\n{selection}")).unwrap();
        convert(
            &load_agent_definition(&path).unwrap(),
            "pi",
            DefinitionScope::Global,
        )
    };
    let build = |definition| {
        engine.build_scoped_profile_overlays(
            &session,
            &OverlayRequest {
                agent: Some(agent.clone()),
                definition: Some(Arc::new(definition)),
                ..Default::default()
            },
            None,
            &[],
            None,
        )
    };
    let selected = definition(Some("['settings.json']"));
    engine
        .preflight_custom_host_settings(
            &world.env,
            &selected,
            true,
            &HostCopyPolicy::builtin_default(agent.as_str()),
            &AtomicBool::new(false),
        )
        .unwrap();
    // An invocation can relocate awman's data home independently of the
    // overlay engine snapshot. Admission must protect that actual location.
    let relocated = awman::data::config::env::EnvSnapshot::with_overrides([
        ("HOME", world.s.home().to_string_lossy().into_owned()),
        (
            "AWMAN_HOME",
            source.join("private-awman").to_string_lossy().into_owned(),
        ),
    ]);
    let error = engine
        .preflight_custom_host_settings(
            &relocated,
            &selected,
            true,
            &HostCopyPolicy::builtin_default(agent.as_str()),
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("overlaps a protected directory"),
        "{error}"
    );
    assert_eq!(engine.pending_skill_carriers(), 0);
    assert!(engine
        .delivers_project_host_settings(
            &agent,
            &selected,
            &HostCopyPolicy::builtin_default(agent.as_str()),
            &AtomicBool::new(false)
        )
        .unwrap());
    let result = build(selected).unwrap();
    let mount = result
        .overlays
        .iter()
        .find(|mount| mount.container_path.ends_with(".pi/agent"))
        .unwrap();
    let staged = mount.host_path.clone();
    assert_eq!(
        fs::read_to_string(staged.join("settings.json")).unwrap(),
        "SEEDED-SETTINGS"
    );
    assert_eq!(fs::read_dir(&staged).unwrap().count(), 1);
    assert_eq!(
        fs::metadata(staged.join("settings.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
        0o700
    );
    fs::write(staged.join("replacement"), "GUEST-EDIT").unwrap();
    fs::rename(staged.join("replacement"), staged.join("settings.json")).unwrap();
    assert_eq!(
        fs::read_to_string(source.join("settings.json")).unwrap(),
        "SEEDED-SETTINGS"
    );
    drop(result);
    assert!(!staged.exists());
    // Staging enforces ancestor types too, independently of command admission.
    let error = build(definition(Some("['settings.json/child']"))).unwrap_err();
    assert!(error.to_string().contains("must be a directory"), "{error}");
    for entry in ["oversized", "history", "link", "hardlink", "socket"] {
        let error = build(definition(Some(&format!("['{entry}']")))).unwrap_err();
        if let awman::engine::error::EngineError::HostSettingsBudget(report) = &error {
            assert_eq!(report.agent, "pi");
            assert_eq!(report.root, ".pi/agent");
            assert!(report.crossing_path.contains(entry));
        } else {
            let error = error.to_string();
            assert!(error.contains(entry), "{entry}: {error}");
            assert!(
                error.contains("retry") || error.contains("regular file"),
                "{error}"
            );
        }
        assert_eq!(engine.pending_skill_carriers(), 0);
        assert_eq!(
            fs::read_dir(world.s.tmp())
                .unwrap()
                .filter(|entry| entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("awman-agent-settings-"))
                .count(),
            0
        );
    }
    let error = build(definition(None)).unwrap_err();
    match error {
        awman::engine::error::EngineError::HostSettingsBudget(report) => {
            // The command layer adds the custom-agent narrowing hint. The
            // engine preserves the budget variant regardless of walk order.
            assert_eq!(report.agent, "pi");
            assert_eq!(report.root, ".pi/agent");
        }
        error => assert!(error.to_string().contains("settings.host_paths"), "{error}"),
    }
    let empty = definition(Some("[]"));
    assert!(!engine
        .delivers_project_host_settings(
            &agent,
            &empty,
            &HostCopyPolicy::builtin_default(agent.as_str()),
            &AtomicBool::new(false)
        )
        .unwrap());
    let result = build(empty).unwrap();
    let mount = result
        .overlays
        .iter()
        .find(|mount| mount.container_path.ends_with(".pi/agent"))
        .unwrap();
    assert_eq!(fs::read_dir(&mount.host_path).unwrap().count(), 0);
}

fn policy_session(world: &World) -> Session {
    Session::open_at_git_root(
        world.api.clone(),
        world.api.clone(),
        SessionOpenOptions {
            env: Some(world.env.clone()),
            ..Default::default()
        },
    )
    .unwrap()
}

fn policy_project_session(world: &World, project: awman::data::project::ProjectId) -> Session {
    use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    let mut session = world.tab(project, None, None);
    let (git, store) = (world.git(), world.store());
    ProjectSessionBinder::new(&store, &git)
        .with_env(&world.env)
        .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
        .unwrap();
    session
}

#[test]
fn default_budget_copies_large_plugin_trees_and_skills_intact() {
    let world = World::new(
        "engine::host_settings::default_budget_copies_large_plugin_trees_and_skills_intact",
    );
    let session = policy_session(&world);
    let engines = Engines::build(&session).unwrap();
    let project = world.create("Settings", awman::data::project::SetupSource::PrimaryRepo);
    let named = policy_project_session(&world, project.metadata.id);
    let named_engine = awman::engine::overlay::OverlayEngine::new(&named).unwrap();
    for name in ["claude", "codex"] {
        let root = format!(".{name}");
        let source = world.s.home().join(&root);
        fs::create_dir_all(source.join("plugins/unfamiliar-content")).unwrap();
        fs::create_dir_all(source.join("skills/retained")).unwrap();
        let big = source.join("plugins/unfamiliar-content/data");
        let data = vec![0x5a; 33 * 1024 * 1024];
        fs::write(&big, &data).unwrap();
        fs::write(
            source.join("skills/retained/SKILL.md"),
            "skill stays intact",
        )
        .unwrap();
        let agent = AgentName::new(name).unwrap();
        let options = engines
            .agent_engine
            .build_options(&session, &agent, &AgentRunOptions::default())
            .unwrap();
        let launch = ResolvedContainerOptions::resolve_in(options, session.env()).unwrap();
        let mount = launch
            .overlays
            .iter()
            .find(|m| m.container_path.ends_with(&root))
            .unwrap();
        assert_eq!(
            fs::read(mount.host_path.join("plugins/unfamiliar-content/data")).unwrap(),
            data
        );
        assert_eq!(
            fs::read_to_string(mount.host_path.join("skills/retained/SKILL.md")).unwrap(),
            "skill stays intact"
        );
        assert_eq!(fs::read(&big).unwrap(), data, "host input changed");
        let staged = mount.host_path.clone();
        drop(launch);
        assert!(!staged.exists());
        let staged = named_engine
            .build_scoped_profile_overlays(
                &named,
                &awman::engine::overlay::OverlayRequest {
                    agent: Some(agent),
                    definition: Some(std::sync::Arc::new(
                        awman::engine::agent::first_party::first_party(name).unwrap(),
                    )),
                    ..Default::default()
                },
                None,
                &[],
                None,
            )
            .unwrap();
        let mount = staged
            .overlays
            .iter()
            .find(|m| m.container_path.ends_with(&root))
            .unwrap();
        assert_eq!(
            fs::read(mount.host_path.join("plugins/unfamiliar-content/data")).unwrap(),
            data
        );
        assert!(
            !mount.host_path.join("skills/retained").exists(),
            "named project must replace native host skills"
        );
    }
}

#[test]
fn storage_seed_uses_the_same_policy_for_limits_exclusions_and_cancellation() {
    use awman::data::config::host_settings::{HostCopyAdjustment, HostExcludePath};
    use awman::engine::error::EngineError;
    use std::sync::Arc;
    let world = World::new("engine::host_settings::storage_seed_uses_the_same_policy_for_limits_exclusions_and_cancellation");
    let source = world.s.home().join(".config/opencode");
    fs::create_dir_all(source.join("plugins/leave-out")).unwrap();
    fs::write(source.join("opencode.json"), "{}").unwrap();
    fs::write(source.join("plugins/leave-out/big"), vec![0x42; 4096]).unwrap();
    let session = policy_session(&world);
    let engines = Engines::build(&session).unwrap();
    let agent = AgentName::new("opencode-v2").unwrap();
    let definition = awman::engine::agent::first_party::first_party("opencode-v2").unwrap();
    let original = HostCopyPolicy::with_limits(agent.as_str(), 1024, 10, vec![]);
    let options = |policy| AgentRunOptions {
        host_copy: Some(Arc::new(policy)),
        ..Default::default()
    };
    let failure = engines
        .agent_engine
        .build_options(&session, &agent, &options(original.clone()))
        .unwrap_err();
    let EngineError::HostSettingsBudget(report) = failure else {
        panic!("expected typed budget, got {failure}");
    };
    assert_eq!(report.root, ".config/opencode");
    assert_eq!(report.limit, 1024);
    assert!(!report.observations_complete);
    assert_eq!(report.policy, original);
    assert_eq!(report.agent, agent.as_str());
    let adjusted = original
        .adjusted(
            &HostCopyAdjustment {
                exclude: Some(vec![HostExcludePath::parse(
                    ".config/opencode/plugins/leave-out",
                )
                .unwrap()]),
                ..Default::default()
            },
            &definition.host_settings_roots(),
        )
        .unwrap();
    // A selected unsafe child is skipped before inspection, alongside its oversized sibling.
    std::os::unix::fs::symlink("/does-not-exist", source.join("plugins/leave-out/link")).unwrap();
    let resolved = engines
        .agent_engine
        .build_options(&session, &agent, &options(adjusted))
        .unwrap();
    let launch = ResolvedContainerOptions::resolve_in(resolved, session.env()).unwrap();
    let mount = launch
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with(".config/opencode"))
        .unwrap();
    assert_eq!(
        fs::read(mount.host_path.join("opencode.json")).unwrap(),
        b"{}"
    );
    assert!(
        !mount.host_path.join("plugins").exists(),
        "empty exclusion ancestors must be pruned"
    );
    assert_eq!(
        fs::metadata(source.join("plugins/leave-out/big"))
            .unwrap()
            .len(),
        4096
    );
    let staged = mount.host_path.clone();
    drop(launch);
    assert!(!staged.exists());
    let cancelled = AgentRunOptions {
        staging_cancel: Arc::new(AtomicBool::new(true)),
        ..options(original.clone())
    };
    assert!(matches!(
        engines
            .agent_engine
            .build_options(&session, &agent, &cancelled),
        Err(EngineError::HostSettingsCopyCancelled)
    ));
    let raised = original
        .adjusted(
            &HostCopyAdjustment {
                max_bytes: Some(8192),
                ..Default::default()
            },
            &definition.host_settings_roots(),
        )
        .unwrap();
    let error = engines
        .agent_engine
        .build_options(&session, &agent, &options(raised))
        .unwrap_err();
    assert_ne!(
        error.code(),
        "host_settings_budget_exceeded",
        "retained link must still refuse"
    );
}

#[test]
fn future_custom_selection_inventory_and_admission_agree() {
    use awman::data::{
        config::{agent_definition::load_agent_definition, host_settings::HostExcludePath},
        fs::agent_dirs::DefinitionScope,
        host_settings_report::{InventoryBounds, InventoryStop},
    };
    use awman::engine::{
        agent::custom::convert,
        overlay::{OverlayEngine, OverlayRequest},
    };
    use std::sync::Arc;
    let world =
        World::new("engine::host_settings::future_custom_selection_inventory_and_admission_agree");
    let path = world.s.work().join("future42.toml");
    fs::write(&path, "schema=1\ndisplay_name='Future'\n[run]\ncommand=['future42']\n[image]\ninstall=['true']\n[settings]\nhost_dir='.future-layout'\nhost_paths=['rules/deny','bundle']\n").unwrap();
    let definition = convert(
        &load_agent_definition(&path).unwrap(),
        "future42",
        DefinitionScope::Global,
    );
    let agent = AgentName::new("future42").unwrap();
    let source = world.s.home().join(".future-layout");
    fs::create_dir_all(source.join("rules")).unwrap();
    fs::create_dir_all(source.join("bundle/unsafe")).unwrap();
    fs::write(source.join("rules/deny"), "deny").unwrap();
    fs::write(source.join("bundle/keep"), "retained").unwrap();
    fs::File::create(source.join("bundle/unsafe/oversized"))
        .unwrap()
        .set_len(1024 * 1024)
        .unwrap();
    std::os::unix::fs::symlink("/outside", source.join("rules/unapproved-link")).unwrap();
    std::os::unix::fs::symlink("/outside", source.join("bundle/unsafe/link")).unwrap();
    plant_socket(&world.s, &source.join("bundle/unsafe/socket"));
    let session = policy_session(&world);
    let engine = OverlayEngine::new(&session).unwrap();
    let policy = HostCopyPolicy::with_limits(
        agent.as_str(),
        20,
        8,
        vec![HostExcludePath::parse(".future-layout/bundle/unsafe").unwrap()],
    );
    engine
        .preflight_custom_host_settings(
            &world.env,
            &definition,
            true,
            &policy,
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(matches!(
        engine.preflight_custom_host_settings(
            &world.env,
            &definition,
            true,
            &policy,
            &AtomicBool::new(true)
        ),
        Err(awman::engine::error::EngineError::HostSettingsCopyCancelled)
    ));
    assert!(engine
        .delivers_project_host_settings(&agent, &definition, &policy, &AtomicBool::new(false))
        .unwrap());
    assert!(matches!(
        engine.delivers_project_host_settings(&agent, &definition, &policy, &AtomicBool::new(true)),
        Err(awman::engine::error::EngineError::HostSettingsCopyCancelled)
    ));
    let cancel = AtomicBool::new(false);
    let inspect = |level: &Path, bounds, cancelled: &AtomicBool| {
        engine.host_settings_inventory(awman::engine::overlay::HostSettingsInventory {
            env: &world.env,
            definition: &definition,
            project: true,
            policy: &policy,
            level,
            bounds,
            cancelled,
        })
    };
    let full = inspect(
        Path::new(".future-layout"),
        InventoryBounds::INTERACTIVE,
        &cancel,
    )
    .unwrap();
    assert!(full.complete);
    assert_eq!(full.total_bytes, 12);
    assert_eq!(full.total_entries, 4);
    assert_eq!(
        full.rows.iter().map(|row| row.bytes).sum::<u64>(),
        full.total_bytes
    );
    assert!(full
        .largest_files
        .iter()
        .all(|row| !row.path.contains("unsafe")));
    let partial = inspect(
        Path::new(".future-layout"),
        InventoryBounds {
            max_entries: 1,
            ..InventoryBounds::INTERACTIVE
        },
        &cancel,
    )
    .unwrap();
    assert!(!partial.complete);
    assert_eq!(partial.stopped, Some(InventoryStop::Entries));
    assert!(partial.total_bytes <= full.total_bytes);
    for (bounds, cancelled, expected) in [
        (
            InventoryBounds {
                max_depth: 1,
                ..InventoryBounds::INTERACTIVE
            },
            false,
            InventoryStop::Depth,
        ),
        (
            InventoryBounds {
                deadline: std::time::Duration::ZERO,
                ..InventoryBounds::INTERACTIVE
            },
            false,
            InventoryStop::Deadline,
        ),
        (InventoryBounds::INTERACTIVE, true, InventoryStop::Cancelled),
    ] {
        let partial = inspect(
            Path::new(".future-layout"),
            bounds,
            &AtomicBool::new(cancelled),
        )
        .unwrap();
        assert!(!partial.complete);
        assert_eq!(partial.stopped, Some(expected));
        assert!(partial.total_bytes <= full.total_bytes);
    }
    let drill = inspect(
        Path::new(".future-layout/bundle"),
        InventoryBounds::INTERACTIVE,
        &cancel,
    )
    .unwrap();
    assert!(drill.complete);
    assert_eq!(drill.total_bytes, 8);
    assert_eq!(drill.rows.len(), 1);
    let build = |policy| {
        engine.build_scoped_profile_overlays(
            &session,
            &OverlayRequest {
                agent: Some(agent.clone()),
                definition: Some(Arc::new(definition.clone())),
                host_copy: Some(Arc::new(policy)),
                ..Default::default()
            },
            None,
            &[],
            None,
        )
    };
    let staged = build(policy.clone()).unwrap();
    let mount = &staged.overlays[0];
    assert_eq!(
        fs::read(mount.host_path.join("rules/deny")).unwrap(),
        b"deny"
    );
    assert_eq!(
        fs::read(mount.host_path.join("bundle/keep")).unwrap(),
        b"retained"
    );
    assert!(!mount.host_path.join("bundle/unsafe").exists());
    assert!(!mount.host_path.join("rules/unapproved-link").exists());
    let root = mount.host_path.clone();
    drop(staged);
    assert!(!root.exists());
    // All positive selections excluded: no opening the unsafe ancestors and no delivery.
    let empty = HostCopyPolicy::with_limits(
        agent.as_str(),
        1,
        1,
        vec![
            HostExcludePath::parse(".future-layout/rules/deny").unwrap(),
            HostExcludePath::parse(".future-layout/bundle").unwrap(),
        ],
    );
    assert!(!engine
        .delivers_project_host_settings(&agent, &definition, &empty, &AtomicBool::new(false))
        .unwrap());
    let staged = build(empty).unwrap();
    assert_eq!(
        fs::read_dir(&staged.overlays[0].host_path).unwrap().count(),
        0
    );
    // Excluding the complete root succeeds even if it becomes a selected symlink.
    fs::rename(&source, source.with_extension("original")).unwrap();
    std::os::unix::fs::symlink("/outside", &source).unwrap();
    let empty = HostCopyPolicy::with_limits(
        agent.as_str(),
        1,
        1,
        vec![HostExcludePath::parse(".future-layout").unwrap()],
    );
    engine
        .preflight_custom_host_settings(
            &world.env,
            &definition,
            true,
            &empty,
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(!engine
        .delivers_project_host_settings(&agent, &definition, &empty, &AtomicBool::new(false))
        .unwrap());
    assert!(build(empty).is_ok());
}

#[test]
fn multiple_roots_each_have_one_budget_and_entry_failures_are_typed() {
    use awman::data::host_settings_report::BudgetDimension;
    use awman::engine::{
        agent::definition::SettingsMount,
        error::EngineError,
        overlay::{OverlayEngine, OverlayRequest},
    };
    use std::sync::Arc;
    let world = World::new(
        "engine::host_settings::multiple_roots_each_have_one_budget_and_entry_failures_are_typed",
    );
    let session = policy_session(&world);
    let engine = OverlayEngine::new(&session).unwrap();
    let agent = AgentName::new("future42").unwrap();
    let mut definition = awman::engine::agent::first_party::first_party("codex").unwrap();
    definition.name = agent.to_string();
    definition.host_settings = None;
    definition.skills_mount = None;
    definition.settings_mount = SettingsMount::Direct(".future-a".into());
    definition.extra_settings_mounts = vec![".future-b".into()];
    definition.session_storage_dirs.clear();
    for root in [".future-a", ".future-b"] {
        fs::create_dir_all(world.s.home().join(root)).unwrap();
        fs::write(world.s.home().join(root).join("one"), "12345678").unwrap();
    }
    assert_eq!(
        definition.host_settings_roots(),
        vec![".future-a", ".future-b"]
    );
    let build = |bytes, entries| {
        engine.build_scoped_profile_overlays(
            &session,
            &OverlayRequest {
                agent: Some(agent.clone()),
                definition: Some(Arc::new(definition.clone())),
                host_copy: Some(Arc::new(HostCopyPolicy::with_limits(
                    agent.as_str(),
                    bytes,
                    entries,
                    vec![],
                ))),
                ..Default::default()
            },
            None,
            &[],
            None,
        )
    };
    let staged = build(8, 1).unwrap();
    assert_eq!(staged.overlays.len(), 2);
    for mount in &staged.overlays {
        assert_eq!(fs::read(mount.host_path.join("one")).unwrap(), b"12345678");
    }
    drop(staged);
    fs::write(world.s.home().join(".future-a/two"), "12345678").unwrap();
    let EngineError::HostSettingsBudget(bytes) = build(8, 10).unwrap_err() else {
        panic!("expected byte failure");
    };
    assert_eq!(bytes.dimension, BudgetDimension::Bytes);
    assert_eq!(bytes.observed_bytes, 16);
    assert_eq!(bytes.root, ".future-a");
    let EngineError::HostSettingsBudget(entries) = build(100, 1).unwrap_err() else {
        panic!("expected entry failure");
    };
    assert_eq!(entries.dimension, BudgetDimension::Entries);
    assert_eq!(entries.observed_entries, 2);
    fs::create_dir_all(world.s.home().join(".future-a/many")).unwrap();
    for index in 0..12 {
        fs::write(world.s.home().join(format!(".future-a/many/{index}")), "").unwrap();
    }
    let EngineError::HostSettingsBudget(entries) = build(100, 6).unwrap_err() else {
        panic!("expected entry failure for the selected subtree");
    };
    assert_eq!(entries.dimension, BudgetDimension::Entries);
    assert_eq!(entries.limit, 6);
    assert_eq!(entries.observed_entries, 7);
    assert_eq!(
        fs::read(world.s.home().join(".future-a/one")).unwrap(),
        b"12345678"
    );
}

#[test]
fn policy_save_scopes_use_atomic_config_updates_and_show_masking() {
    use awman::data::config::{
        effective::{EffectiveConfig, Layer},
        fields::FileKind,
        file::ConfigFile,
        host_settings::{HostCopyAdjustment, HostCopySavePlan, HostCopySaveScope, HostExcludePath},
        overrides::ConfigOverrides,
    };
    use awman::data::project::SetupSource;
    let world = World::new(
        "engine::host_settings::policy_save_scopes_use_atomic_config_updates_and_show_masking",
    );
    let record = world.create("Settings scopes", SetupSource::PrimaryRepo);
    let named = policy_project_session(&world, record.metadata.id);
    let adjustment = HostCopyAdjustment {
        max_bytes: Some(256 * 1024 * 1024),
        max_entries: Some(9000),
        exclude: Some(vec![
            HostExcludePath::parse(".codex/plugins/unfamiliar").unwrap()
        ]),
    };
    let config = named.effective_config();
    let mut layers = config.layers().clone();
    layers.set = ConfigOverrides::parse_set_args(&[
        "agents.hostSettings.overrides.codex.maxBytes=512MiB".into(),
    ])
    .unwrap();
    let config =
        EffectiveConfig::resolve(layers, config.flags().clone(), config.env().clone()).unwrap();
    let scopes =
        HostCopySavePlan::scopes(&config, Some(named.git_root()), "codex", &adjustment).unwrap();
    assert_eq!(
        scopes.iter().map(|scope| scope.scope).collect::<Vec<_>>(),
        vec![
            HostCopySaveScope::Repo,
            HostCopySaveScope::Project,
            HostCopySaveScope::Global
        ]
    );
    for scope in scopes {
        assert!(scope
            .masked_by
            .iter()
            .any(|(key, layer)| key.ends_with("maxBytes") && *layer == Layer::Set));
        let plan = HostCopySavePlan::prepare(
            &config,
            Some(named.git_root()),
            "codex",
            &adjustment,
            scope.scope,
        )
        .unwrap();
        plan.apply().unwrap();
        let kind = match scope.scope {
            HostCopySaveScope::Repo => FileKind::Repo,
            HostCopySaveScope::Global => FileKind::Global,
            HostCopySaveScope::Project => FileKind::Project,
        };
        let saved = ConfigFile::load(&scope.path, kind).unwrap();
        let entry = &saved
            .agents
            .unwrap()
            .host_settings
            .unwrap()
            .overrides
            .unwrap()["codex"];
        assert_eq!(entry.max_bytes.as_ref().unwrap().bytes(), 256 * 1024 * 1024);
        assert_eq!(
            entry.exclude.as_ref().unwrap(),
            &[".codex/plugins/unfamiliar"]
        );
    }
    let current = policy_project_session(&world, record.metadata.id);
    let plan = HostCopySavePlan::prepare(
        &current.effective_config(),
        Some(current.git_root()),
        "codex",
        &adjustment,
        HostCopySaveScope::Project,
    )
    .unwrap();
    let store = world.store();
    let before = world.record(record.metadata.id);
    store
        .update_settings(before.metadata.id, &before.revision, &mut |document| {
            document["agents"]["default"] = serde_json::json!("claude");
            Ok(())
        })
        .unwrap();
    assert!(plan.apply().is_err());
    assert_eq!(
        world
            .record(record.metadata.id)
            .settings
            .agents
            .unwrap()
            .default
            .as_deref(),
        Some("claude")
    );
    let owned = world.create("Owned settings", SetupSource::Project);
    let owned = policy_project_session(&world, owned.metadata.id);
    let scopes = HostCopySavePlan::scopes(
        &owned.effective_config(),
        Some(owned.git_root()),
        "codex",
        &adjustment,
    )
    .unwrap();
    assert_eq!(
        scopes.iter().map(|scope| scope.scope).collect::<Vec<_>>(),
        vec![HostCopySaveScope::Project, HostCopySaveScope::Global]
    );
}

#[test]
fn antigravity_private_staging_is_repeatable_and_isolated() {
    use awman::engine::overlay::{OverlayEngine, OverlayRequest};
    use std::sync::Arc;

    let world =
        World::new("engine::host_settings::antigravity_private_staging_is_repeatable_and_isolated");
    let source = world.s.home().join(".gemini/antigravity-cli");
    fs::create_dir_all(source.join("cache")).unwrap();
    fs::create_dir_all(source.join("conversations")).unwrap();
    let settings = br#"{"colorScheme":"tokyo night"}"#;
    let onboarding = br#"{"consumerOnboardingComplete":true,"onboardingComplete":true}"#;
    fs::write(source.join("settings.json"), settings).unwrap();
    fs::write(source.join("cache/onboarding.json"), onboarding).unwrap();
    for path in [
        "cache/other.json",
        "conversations/history.json",
        "antigravity-oauth-token",
        "cache/token.json",
    ] {
        fs::write(source.join(path), b"private fixture").unwrap();
    }
    let session = policy_session(&world);
    let engine = OverlayEngine::new(&session)
        .unwrap()
        .with_secret_files_provider(Arc::new(|_| vec![]));
    let request = OverlayRequest {
        agent: Some(AgentName::new("antigravity").unwrap()),
        container_home: Some("/home/guest-custom".into()),
        ..Default::default()
    };
    let first = engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .unwrap();
    let second = engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .unwrap();
    let root = |overlays: &awman::engine::overlay::ResolvedOverlays| {
        overlays
            .overlays
            .iter()
            .find(|m| m.container_path == Path::new("/home/guest-custom/.gemini"))
            .unwrap()
            .host_path
            .clone()
    };
    let a = root(&first);
    let b = root(&second);
    assert_ne!(a, b);
    for staged in [&a, &b] {
        assert!(!staged.starts_with(world.s.home()));
        assert_eq!(
            fs::read(staged.join("antigravity-cli/settings.json")).unwrap(),
            settings
        );
        assert_eq!(
            fs::read(staged.join("antigravity-cli/cache/onboarding.json")).unwrap(),
            onboarding
        );
        for path in [
            "cache/other.json",
            "conversations/history.json",
            "antigravity-oauth-token",
            "cache/token.json",
        ] {
            assert!(
                !staged.join("antigravity-cli").join(path).exists(),
                "selected {path}"
            );
        }
    }
    fs::write(a.join("antigravity-cli/settings.json"), b"guest settings").unwrap();
    fs::write(
        a.join("antigravity-cli/cache/onboarding.json"),
        b"guest onboarding",
    )
    .unwrap();
    assert_eq!(
        fs::read(b.join("antigravity-cli/cache/onboarding.json")).unwrap(),
        onboarding
    );
    assert_eq!(
        fs::read(b.join("antigravity-cli/settings.json")).unwrap(),
        settings
    );
    drop(first);
    assert!(!a.exists());
    assert!(b.exists());
    drop(second);
    assert!(!b.exists());
    assert_eq!(fs::read(source.join("settings.json")).unwrap(), settings);
    assert_eq!(
        fs::read(source.join("cache/onboarding.json")).unwrap(),
        onboarding
    );
}

#[test]
fn antigravity_onboarding_only_selection_matches_delivery_and_exclusions() {
    use awman::data::{
        config::host_settings::HostExcludePath, host_settings_report::InventoryBounds,
    };
    use awman::engine::overlay::{HostSettingsInventory, OverlayEngine, OverlayRequest};
    use std::sync::Arc;

    let world = World::new("engine::host_settings::antigravity_onboarding_only_selection_matches_delivery_and_exclusions");
    let cache = world.s.home().join(".gemini/antigravity-cli/cache");
    fs::create_dir_all(&cache).unwrap();
    let contents = br#"{"onboardingComplete":true}"#;
    fs::write(cache.join("onboarding.json"), contents).unwrap();
    fs::write(cache.join("other.json"), b"ignored").unwrap();
    let session = policy_session(&world);
    let engine = OverlayEngine::new(&session)
        .unwrap()
        .with_secret_files_provider(Arc::new(|_| vec![]));
    let agent = AgentName::new("antigravity").unwrap();
    let definition = awman::engine::agent::first_party::first_party("antigravity").unwrap();
    let cancel = AtomicBool::new(false);
    for excluded in [
        None,
        Some(".gemini/antigravity-cli/cache/onboarding.json"),
        Some(".gemini/antigravity-cli/cache"),
    ] {
        let policy = HostCopyPolicy::with_limits(
            agent.as_str(),
            1024,
            100,
            excluded
                .into_iter()
                .map(|p| HostExcludePath::parse(p).unwrap())
                .collect(),
        );
        let delivers = engine
            .delivers_project_host_settings(&agent, &definition, &policy, &cancel)
            .unwrap();
        assert_eq!(delivers, excluded.is_none());
        let inventory = engine
            .host_settings_inventory(HostSettingsInventory {
                env: &world.env,
                definition: &definition,
                project: true,
                policy: &policy,
                level: Path::new(".gemini"),
                bounds: InventoryBounds::INTERACTIVE,
                cancelled: &cancel,
            })
            .unwrap();
        assert!(inventory.complete);
        assert_eq!(
            inventory.total_bytes,
            if delivers { contents.len() as u64 } else { 0 }
        );
        let staged = engine
            .build_scoped_profile_overlays(
                &session,
                &OverlayRequest {
                    agent: Some(agent.clone()),
                    host_copy: Some(Arc::new(policy)),
                    ..Default::default()
                },
                None,
                &[],
                None,
            )
            .unwrap();
        let mount = staged
            .overlays
            .iter()
            .find(|m| m.container_path.ends_with(".gemini"))
            .unwrap();
        assert_eq!(
            mount
                .host_path
                .join("antigravity-cli/cache/onboarding.json")
                .exists(),
            delivers
        );
        assert!(!mount
            .host_path
            .join("antigravity-cli/cache/other.json")
            .exists());
        if !delivers {
            assert!(!mount.host_path.join("antigravity-cli/cache").exists());
        }
    }
    fs::remove_file(cache.join("onboarding.json")).unwrap();
    let generated = OverlayEngine::new(&session)
        .unwrap()
        .with_secret_files_provider(Arc::new(|_| {
            vec![awman::engine::auth::keychain::AgentSecretFile {
                relative_path: "antigravity-cli/antigravity-oauth-token".into(),
                contents: b"fixture".to_vec(),
                mode: 0o600,
            }]
        }));
    assert!(generated
        .delivers_project_host_settings(
            &agent,
            &definition,
            &HostCopyPolicy::builtin_default(agent.as_str()),
            &cancel
        )
        .unwrap());
}

#[test]
fn unsafe_antigravity_onboarding_refuses_and_cleans_private_copy() {
    use awman::engine::overlay::{OverlayEngine, OverlayRequest};
    use std::sync::Arc;

    let world = World::new(
        "engine::host_settings::unsafe_antigravity_onboarding_refuses_and_cleans_private_copy",
    );
    let source = world.s.home().join(".gemini/antigravity-cli");
    fs::create_dir_all(source.join("cache")).unwrap();
    fs::write(source.join("settings.json"), b"{}").unwrap();
    std::os::unix::fs::symlink(
        source.join("settings.json"),
        source.join("cache/onboarding.json"),
    )
    .unwrap();
    let session = policy_session(&world);
    let engine = OverlayEngine::new(&session)
        .unwrap()
        .with_secret_files_provider(Arc::new(|_| vec![]));
    let temp = session.env().temp_dir();
    let entries = || {
        let mut paths: Vec<_> = fs::read_dir(&*temp)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        paths.sort();
        paths
    };
    let before = entries();
    let error = engine
        .build_scoped_profile_overlays(
            &session,
            &OverlayRequest {
                agent: Some(AgentName::new("antigravity").unwrap()),
                ..Default::default()
            },
            None,
            &[],
            None,
        )
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("host settings") && error.contains("symlink"),
        "{error}"
    );
    assert_eq!(entries(), before, "failed staging left a private copy");
    assert_eq!(fs::read(source.join("settings.json")).unwrap(), b"{}");
}

const AW_DEFAULT: &str =
    include_str!("../../fixtures/aw/host-home/dot-aw/.aw/manifests/default.toml");
const AW_LOCK: &str = include_str!("../../fixtures/aw/host-home/dot-aw/.aw/manifests/default.lock");
const AW_PLUGIN: &str =
    include_str!("../../fixtures/aw/host-home/dot-aw/.aw/plugins/notes/plugin.json");

/// A complete aw home at `config`, beside everything that is not setup.
fn aw_setup(world: &World, config: &str) -> std::path::PathBuf {
    let root = world.s.home().join(config);
    for (path, body) in [
        ("manifests/default.toml", AW_DEFAULT),
        ("manifests/default.lock", AW_LOCK),
        ("manifests/components/local.wasm", "component"),
        ("plugins/notes/plugin.json", AW_PLUGIN),
        ("plugins/notes/node_modules/dep/index.js", "not delivered"),
        ("state/trust/record.json", "host trust"),
        ("state/sessions/one.jsonl", "host history"),
        ("logs/aw.log", "host log"),
        ("data/notes/kv", "plugin data"),
        ("cache/component.wasm", "cache"),
        ("history", "host history"),
    ] {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    root
}

/// Every file below `root`, relative, sorted.
fn files_below(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &entry.path(), out);
            } else {
                let path = entry.path();
                out.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn aw_run(engines: &Engines, session: &Session, run: AgentRunOptions) -> AgentRunOptions {
    let review = engines
        .agent_engine
        .inspect_aw(session, &AgentName::new("aw").unwrap(), &run)
        .unwrap();
    AgentRunOptions {
        aw_manifest: Some(review.admit().unwrap()),
        ..run
    }
}

fn aw_launch(
    engines: &Engines,
    session: &Session,
    run: &AgentRunOptions,
) -> Result<ResolvedContainerOptions, awman::engine::error::EngineError> {
    let options =
        engines
            .agent_engine
            .build_options(session, &AgentName::new("aw").unwrap(), run)?;
    Ok(ResolvedContainerOptions::resolve_in(options, session.env()).unwrap())
}

#[test]
fn aw_active_home_delivers_only_manifests_and_plugins() {
    let world =
        World::new("engine::host_settings::aw_active_home_delivers_only_manifests_and_plugins");
    let session = policy_session(&world);
    let engines = Engines::build(&session).unwrap();
    // XDG first: `~/.aw` does not exist yet, and must then win.
    for (config, absent) in [(".config/aw", Some(".aw")), (".aw", None)] {
        let source = aw_setup(&world, config);
        let run = aw_run(&engines, &session, AgentRunOptions::default());
        let launch = aw_launch(&engines, &session, &run).unwrap();
        let guest = Path::new("/home/awman").join(config);
        let below = |path: &Path| {
            launch
                .overlays
                .iter()
                .filter(|m| m.container_path.starts_with(path))
                .collect::<Vec<_>>()
        };
        let mount = below(&guest)
            .into_iter()
            .find(|m| m.container_path == guest)
            .unwrap();
        assert_eq!(
            files_below(&mount.host_path),
            [
                "manifests/components/local.wasm",
                "manifests/default.lock",
                "manifests/default.toml",
                "plugins/notes/plugin.json",
            ],
            "{config}"
        );
        assert_eq!(
            fs::read_to_string(mount.host_path.join("manifests/default.toml")).unwrap(),
            AW_DEFAULT,
            "the manifest is delivered as written"
        );
        if let Some(absent) = absent {
            assert!(
                below(&Path::new("/home/awman").join(absent)).is_empty(),
                "a created ~/.aw would hide the XDG setup: {:?}",
                launch.overlays
            );
        } else {
            assert!(
                below(Path::new("/home/awman/.config/aw")).is_empty(),
                "the inactive home is not delivered"
            );
        }
        // An edit or a fork writes to the private copy and ends with the run.
        let staged = mount.host_path.clone();
        fs::write(staged.join("manifests/fork.toml"), "# fork").unwrap();
        fs::write(staged.join("manifests/default.toml"), "# edited").unwrap();
        drop(launch);
        // The copy lasts until awman has looked for forks to keep.
        assert!(run.aw_manifest.as_ref().unwrap().keep_forks("").is_empty());
        assert!(!staged.exists());
        assert!(!source.join("manifests/fork.toml").exists());
        assert_eq!(
            fs::read_to_string(source.join("manifests/default.toml")).unwrap(),
            AW_DEFAULT
        );
    }
}

/// An empty `~/.aw` still hides an XDG setup, in admission and in delivery,
/// and queued work refuses only what would really be delivered.
#[test]
fn aw_empty_home_wins_for_every_consumer() {
    let world = World::new("engine::host_settings::aw_empty_home_wins_for_every_consumer");
    let session = policy_session(&world);
    let engines = Engines::build(&session).unwrap();
    let agent = AgentName::new("aw").unwrap();
    let definition = awman::engine::agent::first_party::first_party("aw").unwrap();
    let policy = HostCopyPolicy::builtin_default("aw");
    let delivers = || {
        engines
            .overlay_engine
            .delivers_project_host_settings(&agent, &definition, &policy, &AtomicBool::new(false))
            .unwrap()
    };
    assert!(!delivers());
    aw_setup(&world, ".config/aw");
    assert!(delivers());
    fs::create_dir(world.s.home().join(".aw")).unwrap();
    assert!(!delivers());
    let error = engines
        .agent_engine
        .inspect_aw(&session, &agent, &AgentRunOptions::default())
        .err()
        .unwrap();
    assert_eq!(error.code(), "aw_setup_missing");

    // A repository manifest launches; the empty home is still mounted empty.
    fs::write(world.api.join("aw.toml"), "[aw]\nmanifest = 1\n").unwrap();
    let mut run = AgentRunOptions::default();
    crate::command::aw_manifest::approve(&engines.agent_engine, &session, &mut run);
    let launch = aw_launch(&engines, &session, &run).unwrap();
    let mount = launch
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/home/awman/.aw"))
        .unwrap();
    assert!(files_below(&mount.host_path).is_empty());
    assert!(!launch
        .overlays
        .iter()
        .any(|m| m.container_path.starts_with("/home/awman/.config/aw")));
}

#[test]
fn aw_exclusions_budgets_and_late_changes_leave_nothing_behind() {
    use awman::{data::config::host_settings::HostExcludePath, engine::error::EngineError};
    use std::sync::Arc;
    let world = World::new(
        "engine::host_settings::aw_exclusions_budgets_and_late_changes_leave_nothing_behind",
    );
    let source = aw_setup(&world, ".aw");
    let session = policy_session(&world);
    let engines = Engines::build(&session).unwrap();
    let agent = AgentName::new("aw").unwrap();
    let with = |bytes, exclude: &[&str]| AgentRunOptions {
        host_copy: Some(Arc::new(HostCopyPolicy::with_limits(
            "aw",
            bytes,
            100,
            exclude
                .iter()
                .map(|p| HostExcludePath::parse(p).unwrap())
                .collect(),
        ))),
        ..Default::default()
    };
    // Excluding the default manifest is a missing setup, not another manifest.
    let error = engines
        .agent_engine
        .inspect_aw(
            &session,
            &agent,
            &with(1 << 20, &[".aw/manifests/default.toml"]),
        )
        .err()
        .unwrap();
    assert_eq!(error.code(), "aw_setup_missing");
    assert!(error.to_string().contains("hostSettings"), "{error}");

    let run = aw_run(&engines, &session, with(1 << 20, &[".aw/plugins"]));
    let launch = aw_launch(&engines, &session, &run).unwrap();
    let staged = launch
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/home/awman/.aw"))
        .unwrap()
        .host_path
        .clone();
    assert!(staged.join("manifests/default.lock").exists());
    assert!(!staged.join("plugins").exists());
    drop(launch);

    let staging = || {
        let mut names: Vec<_> = fs::read_dir(world.s.tmp())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = staging();
    let small = aw_run(&engines, &session, with(64, &[]));
    let error = aw_launch(&engines, &session, &small).unwrap_err();
    let EngineError::HostSettingsBudget(report) = error else {
        panic!("expected a typed budget, got {error}");
    };
    assert_eq!((report.root.as_str(), report.limit), (".aw", 64));
    assert_eq!(staging(), before, "a refused copy is removed");

    // The setup changed after it was admitted: staged bytes are compared with
    // the admitted ones, and the finished copy is removed again.
    let run = aw_run(&engines, &session, with(1 << 20, &[]));
    fs::write(source.join("manifests/default.toml"), "# replaced").unwrap();
    assert_eq!(
        aw_launch(&engines, &session, &run).unwrap_err().code(),
        "aw_manifest_changed"
    );
    assert_eq!(staging(), before, "a failed delivery is removed");
}

/// A named project names its other repositories and `/awman` once each.
#[test]
fn aw_named_project_names_every_extra_directory_once() {
    use awman::command::project::launch_plan::{resolve_launch_plan, LaunchPlanRequest};
    let world =
        World::new("engine::host_settings::aw_named_project_names_every_extra_directory_once");
    aw_setup(&world, ".config/aw");
    let project = world.create("Aw", awman::data::project::SetupSource::PrimaryRepo);
    let session = policy_project_session(&world, project.metadata.id);
    let engines = Engines::build(&session).unwrap();
    let context = world.s.work().join("context-store");
    fs::create_dir(&context).unwrap();
    let workspace_plan = resolve_launch_plan(
        &session,
        engines.runtime.as_ref(),
        &engines.git_engine,
        LaunchPlanRequest {
            access: awman::data::workspace::WorkspaceAccess::ReadWrite,
            agent: Some(&AgentName::new("aw").unwrap()),
            other_guest_paths: vec!["/awman/context/repo".into()],
            checkouts: &[],
        },
    )
    .unwrap();
    let run = aw_run(
        &engines,
        &session,
        AgentRunOptions {
            workspace_plan,
            context_overlays: vec![awman::engine::overlay::ContextOverlay {
                scope: awman::data::config::overlays::ContextScope::Repo,
                host_path: context,
                container_path: "/awman/context/repo".into(),
                permission: awman::engine::container::options::OverlayPermission::ReadWrite,
            }],
            ..Default::default()
        },
    );
    let launch = aw_launch(&engines, &session, &run).unwrap();
    let mut dirs: Vec<_> = launch
        .agent_add_dirs
        .iter()
        .map(|(flag, dir)| {
            assert_eq!(flag, "--add-dir");
            dir.display().to_string()
        })
        .collect();
    let count = dirs.len();
    dirs.sort();
    dirs.dedup();
    assert_eq!(dirs.len(), count, "repeated: {:?}", launch.agent_add_dirs);
    assert!(dirs.iter().any(|d| d == "/awman"), "{dirs:?}");
    assert!(
        dirs.iter().any(|d| d.ends_with("/web")),
        "the extra repository: {dirs:?}"
    );
    assert!(
        launch
            .overlays
            .iter()
            .all(|m| m.container_path != Path::new("/awman")),
        "naming a directory never mounts it"
    );
}
