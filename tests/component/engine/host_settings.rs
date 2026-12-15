//! Host configuration selection through production launch options.
use crate::command::project::journeys::World;
use awman::{
    command::dispatch::Engines,
    data::session::{AgentName, Session, SessionOpenOptions},
    engine::{agent::AgentRunOptions, container::options::ResolvedContainerOptions},
};
use std::{fs, path::Path};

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
        .delivers_project_host_settings(&agent, &definition)
        .unwrap());
    fs::write(codex.join("config.toml"), "model = 'test-model'\n").unwrap();
    assert!(engine
        .delivers_project_host_settings(&agent, &definition)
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
        .set_len(33 * 1024 * 1024)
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
        .preflight_custom_host_settings(&world.env, &selected, true)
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
        .preflight_custom_host_settings(&relocated, &selected, true)
        .unwrap_err();
    assert!(
        error.to_string().contains("overlaps a protected directory"),
        "{error}"
    );
    assert_eq!(engine.pending_skill_carriers(), 0);
    assert!(engine
        .delivers_project_host_settings(&agent, &selected)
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
        let error = build(definition(Some(&format!("['{entry}']"))))
            .unwrap_err()
            .to_string();
        assert!(error.contains(entry), "{entry}: {error}");
        assert!(
            error.contains("retry") || error.contains("regular file"),
            "{error}"
        );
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
    let error = build(definition(None)).unwrap_err().to_string();
    assert!(error.contains("settings.host_paths"), "{error}");
    let empty = definition(Some("[]"));
    assert!(!engine
        .delivers_project_host_settings(&agent, &empty)
        .unwrap());
    let result = build(empty).unwrap();
    let mount = result
        .overlays
        .iter()
        .find(|mount| mount.container_path.ends_with(".pi/agent"))
        .unwrap();
    assert_eq!(fs::read_dir(&mount.host_path).unwrap().count(), 0);
}
