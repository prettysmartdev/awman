//! Explicit native delivery capability, namespaced global libraries and collisions.
use crate::command::project::journeys::World;
use awman::{
    data::{
        fs::{AuthPathResolver, SkillDirs},
        project::SetupSource,
        session::{AgentName, Session, SessionOpenOptions},
    },
    engine::{
        agent::registry::AgentRegistry,
        container::options::OverlayPermission,
        overlay::{DirectorySpec, OverlayEngine, OverlayRequest},
    },
};
use awman_test_support::fixtures::RepoBuilder;
use std::path::Path;

#[test]
fn unknown_discovery_without_a_home_skill_directory_still_refuses_competitors() {
    use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    let w = World::new(
        "engine::project::skills::unknown_discovery_without_a_home_skill_directory_still_refuses_competitors",
    );
    let project = w.create("Unknown", SetupSource::Project);
    let mut session = w.tab(project.metadata.id, None, Some("src"));
    ProjectSessionBinder::new(&w.store(), &w.git())
        .with_env(&w.env)
        .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
        .unwrap();
    let mut def = awman::engine::agent::first_party::first_party("codex").unwrap();
    def.skills_mount = None;
    def.repo_skill_discovery = None;
    let request = OverlayRequest {
        agent: Some(AgentName::new("codex").unwrap()),
        definition: Some(std::sync::Arc::new(def)),
        ..Default::default()
    };
    let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(w.s.home()));
    for root in [&w.api, &w.web, &w.api.join("src")] {
        let skills = root.join(".agents/skills/unselected");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(skills.join("SKILL.md"), "unselected").unwrap();
        let preflight = awman::command::project::skills::preflight(
            &session,
            request.definition.as_deref().unwrap(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            preflight.contains("skill_delivery_unsupported"),
            "{preflight}"
        );
        let error = engine
            .build_scoped_profile_overlays(&session, &request, None, &[], None)
            .expect_err("unknown discovery must not become disabled isolation")
            .to_string();
        assert!(error.contains("skill_delivery_unsupported"), "{error}");
        std::fs::remove_dir_all(root.join(".agents")).unwrap();
    }
}

#[test]
fn required_skills_refuse_an_agent_without_native_delivery() {
    let s = crate::support::sandbox(
        "engine::project::skills::required_skills_refuse_an_agent_without_native_delivery",
    );
    let env = crate::support::env_snapshot(&s);
    let dirs = SkillDirs::from_env(&env, None).unwrap();
    let skill = dirs.global_dir().join("guide");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "guide").unwrap();
    let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home()));
    let err = engine
        .resolved_skill_overlays(
            &dirs,
            None,
            &AgentName::new("unknown").unwrap(),
            true,
            &[],
            &Some("/home/agent".into()),
        )
        .unwrap_err();
    assert!(err.to_string().contains("skill_delivery_unsupported"));
}

#[test]
fn global_library_all_and_named_delivery_share_one_namespace_without_git_metadata() {
    use awman::data::fs::skill_library::{write_library_meta, SkillLibraryMeta};
    let s = crate::support::sandbox(
        "engine::project::skills::global_library_all_and_named_delivery_share_one_namespace_without_git_metadata",
    );
    let dirs = SkillDirs::from_env(&crate::support::env_snapshot(&s), None).unwrap();
    let root = dirs.library_dir("library");
    std::fs::create_dir_all(root.join("skills/guide")).unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join("skills/guide/SKILL.md"), "library guide").unwrap();
    std::fs::write(root.join(".git/config"), "private git data").unwrap();
    write_library_meta(
        &root,
        &SkillLibraryMeta {
            source: "fixture".into(),
            owner: "fixture".into(),
            repo: "library".into(),
            subdir: "skills".into(),
            sparse: false,
        },
    )
    .unwrap();
    let all = dirs.resolve(true, &[]).unwrap();
    // Library skills sit at the native depth under their own name, where
    // every agent discovers them (`<native>/guide/SKILL.md`).
    assert_eq!(all.names(), ["guide"]);
    assert_eq!(dirs.resolve(false, &["library/guide".into()]).unwrap(), all);
    assert_eq!(dirs.resolve(false, &["library".into()]).unwrap(), all);
    assert!(!all
        .files
        .keys()
        .any(|p| p.starts_with(".library") || p.starts_with(".git")));
    // Two different skills with one name are refused, never shadowed.
    let other = dirs.library_dir("other");
    std::fs::create_dir_all(other.join("skills/guide")).unwrap();
    std::fs::write(other.join("skills/guide/SKILL.md"), "other guide").unwrap();
    write_library_meta(
        &other,
        &SkillLibraryMeta {
            source: "fixture".into(),
            owner: "fixture".into(),
            repo: "other".into(),
            subdir: "skills".into(),
            sparse: false,
        },
    )
    .unwrap();
    let error = dirs
        .resolve(false, &["library".into(), "other".into()])
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("collision") && error.contains("library/guide"),
        "{error}"
    );
    std::fs::create_dir_all(dirs.global_dir().join("guide")).unwrap();
    std::fs::write(dirs.global_dir().join("guide/SKILL.md"), "plain").unwrap();
    let error = dirs
        .resolve(false, &["guide".into(), "library/guide".into()])
        .unwrap_err()
        .to_string();
    assert!(error.contains("collision"), "{error}");
    // One library requested twice delivers its skill once.
    std::fs::remove_dir_all(dirs.global_dir().join("guide")).unwrap();
    assert_eq!(
        dirs.resolve(false, &["library".into(), "library/guide".into()])
            .unwrap(),
        all
    );
}

#[test]
fn project_skills_refuse_a_colliding_user_mount() {
    use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    let world = World::new("engine::project::skills::project_skills_refuse_a_colliding_user_mount");
    let project = world.create("Shop", SetupSource::PrimaryRepo);
    let mut session = world.tab(project.metadata.id, None, None);
    let (git, store) = (world.git(), world.store());
    ProjectSessionBinder::new(&store, &git)
        .with_env(&world.env)
        .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
        .unwrap();
    let agent = AgentName::new("codex").unwrap();
    let def = AgentRegistry::resolve_for_session(&session, &agent).unwrap();
    let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(world.s.home()));
    let err = engine
        .build_scoped_profile_overlays(
            &session,
            &OverlayRequest {
                directories: vec![DirectorySpec {
                    host: world.s.work().to_string_lossy().into_owned(),
                    container: "/home/agent/.codex/skills".into(),
                    permission: OverlayPermission::ReadOnly,
                }],
                agent: Some(agent),
                definition: Some(def.definition()),
                container_home: Some("/home/agent".into()),
                ..Default::default()
            },
            None,
            &[],
            None,
        )
        .unwrap_err();
    assert!(err.to_string().contains("collid"), "{err}");
}

#[cfg(unix)]
#[test]
fn project_codex_settings_exclude_runtime_state_before_copying() {
    check_codex_settings_exclude_runtime_state(
        "engine::project::skills::project_codex_settings_exclude_runtime_state_before_copying",
        SetupSource::PrimaryRepo,
    );
}

#[cfg(unix)]
#[test]
fn project_owned_codex_settings_exclude_runtime_state_before_copying() {
    check_codex_settings_exclude_runtime_state(
        "engine::project::skills::project_owned_codex_settings_exclude_runtime_state_before_copying",
        SetupSource::Project,
    );
}

#[cfg(unix)]
fn check_codex_settings_exclude_runtime_state(test_name: &'static str, setup_source: SetupSource) {
    use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    let world = World::new(test_name);
    let project = world.create("Shop", setup_source);
    let mut session = world.tab(project.metadata.id, None, None);
    let (git, store) = (world.git(), world.store());
    ProjectSessionBinder::new(&store, &git)
        .with_env(&world.env)
        .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
        .unwrap();
    let settings = world.s.home().join(".codex");
    std::fs::create_dir_all(settings.join("sessions")).unwrap();
    std::fs::create_dir_all(settings.join("packages")).unwrap();
    std::fs::create_dir_all(settings.join("rules")).unwrap();
    std::fs::create_dir_all(settings.join("app-server-daemon")).unwrap();
    std::fs::create_dir_all(settings.join("future-runtime")).unwrap();
    std::os::unix::fs::symlink(world.s.work(), settings.join("future-link")).unwrap();
    for relative in ["app-server-daemon/daemon-updater.sock", "future.sock"] {
        plant_settings_socket(&world.s, &settings.join(relative));
    }
    let extra_settings = [
        ("AGENTS.md", "global instructions"),
        ("AGENTS.override.md", "override instructions"),
        ("review.config.toml", "model = 'test-model'"),
        ("managed_config.toml", "managed policy"),
        ("requirements.toml", "requirements"),
        ("hooks.json", "{}"),
        ("hooks/check.sh", "fixture hook"),
        ("agents/reviewer.toml", "fixture role"),
        ("prompts/review.md", "fixture prompt"),
        ("plugins/example/plugin.json", "fixture plugin"),
        ("rules/app-server-daemon/policy.rules", "nested policy"),
    ];
    for (relative, content) in extra_settings {
        let path = settings.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    std::fs::write(
        settings.join("config.toml"),
        "approval_policy = 'on-request'\n",
    )
    .unwrap();
    std::fs::write(settings.join("auth.json"), "fixture credential").unwrap();
    std::fs::write(settings.join("rules/default.rules"), "fixture policy").unwrap();
    for path in [
        "sessions/large.jsonl",
        "packages/cached-tool",
        "state_5.sqlite",
        "logs_2.sqlite-wal",
        "thread_history_1.sqlite",
        "thread_history_1.sqlite-wal",
        "thread_history_1.sqlite-shm",
        "future-runtime/unknown.data",
        "future-state.data",
    ] {
        std::fs::File::create(settings.join(path))
            .unwrap()
            .set_len(64 * 1024 * 1024)
            .unwrap();
    }
    // Host skills are replaced entirely, so even their unsafe contents must
    // never be opened. An unsafe configuration file still refuses the launch.
    std::os::unix::fs::symlink(world.s.work(), settings.join("skills")).unwrap();
    let agent = AgentName::new("codex").unwrap();
    let def = AgentRegistry::resolve_for_session(&session, &agent).unwrap();
    let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(world.s.home()));
    let request = OverlayRequest {
        agent: Some(agent),
        definition: Some(def.definition()),
        container_home: Some("/home/agent".into()),
        ..Default::default()
    };
    let mounts = engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .unwrap();
    for (name, content) in [
        ("config.toml", "approval_policy = 'on-request'\n"),
        ("auth.json", "fixture credential"),
        ("rules", "fixture policy"),
    ] {
        let mount = mounts
            .overlays
            .iter()
            .find(|m| m.container_path == Path::new("/home/agent/.codex"))
            .unwrap();
        assert!(!mount.host_path.starts_with(&settings));
        let file = if name == "rules" {
            mount.host_path.join("rules/default.rules")
        } else {
            mount.host_path.join(name)
        };
        assert_eq!(std::fs::read_to_string(file).unwrap(), content);
    }
    let names: Vec<_> = mounts
        .overlays
        .iter()
        .filter_map(|m| m.container_path.strip_prefix("/home/agent/.codex").ok())
        .collect();
    assert_eq!(
        names.len(),
        2,
        "settings directory and read-only skills: {names:?}"
    );
    for (relative, content) in extra_settings {
        let guest = Path::new("/home/agent/.codex").join(relative);
        let mount = mounts
            .overlays
            .iter()
            .find(|m| guest.starts_with(&m.container_path))
            .unwrap();
        let remainder = guest.strip_prefix(&mount.container_path).unwrap();
        let file = if remainder.as_os_str().is_empty() {
            mount.host_path.clone()
        } else {
            mount.host_path.join(remainder)
        };
        assert_eq!(std::fs::read_to_string(file).unwrap(), content);
    }
    let unsafe_policy = settings.join("rules/unsafe.sock");
    plant_settings_socket(&world.s, &unsafe_policy);
    let error = engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("unsafe.sock") && error.contains("host settings"),
        "{error}"
    );
    std::fs::remove_file(unsafe_policy).unwrap();
    let skills = mounts
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/home/agent/.codex/skills"))
        .unwrap();
    assert_eq!(skills.permission, OverlayPermission::ReadOnly);
    std::fs::remove_file(settings.join("config.toml")).unwrap();
    std::os::unix::fs::symlink(world.s.work(), settings.join("config.toml")).unwrap();
    assert!(engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .is_err());
    std::fs::remove_file(settings.join("config.toml")).unwrap();
    std::fs::File::create(settings.join("config.toml"))
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    let error = engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("host settings") && error.contains("larger than"),
        "{error}"
    );

    // Explicit profiles own their history; host-state exclusions must not
    // discard it, or consult the oversized host config while using a profile.
    let run_dir = world.s.work().join("profile-run");
    std::fs::create_dir_all(run_dir.join(".codex/sessions")).unwrap();
    std::fs::create_dir_all(run_dir.join(".codex-sqlite")).unwrap();
    std::fs::write(
        run_dir.join(".codex/thread_history_1.sqlite"),
        "profile database",
    )
    .unwrap();
    std::fs::write(
        run_dir.join(".codex/sessions/history.jsonl"),
        "profile history",
    )
    .unwrap();
    let profile = awman::engine::agent::profile_state::ProfileRunState {
        run_dir,
        execution_id: awman::data::ids::ExecutionId::new(),
    };
    let mounts = engine
        .build_scoped_profile_overlays(&session, &request, None, &[], Some(&profile))
        .unwrap();
    let history = mounts
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/home/agent/.codex"))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(history.host_path.join("sessions/history.jsonl")).unwrap(),
        "profile history"
    );
    let database = mounts
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/home/agent/.codex"))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(database.host_path.join("thread_history_1.sqlite")).unwrap(),
        "profile database"
    );
}

#[cfg(unix)]
/// hygiene-allow(H4): Ports owns the short bind path; the listener closes before the socket inode moves into the private fixture tree.
fn plant_settings_socket(sandbox: &awman_test_support::TestSandbox, destination: &Path) {
    let socket = sandbox.ports().unix_socket("settings-state.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    drop(listener);
    std::fs::rename(socket, destination).unwrap();
}

#[test]
fn default_sessions_mount_each_requested_global_skill_from_its_own_directory() {
    let s = crate::support::sandbox(
        "engine::project::skills::default_sessions_mount_each_requested_global_skill_from_its_own_directory",
    );
    let env = crate::support::env_snapshot(&s);
    let repo = RepoBuilder::new(&s, "app").file("README", "fixture").init();
    let session = Session::open_at_git_root(
        repo.path().into(),
        repo.path().into(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let dirs = SkillDirs::from_env(&env, None).unwrap();
    for name in ["guide", "other"] {
        std::fs::create_dir_all(dirs.global_dir().join(name)).unwrap();
        std::fs::write(dirs.global_dir().join(name).join("SKILL.md"), name).unwrap();
    }
    let agent = AgentName::new("codex").unwrap();
    let def = AgentRegistry::resolve_for_session(&session, &agent).unwrap();
    let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home()));
    let skills = |include_all: bool, names: &[&str]| {
        engine
            .build_scoped_profile_overlays(
                &session,
                &OverlayRequest {
                    include_all_skills: include_all,
                    named_skills: names.iter().map(|n| n.to_string()).collect(),
                    agent: Some(agent.clone()),
                    definition: Some(def.definition()),
                    container_home: Some("/home/agent".into()),
                    ..Default::default()
                },
                None,
                &[],
                None,
            )
            .map(|mounts| {
                mounts
                    .overlays
                    .into_iter()
                    .filter(|m| m.container_path.starts_with("/home/agent/.codex/skills"))
                    .map(|m| (m.host_path, m.container_path, m.permission))
                    .collect::<Vec<_>>()
            })
    };
    assert_eq!(
        skills(false, &["guide"]).unwrap(),
        [(
            dirs.global_dir().join("guide").canonicalize().unwrap(),
            Path::new("/home/agent/.codex/skills/guide").to_path_buf(),
            OverlayPermission::ReadOnly
        )]
    );
    // `skill(*)` mounts each hand-authored skill, never the managed
    // `.library` beneath the global directory.
    std::fs::create_dir_all(dirs.library_root()).unwrap();
    assert_eq!(
        skills(true, &[]).unwrap(),
        ["guide", "other"].map(|name| (
            dirs.global_dir().join(name).canonicalize().unwrap(),
            Path::new("/home/agent/.codex/skills").join(name),
            OverlayPermission::ReadOnly
        ))
    );
    // Nothing requested leaves the agent's own skills alone.
    assert!(skills(false, &[]).unwrap().is_empty());
    assert!(skills(false, &["absent"])
        .unwrap_err()
        .to_string()
        .contains("absent"));
}

#[test]
fn empty_selected_setup_still_masks_host_native_skills() {
    use awman::data::project::SetupRoot;
    let s = crate::support::sandbox(
        "engine::project::skills::empty_selected_setup_still_masks_host_native_skills",
    );
    let env = crate::support::env_snapshot(&s);
    let repo = RepoBuilder::new(&s, "app").file("README", "fixture").init();
    let session = Session::open_at_git_root(
        repo.path().into(),
        repo.path().into(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let dirs = SkillDirs::from_setup_root(
        &env,
        &SetupRoot::Repo {
            root: repo.path().into(),
        },
    )
    .unwrap();
    let agent = AgentName::new("codex").unwrap();
    let def = AgentRegistry::resolve_for_session(&session, &agent).unwrap();
    let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home()));
    let mounts = engine
        .resolved_skill_overlays(
            &dirs,
            Some(&def),
            &agent,
            false,
            &[],
            &Some("/home/agent".into()),
        )
        .unwrap();
    assert_eq!(mounts.len(), 1);
    assert_eq!(
        mounts[0].container_path,
        Path::new("/home/agent/.codex/skills")
    );
    assert!(std::fs::read_dir(&mounts[0].host_path)
        .unwrap()
        .next()
        .is_none());
}

/// Review finding L4: a named Default-session skill is mounted from exactly
/// the canonical path its confinement check approved, never from the link
/// that named it (a link swapped later is not followed by the mount).
#[cfg(unix)]
#[test]
fn a_named_skill_is_mounted_from_its_checked_canonical_path() {
    let s = crate::support::sandbox(
        "engine::project::skills::a_named_skill_is_mounted_from_its_checked_canonical_path",
    );
    let env = crate::support::env_snapshot(&s);
    let repo = RepoBuilder::new(&s, "app").file("README", "fixture").init();
    let session = Session::open_at_git_root(
        repo.path().into(),
        repo.path().into(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let dirs = SkillDirs::from_env(&env, None).unwrap();
    let real = dirs.global_dir().join("real-guide");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("SKILL.md"), "guide").unwrap();
    std::os::unix::fs::symlink(&real, dirs.global_dir().join("guide")).unwrap();
    let agent = AgentName::new("codex").unwrap();
    let def = AgentRegistry::resolve_for_session(&session, &agent).unwrap();
    let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home()));
    let mounts = engine
        .build_scoped_profile_overlays(
            &session,
            &OverlayRequest {
                named_skills: vec!["guide".into()],
                agent: Some(agent.clone()),
                definition: Some(def.definition()),
                container_home: Some("/home/agent".into()),
                ..Default::default()
            },
            None,
            &[],
            None,
        )
        .unwrap();
    let guide = mounts
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/home/agent/.codex/skills/guide"))
        .unwrap();
    assert_eq!(guide.host_path, real.canonicalize().unwrap());
}
