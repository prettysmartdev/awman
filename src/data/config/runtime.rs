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
/// `sbx` and `builtin` are experimental; that maturity is stated in the docs
/// and in `awman config show`, never in the value.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSelection {
    /// The local Docker daemon, driven through the `docker` CLI. The default.
    #[default]
    Docker,
    /// Apple Containers, driven through the `container` CLI (macOS only).
    #[serde(rename = "apple")]
    AppleContainers,
    /// Docker Sandboxes, driven through the `sbx` CLI (experimental).
    #[serde(rename = "sbx")]
    DockerSbxExperimental,
    /// The microVM runtime embedded in the awman executable (experimental;
    /// released for macOS on Apple Silicon only).
    #[serde(rename = "builtin")]
    BuiltinExperimental,
}

/// The new name of [`RuntimeSelection`] (`runtime.kind`).
pub type RuntimeKind = RuntimeSelection;

/// A `runtime.kind` value that names no known runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownRuntimeValue(pub String);

impl RuntimeSelection {
    /// Every selectable runtime, in the order the valid values are listed.
    pub const ALL: &'static [RuntimeSelection] = &[
        Self::Docker,
        Self::AppleContainers,
        Self::DockerSbxExperimental,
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
            Self::DockerSbxExperimental => "sbx",
            Self::BuiltinExperimental => "builtin",
        }
    }

    /// Whether the runtime is experimental (`sbx`, `builtin`).
    pub const fn is_experimental(self) -> bool {
        matches!(
            self,
            Self::DockerSbxExperimental | Self::BuiltinExperimental
        )
    }

    /// A pointer for a value that is close to a real runtime name. The
    /// pre-0139 spellings name their replacement.
    pub fn hint_for(value: &str) -> Option<&'static str> {
        match value {
            "apple-containers" => Some("runtime.kind is now \"apple\""),
            "docker-sbx-experimental" => Some("runtime.kind is now \"sbx\""),
            "builtin-experimental" => Some("runtime.kind is now \"builtin\""),
            _ => None,
        }
    }

    /// The machine name the runtime engine reports for this backend
    /// (`AgentRuntimeEngine::runtime_name`). It differs from the config
    /// spelling for Apple Containers and Docker Sandboxes.
    pub const fn engine_name(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::AppleContainers => "apple-containers",
            Self::DockerSbxExperimental => "docker-sbx-experimental",
            Self::BuiltinExperimental => "builtin",
        }
    }

    /// The backend a runtime engine's machine name identifies. `None` for a
    /// name no backend reports; an unknown name never becomes Docker.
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
            Self::DockerSbxExperimental => RuntimeIsolation::Sandboxed,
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
    /// A Docker Sandboxes (`sbx`) sandbox.
    Sandboxed,
    /// The builtin runtime's microVM.
    Microvm,
}

impl RuntimeIsolation {
    /// The word shown beside an agent's name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Containerized => "containerized",
            Self::Sandboxed => "sandboxed",
            Self::Microvm => "microvm",
        }
    }
}

impl std::fmt::Display for RuntimeIsolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
