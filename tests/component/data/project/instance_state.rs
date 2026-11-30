use crate::support;
use awman::data::{
    config::EnvSnapshot,
    fs::DataPaths,
    project::*,
    session::{Session, SessionId, SessionOpenOptions},
};
#[test]
fn old_session_rows_and_sessions_retain_default_membership() {
    let s = support::sandbox(
        "data::project::instance_state::old_session_rows_and_sessions_retain_default_membership",
    );
    let env =
        EnvSnapshot::with_overrides([("AWMAN_HOME", s.awman_home().to_string_lossy().to_string())]);
    let session = Session::open_at_directory_root(
        s.work().to_path_buf(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(session.project_key(), ProjectKey::Default);
    assert!(session.project().is_none());
    let paths = DataPaths::from_env(&env).unwrap();
    paths.ensure_root().unwrap();
    let store = InstanceProjectStateStore::new(&paths);
    let owner = InstanceOwnerKey::new();
    let mut state = store.load(&owner).unwrap();
    let id = SessionId::new();
    assert_eq!(state.project_key(id), ProjectKey::Default);
    let p = ProjectId::new();
    state.reconcile(&[id], &[p]);
    state.selected = Some(p);
    state.last_tab.insert("default".into(), id);
    store.save(&owner, &state).unwrap();
    assert_eq!(store.load(&owner).unwrap(), state);
    // SQLite getter is exercised by the existing persistence journey; this test pins absent membership semantics.
    s.finish();
}
