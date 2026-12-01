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
            &s.work(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("skill_delivery_unsupported"));
}

#[test]
fn global_library_all_and_named_delivery_share_one_namespace_without_git_metadata() {
    use awman::data::fs::skill_library::{write_library_meta, SkillLibraryMeta};
    let s = crate::support::sandbox("engine::project::skills::global_library_all_and_named_delivery_share_one_namespace_without_git_metadata");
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
    assert_eq!(all.names(), ["library/guide"]);
    assert_eq!(dirs.resolve(false, &["library/guide".into()]).unwrap(), all);
    assert_eq!(dirs.resolve(false, &["library".into()]).unwrap(), all);
    assert!(!all
        .files
        .keys()
        .any(|p| p.starts_with(".library") || p.starts_with(".git")));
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
        .build_overlays(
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
        )
        .unwrap_err();
    assert!(err.to_string().contains("collid"), "{err}");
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
            .build_overlays(
                &session,
                &OverlayRequest {
                    include_all_skills: include_all,
                    named_skills: names.iter().map(|n| n.to_string()).collect(),
                    agent: Some(agent.clone()),
                    definition: Some(def.definition()),
                    container_home: Some("/home/agent".into()),
                    ..Default::default()
                },
            )
            .map(|mounts| {
                mounts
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
    assert_eq!(
        skills(true, &[]).unwrap(),
        [(
            dirs.global_dir(),
            Path::new("/home/agent/.codex/skills").to_path_buf(),
            OverlayPermission::ReadOnly
        )]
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
            repo.path(),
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
        .build_overlays(
            &session,
            &OverlayRequest {
                named_skills: vec!["guide".into()],
                agent: Some(agent.clone()),
                definition: Some(def.definition()),
                container_home: Some("/home/agent".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let guide = mounts
        .iter()
        .find(|m| m.container_path == Path::new("/home/agent/.codex/skills/guide"))
        .unwrap();
    assert_eq!(guide.host_path, real.canonicalize().unwrap());
}
