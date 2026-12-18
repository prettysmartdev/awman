//! The protected Git view in the final mount union: exact plan mounts, the
//! alias rule, guest shadowing and the per-backend capability refusal.
use super::*;
use crate::data::config::overlays::OverlayPermission;
use crate::data::git_layout::tests::fixture;
use crate::data::git_layout::{GitMountRole, PresentOptionalPaths, ProtectedGitLayout};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::container::options::{ContainerOption, ResolvedContainerOptions};

fn workspace(host: &Path, access: WorkspaceAccess) -> OverlaySpec {
    OverlaySpec {
        host_path: host.to_path_buf(),
        container_path: "/workspace".into(),
        permission: if access.is_read_only() {
            OverlayPermission::ReadOnly
        } else {
            OverlayPermission::ReadWrite
        },
    }
}

fn plan_for(checkout: &Path, common: &[PathBuf], access: WorkspaceAccess) -> ProtectedGitMounts {
    let layout = ProtectedGitLayout::inspect(checkout, common)
        .unwrap()
        .unwrap();
    layout
        .plan(
            Path::new("/workspace"),
            access,
            &PresentOptionalPaths::observe(&layout),
        )
        .unwrap()
}

fn resolve(
    plan: ProtectedGitMounts,
    extra: Vec<OverlaySpec>,
) -> Result<ResolvedContainerOptions, EngineError> {
    let access = plan.access();
    let checkout = plan.layout().checkout_root().to_path_buf();
    let mut options = vec![
        ContainerOption::Overlay(workspace(&checkout, access)),
        ContainerOption::ProtectedGit(plan),
    ];
    options.extend(extra.into_iter().map(ContainerOption::Overlay));
    if access.is_read_only() {
        options.push(ContainerOption::ReadOnlyWorkspace(true));
        options.push(ContainerOption::Tmpfs("/tmp".into()));
    }
    let resolved = ResolvedContainerOptions::resolve(options).map_err(EngineError::from)?;
    resolved.validate_protected_git()?;
    Ok(resolved)
}

fn refused_with(result: Result<ResolvedContainerOptions, EngineError>, needle: &str) {
    let error = result.expect_err("must be refused").to_string();
    assert!(error.contains(needle), "{error}");
}

#[test]
fn linked_plan_passes_and_labels_the_container() {
    let f = fixture();
    let plan = plan_for(
        &f.sel,
        std::slice::from_ref(&f.common),
        WorkspaceAccess::ReadWrite,
    );
    let identity = plan.identity();
    let resolved = resolve(plan, Vec::new()).unwrap();
    assert!(resolved.labels.contains(&(
        crate::data::git_layout::GIT_PROTECTION_LABEL.to_string(),
        identity
    )));
    // No overlay mounts the common directory read-write as a whole.
    assert!(!resolved
        .overlays
        .iter()
        .any(|o| o.host_path == f.common && o.permission == OverlayPermission::ReadWrite));
}

#[test]
fn main_plan_passes() {
    let f = fixture();
    resolve(
        plan_for(&f.main, &[], WorkspaceAccess::ReadWrite),
        Vec::new(),
    )
    .unwrap();
    resolve(
        plan_for(&f.main, &[], WorkspaceAccess::ReadOnly),
        Vec::new(),
    )
    .unwrap();
}

#[test]
fn no_git_view_is_labelled() {
    let resolved = ResolvedContainerOptions::resolve([ContainerOption::NoGitView]).unwrap();
    assert!(resolved.labels.contains(&(
        crate::data::git_layout::GIT_PROTECTION_LABEL.to_string(),
        "2:none".to_string()
    )));
}

#[test]
fn overlays_aliasing_protected_metadata_are_refused() {
    let f = fixture();
    let common = std::slice::from_ref(&f.common);
    let rw = |host: &Path, guest: &str| OverlaySpec {
        host_path: host.to_path_buf(),
        container_path: guest.into(),
        permission: OverlayPermission::ReadWrite,
    };
    let ro = |host: &Path, guest: &str| OverlaySpec {
        permission: OverlayPermission::ReadOnly,
        ..rw(host, guest)
    };
    for extra in [
        // The old unrestricted mount, under its own or another name.
        rw(&f.common, "/elsewhere"),
        // The registry, a sibling's admin dir, the own admin dir.
        rw(&f.common.join("worktrees"), "/x"),
        ro(&f.common.join("worktrees/sib"), "/x"),
        rw(&f.common.join("worktrees/sel"), "/x"),
        // A parent of the common directory.
        rw(f.main.as_path(), "/x"),
        rw(f.main.parent().unwrap(), "/x"),
        // The checkout's own pointer.
        rw(&f.sel.join(".git"), "/x"),
    ] {
        refused_with(
            resolve(
                plan_for(&f.sel, common, WorkspaceAccess::ReadWrite),
                vec![extra],
            ),
            "exposes protected Git metadata",
        );
    }
    // A main session: a second mount of the checkout or its `.git`.
    for extra in [rw(&f.main, "/second"), ro(&f.common, "/x")] {
        refused_with(
            resolve(
                plan_for(&f.main, &[], WorkspaceAccess::ReadWrite),
                vec![extra],
            ),
            "exposes protected Git metadata",
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_alias_of_the_common_directory_is_refused() {
    let f = fixture();
    let link = f.main.parent().unwrap().join("link-to-git");
    std::os::unix::fs::symlink(&f.common, &link).unwrap();
    let extra = OverlaySpec {
        host_path: link,
        container_path: "/x".into(),
        permission: OverlayPermission::ReadWrite,
    };
    refused_with(
        resolve(
            plan_for(
                &f.sel,
                std::slice::from_ref(&f.common),
                WorkspaceAccess::ReadWrite,
            ),
            vec![extra],
        ),
        "exposes protected Git metadata",
    );
}

#[test]
fn mounts_shadowing_plan_destinations_are_refused() {
    let f = fixture();
    let scratch = f.main.parent().unwrap().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let at = |guest: &str| OverlaySpec {
        host_path: scratch.clone(),
        container_path: guest.into(),
        permission: OverlayPermission::ReadWrite,
    };
    // Main: over the registry mount and inside it.
    for guest in [
        "/workspace/.git/worktrees",
        "/workspace/.git/worktrees/new",
        "/workspace/.git",
    ] {
        assert!(
            resolve(
                plan_for(&f.main, &[], WorkspaceAccess::ReadWrite),
                vec![at(guest)]
            )
            .is_err(),
            "{guest}"
        );
    }
    // Linked: an overlay whose guest path contains the common view.
    let parent = f.main.display().to_string();
    assert!(resolve(
        plan_for(
            &f.sel,
            std::slice::from_ref(&f.common),
            WorkspaceAccess::ReadWrite
        ),
        vec![at(&parent)]
    )
    .is_err());
    // A tmpfs over the registry.
    let plan = plan_for(&f.main, &[], WorkspaceAccess::ReadWrite);
    let resolved = ResolvedContainerOptions::resolve([
        ContainerOption::Overlay(workspace(&f.main, WorkspaceAccess::ReadWrite)),
        ContainerOption::ProtectedGit(plan),
        ContainerOption::Tmpfs("/workspace/.git/worktrees".into()),
    ])
    .unwrap();
    assert!(resolved.validate_protected_git().is_err());
}

#[test]
fn plan_mounts_must_be_exact() {
    let f = fixture();
    let plan = plan_for(
        &f.sel,
        std::slice::from_ref(&f.common),
        WorkspaceAccess::ReadWrite,
    );
    // A writable duplicate at the registry-carrying common view.
    let view = plan
        .mounts()
        .iter()
        .find(|m| m.role() == GitMountRole::CommonView)
        .unwrap();
    let dup = OverlaySpec {
        host_path: view.host().to_path_buf(),
        container_path: view.guest().to_path_buf(),
        permission: OverlayPermission::ReadWrite,
    };
    assert!(resolve(plan.clone(), vec![dup]).is_err());
    // Missing workspace mount / wrong workspace access.
    let resolved =
        ResolvedContainerOptions::resolve([ContainerOption::ProtectedGit(plan.clone())]).unwrap();
    assert!(resolved.validate_protected_git().is_err());
    let resolved = ResolvedContainerOptions::resolve([
        ContainerOption::Overlay(workspace(&f.sel, WorkspaceAccess::ReadOnly)),
        ContainerOption::ProtectedGit(plan.clone()),
    ])
    .unwrap();
    assert!(resolved.validate_protected_git().is_err());
    // Another checkout at /workspace.
    let resolved = ResolvedContainerOptions::resolve([
        ContainerOption::Overlay(workspace(&f.sib, WorkspaceAccess::ReadWrite)),
        ContainerOption::ProtectedGit(plan),
    ])
    .unwrap();
    assert!(resolved.validate_protected_git().is_err());
}

#[test]
fn source_replaced_by_a_symlink_before_create_is_refused() {
    let f = fixture();
    let plan = plan_for(
        &f.sel,
        std::slice::from_ref(&f.common),
        WorkspaceAccess::ReadWrite,
    );
    let gitdir = f.common.join("worktrees/sel/gitdir");
    std::fs::remove_file(&gitdir).unwrap();
    std::fs::create_dir(&gitdir).unwrap();
    refused_with(resolve(plan, Vec::new()), "unsupported Git layout");
}

#[test]
fn unsupported_runtimes_refuse_writable_plans_only() {
    let f = fixture();
    let common = std::slice::from_ref(&f.common);
    let writable = resolve(
        plan_for(&f.sel, common, WorkspaceAccess::ReadWrite),
        Vec::new(),
    )
    .unwrap();
    let error = writable
        .require_protected_git_view(false, "builtin")
        .unwrap_err();
    assert!(matches!(
        error,
        EngineError::ProtectedGitViewUnsupported { .. }
    ));
    assert!(error
        .to_string()
        .contains("cannot protect Git worktree metadata"));
    writable.require_protected_git_view(true, "docker").unwrap();
    let read_only = resolve(
        plan_for(&f.sel, common, WorkspaceAccess::ReadOnly),
        Vec::new(),
    )
    .unwrap();
    read_only
        .require_protected_git_view(false, "builtin")
        .unwrap();
    let main_ro = resolve(
        plan_for(&f.main, &[], WorkspaceAccess::ReadOnly),
        Vec::new(),
    )
    .unwrap();
    main_ro
        .require_protected_git_view(false, "apple-containers")
        .unwrap();
}

#[test]
fn a_launch_cannot_both_mount_and_omit_its_git_view() {
    let f = fixture();
    let plan = plan_for(&f.main, &[], WorkspaceAccess::ReadWrite);
    assert!(ResolvedContainerOptions::resolve([
        ContainerOption::ProtectedGit(plan),
        ContainerOption::NoGitView
    ])
    .is_err());
}

#[test]
fn writable_git_sources_require_a_plan_at_custom_guest_paths() {
    let f = fixture();
    for source in [&f.main, &f.common, &f.common.join("worktrees/sib")] {
        let resolved = ResolvedContainerOptions::resolve([ContainerOption::Overlay(OverlaySpec {
            host_path: source.clone(),
            container_path: "/checkout".into(),
            permission: OverlayPermission::ReadWrite,
        })])
        .unwrap();
        assert!(resolved.validate_protected_git().is_err());
    }
}

#[cfg(unix)]
#[test]
fn read_only_git_view_refuses_a_writable_side_mount_with_a_shared_inode() {
    let f = fixture();
    let side = f.main.parent().unwrap().join("output");
    std::fs::create_dir(&side).unwrap();
    let link = side.join("record");
    std::fs::hard_link(f.common.join("worktrees/sib/HEAD"), &link).unwrap();
    for source in [side, link] {
        let resolved = resolve(
            plan_for(&f.main, &[], WorkspaceAccess::ReadOnly),
            vec![OverlaySpec {
                host_path: source,
                container_path: "/output".into(),
                permission: OverlayPermission::ReadWrite,
            }],
        )
        .unwrap();
        let error = resolved.validate_read_only_workspace().unwrap_err();
        assert!(error.to_string().contains("single name"), "{error}");
    }
}

#[test]
fn docker_and_apple_build_main_and_linked_writable_views() {
    use crate::engine::container::ContainerRuntime;
    let f = fixture();
    for plan in [
        plan_for(&f.main, &[], WorkspaceAccess::ReadWrite),
        plan_for(
            &f.sel,
            std::slice::from_ref(&f.common),
            WorkspaceAccess::ReadWrite,
        ),
    ] {
        let mut opts = resolve(plan, Vec::new()).unwrap();
        opts.image = Some(crate::engine::container::options::ImageRef::new("fixture"));
        for runtime in [ContainerRuntime::docker(), ContainerRuntime::apple()] {
            runtime.build(opts.clone()).unwrap();
        }
    }
}

#[test]
fn writable_launch_refuses_generic_bind_of_configured_daemon_directory() {
    let root = tempfile::tempdir().unwrap();
    let env = crate::data::config::env::EnvSnapshot::from_full_env(
        [(
            "DOCKER_HOST".to_string(),
            format!("unix://{}/daemon.sock", root.path().display()),
        )]
        .into_iter()
        .collect(),
    );
    let opts = ResolvedContainerOptions::resolve_in(
        [ContainerOption::Overlay(OverlaySpec {
            host_path: root.path().into(),
            container_path: "/aux".into(),
            permission: OverlayPermission::ReadOnly,
        })],
        &env,
    )
    .unwrap();
    let error = opts.validate_read_only_workspace().unwrap_err();
    assert!(error.to_string().contains("control socket"), "{error}");
}
