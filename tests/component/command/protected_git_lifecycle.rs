//! WI 0148 lifecycle through production command admission: the `docker()`
//! warning reaches every granted step execution, and a launch performs no
//! host Git writes beyond creating the empty registry mount point (no
//! metadata-health probe, repair, prune or rewrite).
use super::*;
use std::collections::BTreeMap;
use std::path::Path;

const TWO_STEPS: &str = "title = 'two'\n\n[[step]]\nname = 'build'\nprompt = 'build'\n\n[[step]]\nname = 'check'\nprompt = 'check'\ndepends_on = ['build']\n";

/// File bytes and directory entries below `root`.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            out.insert(path.clone(), None);
            for entry in std::fs::read_dir(&path).unwrap() {
                stack.push(entry.unwrap().path());
            }
        } else {
            out.insert(path.clone(), Some(std::fs::read(&path).unwrap()));
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn docker_grant_warns_for_every_granted_execution() {
    let s = support::sandbox("command::read_only_workspace::protected_git_lifecycle::docker_grant_warns_for_every_granted_execution");
    let mut f = fixture(&s, "docker-steps", TWO_STEPS, true);
    f.engines.agent_engine = Arc::new(AgentEngine::new(
        f.engines.overlay_engine.clone(),
        f.runtime.clone(),
    ));
    const WARNING: &str = "Worktree mount protection does not cover this access";
    // The capturing runtime ends each execution after its build, so every
    // launch below is a separate effective execution of the grant.
    let (_, events) = run_workflow(&f, WorkspaceAccess::ReadWrite, true, false).await;
    assert_eq!(f.builds(), 1, "{events}");
    assert_eq!(events.matches(WARNING).count(), 1, "{events}");
    assert!(
        events.contains("workflow step 'build': docker() gives the agent access"),
        "the step warning names its step:\n{events}"
    );
    for n in 2..=3 {
        let (_, events) = run_prompt(&f, WorkspaceAccess::ReadWrite, true, None).await;
        assert_eq!(f.builds(), n, "{events}");
        assert_eq!(events.matches(WARNING).count(), 1, "{events}");
    }
    let launches = f.launches();
    assert_eq!(launches.len(), 3);
    assert!(launches.iter().all(|launch| launch.allow_docker));
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn launches_write_no_host_git_metadata_beyond_the_registry_mount_point() {
    let s = support::sandbox("command::read_only_workspace::protected_git_lifecycle::launches_write_no_host_git_metadata_beyond_the_registry_mount_point");
    let mut f = fixture(&s, "no-repair", ONE_STEP, true);
    f.engines.agent_engine = Arc::new(AgentEngine::new(
        f.engines.overlay_engine.clone(),
        f.runtime.clone(),
    ));
    let git_dir = f.session.git_root().join(".git");
    let registry = git_dir.join("worktrees");
    assert!(!registry.exists(), "the fixture has no linked worktrees");
    let before = tree(&git_dir);

    // A refused launch (read-only with the Docker grant) writes nothing.
    let (refused, _) = run_prompt(&f, WorkspaceAccess::ReadOnly, true, None).await;
    assert!(refused.is_err());
    assert_eq!(f.builds(), 0);
    assert_eq!(
        tree(&git_dir),
        before,
        "a refused launch changed Git metadata"
    );

    // A read-only launch writes nothing, not even the registry.
    let (result, events) = run_prompt(&f, WorkspaceAccess::ReadOnly, false, None).await;
    assert_eq!(f.builds(), 1, "{result:?}\n{events}");
    assert_eq!(
        tree(&git_dir),
        before,
        "a read-only launch changed Git metadata"
    );

    // A writable launch creates only the empty registry directory (D2).
    let (result, events) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
    assert_eq!(f.builds(), 2, "{result:?}\n{events}");
    let mut expected = before.clone();
    expected.insert(registry.clone(), None);
    assert_eq!(
        tree(&git_dir),
        expected,
        "a writable launch wrote Git metadata other than the empty registry"
    );
    assert_eq!(std::fs::read_dir(&registry).unwrap().count(), 0);

    // Relaunching reuses the existing registry and changes nothing.
    let (result, events) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
    assert_eq!(f.builds(), 3, "{result:?}\n{events}");
    assert_eq!(tree(&git_dir), expected, "a relaunch changed Git metadata");
    assert_eq!(f.builds(), 3);
    s.finish();
}
