//! `Capabilities` — static description of what an `AgentRuntimeEngine` can do.
//!
//! Layer 2 reads these flags instead of matching on concrete runtime types.
//!
//! Every flag here has a production reader. A flag that no decision branches
//! on is deleted rather than kept as documentation (WI 0126 C7 removed
//! `arbitrary_env_vars`, `cpu_limits`, `fractional_cpu`, `per_resource_stats`,
//! `persistent_lifecycle`, `host_paths_visible`, `session_label_supported` and
//! `dind`; WI 0157 removed the flags that only distinguished a retired
//! runtime: `arbitrary_host_mounts`, `kit_declarative`,
//! `has_image_store` and `reports_resource_stats`). Every remaining backend
//! (Docker, Apple Containers, builtin) bind-mounts the project workspace,
//! honours a read-only workspace, keeps a local image store and measures
//! per-agent stats; a stats probe that fails is still "not reported", never
//! zero. Where a runtime cannot honour a request (builtin and
//! `--allow-docker`, fractional `--cpus`), its backend refuses the launch with
//! a typed error; that is the single enforcement point.

/// Backend-specific flags Layer 2 can branch on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// How the runtime obtains an agent image. `Build`: Docker, Apple;
    /// `Import`: builtin.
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
    /// Docker and Apple, which neither read nor validate a `builtin` block.
    /// Read by `AgentEngine::builtin_launch_settings`.
    pub per_launch_vm_settings: bool,
}

// The protected Git view (WI 0148) is reported by
// `AgentRuntimeEngine::protected_git_view`, not by a field here: it is a
// property of each backend's mount implementation.

/// How a runtime obtains the image an agent runs from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageAcquisition {
    /// Built locally from a Dockerfile by the runtime (`build_image`).
    Build,
    /// Imported from an explicit, already-built source (`import_image`).
    Import,
}
