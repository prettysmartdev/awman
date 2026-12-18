//! Unit tests for the protected Git layout: inspection of hand-built
//! layouts (no Git), classification, plan shape and the nested exception.
use super::*;
use std::fs;

/// A main checkout `main` with linked checkouts `sel` and `sib`, built by
/// hand in the shape `git worktree add` leaves.
pub(crate) struct Fixture {
    _dir: tempfile::TempDir,
    pub main: PathBuf,
    pub common: PathBuf,
    pub sel: PathBuf,
    pub sib: PathBuf,
}

pub(crate) fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let main = base.join("main");
    let common = main.join(".git");
    for d in ["objects", "refs/heads", "logs/refs/heads", "worktrees"] {
        fs::create_dir_all(common.join(d)).unwrap();
    }
    fs::write(common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(common.join("config"), "[core]\n").unwrap();
    let mut out = Vec::new();
    for name in ["sel", "sib"] {
        let wt = base.join(name);
        fs::create_dir_all(&wt).unwrap();
        let admin = common.join("worktrees").join(name);
        fs::create_dir_all(&admin).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", wt.join(".git").display()),
        )
        .unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        fs::write(admin.join("HEAD"), "ref: refs/heads/x\n").unwrap();
        out.push(wt);
    }
    Fixture {
        sib: out.pop().unwrap(),
        sel: out.pop().unwrap(),
        main,
        common,
        _dir: dir,
    }
}

fn linked(f: &Fixture) -> ProtectedGitLayout {
    ProtectedGitLayout::inspect(&f.sel, std::slice::from_ref(&f.common))
        .unwrap()
        .unwrap()
}

fn main_layout(f: &Fixture) -> ProtectedGitLayout {
    ProtectedGitLayout::inspect(&f.main, &[]).unwrap().unwrap()
}

fn plan(layout: &ProtectedGitLayout, access: WorkspaceAccess) -> ProtectedGitMounts {
    layout
        .plan(
            Path::new("/workspace"),
            access,
            &PresentOptionalPaths::observe(layout),
        )
        .unwrap()
}

fn mref(m: &ProtectedGitMount) -> MountRef<'_> {
    MountRef {
        host: m.host(),
        guest: m.guest(),
        permission: m.permission(),
    }
}

#[test]
fn inspects_main_and_linked_layouts() {
    let f = fixture();
    let main = main_layout(&f);
    assert_eq!(main.kind(), CheckoutKind::Main);
    assert_eq!(main.common_dir(), f.common);
    assert_eq!(main.own_admin(), f.common);
    let l = linked(&f);
    assert_eq!(l.kind(), CheckoutKind::Linked);
    assert_eq!(l.common_dir(), f.common);
    assert_eq!(l.own_admin(), f.common.join("worktrees/sel"));
    assert_eq!(l.registry(), f.common.join("worktrees"));
}

#[test]
fn non_git_and_unauthorized_pointers_have_no_view() {
    let f = fixture();
    let plain = f.main.parent().unwrap().join("plain");
    fs::create_dir_all(&plain).unwrap();
    assert_eq!(ProtectedGitLayout::inspect(&plain, &[]).unwrap(), None);
    // A pointer this launch does not authorize is not followed.
    assert_eq!(ProtectedGitLayout::inspect(&f.sel, &[]).unwrap(), None);
}

#[test]
fn refuses_pointers_that_do_not_verify() {
    let f = fixture();
    let common = std::slice::from_ref(&f.common);
    // Pointer naming the sibling's registration: backlink disagrees.
    fs::write(
        f.sel.join(".git"),
        format!("gitdir: {}\n", f.common.join("worktrees/sib").display()),
    )
    .unwrap();
    assert!(ProtectedGitLayout::inspect(&f.sel, common).is_err());
    // Pointer naming the common directory itself (not a registration).
    fs::write(
        f.sel.join(".git"),
        format!("gitdir: {}\n", f.common.display()),
    )
    .unwrap();
    assert!(ProtectedGitLayout::inspect(&f.sel, common).is_err());
    // Restored pointer, but a different authorized common dir.
    fs::write(
        f.sel.join(".git"),
        format!("gitdir: {}\n", f.common.join("worktrees/sel").display()),
    )
    .unwrap();
    let other = f.sib.clone();
    assert!(ProtectedGitLayout::inspect(&f.sel, &[other]).is_err());
    // commondir pointing elsewhere.
    fs::write(f.common.join("worktrees/sel/commondir"), "/\n").unwrap();
    assert!(ProtectedGitLayout::inspect(&f.sel, common).is_err());
}

#[cfg(unix)]
#[test]
fn refuses_symlinked_metadata() {
    let f = fixture();
    // Symlinked `.git` in a main checkout: a second name for the registry.
    let alias = f.main.parent().unwrap().join("alias");
    fs::create_dir_all(&alias).unwrap();
    std::os::unix::fs::symlink(&f.common, alias.join(".git")).unwrap();
    assert!(ProtectedGitLayout::inspect(&alias, &[]).is_err());
    // Symlinked registry.
    let elsewhere = f.main.parent().unwrap().join("reg");
    fs::rename(f.common.join("worktrees"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, f.common.join("worktrees")).unwrap();
    assert!(ProtectedGitLayout::inspect(&f.main, &[]).is_err());
    assert!(ProtectedGitLayout::inspect(&f.sel, std::slice::from_ref(&f.common)).is_err());
}

#[test]
fn refuses_common_dir_inside_the_checkout_for_linked() {
    let f = fixture();
    // Re-point `sel` so that its "common dir" lies inside the checkout.
    let inner = f.sel.join("inner");
    for d in ["objects", "refs", "worktrees/sel"] {
        fs::create_dir_all(inner.join(d)).unwrap();
    }
    fs::write(inner.join("HEAD"), "x").unwrap();
    let admin = inner.join("worktrees/sel");
    fs::write(f.sel.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    fs::write(
        admin.join("gitdir"),
        format!("{}\n", f.sel.join(".git").display()),
    )
    .unwrap();
    fs::write(admin.join("commondir"), "../..\n").unwrap();
    assert!(ProtectedGitLayout::inspect(&f.sel, &[inner]).is_err());
}

#[test]
fn classifies_main_session_paths() {
    let f = fixture();
    let l = main_layout(&f);
    let c = &f.common;
    use GitPathClass as K;
    for (path, class) in [
        (c.clone(), K::StructuralLinkage),
        (c.join("HEAD"), K::OwnOperational),
        (c.join("index"), K::OwnOperational),
        (c.join("MERGE_HEAD"), K::OwnOperational),
        (c.join("rebase-merge/done"), K::OwnOperational),
        (c.join("logs/HEAD"), K::OwnOperational),
        (c.join("refs/bisect/bad"), K::OwnOperational),
        (c.join("sharedindex.abc"), K::OwnOperational),
        (c.join("objects/ab/cdef"), K::SharedStore),
        (c.join("refs/heads/main"), K::SharedStore),
        (c.join("packed-refs"), K::SharedStore),
        (c.join("logs/refs/heads/main"), K::SharedStore),
        (c.join("config"), K::CommonConfig),
        (c.join("hooks/pre-commit"), K::CommonConfig),
        (c.join("worktrees"), K::Registry),
        (c.join("worktrees/sib/HEAD"), K::ForeignAdmin),
        (c.join("worktrees/new-later"), K::ForeignAdmin),
        (f.main.join("src/lib.rs"), K::Outside),
        (f.sel.join("src"), K::Outside),
    ] {
        assert_eq!(l.classify(&path), class, "{}", path.display());
    }
}

#[test]
fn classifies_linked_session_paths() {
    let f = fixture();
    let l = linked(&f);
    let c = &f.common;
    let a = c.join("worktrees/sel");
    use GitPathClass as K;
    for (path, class) in [
        (f.sel.join(".git"), K::StructuralLinkage),
        (a.clone(), K::StructuralLinkage),
        (a.join("gitdir"), K::StructuralLinkage),
        (a.join("commondir"), K::StructuralLinkage),
        (a.join("HEAD"), K::OwnOperational),
        (a.join("index.lock"), K::OwnOperational),
        (a.join("logs/HEAD"), K::OwnOperational),
        (a.join("refs/bisect/bad"), K::OwnOperational),
        (c.join("HEAD"), K::MainAdmin),
        (c.join("index"), K::MainAdmin),
        (c.join("MERGE_HEAD"), K::MainAdmin),
        (c.join("logs/HEAD"), K::MainAdmin),
        (c.join("refs/bisect/bad"), K::MainAdmin),
        (c.join("refs/heads/x"), K::SharedStore),
        (c.join("objects/pack"), K::SharedStore),
        (c.join("config"), K::CommonConfig),
        (c.join("worktrees"), K::Registry),
        (c.join("worktrees/sib/gitdir"), K::ForeignAdmin),
        (c.join("worktrees/sib/HEAD"), K::ForeignAdmin),
        (f.sel.join("README"), K::Outside),
    ] {
        assert_eq!(l.classify(&path), class, "{}", path.display());
    }
}

#[test]
fn main_writable_plan_pins_dot_git_and_masks_the_registry() {
    let f = fixture();
    let p = plan(&main_layout(&f), WorkspaceAccess::ReadWrite);
    let roles: Vec<_> = p.mounts().iter().map(|m| m.role()).collect();
    assert_eq!(roles, [GitMountRole::DotGitPin, GitMountRole::Registry]);
    let rw = Some(OverlayPermission::ReadWrite);
    let ro = Some(OverlayPermission::ReadOnly);
    let c = &f.common;
    assert_eq!(p.effective_permission(&c.join("HEAD")), rw);
    assert_eq!(p.effective_permission(&c.join("index.lock")), rw);
    assert_eq!(p.effective_permission(&c.join("refs/heads/main")), rw);
    assert_eq!(p.effective_permission(&c.join("config")), rw);
    assert_eq!(p.effective_permission(&c.join("worktrees")), ro);
    assert_eq!(p.effective_permission(&c.join("worktrees/sib/gitdir")), ro);
    assert_eq!(p.effective_permission(&c.join("worktrees/added-later")), ro);
    assert_eq!(p.effective_permission(&f.sib.join("file")), None);
    assert!(p.needs_nested_protection());
}

#[test]
fn main_writable_plan_requires_a_registry() {
    let f = fixture();
    fs::remove_dir_all(f.common.join("worktrees")).unwrap();
    // Linked registrations gone: only the main checkout remains.
    let l = main_layout(&f);
    let present = PresentOptionalPaths::observe(&l);
    assert!(l
        .plan(
            Path::new("/workspace"),
            WorkspaceAccess::ReadWrite,
            &present
        )
        .is_err());
    // Read-only needs no registry mount.
    assert!(l
        .plan(Path::new("/workspace"), WorkspaceAccess::ReadOnly, &present)
        .unwrap()
        .mounts()
        .is_empty());
    ensure_registry_dir(&l).unwrap();
    assert!(f.common.join("worktrees").is_dir());
    assert_eq!(fs::read_dir(f.common.join("worktrees")).unwrap().count(), 0);
    plan(&l, WorkspaceAccess::ReadWrite);
}

#[test]
fn linked_writable_plan_matrix() {
    let f = fixture();
    let p = plan(&linked(&f), WorkspaceAccess::ReadWrite);
    let c = &f.common;
    let a = c.join("worktrees/sel");
    let rw = Some(OverlayPermission::ReadWrite);
    let ro = Some(OverlayPermission::ReadOnly);
    for (path, want) in [
        (f.sel.join("src.rs"), rw),
        (f.sel.join(".git"), ro),
        (c.clone(), ro),
        (c.join("HEAD"), ro),
        (c.join("index"), ro),
        (c.join("MERGE_HEAD"), ro),
        (c.join("index.lock"), ro),
        (c.join("config"), ro),
        (c.join("packed-refs"), ro),
        (c.join("logs/HEAD"), ro),
        (c.join("objects/ab/cd"), rw),
        (c.join("refs/heads/feature.lock"), rw),
        (c.join("logs/refs/heads/x"), rw),
        (c.join("worktrees"), ro),
        (c.join("worktrees/sib/HEAD"), ro),
        (c.join("worktrees/new"), ro),
        (a.join("HEAD"), rw),
        (a.join("index.lock"), rw),
        (a.join("MERGE_HEAD"), rw),
        (a.join("gitdir"), ro),
        (a.join("commondir"), ro),
        (f.main.join("README"), None),
        (f.sib.join("README"), None),
    ] {
        assert_eq!(p.effective_permission(&path), want, "{}", path.display());
    }
    let backlink = p
        .mounts()
        .iter()
        .find(|m| m.role() == GitMountRole::BacklinkTarget)
        .unwrap();
    assert_eq!(backlink.guest(), f.sel.join(".git"));
    assert_eq!(backlink.permission(), OverlayPermission::ReadOnly);
    assert_eq!(backlink.kind(), GitMountKind::File);
    #[cfg(unix)]
    assert_eq!(
        p.at_guest(&f.sel)
            .unwrap()
            .mounts()
            .iter()
            .filter(|m| m.host() == backlink.host())
            .count(),
        1
    );
    // Pointer at the workspace, everything else at its host path.
    for m in p.mounts() {
        if m.role() == GitMountRole::CheckoutPointer {
            assert_eq!(m.guest(), Path::new("/workspace/.git"));
            assert_eq!(m.kind(), GitMountKind::File);
        } else {
            assert_eq!(m.host(), m.guest());
        }
    }
    // Parent first.
    let guests: Vec<_> = p.mounts().iter().map(|m| m.guest()).collect();
    for (i, g) in guests.iter().enumerate() {
        assert!(guests[i + 1..]
            .iter()
            .all(|later| !g.starts_with(later) || g == later));
    }
}

#[test]
fn linked_plan_protects_existing_main_per_worktree_refs() {
    let f = fixture();
    fs::create_dir_all(f.common.join("refs/bisect")).unwrap();
    let p = plan(&linked(&f), WorkspaceAccess::ReadWrite);
    assert_eq!(
        p.effective_permission(&f.common.join("refs/bisect/bad")),
        Some(OverlayPermission::ReadOnly)
    );
    assert!(p
        .mounts()
        .iter()
        .any(|m| m.role() == GitMountRole::MainPerWorktreeRefs));
}

#[test]
fn read_only_plans_collapse() {
    let f = fixture();
    assert!(plan(&main_layout(&f), WorkspaceAccess::ReadOnly)
        .mounts()
        .is_empty());
    let p = plan(&linked(&f), WorkspaceAccess::ReadOnly);
    assert_eq!(p.mounts().len(), 1);
    assert_eq!(p.mounts()[0].role(), GitMountRole::CommonView);
    assert_eq!(p.mounts()[0].permission(), OverlayPermission::ReadOnly);
    assert!(!p.needs_nested_protection());
    let a = f.common.join("worktrees/sel/HEAD");
    assert_eq!(
        p.effective_permission(&a),
        Some(OverlayPermission::ReadOnly)
    );
    // Narrowing a writable plan equals planning read-only.
    let w = plan(&linked(&f), WorkspaceAccess::ReadWrite);
    assert_eq!(w.with_access(WorkspaceAccess::ReadOnly).unwrap(), p);
}

#[test]
fn nested_exception_admits_only_exact_own_pairs() {
    let f = fixture();
    let p = plan(&linked(&f), WorkspaceAccess::ReadWrite);
    let ws_host = f.sel.clone();
    let ws = MountRef {
        host: &ws_host,
        guest: Path::new("/workspace"),
        permission: OverlayPermission::ReadWrite,
    };
    let by_role = |r| p.mounts().iter().find(|m| m.role() == r).unwrap();
    let pointer = by_role(GitMountRole::CheckoutPointer);
    let view = by_role(GitMountRole::CommonView);
    let admin = by_role(GitMountRole::OwnAdmin);
    let gitdir = by_role(GitMountRole::OwnGitdirLink);
    let refs = by_role(GitMountRole::SharedRefs);
    assert!(p.allows_nested(ws, mref(pointer)));
    assert!(p.allows_nested(mref(view), mref(admin)));
    assert!(p.allows_nested(mref(admin), mref(gitdir)));
    assert!(p.allows_nested(mref(gitdir), mref(admin)));
    assert!(p.allows_nested(mref(view), mref(refs)));
    // Transitive chains of the plan are admitted.
    assert!(p.allows_nested(mref(view), mref(gitdir)));
    // Not nested within each other in the guest.
    assert!(!p.allows_nested(ws, mref(admin)));
    assert!(!p.allows_nested(mref(refs), mref(admin)));
    // Same paths, different access: a writable "copy" of the common view.
    let rw_view = MountRef {
        permission: OverlayPermission::ReadWrite,
        ..mref(view)
    };
    assert!(!p.allows_nested(rw_view, mref(admin)));
    // A user overlay re-rooting the common dir somewhere else in the guest.
    let reroot = MountRef {
        guest: Path::new("/elsewhere"),
        ..mref(view)
    };
    assert!(!p.allows_nested(reroot, mref(admin)));
    // A workspace mount of the wrong checkout or access.
    let main_ws = MountRef {
        host: &f.main,
        ..ws
    };
    assert!(!p.allows_nested(main_ws, mref(pointer)));
    let ro_ws = MountRef {
        permission: OverlayPermission::ReadOnly,
        ..ws
    };
    assert!(!p.allows_nested(ro_ws, mref(pointer)));
    // Another repository's plan never admits this plan's mounts.
    let main_plan = plan(&main_layout(&f), WorkspaceAccess::ReadWrite);
    assert!(!main_plan.allows_nested(mref(view), mref(admin)));
}

#[test]
fn main_nested_exception() {
    let f = fixture();
    let p = plan(&main_layout(&f), WorkspaceAccess::ReadWrite);
    let ws = MountRef {
        host: &f.main,
        guest: Path::new("/workspace"),
        permission: OverlayPermission::ReadWrite,
    };
    let pin = &p.mounts()[0];
    let reg = &p.mounts()[1];
    assert!(p.allows_nested(ws, mref(pin)));
    assert!(p.allows_nested(mref(pin), mref(reg)));
    // Transitively, through the pin.
    assert!(p.allows_nested(ws, mref(reg)));
    // A writable registry with the same paths is not the plan's.
    let rw_reg = MountRef {
        permission: OverlayPermission::ReadWrite,
        ..mref(reg)
    };
    assert!(!p.allows_nested(mref(pin), rw_reg));
}

#[test]
fn alias_rule_covers_protected_roots() {
    let f = fixture();
    let p = plan(&linked(&f), WorkspaceAccess::ReadWrite);
    assert!(p.aliases_protected(&f.common));
    assert!(p.aliases_protected(&f.common.join("worktrees/sib")));
    assert!(p.aliases_protected(f.common.parent().unwrap()));
    assert!(p.aliases_protected(&f.sel.join(".git")));
    assert!(!p.aliases_protected(&f.sel.join("src")));
    assert!(!p.aliases_protected(&f.sib));
}

#[test]
fn identity_changes_with_access_guest_and_registry() {
    let f = fixture();
    let l = main_layout(&f);
    let a = plan(&l, WorkspaceAccess::ReadWrite);
    assert_eq!(
        a.identity(),
        plan(&l, WorkspaceAccess::ReadWrite).identity()
    );
    assert!(a.identity().starts_with("2:"));
    assert_ne!(a.identity(), plan(&l, WorkspaceAccess::ReadOnly).identity());
    assert_ne!(
        a.identity(),
        a.at_guest(Path::new("/workspace/repos/x"))
            .unwrap()
            .identity()
    );
    // The host recreates the registry: a running container's mount no
    // longer covers it, so the identity differs.
    let moved = f.common.parent().unwrap().join("old-registry");
    fs::rename(f.common.join("worktrees"), &moved).unwrap();
    fs::create_dir(f.common.join("worktrees")).unwrap();
    assert_ne!(
        a.identity(),
        plan(&l, WorkspaceAccess::ReadWrite).identity()
    );
    assert_eq!(git_protection_identity(&[]), "2:none");
    assert_eq!(
        git_protection_identity(std::slice::from_ref(&a)),
        a.identity()
    );
}

#[test]
fn omitting_the_git_view_refuses_an_in_tree_separate_git_directory() {
    let f = fixture();
    fs::create_dir(f.sel.join("administration")).unwrap();
    fs::write(f.sel.join(".git"), b"gitdir: administration\n").unwrap();
    assert!(ProtectedGitLayout::inspect(&f.sel, &[]).is_err());
}
