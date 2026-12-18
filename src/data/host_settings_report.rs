//! Bounded metadata estimates and typed host-settings budget failures.
use crate::data::config::host_settings::{HostCopyPolicy, PolicySource};
use serde::{Deserialize, Serialize};

pub const HOST_SETTINGS_BUDGET_EXCEEDED: &str = "host_settings_budget_exceeded";
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetDimension {
    Bytes,
    Entries,
}

impl BudgetDimension {
    pub fn maximum(self) -> u64 {
        match self {
            Self::Bytes => HostCopyPolicy::MAX_BYTES,
            Self::Entries => HostCopyPolicy::MAX_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSettingsBudgetExceeded {
    pub agent: String,
    pub root: String,
    pub dimension: BudgetDimension,
    pub limit: u64,
    pub limit_key: String,
    pub limit_source: PolicySource,
    pub observed_bytes: u64,
    pub observed_entries: u64,
    pub observations_complete: bool,
    /// Counting stopped here; this need not be the largest contributor.
    pub crossing_path: String,
    pub policy: HostCopyPolicy,
}
impl std::fmt::Display for HostSettingsBudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let dimension = match self.dimension {
            BudgetDimension::Bytes => "bytes",
            BudgetDimension::Entries => "entries",
        };
        write!(f, "{} host settings ({}) exceed the copy limit of {} {dimension} ({}, {}). awman refuses a partial copy. Counting stopped at {} (not necessarily the largest contributor).", self.agent, display_path(&self.root), self.limit, self.limit_key, self.limit_source, display_path(&self.crossing_path))
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeRowKind {
    File,
    Directory,
    Other,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeRow {
    pub path: String,
    pub kind: SizeRowKind,
    pub bytes: u64,
    pub entries: u64,
    pub complete: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InventoryStop {
    Entries,
    Depth,
    Deadline,
    Cancelled,
    Unreadable,
    Unsupported,
}
/// One non-overlapping directory level. Largest files are a separate view,
/// never added to row totals. Even a complete result estimates a later copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeInventory {
    pub path: String,
    pub rows: Vec<SizeRow>,
    pub rows_omitted: u64,
    pub largest_files: Vec<SizeRow>,
    pub total_bytes: u64,
    pub total_entries: u64,
    pub complete: bool,
    pub stopped: Option<InventoryStop>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InventoryBounds {
    pub max_entries: usize,
    pub max_depth: usize,
    pub max_rows: usize,
    pub max_files: usize,
    pub deadline: std::time::Duration,
}
impl InventoryBounds {
    pub const INTERACTIVE: Self = Self {
        max_entries: 200_000,
        max_depth: 64,
        max_rows: 50,
        max_files: 10,
        deadline: std::time::Duration::from_secs(5),
    };
    pub const UNATTENDED: Self = Self {
        max_entries: 50_000,
        max_depth: 64,
        max_rows: 20,
        max_files: 5,
        deadline: std::time::Duration::from_secs(2),
    };
}
/// A host settings copy over its budget that nobody could decide about
/// (`--headless`, `--json`, the API, workers, squad runs, queued jobs).
/// Built by `launch::host_settings_recovery`; the message is the one refusal
/// sentence every frontend prints (cli.md "Host settings copy budgets").
#[derive(Debug, Clone)]
pub struct HostSettingsBudgetFailure {
    pub message: String,
    pub report: HostSettingsBudgetExceeded,
    /// A bounded (`InventoryBounds::UNATTENDED`) size inventory of the
    /// settings root, when one could be taken.
    pub inventory: Option<SizeInventory>,
    pub remediation: HostSettingsRemediation,
}

/// Commands that resolve a host-settings budget failure without a prompt.
/// Each is an argv generated from the active command path and the effective
/// agent only: never a prompt, a secret, an environment value or a file's
/// content.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostSettingsRemediation {
    /// Re-run with a larger finite limit, empty at the maximum.
    pub raise_limit: Vec<String>,
    /// Re-run leaving a path out; `<path>` is a literal placeholder.
    pub exclude: Vec<String>,
    /// Save the larger limit, or a reviewed exclusion list at the maximum.
    pub save: Vec<String>,
}

impl HostSettingsBudgetFailure {
    /// The shared CLI, relay and API details object.
    pub fn details(&self) -> Option<serde_json::Value> {
        let mut value = serde_json::to_value(&self.report).ok()?;
        let object = value.as_object_mut()?;
        // The wire form of the policy (cli.md): values with their
        // layers, flat.
        let policy = &self.report.policy;
        object.insert(
            "policy".into(),
            serde_json::json!({
                "max_bytes": policy.max_bytes().value,
                "max_bytes_source": policy.max_bytes().source,
                "max_entries": policy.max_entries().value,
                "max_entries_source": policy.max_entries().source,
                "exclude": policy.exclude().value,
                "exclude_source": policy.exclude().source,
            }),
        );
        if let Some(inventory) = &self.inventory {
            object.insert("inventory".into(), serde_json::to_value(inventory).ok()?);
        }
        object.insert(
            "remediation".into(),
            serde_json::to_value(&self.remediation).ok()?,
        );
        Some(value)
    }
}

pub fn display_size(bytes: u64) -> String {
    for (unit, factor) in [
        ("GiB", 1u64 << 30),
        ("MiB", 1u64 << 20),
        ("KiB", 1u64 << 10),
    ] {
        if bytes >= factor {
            return format!("{:.1} {unit}", bytes as f64 / factor as f64);
        }
    }
    format!("{bytes} B")
}
pub fn display_path(path: &str) -> String {
    format!(
        "~/{}",
        path.chars()
            .map(|ch| if ch.is_control() { '\u{fffd}' } else { ch })
            .collect::<String>()
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn safe_rendering_and_source_names() {
        assert_eq!(display_path("a\n\u{1b}b"), "~/a��b");
        assert_eq!(display_size(35_022_438), "33.4 MiB");
        assert_eq!(
            serde_json::to_value(PolicySource::Config(
                crate::data::config::effective::Layer::Repo
            ))
            .unwrap(),
            "repo"
        );
    }
}
