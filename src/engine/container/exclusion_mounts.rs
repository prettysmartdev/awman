//! Runtime rendering of workspace exclusion plans (WI 0177).
//!
//! `ResolvedContainerOptions::workspace_exclusions` is the only input. An
//! excluded directory is rendered as a tmpfs mounted over the workspace
//! bind: fresh and empty for each container and each target, held in the
//! container's own memory, never copied from the host or the image and never
//! written back. It ends with the container (exit, failure, cancellation,
//! forced stop), so awman keeps no backing storage and has nothing to
//! reclaim after a crash.
//!
//! Only an *existing directory* has a rendering. A missing target would make
//! the runtime create the mount point inside the checkout, and a file cannot
//! be made absent by mounting over it, so both are refused here as well as by
//! `Capabilities::require_workspace_exclusions`. Nothing in this module reads
//! the excluded host tree.

use std::path::{Path, PathBuf};

use crate::data::workspace::{
    is_normalized_guest_path, workspace_exclusion_identity, WorkspaceExclusionKind,
    WorkspaceExclusionPlan,
};
use crate::engine::container::options::{OverlaySpec, ResolvedContainerOptions};
use crate::engine::error::EngineError;

/// Container label carrying `workspace_exclusion_identity` of the plans the
/// container was created with. Absent when no rule applied.
pub(crate) const EXCLUSION_LABEL: &str = "awman.workspace-exclusions";
/// Container label listing the excluded guest directories (a JSON array), so
/// an attach can check that each is still container-private storage.
pub(crate) const EXCLUSION_TARGETS_LABEL: &str = "awman.workspace-exclusion-targets";

/// Writable replacement: usable by any image user, executables allowed.
const WRITABLE_OPTIONS: &str = "rw,exec,nosuid,nodev,mode=1777";
/// Read-only launch: the replacement is empty and cannot be written.
const READ_ONLY_OPTIONS: &str = "ro,noexec,nosuid,nodev,mode=0555";

/// The exclusion part of a `run` argv.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ExclusionMounts {
    /// `--label` pairs: plan identity and target list. Empty without rules.
    pub labels: Vec<(String, String)>,
    /// `--tmpfs` values, parents before children.
    pub tmpfs: Vec<String>,
    targets: Vec<PathBuf>,
}

impl ExclusionMounts {
    /// Whether `guest` lies strictly inside an excluded directory. Such a
    /// bind must follow the tmpfs that replaces its parent.
    pub fn is_inside(&self, guest: &Path) -> bool {
        self.targets
            .iter()
            .any(|target| guest != target && guest.starts_with(target))
    }
}

fn refuse(target: &Path, reason: &str) -> EngineError {
    EngineError::Config(format!(
        "cannot render the workspace exclusion of {}: {reason}",
        target.display()
    ))
}

/// Render `options.workspace_exclusions` and check `options.overlays`
/// against it. With `tmpfs_bare_paths` (Apple) the value is the guest path
/// alone, which has no options and therefore no read-only variant.
pub(super) fn render(options: &ResolvedContainerOptions) -> Result<ExclusionMounts, EngineError> {
    let plans = &options.workspace_exclusions;
    let Some(identity) = workspace_exclusion_identity(plans) else {
        return Ok(ExclusionMounts::default());
    };
    let mut entries: Vec<(PathBuf, bool)> = Vec::new();
    let mut grants: Vec<&Path> = Vec::new();
    for plan in plans {
        let read_only = plan.access().is_read_only() || options.read_only_workspace;
        for target in plan.targets() {
            let guest = target.guest_target();
            if target.kind() != WorkspaceExclusionKind::Directory {
                return Err(refuse(guest, "a file cannot be made absent by a mount"));
            }
            if !target.present() {
                return Err(refuse(
                    guest,
                    "it is missing on the host and mounting over it would create it there",
                ));
            }
            if !is_normalized_guest_path(guest) || !guest.starts_with(plan.guest_root()) {
                return Err(refuse(
                    guest,
                    "its guest path cannot be passed to the runtime",
                ));
            }
            if read_only && options.tmpfs_bare_paths {
                return Err(refuse(guest, "this runtime's tmpfs has no read-only form"));
            }
            if entries.iter().any(|(seen, _)| seen == guest) {
                return Err(refuse(guest, "it is excluded twice"));
            }
            entries.push((guest.to_path_buf(), read_only));
            grants.extend(target.exceptions().iter().map(|grant| grant.guest()));
        }
    }
    // Parents before children; the Apple runtime mounts in argv order.
    entries.sort_by(|a, b| (a.0.components().count(), &a.0).cmp(&(b.0.components().count(), &b.0)));
    let mounts = ExclusionMounts {
        labels: vec![
            (EXCLUSION_LABEL.into(), identity),
            (
                EXCLUSION_TARGETS_LABEL.into(),
                serde_json::to_string(
                    &entries
                        .iter()
                        .map(|(guest, _)| guest.display().to_string())
                        .collect::<Vec<_>>(),
                )
                .map_err(|e| EngineError::Config(e.to_string()))?,
            ),
        ],
        tmpfs: entries
            .iter()
            .map(|(guest, read_only)| {
                if options.tmpfs_bare_paths {
                    guest.display().to_string()
                } else if *read_only {
                    format!("{}:{READ_ONLY_OPTIONS}", guest.display())
                } else {
                    format!("{}:{WRITABLE_OPTIONS}", guest.display())
                }
            })
            .collect(),
        targets: entries.into_iter().map(|(guest, _)| guest).collect(),
    };
    for overlay in &options.overlays {
        check_overlay(&mounts, &grants, overlay)?;
    }
    for scratch in &options.tmpfs {
        if mounts
            .targets
            .iter()
            .any(|target| scratch.starts_with(target) || target.starts_with(scratch))
        {
            return Err(refuse(
                scratch,
                "a scratch tmpfs overlaps an excluded directory",
            ));
        }
    }
    Ok(mounts)
}

/// A bind on an excluded directory would put host content back; one inside
/// it is allowed only when the plan granted exactly that guest path.
fn check_overlay(
    mounts: &ExclusionMounts,
    grants: &[&Path],
    overlay: &OverlaySpec,
) -> Result<(), EngineError> {
    let guest = overlay.container_path.as_path();
    if mounts.targets.iter().any(|target| target == guest) {
        return Err(refuse(
            guest,
            "a host mount targets the excluded directory itself",
        ));
    }
    if mounts.is_inside(guest) && !grants.contains(&guest) {
        return Err(refuse(
            guest,
            "a host mount inside an excluded directory was not granted by the plan",
        ));
    }
    Ok(())
}

/// Recheck every plan against the host without following links, immediately
/// before the runtime creates the container.
pub(super) fn verify_sources(plans: &[WorkspaceExclusionPlan]) -> Result<(), EngineError> {
    for plan in plans {
        plan.verify_sources()?;
    }
    Ok(())
}

/// What a running container was created with, kept for reuse checks.
#[derive(Debug, Clone, Default)]
pub(super) struct ExclusionOwner {
    plans: Vec<WorkspaceExclusionPlan>,
}

impl ExclusionOwner {
    pub fn of(options: &ResolvedContainerOptions) -> Self {
        Self {
            plans: options.workspace_exclusions.clone(),
        }
    }

    /// Identity of the plans this container enforces; `None` without rules.
    pub fn identity(&self) -> Option<String> {
        workspace_exclusion_identity(&self.plans)
    }

    /// Whether the container may take another step: the host paths its
    /// storage was created over are unchanged. A changed host means the
    /// plan would resolve differently now, so the caller launches fresh.
    pub fn still_valid(&self) -> bool {
        verify_sources(&self.plans).is_ok()
    }
}

/// An attach has no checked incoming plan or live storage owner. Labels and
/// mount destinations alone cannot establish either, so refuse containers
/// claiming exclusions until attach can verify both. Unlabelled containers
/// retain their existing attach behavior.
pub(super) fn validate_attach(value: &serde_json::Value, subject: &str) -> Result<(), EngineError> {
    let labels = &value["Config"]["Labels"];
    if labels.get(EXCLUSION_LABEL).is_none() && labels.get(EXCLUSION_TARGETS_LABEL).is_none() {
        return Ok(());
    }
    Err(EngineError::Config(format!(
        "container {subject} cannot be attached with workspace exclusions: \
         its effective plan and live private storage ownership cannot be verified; \
         create a fresh container"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::config::effective::ConfigLayers;
    use crate::data::config::{ConfigFile, WorkspaceConfig};
    use crate::data::workspace::{
        resolve_workspace_exclusions, WorkspaceAccess, WorkspaceExclusionDeclarations,
        WorkspaceExclusionMount, WorkspaceExclusionRequest,
    };
    use crate::engine::container::options::OverlayPermission;

    /// A checkout with `app/node_modules`, `vendor cache/` (a space) and
    /// `package.json`, mounted at `/workspace`.
    pub(crate) fn checkout() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("app/node_modules/left-pad")).unwrap();
        std::fs::create_dir(dir.path().join("vendor cache")).unwrap();
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        dir
    }

    pub(crate) fn plans(
        root: &Path,
        dirs: &[&str],
        files: &[&str],
        access: WorkspaceAccess,
    ) -> Vec<WorkspaceExclusionPlan> {
        let list = |v: &[&str]| Some(v.iter().map(|s| s.to_string()).collect());
        let layers = ConfigLayers {
            repo: ConfigFile {
                workspace: Some(WorkspaceConfig {
                    excluded_dirs: list(dirs),
                    excluded_files: list(files),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let declarations =
            WorkspaceExclusionDeclarations::from_layers(&layers, None, None).unwrap();
        let mounts = [WorkspaceExclusionMount::default_mount(
            root,
            "/workspace",
            access,
        )];
        resolve_workspace_exclusions(WorkspaceExclusionRequest {
            declarations: &declarations,
            mounts: &mounts,
            overlays: &[],
            invoking_cwd: root,
        })
        .unwrap()
        .into_plans()
    }

    fn options(plans: Vec<WorkspaceExclusionPlan>) -> ResolvedContainerOptions {
        ResolvedContainerOptions {
            workspace_exclusions: plans,
            ..Default::default()
        }
    }

    const RW: WorkspaceAccess = WorkspaceAccess::ReadWrite;
    const RO: WorkspaceAccess = WorkspaceAccess::ReadOnly;

    #[test]
    fn no_rules_render_nothing() {
        assert_eq!(
            render(&ResolvedContainerOptions::default()).unwrap(),
            ExclusionMounts::default()
        );
    }

    #[test]
    fn each_existing_directory_gets_its_own_writable_tmpfs_and_labels() {
        let dir = checkout();
        let plans = plans(dir.path(), &["vendor cache", "app/node_modules"], &[], RW);
        let mounts = render(&options(plans.clone())).unwrap();
        assert_eq!(
            mounts.tmpfs,
            [
                "/workspace/vendor cache:rw,exec,nosuid,nodev,mode=1777",
                "/workspace/app/node_modules:rw,exec,nosuid,nodev,mode=1777",
            ]
        );
        assert_eq!(
            mounts.labels,
            [
                (
                    EXCLUSION_LABEL.to_string(),
                    workspace_exclusion_identity(&plans).unwrap()
                ),
                (
                    EXCLUSION_TARGETS_LABEL.to_string(),
                    r#"["/workspace/vendor cache","/workspace/app/node_modules"]"#.to_string()
                ),
            ]
        );
        assert!(mounts.is_inside(Path::new("/workspace/app/node_modules/.bin")));
        assert!(!mounts.is_inside(Path::new("/workspace/app/node_modules")));
        assert!(!mounts.is_inside(Path::new("/workspace/app/package.json")));
    }

    #[test]
    fn a_read_only_launch_keeps_the_replacement_read_only() {
        let dir = checkout();
        let by_plan = render(&options(plans(dir.path(), &["app/node_modules"], &[], RO))).unwrap();
        assert_eq!(
            by_plan.tmpfs,
            ["/workspace/app/node_modules:ro,noexec,nosuid,nodev,mode=0555"]
        );
        let mut by_option = options(plans(dir.path(), &["app/node_modules"], &[], RW));
        by_option.read_only_workspace = true;
        assert_eq!(render(&by_option).unwrap().tmpfs, by_plan.tmpfs);
        // The bare (Apple) form cannot say read-only, so it is refused.
        by_option.tmpfs_bare_paths = true;
        let err = render(&by_option).unwrap_err().to_string();
        assert!(err.contains("no read-only form"), "{err}");
    }

    #[test]
    fn the_bare_form_passes_only_the_guest_path() {
        let dir = checkout();
        let mut options = options(plans(dir.path(), &["app/node_modules"], &[], RW));
        options.tmpfs_bare_paths = true;
        assert_eq!(
            render(&options).unwrap().tmpfs,
            ["/workspace/app/node_modules"]
        );
    }

    #[test]
    fn missing_directories_and_files_have_no_rendering() {
        let dir = checkout();
        for (dirs, files, needle) in [
            (&["fresh/node_modules"][..], &[][..], "missing on the host"),
            (&[][..], &["package.json"][..], "file cannot be made absent"),
            (&[][..], &[".env"][..], "file cannot be made absent"),
        ] {
            let err = render(&options(plans(dir.path(), dirs, files, RW)))
                .unwrap_err()
                .to_string();
            assert!(err.contains(needle), "{err}");
        }
        // Rendering never creates the missing path in the checkout.
        assert!(!dir.path().join("fresh").exists());
        assert!(!dir.path().join(".env").exists());
    }

    #[test]
    fn a_host_mount_on_or_inside_an_excluded_directory_is_refused() {
        let dir = checkout();
        for guest in [
            "/workspace/app/node_modules",
            "/workspace/app/node_modules/.cache",
        ] {
            let mut options = options(plans(dir.path(), &["app/node_modules"], &[], RW));
            options.overlays.push(OverlaySpec {
                host_path: dir.path().join("vendor cache"),
                container_path: guest.into(),
                permission: OverlayPermission::ReadWrite,
            });
            render(&options).unwrap_err();
        }
        // Siblings and the workspace bind itself stay live.
        let mut options = options(plans(dir.path(), &["app/node_modules"], &[], RW));
        for guest in ["/workspace", "/workspace/app/src"] {
            options.overlays.push(OverlaySpec {
                host_path: dir.path().to_path_buf(),
                container_path: guest.into(),
                permission: OverlayPermission::ReadWrite,
            });
        }
        render(&options).unwrap();
        // A scratch tmpfs may not swallow or sit in an excluded directory.
        options.tmpfs.push("/workspace/app".into());
        render(&options).unwrap_err();
    }

    #[test]
    fn reuse_ends_when_the_host_target_changes_or_the_rules_differ() {
        let dir = checkout();
        let first = plans(dir.path(), &["app/node_modules"], &[], RW);
        let owner = ExclusionOwner::of(&options(first.clone()));
        assert!(owner.still_valid());
        assert_eq!(owner.identity(), workspace_exclusion_identity(&first));
        // A changed rule set, changed access and the empty set all differ.
        let more = plans(dir.path(), &["app/node_modules", "vendor cache"], &[], RW);
        let read_only = plans(dir.path(), &["app/node_modules"], &[], RO);
        assert_ne!(owner.identity(), workspace_exclusion_identity(&more));
        assert_ne!(owner.identity(), workspace_exclusion_identity(&read_only));
        assert_ne!(owner.identity(), None);
        assert_eq!(ExclusionOwner::default().identity(), None);
        assert!(ExclusionOwner::default().still_valid());
        // The host directory is replaced (a host reinstall): same name,
        // another object. The old container is no longer reusable.
        // Keep the old directory alive so the filesystem cannot reuse its
        // identity for the replacement.
        std::fs::rename(
            dir.path().join("app/node_modules"),
            dir.path().join("app/node_modules-old"),
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("app/node_modules")).unwrap();
        assert!(!owner.still_valid());
        verify_sources(&first).unwrap_err();
    }

    fn inspect(labels: serde_json::Value, tmpfs: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "Config": { "Labels": labels },
            "HostConfig": { "Tmpfs": tmpfs },
            "Mounts": [
                { "Type": "bind", "Source": "/host/repo", "Destination": "/workspace" },
            ],
        })
    }

    #[test]
    fn attach_refuses_exclusions_without_a_checked_plan_and_live_owner() {
        let target = "/workspace/app/node_modules";
        let labels = serde_json::json!({
            EXCLUSION_LABEL: "id",
            EXCLUSION_TARGETS_LABEL: format!(r#"["{target}"]"#),
        });
        let good = inspect(
            labels.clone(),
            serde_json::json!({ target: WRITABLE_OPTIONS }),
        );
        let err = validate_attach(&good, "c").unwrap_err().to_string();
        assert!(
            err.contains("effective plan and live private storage ownership"),
            "{err}"
        );
        // No labels: a container without exclusions.
        validate_attach(&inspect(serde_json::json!({}), serde_json::json!({})), "c").unwrap();
        // Declared but not a tmpfs of this container.
        let err = validate_attach(&inspect(labels.clone(), serde_json::json!({})), "c")
            .unwrap_err()
            .to_string();
        assert!(err.contains("workspace exclusions"), "{err}");
        // Declared, but a host bind sits on it.
        let mut bound = good.clone();
        bound["Mounts"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "Type": "bind", "Source": "/host/repo/app/node_modules", "Destination": target,
            }));
        validate_attach(&bound, "c").unwrap_err();
        // Half-labelled containers are not trusted.
        for labels in [
            serde_json::json!({ EXCLUSION_LABEL: null }),
            serde_json::json!({ EXCLUSION_TARGETS_LABEL: 42 }),
            serde_json::json!({ EXCLUSION_LABEL: "id" }),
            serde_json::json!({ EXCLUSION_TARGETS_LABEL: format!(r#"["{target}"]"#) }),
            serde_json::json!({ EXCLUSION_LABEL: "id", EXCLUSION_TARGETS_LABEL: "[]" }),
        ] {
            validate_attach(
                &inspect(labels, serde_json::json!({ target: WRITABLE_OPTIONS })),
                "c",
            )
            .unwrap_err();
        }
    }
}

#[cfg(test)]
mod backend_tests {
    use super::tests::{checkout, plans};
    use super::*;
    use crate::data::workspace::WorkspaceAccess;
    use crate::engine::container::backend::ContainerBackend;
    use crate::engine::container::options::{
        ContainerName, Entrypoint, ImageRef, OverlayPermission,
    };

    fn options(root: &Path, plans: Vec<WorkspaceExclusionPlan>) -> ResolvedContainerOptions {
        ResolvedContainerOptions {
            image: Some(ImageRef::new("exclusion-test")),
            entrypoint: Some(Entrypoint::new(["true"])),
            overlays: vec![
                OverlaySpec {
                    host_path: root.join("out"),
                    container_path: "/awman/output".into(),
                    permission: OverlayPermission::ReadWrite,
                },
                OverlaySpec {
                    host_path: root.to_path_buf(),
                    container_path: "/workspace".into(),
                    permission: OverlayPermission::ReadWrite,
                },
            ],
            host_env: Some(crate::data::config::env::EnvSnapshot::from_full_env(
                Default::default(),
            )),
            workspace_exclusions: plans,
            ..Default::default()
        }
    }

    fn argv(options: &ResolvedContainerOptions) -> Vec<String> {
        crate::engine::container::docker::build_run_argv(
            &ContainerName::new("test"),
            options.image.as_ref().unwrap(),
            options,
        )
        .unwrap()
    }

    #[test]
    fn the_private_tmpfs_follows_the_workspace_bind_and_names_no_host_path() {
        let dir = checkout();
        let plans = plans(
            dir.path(),
            &["app/node_modules", "vendor cache"],
            &[],
            WorkspaceAccess::ReadWrite,
        );
        let with = argv(&options(dir.path(), plans));
        let at = |needle: &str| {
            with.iter()
                .position(|arg| arg == needle)
                .unwrap_or_else(|| panic!("{needle} missing from {with:?}"))
        };
        let bind = at(&format!("{}:/workspace", dir.path().display()));
        let cache = at("/workspace/vendor cache:rw,exec,nosuid,nodev,mode=1777");
        let modules = at("/workspace/app/node_modules:rw,exec,nosuid,nodev,mode=1777");
        assert!(bind < cache && cache < modules, "{with:?}");
        assert_eq!(with[cache - 1], "--tmpfs");
        assert_eq!(with[modules - 1], "--tmpfs");
        // The excluded host directory is never a mount source.
        let host = dir.path().join("app/node_modules").display().to_string();
        assert!(!with.iter().any(|arg| arg.starts_with(&host)), "{with:?}");
        assert!(with
            .iter()
            .any(|arg| arg.starts_with(&format!("{EXCLUSION_LABEL}="))));

        // Without rules the argv has no trace of the feature.
        let without = argv(&options(dir.path(), Vec::new()));
        assert!(!without.iter().any(|arg| arg == "--tmpfs"));
        assert!(!without
            .iter()
            .any(|arg| arg.contains("workspace-exclusion")));
        let stripped: Vec<&String> = with
            .iter()
            .enumerate()
            .filter(|(i, arg)| {
                let exclusion =
                    |a: &str| a.contains("workspace-exclusion") || a.ends_with(",mode=1777");
                !(exclusion(arg) || with.get(i + 1).is_some_and(|next| exclusion(next)))
            })
            .map(|(_, arg)| arg)
            .collect();
        assert_eq!(stripped, without.iter().collect::<Vec<_>>());
    }

    #[test]
    fn docker_and_apple_refuse_a_plan_before_an_instance_or_argv_exists() {
        let dir = checkout();
        let plans = plans(
            dir.path(),
            &["app/node_modules"],
            &[],
            WorkspaceAccess::ReadWrite,
        );
        let options = options(dir.path(), plans);
        let env = options.host_env.clone().unwrap();
        let backends: [Box<dyn ContainerBackend>; 2] = [
            Box::new(crate::engine::container::docker::DockerBackend::new(
                env.clone(),
            )),
            Box::new(crate::engine::container::apple::AppleBackend::new(env)),
        ];
        for backend in backends {
            let err = match backend.build(options.clone()) {
                Ok(_) => panic!("{} accepted an unproven exclusion", backend.name()),
                Err(err) => err.to_string(),
            };
            assert!(
                err.contains(&format!("runtime {} ", backend.name())),
                "{err}"
            );
            assert!(err.contains("/workspace/app/node_modules"), "{err}");
            assert!(err.contains("workspace.excludedDirs"), "{err}");
            // The same options without rules are accepted.
            let mut plain = options.clone();
            plain.workspace_exclusions.clear();
            backend.build(plain).unwrap();
        }
        // The host directory was neither removed nor emptied.
        assert!(dir.path().join("app/node_modules/left-pad").is_dir());
    }

    #[test]
    fn create_is_refused_when_an_excluded_directory_changed_after_planning() {
        let dir = checkout();
        let plans = plans(
            dir.path(),
            &["app/node_modules"],
            &[],
            WorkspaceAccess::ReadWrite,
        );
        let options = options(dir.path(), plans);
        crate::engine::container::process::verify_mount_sources(&options).unwrap();
        // Replaced by a link to another host directory.
        std::fs::remove_dir_all(dir.path().join("app/node_modules")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            dir.path().join("vendor cache"),
            dir.path().join("app/node_modules"),
        )
        .unwrap();
        crate::engine::container::process::verify_mount_sources(&options).unwrap_err();
        // Deleted outright: the runtime would recreate it on the host.
        let _ = std::fs::remove_file(dir.path().join("app/node_modules"));
        crate::engine::container::process::verify_mount_sources(&options).unwrap_err();
        assert!(!dir.path().join("app/node_modules").exists());
    }

    #[test]
    fn deferred_builtin_refuses_before_opening_for_foreground_and_background() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let opens = Arc::new(AtomicUsize::new(0));
        let observed = opens.clone();
        let backend =
            crate::engine::container::deferred::DeferredBackend::new(Box::new(move || {
                observed.fetch_add(1, Ordering::SeqCst);
                Err(EngineError::Other("opener reached".into()))
            }));
        let dir = checkout();
        let options = options(
            dir.path(),
            plans(
                dir.path(),
                &["app/node_modules"],
                &[],
                WorkspaceAccess::ReadWrite,
            ),
        );
        let err = backend.build(options.clone()).err().expect("must refuse");
        assert!(
            err.to_string().contains("runtime builtin cannot enforce"),
            "{err}"
        );
        let env = Default::default();
        let request = crate::engine::container::background::BackgroundLaunchRequest {
            host_access: false,
            private_git: None,
            labels: &[],
            secret_env: &[],
            name: None,
            image: "test",
            workdir: dir.path(),
            env: &env,
            literal_env: &env,
            overlays: &[],
            builtin_launch: None,
        };
        let err = backend
            .start_project_background(options.clone(), &request)
            .unwrap_err();
        assert!(
            err.to_string().contains("runtime builtin cannot enforce"),
            "{err}"
        );
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        let mut plain = options;
        plain.workspace_exclusions.clear();
        let err = backend.build(plain).err().expect("opener fails");
        assert!(err.to_string().contains("opener reached"), "{err}");
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }
}
