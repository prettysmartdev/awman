//! `Capabilities` — static description of what an `AgentRuntimeEngine` can do.
//!
//! Layer 2 reads these flags to decide how to map cross-paradigm options
//! before calling `build()`, instead of matching on concrete runtime types.
//!
//! Every flag here has a production reader. A flag that no decision branches
//! on is deleted rather than kept as documentation (WI 0126 C7 removed
//! `arbitrary_env_vars`, `cpu_limits`, `fractional_cpu`, `per_resource_stats`,
//! `persistent_lifecycle`, `host_paths_visible`, `session_label_supported` and
//! `dind`). Where a runtime cannot honour a request (builtin and
//! `--allow-docker`, fractional `--cpus`), its backend refuses the launch with
//! a typed error; that is the single enforcement point.

/// Paradigm-specific flags Layer 2 can branch on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// Arbitrary host paths can be bind-mounted.
    /// true: container; false: sandbox. Read by [`Self::squad_supported`].
    pub arbitrary_host_mounts: bool,
    /// The agent environment is declared via a kit/template rather than a
    /// locally-built image. false: container; true: sandbox. Read by the
    /// chat/exec/workflow commands to pick the option paradigm.
    pub kit_declarative: bool,
    /// The runtime keeps a local image store that can accumulate dangling
    /// images and needs reclaiming. true: container; false: sandbox, whose
    /// agent environments are declared by kit and have no image layer cache
    /// of awman's own to sweep. Read by `awman clean`.
    pub has_image_store: bool,
    /// How the runtime obtains an agent image. `Build`: container (Docker,
    /// Apple); `Import`: builtin; `Kit`: sandbox.
    ///
    /// Static by design. What a runtime *can* do is a capability; what a
    /// session *will* do for a given image (build locally, import, or warn
    /// that the source is incompatible with the local builder) depends on
    /// that session's config and the image's resolved source, and is decided
    /// per image by the preparer's `BuilderSelection`
    /// (`engine::oci::resolve`). Nothing folds session config into this
    /// value; a caller that needs the per-image answer asks the preparer.
    pub image_acquisition: ImageAcquisition,
    /// Each launch is sized and confined by its own session's
    /// `BuiltinLaunchSettings` (network policy, default vCPUs and memory),
    /// which the backend refuses to launch without. true: builtin; false:
    /// Docker, Apple, sandbox, which neither read nor validate a `builtin`
    /// block. Read by `AgentEngine::builtin_launch_settings`.
    pub per_launch_vm_settings: bool,
    /// Whether `stats()` returns measured per-agent CPU/memory. `false` means
    /// the runtime answers zeros it did not measure (Docker Sandboxes), so
    /// callers show "not reported" instead of `0.0%`. Read by
    /// `execution::default_detail` and by the agents commands that collect
    /// stats.
    pub reports_resource_stats: bool,
}

// The protected Git view (WI 0148) is reported by
// `AgentRuntimeEngine::protected_git_view`, not by a field here: it is a
// property of each backend's mount implementation and is never inferred from
// `arbitrary_host_mounts` or `read_only_workspace`.

impl Capabilities {
    /// Complete project mounts, cwd and access are supported by container backends.
    pub fn project_workspace(&self) -> bool {
        self.arbitrary_host_mounts
    }

    /// Whether squad can run tasks on this runtime.
    ///
    /// squad binds a task's persistent workspace and per-run context
    /// directories into the leader container and runs workflow setup/teardown
    /// steps against the host tree, so a runtime that cannot mount arbitrary
    /// host paths cannot host a task at all. Reading it off the capability
    /// rather than the concrete tier is what lets Layer 1 assert the same
    /// admission rule Layer 2 enforces before bootstrap (WI 0113 F-02).
    pub fn squad_supported(&self) -> bool {
        self.arbitrary_host_mounts
    }

    /// Whether the runtime can mount the session workspace read-only while
    /// keeping tmpfs /tmp, the scratch directory and the agent home writable. Every
    /// container-tier driver (Docker, Apple, builtin) honours a read-only
    /// bind mount and a writable tmpfs; the sandbox tier shares its workspace directory
    /// read-write and cannot. Read by `AgentEngine` (which refuses a
    /// read-only launch it cannot enforce) and by the worker's lease
    /// eligibility check and WSP registration (`lease_read_only`).
    pub fn read_only_workspace(&self) -> bool {
        self.arbitrary_host_mounts
    }

    /// Whether a requested `/awman/output` directory is actually mounted on
    /// this runtime (`outputs_mounted` of a command result and WSP lease
    /// result). `requested` is whether the command was given an output
    /// directory at all.
    pub fn mounts_outputs(&self, requested: bool) -> bool {
        requested && self.arbitrary_host_mounts
    }

    /// Refuse workspace exclusion plans this runtime cannot enforce (WI
    /// 0177), before any container or setup step starts. `runtime` is the
    /// engine's `runtime_name()`; it selects that runtime's explicit
    /// [`WorkspaceExclusionSupport`], which is never inferred from another
    /// flag here. A name with no entry (a remote runtime, a test double) is
    /// refused. The error names the runtime, the guest target and the
    /// reason; the host path is never exposed instead and no other runtime
    /// is tried.
    pub fn require_workspace_exclusions(
        &self,
        plans: &[crate::data::workspace::WorkspaceExclusionPlan],
        runtime: &str,
    ) -> Result<(), crate::engine::error::EngineError> {
        let support = if self.arbitrary_host_mounts {
            WorkspaceExclusionSupport::for_runtime(runtime)
        } else {
            // One persistent workspace share: no nested mount can exist.
            WorkspaceExclusionSupport::refused(SINGLE_WORKSPACE)
        };
        support.require(plans, runtime)
    }
}

/// One cell of a runtime's [`WorkspaceExclusionSupport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusionSupport {
    /// The backend renders this case and a real-runtime test has shown the
    /// host path absent, the storage private and nothing written back.
    Proven,
    /// Launches needing this case are refused, with this reason.
    Refused(&'static str),
}

/// What one runtime can enforce for `workspace.excludedDirs` and
/// `workspace.excludedFiles`. Every cell is explicit and defaults to a
/// refusal: a cell becomes [`ExclusionSupport::Proven`] only together with
/// the real-runtime evidence for that runtime, never because the backend can
/// already render the mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceExclusionSupport {
    /// An excluded directory that exists on the host, writable launch.
    pub writable_directories: ExclusionSupport,
    /// An excluded directory that exists on the host, read-only launch.
    pub read_only_directories: ExclusionSupport,
    /// An excluded directory (or one of its parents) missing on the host.
    pub missing_directories: ExclusionSupport,
    /// An excluded file, present or missing.
    pub files: ExclusionSupport,
    /// A directly requested mount strictly inside an excluded directory.
    pub nested_grants: ExclusionSupport,
}

const SINGLE_WORKSPACE: &str = "this runtime shares one persistent workspace directory and \
     cannot hide a path inside it or give it storage that ends with the container";
const NOT_QUALIFIED: &str = "private storage for an excluded directory has not been qualified \
     on this runtime by a real-runtime test, so the host directory could stay visible";
const READ_ONLY_NOT_QUALIFIED: &str = "an empty read-only replacement for an excluded directory \
     has not been qualified on this runtime";
const APPLE_READ_ONLY: &str = "this runtime's tmpfs option takes no read-only flag, so an \
     excluded directory cannot be kept read-only";
const BUILTIN_ORDER: &str = "this runtime is not known to mount a guest tmpfs after the shared \
     workspace; mounted before it, the host directory would stay visible";
const MISSING_TARGET: &str = "the path does not exist on the host and the runtime would create \
     it in the checkout to mount over it; create the directory on the host first";
const NO_FILE_ABSENCE: &str = "this runtime cannot make a single file absent inside a live \
     workspace mount without a placeholder";
const NESTED_NOT_QUALIFIED: &str = "a mount inside an excluded directory has not been \
     qualified on this runtime";

impl WorkspaceExclusionSupport {
    /// Every case refused for one reason.
    pub const fn refused(reason: &'static str) -> Self {
        let cell = ExclusionSupport::Refused(reason);
        Self {
            writable_directories: cell,
            read_only_directories: cell,
            missing_directories: cell,
            files: cell,
            nested_grants: cell,
        }
    }

    /// Docker renders each existing excluded directory as its own tmpfs
    /// mounted over the workspace bind (`docker::build_run_argv`). That
    /// rendering has not been run against a real daemon, so the directory
    /// cells stay refused.
    pub const DOCKER: Self = Self {
        writable_directories: ExclusionSupport::Refused(NOT_QUALIFIED),
        read_only_directories: ExclusionSupport::Refused(READ_ONLY_NOT_QUALIFIED),
        missing_directories: ExclusionSupport::Refused(MISSING_TARGET),
        files: ExclusionSupport::Refused(NO_FILE_ABSENCE),
        nested_grants: ExclusionSupport::Refused(NESTED_NOT_QUALIFIED),
    };

    /// Apple Containers: a guest-local tmpfs after the bind is unproven
    /// (mount order, backing) and has no read-only form.
    pub const APPLE_CONTAINERS: Self = Self {
        writable_directories: ExclusionSupport::Refused(NOT_QUALIFIED),
        read_only_directories: ExclusionSupport::Refused(APPLE_READ_ONLY),
        missing_directories: ExclusionSupport::Refused(MISSING_TARGET),
        files: ExclusionSupport::Refused(NO_FILE_ABSENCE),
        nested_grants: ExclusionSupport::Refused(NESTED_NOT_QUALIFIED),
    };

    /// Builtin microVM: the guest mounts tmpfs before the shared
    /// directories, so a tmpfs inside the workspace would be covered by it.
    pub const BUILTIN: Self = Self {
        writable_directories: ExclusionSupport::Refused(BUILTIN_ORDER),
        read_only_directories: ExclusionSupport::Refused(BUILTIN_ORDER),
        missing_directories: ExclusionSupport::Refused(MISSING_TARGET),
        files: ExclusionSupport::Refused(NO_FILE_ABSENCE),
        nested_grants: ExclusionSupport::Refused(NESTED_NOT_QUALIFIED),
    };

    /// Docker Sandboxes: one persistent workspace, no nested view.
    pub const DOCKER_SANDBOXES: Self = Self::refused(SINGLE_WORKSPACE);

    /// The support of the runtime with this `runtime_name()`. Unknown names
    /// are refused.
    pub fn for_runtime(runtime: &str) -> Self {
        match runtime {
            "docker" => Self::DOCKER,
            "apple-containers" => Self::APPLE_CONTAINERS,
            "builtin" => Self::BUILTIN,
            "docker-sbx-experimental" => Self::DOCKER_SANDBOXES,
            _ => Self::refused("this runtime declares no support for excluded workspace paths"),
        }
    }

    /// The cell that decides `target` of a mount with `access`. A directory
    /// that also carries a nested grant needs both cells.
    fn decide(
        &self,
        access: crate::data::workspace::WorkspaceAccess,
        target: &crate::data::workspace::WorkspaceExclusionTarget,
    ) -> ExclusionSupport {
        use crate::data::workspace::WorkspaceExclusionKind;
        let base = match target.kind() {
            WorkspaceExclusionKind::File => self.files,
            WorkspaceExclusionKind::Directory if !target.present() => self.missing_directories,
            WorkspaceExclusionKind::Directory if access.is_read_only() => {
                self.read_only_directories
            }
            WorkspaceExclusionKind::Directory => self.writable_directories,
        };
        let nested = target
            .exceptions()
            .iter()
            .any(|grant| grant.guest().starts_with(target.guest_target()));
        match base {
            ExclusionSupport::Proven if nested => self.nested_grants,
            cell => cell,
        }
    }

    /// `Ok` only when every target of every plan is proven on this runtime.
    pub fn require(
        &self,
        plans: &[crate::data::workspace::WorkspaceExclusionPlan],
        runtime: &str,
    ) -> Result<(), crate::engine::error::EngineError> {
        for plan in plans {
            for target in plan.targets() {
                let ExclusionSupport::Refused(reason) = self.decide(plan.access(), target) else {
                    continue;
                };
                return Err(crate::engine::error::EngineError::Config(format!(
                    "runtime {runtime} cannot enforce the workspace exclusion of {} ({} {}, \
                     {} workspace): {reason}; remove the rule from {} or choose a runtime \
                     that supports it",
                    target.guest_target().display(),
                    if target.present() {
                        "existing"
                    } else {
                        "missing"
                    },
                    target.kind().as_str(),
                    if plan.access().is_read_only() {
                        "read-only"
                    } else {
                        "writable"
                    },
                    target.kind().key(),
                )));
            }
        }
        Ok(())
    }
}

/// How a runtime obtains the image an agent runs from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageAcquisition {
    /// Built locally from a Dockerfile by the runtime (`build_image`).
    Build,
    /// Imported from an explicit, already-built source (`import_image`).
    Import,
    /// Declared by a kit or template; no image of awman's own (`ready_agent`).
    Kit,
}

#[cfg(test)]
mod workspace_exclusion_tests {
    use super::*;
    use crate::data::config::effective::ConfigLayers;
    use crate::data::config::{ConfigFile, WorkspaceConfig};
    use crate::data::workspace::{
        resolve_workspace_exclusions, WorkspaceAccess, WorkspaceExclusionDeclarations,
        WorkspaceExclusionMount, WorkspaceExclusionPlan, WorkspaceExclusionRequest,
    };

    const CONTAINER: Capabilities = Capabilities {
        arbitrary_host_mounts: true,
        kit_declarative: false,
        has_image_store: true,
        image_acquisition: ImageAcquisition::Build,
        per_launch_vm_settings: false,
        reports_resource_stats: true,
    };

    /// Repo-scope rules resolved against a fresh checkout that contains
    /// only `present/`.
    fn plans(
        dirs: &[&str],
        files: &[&str],
        access: WorkspaceAccess,
    ) -> Vec<WorkspaceExclusionPlan> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("present")).unwrap();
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
            dir.path(),
            "/workspace",
            access,
        )];
        resolve_workspace_exclusions(WorkspaceExclusionRequest {
            declarations: &declarations,
            mounts: &mounts,
            overlays: &[],
            invoking_cwd: dir.path(),
        })
        .unwrap()
        .into_plans()
    }

    const RW: WorkspaceAccess = WorkspaceAccess::ReadWrite;
    const RO: WorkspaceAccess = WorkspaceAccess::ReadOnly;

    #[test]
    fn an_empty_plan_set_is_accepted_everywhere() {
        for runtime in [
            "docker",
            "apple-containers",
            "builtin",
            "docker-sbx-experimental",
            "x",
        ] {
            CONTAINER
                .require_workspace_exclusions(&[], runtime)
                .unwrap();
        }
    }

    #[test]
    fn every_runtime_refuses_an_unproven_directory_with_runtime_path_and_reason() {
        let plans = plans(&["present"], &[], RW);
        for runtime in [
            "docker",
            "apple-containers",
            "builtin",
            "docker-sbx-experimental",
            "remote",
        ] {
            let err = CONTAINER
                .require_workspace_exclusions(&plans, runtime)
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("runtime {runtime} ")), "{err}");
            assert!(err.contains("/workspace/present"), "{err}");
            assert!(err.contains("existing directory"), "{err}");
            assert!(err.contains("workspace.excludedDirs"), "{err}");
        }
    }

    #[test]
    fn a_single_workspace_runtime_refuses_whatever_name_it_reports() {
        let sandbox = Capabilities {
            arbitrary_host_mounts: false,
            kit_declarative: true,
            ..CONTAINER
        };
        let err = sandbox
            .require_workspace_exclusions(&plans(&["present"], &[], RW), "docker")
            .unwrap_err()
            .to_string();
        assert!(err.contains("one persistent workspace"), "{err}");
    }

    /// The per-cell decision, shown with a support table that proves only
    /// writable existing directories: nothing else rides along.
    #[test]
    fn each_case_is_decided_by_its_own_cell() {
        let support = WorkspaceExclusionSupport {
            writable_directories: ExclusionSupport::Proven,
            ..WorkspaceExclusionSupport::refused("cell refused")
        };
        support.require(&plans(&["present"], &[], RW), "t").unwrap();
        for (refused, needle) in [
            (plans(&["present"], &[], RO), "read-only workspace"),
            (
                plans(&["absent/node_modules"], &[], RW),
                "missing directory",
            ),
            (plans(&[], &[".env"], RW), "missing file"),
            (
                plans(&["present"], &["present.txt"], RW),
                "/workspace/present.txt",
            ),
        ] {
            let err = support.require(&refused, "t").unwrap_err().to_string();
            assert!(err.contains(needle), "{err}");
            assert!(err.contains("cell refused"), "{err}");
        }
        let read_only = WorkspaceExclusionSupport {
            read_only_directories: ExclusionSupport::Proven,
            ..WorkspaceExclusionSupport::refused("cell refused")
        };
        read_only
            .require(&plans(&["present"], &[], RO), "t")
            .unwrap();
        read_only
            .require(&plans(&["present"], &[], RW), "t")
            .unwrap_err();
    }

    #[test]
    fn no_runtime_advertises_files_or_missing_targets() {
        for support in [
            WorkspaceExclusionSupport::DOCKER,
            WorkspaceExclusionSupport::APPLE_CONTAINERS,
            WorkspaceExclusionSupport::BUILTIN,
            WorkspaceExclusionSupport::DOCKER_SANDBOXES,
        ] {
            assert!(matches!(support.files, ExclusionSupport::Refused(_)));
            assert!(matches!(
                support.missing_directories,
                ExclusionSupport::Refused(_)
            ));
        }
    }
}
