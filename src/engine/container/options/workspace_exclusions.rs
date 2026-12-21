//! Validate the typed exclusion children against the final mount union.
use super::{OverlayPermission, OverlaySpec, ResolvedContainerOptions};
use crate::data::fs::OverlayPathResolver;
use crate::engine::error::EngineError;
use std::path::Path;

fn host_contains(a: &Path, b: &Path) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        let a: Vec<_> = a
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        let b: Vec<_> = b
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        a.starts_with(&b)
    } else {
        a.starts_with(b)
    }
}
fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

impl ResolvedContainerOptions {
    pub(crate) fn validate_workspace_exclusions(&self) -> Result<(), EngineError> {
        if let Some(view) = &self.project_workspace {
            if self.workspace_exclusions != view.workspace_exclusions() {
                return Err(EngineError::Config(
                    "workspace exclusion plans differ from project launch view".into(),
                ));
            }
        }
        if self.workspace_exclusions.is_empty() {
            return Ok(());
        }
        let mounts = self.final_mounts();
        for (index, plan) in self.workspace_exclusions.iter().enumerate() {
            plan.verify_sources()?;
            let error = |target: &crate::data::workspace::WorkspaceExclusionTarget,
                         reason: &str| {
                EngineError::Config(format!(
                    "{} path '{}' ({}, binding {}): {reason}",
                    target.kind().key(),
                    target.relative(),
                    target
                        .sources()
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; "),
                    plan.binding()
                        .map_or_else(|| "Default".to_owned(), |binding| binding.to_string())
                ))
            };
            let permission = if plan.access().is_read_only() {
                OverlayPermission::ReadOnly
            } else {
                OverlayPermission::ReadWrite
            };
            if self.project_workspace.is_none() && plan.binding().is_some() {
                return Err(error(
                    &plan.targets()[0],
                    "a repository binding requires its checked project launch view",
                ));
            }
            let owner = OverlaySpec {
                host_path: plan.host_root().into(),
                container_path: plan.guest_root().into(),
                permission,
            };
            if mounts.iter().filter(|m| **m == owner).count() != 1
                || (self.read_only_workspace && !plan.access().is_read_only())
            {
                return Err(error(
                    &plan.targets()[0],
                    "exclusion owner source, destination or access differs from workspace mount",
                ));
            }
            for target in plan.targets() {
                let guest = target.guest_target();
                let host = plan.host_target(target);
                let canonical = OverlayPathResolver::canonicalize_lossy(&host);
                for other in self.workspace_exclusions.iter().skip(index + 1) {
                    if other
                        .targets()
                        .iter()
                        .any(|t| overlaps(guest, t.guest_target()))
                    {
                        return Err(error(
                            target,
                            "exclusion children overlap across workspace owners",
                        ));
                    }
                }
                if self.tmpfs.iter().any(|t| overlaps(guest, t)) {
                    return Err(error(target, "scratch tmpfs overlaps excluded path"));
                }
                for git in self.git_plans() {
                    if git
                        .mounts()
                        .iter()
                        .any(|m| overlaps(guest, m.guest()) && m.guest() != plan.guest_root())
                    {
                        return Err(error(target, "exclusion collides with protected Git mount"));
                    }
                }
                for mount in &mounts {
                    if mount == &owner {
                        continue;
                    }
                    let source = OverlayPathResolver::canonicalize_lossy(&mount.host_path);
                    let touches_host = host_contains(&source, &canonical)
                        || host_contains(&canonical, &source)
                        || host_contains(&mount.host_path, &host)
                        || host_contains(&host, &mount.host_path);
                    if !touches_host && !overlaps(guest, &mount.container_path) {
                        continue;
                    }
                    if plan.access().is_read_only()
                        && mount.permission != OverlayPermission::ReadOnly
                    {
                        return Err(error(
                            target,
                            "a launch grant cannot make an excluded read-only path writable",
                        ));
                    }
                    // A grant is for this exact source, target and permission;
                    // matching only its destination would authorize aliases.
                    let granted = target.exceptions().iter().any(|grant| {
                        grant.host() == source
                            && grant.guest() == mount.container_path
                            && grant.permission() == mount.permission
                    });
                    if !granted {
                        return Err(error(
                            target,
                            "mount exposes or covers exclusion without an exact launch grant",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn exclusion_pair(&self, a: &OverlaySpec, b: &OverlaySpec) -> bool {
        self.workspace_exclusions.iter().any(|plan| {
            let owner = |m: &OverlaySpec| {
                m.host_path == plan.host_root()
                    && m.container_path == plan.guest_root()
                    && (m.permission == OverlayPermission::ReadOnly) == plan.access().is_read_only()
            };
            let child = |m: &OverlaySpec| {
                plan.targets()
                    .iter()
                    .flat_map(|t| t.exceptions())
                    .any(|grant| {
                        grant.host() == OverlayPathResolver::canonicalize_lossy(&m.host_path)
                            && grant.guest() == m.container_path
                            && grant.permission() == m.permission
                    })
            };
            (owner(a) && child(b)) || (owner(b) && child(a))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::config::overlays::{
        DirectorySpec, OverlayOrigin, OverlaySource, SourcedOverlay, TypedOverlay,
    };
    use crate::data::config::{effective::ConfigLayers, ConfigFile, FileKind};
    use crate::data::workspace::{
        resolve_workspace_exclusions, WorkspaceAccess, WorkspaceExclusionDeclarations,
        WorkspaceExclusionMount, WorkspaceExclusionRequest,
    };
    use crate::engine::container::options::ContainerOption;
    use awman_test_support::{TestCase, TestSandbox};

    fn options(s: &TestSandbox) -> ResolvedContainerOptions {
        configured_options(s, WorkspaceAccess::ReadWrite, OverlayPermission::ReadOnly).unwrap()
    }

    fn configured_options(
        s: &TestSandbox,
        access: WorkspaceAccess,
        grant_permission: OverlayPermission,
    ) -> Result<ResolvedContainerOptions, crate::engine::container::options::ResolveError> {
        configured_owner_options(s, access, grant_permission, None)
    }

    fn configured_owner_options(
        s: &TestSandbox,
        access: WorkspaceAccess,
        grant_permission: OverlayPermission,
        binding: Option<crate::data::project::RepoBindingId>,
    ) -> Result<ResolvedContainerOptions, crate::engine::container::options::ResolveError> {
        let root = s.work().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("node_modules/grant")).unwrap();
        let layers = ConfigLayers {
            global: ConfigFile::from_value(
                serde_json::json!({"workspace":{"excludedDirs":["node_modules"]}}),
                FileKind::Global,
            )
            .unwrap(),
            ..Default::default()
        };
        let declarations =
            WorkspaceExclusionDeclarations::from_layers(&layers, None, Some(&root)).unwrap();
        let mounts = [binding.map_or_else(
            || WorkspaceExclusionMount::default_mount(&root, "/workspace", access),
            |binding| WorkspaceExclusionMount::repository(binding, &root, "/workspace", access),
        )];
        let overlays = [SourcedOverlay {
            overlay: TypedOverlay::Directory(DirectorySpec {
                host: root
                    .join("node_modules/grant")
                    .to_string_lossy()
                    .into_owned(),
                container: "/workspace/node_modules/grant".into(),
                permission: grant_permission,
            }),
            sources: vec![OverlayOrigin {
                source: OverlaySource::Cli,
                binding: None,
                file: None,
            }],
        }];
        let resolution = resolve_workspace_exclusions(WorkspaceExclusionRequest {
            declarations: &declarations,
            mounts: &mounts,
            overlays: &overlays,
            invoking_cwd: &root,
        })
        .unwrap();
        ResolvedContainerOptions::resolve([
            ContainerOption::Overlay(OverlaySpec {
                host_path: root.clone(),
                container_path: "/workspace".into(),
                permission: if access.is_read_only() {
                    OverlayPermission::ReadOnly
                } else {
                    OverlayPermission::ReadWrite
                },
            }),
            ContainerOption::Overlay(OverlaySpec {
                host_path: root.join("node_modules/grant"),
                container_path: "/workspace/node_modules/grant".into(),
                permission: grant_permission,
            }),
            ContainerOption::WorkspaceExclusions(resolution.into_plans()),
        ])
    }

    #[test]
    fn final_union_requires_exact_grant_and_owner_and_rejects_aliases_and_scratch() {
        let s = TestSandbox::for_test(TestCase::component("engine::container::options::workspace_exclusions::tests::final_union_requires_exact_grant_and_owner_and_rejects_aliases_and_scratch"));
        let valid = options(&s);
        valid.validate_workspace_exclusions().unwrap();
        let mut source = valid.clone();
        source.overlays[1].host_path = s.tmp();
        assert!(source.validate_workspace_exclusions().is_err());
        let mut access = valid.clone();
        access.overlays[1].permission = OverlayPermission::ReadWrite;
        assert!(access.validate_workspace_exclusions().is_err());
        let mut owner = valid.clone();
        owner.overlays[0].permission = OverlayPermission::ReadOnly;
        assert!(owner.validate_workspace_exclusions().is_err());
        let mut alias = valid.clone();
        alias.overlays.push(OverlaySpec {
            host_path: s.work().join("node_modules"),
            container_path: "/alias".into(),
            permission: OverlayPermission::ReadOnly,
        });
        assert!(alias.validate_workspace_exclusions().is_err());
        let mut scratch = valid;
        scratch.tmpfs.push("/workspace/node_modules".into());
        assert!(scratch.validate_workspace_exclusions().is_err());
        let error = configured_options(&s, WorkspaceAccess::ReadOnly, OverlayPermission::ReadWrite)
            .unwrap_err();
        assert!(
            error.to_string().contains("read-only path writable"),
            "{error}"
        );
        configured_options(&s, WorkspaceAccess::ReadOnly, OverlayPermission::ReadOnly).unwrap();
        assert!(configured_owner_options(
            &s,
            WorkspaceAccess::ReadWrite,
            OverlayPermission::ReadOnly,
            Some(crate::data::project::RepoBindingId::new())
        )
        .is_err());
    }

    #[test]
    fn replaced_target_is_refused_at_final_validation_and_duplicate_inputs_fail() {
        let s = TestSandbox::for_test(TestCase::component("engine::container::options::workspace_exclusions::tests::replaced_target_is_refused_at_final_validation_and_duplicate_inputs_fail"));
        let valid = options(&s);
        std::fs::rename(s.work().join("node_modules"), s.work().join("previous")).unwrap();
        std::fs::create_dir(s.work().join("node_modules")).unwrap();
        assert!(valid.validate_workspace_exclusions().is_err());
        assert!(ResolvedContainerOptions::resolve([
            ContainerOption::WorkspaceExclusions(vec![]),
            ContainerOption::WorkspaceExclusions(vec![]),
        ])
        .is_err());
    }
}
