//! Durable profile mechanics through the production filesystem API.
use awman::data::{
    fs::{agent_profiles::*, private_files::*, DataPaths},
    ids::ExecutionId,
    session::AgentName,
    settings_profile::{ProfileState, SettingsProfileName},
};
use awman_test_support::TestSandbox;
use std::time::Duration;
fn fixture(s: &TestSandbox) -> (ProfileLayout, ProfileManifest) {
    let paths = DataPaths::from_env(&crate::support::env_snapshot(s)).unwrap();
    let repo = ProfileRepoBinding::new(&s.work()).unwrap();
    let agent = AgentName::new("claude").unwrap();
    let name = SettingsProfileName::parse("review").unwrap();
    (
        ProfileLayout::new(&paths, &repo, &agent, &name),
        ProfileManifest::new(&repo, &agent, &name),
    )
}
fn stage(lease: &ProfileLease, generation: u64) -> std::path::PathBuf {
    let p = lease.begin_staging().unwrap();
    write_private_json_atomic(
        &p.join("tree/settings.json"),
        &serde_json::json!({"generation":generation}),
        || Ok(()),
    )
    .unwrap();
    write_private_json_atomic(
        &p.join("snapshot.json"),
        &serde_json::json!({"generation":generation}),
        || Ok(()),
    )
    .unwrap();
    p
}
#[test]
#[cfg(unix)] // settings profiles are unix-only
fn layout_private_publication_and_retention() {
    let s = TestSandbox::new();
    let (layout, mut m) = fixture(&s);
    assert!(layout.root().starts_with(s.awman_home()));
    let lease = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    lease.write_manifest(&m).unwrap();
    for n in 1..=4 {
        let p = stage(&lease, n);
        m.current_generation = n;
        lease.publish(p, &m).unwrap();
        lease.prune_generations(&[n, n - 1]).unwrap();
    }
    assert!(lease.generation_tree(4).is_dir());
    assert!(lease.generation_tree(3).is_dir());
    assert!(!lease.generation_tree(2).exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(layout.root())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(layout.root().join("manifest.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let original = std::fs::metadata(s.awman_home()).unwrap().permissions();
        std::fs::set_permissions(s.awman_home(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(layout.try_lock(Duration::ZERO).is_err());
        std::fs::set_permissions(s.awman_home(), original).unwrap();
    }
    let id = ExecutionId::new();
    assert!(lease
        .create_run_dir(&id)
        .unwrap()
        .starts_with(layout.root().join("runs")));
    lease.remove_run_dir(&id).unwrap();
}
#[test]
fn lease_contention_and_reopen_preserves_durable_state() {
    let s = crate::support::sandbox(
        "data::agent_profiles::lease_contention_and_reopen_preserves_durable_state",
    );
    let (layout, m) = fixture(&s);
    let lease = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    lease.write_manifest(&m).unwrap();
    let other = layout.clone();
    let thread = std::thread::spawn(move || other.try_lock(Duration::ZERO).unwrap().is_none());
    assert!(thread.join().unwrap());
    drop(lease);
    let next = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    assert_eq!(
        next.read_manifest().unwrap().unwrap().state,
        ProfileState::Inactive
    );
}
#[test]
#[cfg(unix)] // settings profiles are unix-only
fn orphan_generation_never_becomes_current_and_next_publication_recovers() {
    let s = TestSandbox::new();
    let (layout, mut m) = fixture(&s);
    let lease = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    lease.write_manifest(&m).unwrap();
    let p = stage(&lease, 1);
    m.current_generation = 1;
    lease.publish(p, &m).unwrap();
    let p = stage(&lease, 2);
    std::fs::rename(&p, layout.root().join("generations/g-00000002")).unwrap();
    drop(lease);
    let lease = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    assert_eq!(
        lease.read_manifest().unwrap().unwrap().current_generation,
        1
    );
    let p = stage(&lease, 2);
    m.current_generation = 2;
    lease.publish(p, &m).unwrap();
    assert_eq!(
        lease.read_manifest().unwrap().unwrap().current_generation,
        2
    );
}
#[test]
fn identity_schema_links_and_portable_names_fail_closed() {
    let s = crate::support::sandbox(
        "data::agent_profiles::identity_schema_links_and_portable_names_fail_closed",
    );
    let (layout, mut m) = fixture(&s);
    let lease = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    m.provider = "codex".into();
    assert!(lease.write_manifest(&m).is_err());
    m.provider = "claude".into();
    m.schema = 2;
    assert!(lease.write_manifest(&m).is_err());
    for name in ["nul", "con", "com1", "lpt9", "../review"] {
        assert!(SettingsProfileName::parse(name).is_err());
    }
    #[cfg(unix)]
    {
        let manifest = layout.root().join("manifest.json");
        std::os::unix::fs::symlink(s.work().join("elsewhere"), manifest).unwrap();
        assert!(lease.read_manifest().is_err());
    }
}
#[test]
#[cfg(unix)] // settings profiles are unix-only
fn inactive_deletion_and_delete_launch_race_use_one_namespace() {
    let s = TestSandbox::new();
    let (layout, m) = fixture(&s);
    let lease = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    lease.write_manifest(&m).unwrap();
    let other = layout.clone();
    assert!(other.try_lock(Duration::ZERO).unwrap().is_none());
    let namespace = lock_private_timeout(
        &layout
            .root()
            .parent()
            .unwrap()
            .join(".review.namespace.lock"),
        LockMode::Exclusive,
        Duration::ZERO,
        || Ok(()),
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        lease.remove_profile(),
        Err(awman::data::error::DataError::ProfileLockBusy)
    ));
    assert!(layout.root().join("manifest.json").exists());
    drop(namespace);
    let lease = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    lease.remove_profile().unwrap();
    assert!(!layout.root().exists());
    let next = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    assert!(next.read_manifest().unwrap().is_none());
}

#[test]
fn xdg_and_default_home_layout_have_one_datapaths_source() {
    use awman::data::config::env::EnvSnapshot;
    let s = TestSandbox::new();
    let home = s.home().to_string_lossy().into_owned();
    let xdg = s.tmp().join("xdg").to_string_lossy().into_owned();
    let custom = s.tmp().join("custom").to_string_lossy().into_owned();
    for (env, base) in [
        (
            EnvSnapshot::with_overrides([
                ("HOME", home.as_str()),
                ("XDG_DATA_HOME", xdg.as_str()),
                ("AWMAN_HOME", custom.as_str()),
            ]),
            std::path::PathBuf::from(&custom),
        ),
        (
            EnvSnapshot::with_overrides([("HOME", home.as_str()), ("XDG_DATA_HOME", xdg.as_str())]),
            std::path::PathBuf::from(&xdg).join("awman"),
        ),
        (
            EnvSnapshot::with_overrides([("HOME", home.as_str())]),
            std::path::PathBuf::from(&home).join(".awman"),
        ),
    ] {
        let paths = DataPaths::from_env(&env).unwrap();
        assert!(paths
            .agent_profiles_dir(&s.work())
            .starts_with(base.join("data/repos")));
    }
}

#[cfg(unix)]
#[test]
fn symlinked_home_ancestor_is_allowed_above_the_private_store_boundary() {
    use awman::data::config::env::EnvSnapshot;
    let s = TestSandbox::new();
    let alias = s.tmp().join("home-alias");
    std::os::unix::fs::symlink(s.home(), &alias).unwrap();
    let home = alias.to_string_lossy().into_owned();
    let env = EnvSnapshot::with_overrides([("HOME", home.as_str())]);
    let paths = DataPaths::from_env(&env).unwrap();
    let repo = ProfileRepoBinding::new(&s.work()).unwrap();
    let layout = ProfileLayout::new(
        &paths,
        &repo,
        &AgentName::new("claude").unwrap(),
        &SettingsProfileName::parse("review").unwrap(),
    );
    let lease = layout.try_lock(Duration::ZERO).unwrap().unwrap();
    lease
        .write_manifest(&ProfileManifest::new(
            &repo,
            &AgentName::new("claude").unwrap(),
            &SettingsProfileName::parse("review").unwrap(),
        ))
        .unwrap();
    let run = lease.create_run_dir(&ExecutionId::new()).unwrap();
    assert_eq!(run, std::fs::canonicalize(&run).unwrap());
    let spec = awman::engine::agent::first_party::first_party("claude")
        .unwrap()
        .profile_state
        .unwrap();
    spec.ensure_roots(&run).unwrap();
    let config = run.join(".claude/.claude.json");
    awman::data::fs::config_file::write_config_file_within(&run, &config, "{}").unwrap();
    let staging = lease.begin_staging().unwrap();
    spec.export(&run, &staging).unwrap();
    assert!(staging.join("tree/.claude.json").is_file());
    std::fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink(s.home().join("outside.json"), &config).unwrap();
    assert!(awman::data::fs::config_file::write_config_file_within(&run, &config, "{}").is_err());
    assert!(!s.home().join("outside.json").exists());
}

#[cfg(unix)]
#[test]
fn aw_profile_metadata_is_bounded_and_never_confers_approval() {
    use awman::{
        data::settings_profile::NativeSessionId,
        engine::agent::{first_party::first_party, profile_state::resume_manifest},
    };
    use std::fs;
    use std::os::unix::fs::symlink;
    let s = TestSandbox::new();
    let root = s.tmp().join("aw-records");
    let spec = first_party("aw").unwrap().profile_state.unwrap();
    let cases = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/aw/sessions/malformed");
    let mut checked = 0;
    for entry in fs::read_dir(cases).unwrap() {
        let case = entry.unwrap().path();
        if !case.is_dir() {
            continue;
        }
        let tree = root.join(case.file_name().unwrap());
        let sessions = tree.join(".local/state/aw/sessions");
        create_private_dir(&sessions).unwrap();
        let source = fs::read_dir(case.join("sessions"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let dir = sessions.join(source.file_name().unwrap());
        create_private_dir(&dir).unwrap();
        if source.join("session.json").exists() {
            fs::copy(source.join("session.json"), dir.join("session.json")).unwrap();
        }
        let ids = spec.list_sessions(&tree).unwrap();
        if case.ends_with("chosen-forged") {
            assert_eq!(ids.len(), 1);
            let id = &ids[0];
            let path = dir.join("session.json");
            // The record is still guest input. A trusted imported generation
            // is only readable from an owner-private regular file.
            fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
                .unwrap();
            let stage = root.join("stage");
            create_private_dir(&stage.join("tree")).unwrap();
            let snapshot = spec.export(&tree, &stage).unwrap();
            assert_eq!(snapshot.sessions, ids);
            let clean = stage.join("tree").join(path.strip_prefix(&tree).unwrap());
            let data: serde_json::Value =
                serde_json::from_slice(&fs::read(&clean).unwrap()).unwrap();
            assert_eq!(data["manifest"]["chosen"], false);
            assert!(resume_manifest(&stage.join("tree"), id).is_ok());
            let original = fs::read(&clean).unwrap();
            let mut padded = original.clone();
            padded.resize(16 * 1024 + 1, b' ');
            fs::write(&clean, &padded).unwrap();
            assert!(resume_manifest(&stage.join("tree"), id).is_err());
            fs::write(&clean, original).unwrap();
            fs::hard_link(&clean, root.join("second-link")).unwrap();
            assert!(resume_manifest(&stage.join("tree"), id).is_err());
            fs::remove_file(&clean).unwrap();
            symlink(&path, &clean).unwrap();
            assert!(resume_manifest(&stage.join("tree"), id).is_err());
        } else if case.ends_with("host-path-manifest") {
            // Well formed. Admission refuses it: no launch mounts that path.
            assert!(resume_manifest(&tree, &ids[0]).is_ok());
        } else {
            for id in ids {
                assert!(resume_manifest(&tree, &id).is_err(), "{case:?}");
            }
        }
        checked += 1;
    }
    assert!(checked > 0);
    assert!(resume_manifest(&root, &NativeSessionId::parse("last").unwrap()).is_err());
}
