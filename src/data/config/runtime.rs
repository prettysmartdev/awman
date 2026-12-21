//! `runtime` section: which container runtime agents run in, and the images
//! they run.

use serde::{Deserialize, Serialize};

use crate::data::config::builtin_runtime::BuiltinRuntimeConfig;

/// The `runtime` block.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RuntimeSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin: Option<BuiltinRuntimeConfig>,
}

/// Which agent runtime the user selected (`runtime.kind`).
///
/// `builtin` is experimental; that maturity is stated in the docs and in
/// `awman config show`, never in the value. The removed Docker Sandboxes
/// spellings ([`RETIRED_RUNTIME_SPELLINGS`]) are not variants: every config
/// source refuses them with [`sbx_removal_hint`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSelection {
    /// The local Docker daemon, driven through the `docker` CLI. The default.
    #[default]
    Docker,
    /// Apple Containers, driven through the `container` CLI (macOS only).
    #[serde(rename = "apple")]
    AppleContainers,
    /// The microVM runtime embedded in the awman executable (experimental;
    /// released for macOS on Apple Silicon only).
    #[serde(rename = "builtin")]
    BuiltinExperimental,
}

/// The new name of [`RuntimeSelection`] (`runtime.kind`).
pub type RuntimeKind = RuntimeSelection;

/// The release that removed the Docker Sandboxes runtime. The one place the
/// version is spelled: finalize it against the first release that ships the
/// removal.
pub const SBX_REMOVED_IN: &str = "v0.16.0";

/// Both spellings the removed Docker Sandboxes runtime was selected by: the
/// last one (`sbx`) and the pre-0139 one (`docker-sbx-experimental`).
pub const RETIRED_RUNTIME_SPELLINGS: [&str; 2] = ["sbx", "docker-sbx-experimental"];

/// The user guide that states each runtime's host requirements.
pub const RUNTIME_GUIDE: &str = "docs/11-runtimes.md";

/// Whether `value` (trimmed) spells the removed Docker Sandboxes runtime.
/// Such a value is never selectable and never mapped to another runtime.
pub fn is_retired_runtime(value: &str) -> bool {
    RETIRED_RUNTIME_SPELLINGS.contains(&value.trim())
}

/// The removal message both retired spellings produce, from every config
/// source. The caller's error names the source and the key.
pub fn sbx_removal_hint() -> String {
    format!(
        "The Docker Sandboxes runtime (sbx) was removed in {SBX_REMOVED_IN}. For microVM \
         isolation on a supported host, select builtin: `awman config set runtime.kind \
         builtin --global`. See {RUNTIME_GUIDE} for builtin's host requirements (macOS on \
         Apple Silicon, or Linux x86_64 GNU with KVM)."
    )
}

/// The whole refusal for a retired `runtime.kind` value: the key (with its
/// source when it is an environment variable), the value, and
/// [`sbx_removal_hint`], identical for every source. An environment value
/// also says it must be cleared: the variable overrides every file, so
/// repairing a file alone would not make a launch possible.
pub fn retired_runtime_message(path: &str, value: &str, env_var: Option<&str>) -> String {
    match env_var {
        None => format!(
            "invalid value for `{path}`: \"{value}\" is no longer a runtime. {}",
            sbx_removal_hint()
        ),
        Some(var) => format!(
            "invalid value for `{path}` (from {var}): \"{value}\" is no longer a runtime. {} \
             Clear {var}: the environment overrides every config file.",
            sbx_removal_hint()
        ),
    }
}

/// A `runtime.kind` value that names no known runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownRuntimeValue(pub String);

impl RuntimeSelection {
    /// Every selectable runtime, in the order the valid values are listed.
    pub const ALL: &'static [RuntimeSelection] = &[
        Self::Docker,
        Self::AppleContainers,
        Self::BuiltinExperimental,
    ];

    /// Interpret a `runtime.kind` spelling. `None` or blank → `Docker`; an
    /// unknown value is an error, never a silent fall back.
    pub fn parse(raw: Option<&str>) -> Result<Self, UnknownRuntimeValue> {
        let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::Docker);
        };
        Self::ALL
            .iter()
            .copied()
            .find(|selection| selection.as_str() == value)
            .ok_or_else(|| UnknownRuntimeValue(value.to_string()))
    }

    /// The config spelling of this runtime.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::AppleContainers => "apple",
            Self::BuiltinExperimental => "builtin",
        }
    }

    /// Whether the runtime is experimental (`builtin`).
    pub const fn is_experimental(self) -> bool {
        matches!(self, Self::BuiltinExperimental)
    }

    /// A pointer for a value that is close to a real runtime name. The
    /// pre-0139 spellings name their replacement; both spellings of the
    /// removed Docker Sandboxes runtime get the same removal hint.
    pub fn hint_for(value: &str) -> Option<String> {
        match value {
            "apple-containers" => Some("runtime.kind is now \"apple\"".into()),
            "builtin-experimental" => Some("runtime.kind is now \"builtin\"".into()),
            retired if is_retired_runtime(retired) => Some(sbx_removal_hint()),
            _ => None,
        }
    }

    /// The machine name the runtime engine reports for this backend
    /// (`AgentRuntimeEngine::runtime_name`). It differs from the config
    /// spelling for Apple Containers.
    pub const fn engine_name(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::AppleContainers => "apple-containers",
            Self::BuiltinExperimental => "builtin",
        }
    }

    /// The backend a runtime engine's machine name identifies. `None` for a
    /// name no backend reports (including the removed
    /// `docker-sbx-experimental`); an unknown name never becomes Docker.
    pub fn from_engine_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|selection| selection.engine_name() == name)
    }

    /// How this backend isolates an agent. A fact about the backend, not its
    /// capability tier: builtin is container-tier and still a microVM.
    pub const fn isolation(self) -> RuntimeIsolation {
        match self {
            Self::Docker | Self::AppleContainers => RuntimeIsolation::Containerized,
            Self::BuiltinExperimental => RuntimeIsolation::Microvm,
        }
    }

    /// Every valid spelling, comma-separated, for error messages.
    pub fn valid_values() -> String {
        Self::ALL
            .iter()
            .map(|selection| selection.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl std::fmt::Display for RuntimeSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The kind of isolation an agent runs in, as every frontend words it.
///
/// Derived only from the backend that ran the launch
/// ([`RuntimeSelection::isolation`]). ACP is a transport, never an isolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeIsolation {
    /// A Docker or Apple container.
    Containerized,
    /// The builtin runtime's microVM.
    Microvm,
}

impl RuntimeIsolation {
    /// The word shown beside an agent's name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Containerized => "containerized",
            Self::Microvm => "microvm",
        }
    }
}

impl std::fmt::Display for RuntimeIsolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
