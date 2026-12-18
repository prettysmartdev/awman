//! Explicit native delivery capability, namespaced global libraries and
//! collision warnings: a collision names both sides and a deterministic
//! winner, and never refuses (WI 0160).
use crate::command::project::journeys::World;
use awman::{
    data::{
        fs::{AuthPathResolver, SkillDirs},
        project::{ProjectDirName, ProjectId, ProjectName, SetupRoot, SetupSource},
        session::{AgentName, Session, SessionOpenOptions},
        skill_warning::{
            SkillOutcome, SkillResolution, SkillSourceKind, SkillWarning, SkillWarningKind,
        },
    },
    engine::{
        agent::registry::AgentRegistry,
        container::options::OverlayPermission,
        overlay::{DirectorySpec, OverlayEngine, OverlayRequest},
    },
};
use awman_test_support::fixtures::RepoBuilder;
use std::path::Path;

/// An agent with neither a home skills directory nor a discovery
/// declaration launches in a project whose repositories hold skill folders.
/// Its automatic setup skills are reported as undeliverable, never refused,
/// and no repository folder is overlaid.
#[test]
fn undeclared_discovery_without_a_home_skill_directory_launches_and_reports() {
    use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    let w = World::new(
        "engine::project::skills::undeclared_discovery_without_a_home_skill_directory_launches_and_reports",
    );
    let project = w.create("Unknown", SetupSource::Project);
    let selected = project.dir.join(".awman/skills/guide");
    std::fs::create_dir_all(&selected).unwrap();
    std::fs::write(selected.join("SKILL.md"), "SENTINEL-BODY-0160").unwrap();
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
        awman::command::project::skills::preflight(
            &session,
            request.definition.as_deref().unwrap(),
        )
        .unwrap();
        let resolved = engine
            .build_scoped_profile_overlays(&session, &request, None, &[], None)
            .unwrap_or_else(|e| panic!("{}: {e}", root.display()));
        assert!(
            !resolved
                .overlays
                .iter()
                .any(|m| m.container_path.starts_with("/workspace/repos")
                    && m.container_path.ends_with("skills")),
            "{:?}",
            resolved.overlays
        );
        let notice = resolved
            .skill_warnings
            .iter()
            .find(|w| w.kind == SkillWarningKind::NoNativeSkillsDirectory)
            .unwrap_or_else(|| panic!("{:#?}", resolved.skill_warnings));
        assert_eq!(
            notice.resolution,
            SkillResolution::SetSkillsDir {
                agent: "codex".into()
            }
        );
        let text = notice.text();
        assert!(text.contains("no native skills directory"), "{text}");
        assert!(text.contains("settings.skills_dir"), "{text}");
        assert!(!text.contains("SENTINEL-BODY-0160"), "{text}");
        std::fs::remove_dir_all(root.join(".agents")).unwrap();
    }
}

/// An explicit skill request still needs a native skills directory: that is
/// a capability refusal, not a collision.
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
    for (all, names) in [(true, vec![]), (false, vec!["guide".to_string()])] {
        let err = engine
            .resolved_skill_overlays(
                &dirs,
                None,
                &AgentName::new("unknown").unwrap(),
                all,
                &names,
                &Some("/home/agent".into()),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("skill_delivery_unsupported"),
            "{err}"
        );
    }
    // Empty bulk needs no native directory in the project resolver either.
    std::fs::remove_dir_all(&skill).unwrap();
    let empty = engine
        .resolved_skill_overlays(
            &dirs,
            None,
            &AgentName::new("unknown").unwrap(),
            true,
            &[],
            &Some("/home/agent".into()),
        )
        .unwrap();
    assert!(empty.overlays.is_empty());
    assert!(empty.warnings.is_empty());
    // Automatic setup skills alone are reported and delivered nowhere,
    // including alongside a bulk request with no globals to deliver.
    let root = s.work().join("project");
    let id = ProjectId::new();
    let setup = SetupRoot::Project {
        root: root.clone(),
        project_id: id,
        dir_name: ProjectDirName::derive(&ProjectName::parse("Example").unwrap(), id, &[]),
    };
    let dirs = SkillDirs::from_setup_root(&env, &setup).unwrap();
    let selected = dirs.repo_dir().unwrap();
    std::fs::create_dir_all(selected.join("setup")).unwrap();
    std::fs::write(selected.join("setup/SKILL.md"), "setup").unwrap();
    for include_all in [false, true] {
        let delivery = engine
            .resolved_skill_overlays(
                &dirs,
                None,
                &AgentName::new("unknown").unwrap(),
                include_all,
                &[],
                &Some("/home/agent".into()),
            )
            .unwrap();
        assert!(delivery.overlays.is_empty());
        assert_eq!(
            delivery
                .warnings
                .iter()
                .map(|w| (w.kind, w.subject.path.clone()))
                .collect::<Vec<_>>(),
            [(SkillWarningKind::NoNativeSkillsDirectory, selected.clone())]
        );
        assert!(delivery.warnings[0]
            .text()
            .contains("set settings.skills_dir in the unknown agent definition"));
    }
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
    // The same bytes; only the recorded origin (overlay or library) differs.
    assert_eq!(
        dirs.resolve(false, &["library/guide".into()])
            .unwrap()
            .files,
        all.files
    );
    assert_eq!(
        dirs.resolve(false, &["library".into()]).unwrap().files,
        all.files
    );
    assert!(!all
        .files
        .keys()
        .any(|p| p.starts_with(".library") || p.starts_with(".git")));
    // Two different skills with one name: a deterministic winner by the
    // documented precedence, and a warning naming both. Never a refusal.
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
    let library_guide = root.join("skills").join("guide");
    let other_guide = other.join("skills").join("guide");
    let only_collision = |resolved: &awman::data::fs::skill_dirs::ResolvedSkills| -> SkillWarning {
        let collisions: Vec<_> = resolved
            .warnings
            .iter()
            .filter(|w| w.kind == SkillWarningKind::DeliveredNameCollision)
            .cloned()
            .collect();
        assert_eq!(collisions.len(), 1, "{:#?}", resolved.warnings);
        collisions.into_iter().next().unwrap()
    };
    // Two whole libraries: the lower slug wins, whatever the request order.
    for request in [["library", "other"], ["other", "library"]] {
        let request: Vec<String> = request.map(String::from).to_vec();
        let resolved = dirs.resolve(false, &request).unwrap();
        assert_eq!(resolved.names(), ["guide"]);
        assert_eq!(
            resolved.files[Path::new("guide/SKILL.md")],
            b"library guide"
        );
        let warning = only_collision(&resolved);
        assert_eq!(warning.outcome, SkillOutcome::SubjectWins);
        assert_eq!(warning.subject.path, library_guide);
        assert_eq!(
            warning.subject.source,
            SkillSourceKind::Library {
                library: "library".into()
            }
        );
        let loser = warning.other.as_ref().unwrap();
        assert_eq!(loser.path, other_guide);
        assert_eq!(
            loser.source,
            SkillSourceKind::Library {
                library: "other".into()
            }
        );
        assert_eq!(warning.resolution, SkillResolution::RenameOrRemoveSkill);
        let text = warning.text();
        for fragment in [
            "skill 'guide'",
            "library library",
            "library other",
            "the library library wins for this session",
            "To resolve: rename or remove one of the two skills",
        ] {
            assert!(text.contains(fragment), "{fragment}: {text}");
        }
        assert!(
            text.contains(&library_guide.display().to_string()),
            "{text}"
        );
        assert!(text.contains(&other_guide.display().to_string()), "{text}");
        assert!(!text.contains("other guide"), "no file contents: {text}");
    }
    // An exact `LIB/SKILL` request beats a whole library.
    let resolved = dirs
        .resolve(false, &["library".into(), "other/guide".into()])
        .unwrap();
    assert_eq!(resolved.files[Path::new("guide/SKILL.md")], b"other guide");
    let warning = only_collision(&resolved);
    assert_eq!(
        warning.subject.source,
        SkillSourceKind::Overlay {
            reference: "other/guide".into()
        }
    );
    assert_eq!(
        warning.resolution,
        SkillResolution::ChangeSkillOverlay {
            reference: "other/guide".into()
        }
    );
    assert!(warning
        .text()
        .contains("change the skill(other/guide) overlay"));
    // A hand-authored global skill beats a library skill of the same name.
    std::fs::create_dir_all(dirs.global_dir().join("guide")).unwrap();
    std::fs::write(dirs.global_dir().join("guide/SKILL.md"), "plain").unwrap();
    let resolved = dirs
        .resolve(false, &["guide".into(), "library/guide".into()])
        .unwrap();
    assert_eq!(resolved.files[Path::new("guide/SKILL.md")], b"plain");
    let warning = only_collision(&resolved);
    assert_eq!(warning.subject.path, dirs.global_dir().join("guide"));
    assert_eq!(warning.other.as_ref().unwrap().path, library_guide);
    // One library requested twice delivers its skill once.
    std::fs::remove_dir_all(dirs.global_dir().join("guide")).unwrap();
    assert_eq!(
        dirs.resolve(false, &["library".into(), "library/guide".into()])
            .unwrap()
            .files,
        all.files
    );
}

#[test]
fn project_skills_refuse_a_colliding_user_mount() {
    use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    let world = World::new("engine::project::skills::project_skills_refuse_a_colliding_user_mount");
    let project = world.create("Shop", SetupSource::PrimaryRepo);
    // The selected setup folder, so the skills carrier claims its mount.
    std::fs::create_dir_all(world.api.join(".agents/skills/guide")).unwrap();
    std::fs::write(world.api.join(".agents/skills/guide/SKILL.md"), "guide").unwrap();
    let mut session = world.tab(project.metadata.id, None, None);
    let (git, store) = (world.git(), world.store());
    ProjectSessionBinder::new(&store, &git)
        .with_env(&world.env)
        .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
        .unwrap();
    let agent = AgentName::new("codex").unwrap();
    let def = AgentRegistry::resolve_for_session(&session, &agent).unwrap();
    let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(world.s.home()))
        .with_env(world.env.clone());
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
    assert_eq!(engine.pending_skill_carriers(), 0);
    assert_eq!(
        std::fs::read_dir(world.s.tmp())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("awman-agent-settings-")
            })
            .count(),
        0,
        "refused overlay build retained its settings staging directory"
    );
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
    let selected = if setup_source == SetupSource::PrimaryRepo {
        world.api.join(".agents/skills/guide")
    } else {
        project.dir.join(".awman/skills/guide")
    };
    std::fs::create_dir_all(&selected).unwrap();
    std::fs::write(selected.join("SKILL.md"), "guide").unwrap();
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
        .set_len(129 * 1024 * 1024)
        .unwrap();
    let error = engine
        .build_scoped_profile_overlays(&session, &request, None, &[], None)
        .unwrap_err();
    assert_eq!(error.code(), "host_settings_budget_exceeded");
    let awman::engine::error::EngineError::HostSettingsBudget(report) = error else {
        panic!("typed budget report required");
    };
    assert_eq!(report.agent, "codex");
    assert_eq!(report.root, ".codex");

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

/// An empty selected setup folder stages no carrier. Native skill isolation
/// is handled by the settings selection before traversal.
#[test]
fn empty_selected_setup_still_replaces_host_native_skills() {
    let s = crate::support::sandbox(
        "engine::project::skills::empty_selected_setup_still_replaces_host_native_skills",
    );
    let env = crate::support::env_snapshot(&s);
    let repo = RepoBuilder::new(&s, "app").file("README", "fixture").init();
    std::fs::create_dir_all(repo.path().join(".agents/skills")).unwrap();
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
    assert!(mounts.warnings.is_empty(), "{:#?}", mounts.warnings);
    assert!(mounts.overlays.is_empty());
    assert_eq!(engine.pending_skill_carriers(), 0);
}

#[cfg(unix)]
#[test]
fn overlapping_pi_destinations_keep_settings_until_there_are_skills_to_deliver() {
    use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    use awman::engine::{agent::definition::SettingsMount, error::EngineError};
    let world = World::new(
        "engine::project::skills::overlapping_pi_destinations_keep_settings_until_there_are_skills_to_deliver",
    );
    let source = world.s.home().join(".pi/agent");
    std::fs::create_dir_all(source.join("skills/native")).unwrap();
    std::fs::write(source.join("settings.json"), "SEEDED-SETTINGS").unwrap();
    std::fs::write(source.join("skills/native/SKILL.md"), "host native").unwrap();
    std::fs::create_dir_all(world.api.join(".agents/skills")).unwrap();
    let agent = AgentName::new("pi").unwrap();
    for setup in [SetupSource::PrimaryRepo, SetupSource::Project] {
        let project = world.create(
            if setup == SetupSource::Project {
                "Owned"
            } else {
                "Primary"
            },
            setup,
        );
        let selected = if setup == SetupSource::Project {
            project.dir.join(".awman/skills")
        } else {
            world.api.join(".agents/skills")
        };
        std::fs::create_dir_all(&selected).unwrap();
        let mut session = world.tab(project.metadata.id, None, None);
        ProjectSessionBinder::new(&world.store(), &world.git())
            .with_env(&world.env)
            .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
            .unwrap();
        let engine = OverlayEngine::new(&session).unwrap();
        let mut def = awman::engine::agent::first_party::first_party("codex").unwrap();
        def.settings_mount = SettingsMount::Direct(".pi/agent".into());
        def.host_settings = None;
        for destination in [".pi/agent", ".pi", ".pi/agent/skills"] {
            def.skills_mount = Some(destination.into());
            let request = OverlayRequest {
                agent: Some(agent.clone()),
                definition: Some(std::sync::Arc::new(def.clone())),
                container_home: Some("/home/agent".into()),
                ..Default::default()
            };
            let mounts = engine
                .build_scoped_profile_overlays(&session, &request, None, &[], None)
                .unwrap();
            assert_eq!(mounts.overlays.len(), 1);
            let settings = &mounts.overlays[0];
            assert_eq!(settings.permission, OverlayPermission::ReadWrite);
            assert_eq!(
                std::fs::read_to_string(settings.host_path.join("settings.json")).unwrap(),
                "SEEDED-SETTINGS"
            );
            assert_eq!(
                settings.host_path.join("skills/native/SKILL.md").exists(),
                destination != ".pi/agent/skills"
            );
            assert_eq!(engine.pending_skill_carriers(), 0);
            drop(mounts);
        }
        std::fs::create_dir_all(selected.join("guide")).unwrap();
        std::fs::write(selected.join("guide/SKILL.md"), "guide").unwrap();
        for destination in [".pi/agent", ".pi"] {
            def.skills_mount = Some(destination.into());
            assert!(matches!(
                awman::command::project::skills::preflight_delivery(
                    &session,
                    &agent,
                    &def,
                    false,
                    &[]
                ),
                Err(awman::command::error::CommandError::Engine(
                    EngineError::SkillDestinationConflict { .. }
                ))
            ));
            let request = OverlayRequest {
                agent: Some(agent.clone()),
                definition: Some(std::sync::Arc::new(def.clone())),
                ..Default::default()
            };
            assert!(matches!(
                engine.build_scoped_profile_overlays(&session, &request, None, &[], None),
                Err(EngineError::SkillDestinationConflict { .. })
            ));
            assert_eq!(engine.pending_skill_carriers(), 0);
        }
        def.skills_mount = Some(".pi/agent/skills".into());
        let request = OverlayRequest {
            agent: Some(agent.clone()),
            definition: Some(std::sync::Arc::new(def.clone())),
            container_home: Some("/home/agent".into()),
            ..Default::default()
        };
        let mounts = engine
            .build_scoped_profile_overlays(&session, &request, None, &[], None)
            .unwrap();
        let settings = mounts
            .overlays
            .iter()
            .find(|mount| mount.container_path == Path::new("/home/agent/.pi/agent"))
            .unwrap();
        let skills = mounts
            .overlays
            .iter()
            .find(|mount| mount.container_path == Path::new("/home/agent/.pi/agent/skills"))
            .unwrap();
        assert_eq!(settings.permission, OverlayPermission::ReadWrite);
        assert_eq!(skills.permission, OverlayPermission::ReadOnly);
        assert_eq!(mounts.settings_skills.len(), 1);
        assert_eq!(
            std::fs::read_to_string(skills.host_path.join("guide/SKILL.md")).unwrap(),
            "guide"
        );
        assert!(!settings.host_path.join("skills/native").exists());
        std::fs::write(settings.host_path.join("replacement"), "GUEST-EDIT").unwrap();
        std::fs::rename(
            settings.host_path.join("replacement"),
            settings.host_path.join("settings.json"),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(source.join("settings.json")).unwrap(),
            "SEEDED-SETTINGS"
        );
        let (settings_root, skills_root) = (settings.host_path.clone(), skills.host_path.clone());
        drop(mounts);
        drop(engine);
        assert!(!settings_root.exists());
        assert!(!skills_root.exists());
        std::fs::remove_dir_all(selected.join("guide")).unwrap();
    }
}

/// Default session: an explicit `skill(guide)` replaces the same-named
/// skill in the agent's configured home skills directory, and a warning
/// names both paths, the winner and the overlay to change.
#[cfg(unix)] // secure session config copying (host settings) is Unix-only
#[test]
fn an_explicit_skill_replaces_the_agents_home_skill_in_a_default_session_and_warns() {
    let s = crate::support::sandbox(
        "engine::project::skills::an_explicit_skill_replaces_the_agents_home_skill_in_a_default_session_and_warns",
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
    std::fs::create_dir_all(dirs.global_dir().join("guide")).unwrap();
    std::fs::write(dirs.global_dir().join("guide/SKILL.md"), "chosen").unwrap();
    let home_skill = s.home().join(".codex/skills/guide");
    std::fs::create_dir_all(&home_skill).unwrap();
    std::fs::write(home_skill.join("SKILL.md"), "SENTINEL-BODY-0160").unwrap();
    std::fs::write(
        s.home().join(".codex/config.toml"),
        "approval_policy = 'on-request'\n",
    )
    .unwrap();
    let agent = AgentName::new("codex").unwrap();
    let def = AgentRegistry::resolve_for_session(&session, &agent).unwrap();
    let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home()));
    let resolved = engine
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
    let guide = resolved
        .overlays
        .iter()
        .find(|m| m.container_path == Path::new("/home/agent/.codex/skills/guide"))
        .unwrap();
    assert_eq!(
        guide.host_path,
        dirs.global_dir().join("guide").canonicalize().unwrap()
    );
    // The explicit skill is mounted beneath the private settings copy, after
    // it, so the agent sees the chosen skill in place of the host one.
    let guide_at = resolved
        .overlays
        .iter()
        .position(|m| m.container_path == Path::new("/home/agent/.codex/skills/guide"))
        .unwrap();
    let settings_at = resolved
        .overlays
        .iter()
        .position(|m| m.container_path == Path::new("/home/agent/.codex"))
        .expect("fixture's native settings must be copied");
    assert!(settings_at < guide_at, "{:?}", resolved.overlays);
    assert_ne!(
        resolved.overlays[settings_at].host_path,
        s.home().join(".codex")
    );
    assert_eq!(
        guide.permission,
        awman::data::config::overlays::OverlayPermission::ReadOnly
    );
    assert_eq!(
        std::fs::read_to_string(guide.host_path.join("SKILL.md")).unwrap(),
        "chosen"
    );
    assert_eq!(
        std::fs::read_to_string(home_skill.join("SKILL.md")).unwrap(),
        "SENTINEL-BODY-0160"
    );
    let warnings: Vec<_> = resolved
        .skill_warnings
        .iter()
        .filter(|w| w.kind == SkillWarningKind::AgentSettingsReplaced)
        .collect();
    assert_eq!(warnings.len(), 1, "{:#?}", resolved.skill_warnings);
    let warning = warnings[0];
    assert_eq!(
        warning.subject.source,
        SkillSourceKind::Overlay {
            reference: "guide".into()
        }
    );
    let other = warning.other.as_ref().unwrap();
    assert_eq!(other.path, home_skill);
    assert_eq!(
        other.source,
        SkillSourceKind::AgentSettings {
            agent: "codex".into()
        }
    );
    assert_eq!(warning.outcome, SkillOutcome::SubjectWins);
    assert_eq!(
        warning.resolution,
        SkillResolution::ChangeSkillOverlay {
            reference: "guide".into()
        }
    );
    let text = warning.text();
    for fragment in [
        "skill collision:",
        "overlay skill(guide)",
        "agent settings for codex",
        "the overlay skill(guide) wins for this session",
        "change the skill(guide) overlay",
    ] {
        assert!(text.contains(fragment), "{fragment}: {text}");
    }
    assert!(text.contains(&home_skill.display().to_string()), "{text}");
    assert!(!text.contains("SENTINEL-BODY-0160"), "{text}");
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
