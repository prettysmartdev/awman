//! Labels a worker reports about itself (`awman/…`). Configured labels come
//! from `workServers.<name>.labels`; server-assigned labels come from the
//! server. The three sources stay apart in [`awman_wsp::labels::WorkerLabels`].

use std::collections::BTreeMap;

use awman_wsp::labels::{LabelError, WorkerLabels, RESERVED_PREFIX};
use serde::{Deserialize, Serialize};

/// Which process hosts a worker registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerHostKind {
    Daemon,
    Tui,
}

impl WorkerHostKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::Tui => "tui",
        }
    }
}

/// 0139 runtime kinds used by reported worker labels.
///
/// The retired Docker Sandboxes spelling `sbx` is not a kind: a peer that
/// still reports it does not deserialize into any of these, and is never
/// read as another backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    Docker,
    Apple,
    Builtin,
}
impl RuntimeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Apple => "apple",
            Self::Builtin => "builtin",
        }
    }
}

impl RuntimeKind {
    /// The label kind of the backend that runs this worker's agents.
    pub const fn from_backend(kind: crate::data::config::runtime::RuntimeKind) -> Self {
        use crate::data::config::runtime::RuntimeKind as Backend;
        match kind {
            Backend::Docker => Self::Docker,
            Backend::AppleContainers => Self::Apple,
            Backend::BuiltinExperimental => Self::Builtin,
        }
    }
}

/// Facts the worker reports automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFacts {
    pub os: &'static str,
    pub arch: &'static str,
    pub version: &'static str,
    /// `docker | apple | builtin` (0139's `runtime.kind`). `None` for a
    /// runtime that is none of awman's backends: no `awman/runtime` label
    /// is reported rather than a guessed one.
    pub runtime_kind: Option<RuntimeKind>,
    pub host: WorkerHostKind,
    /// Agents with a working image.
    pub agents_with_images: Vec<String>,
    pub skills: Vec<String>,
    pub interactive_allowed: bool,
    pub headless_allowed: bool,
}

impl HostFacts {
    /// OS, architecture and version of this build.
    pub fn for_this_build(
        runtime_kind: Option<RuntimeKind>,
        host: WorkerHostKind,
        agents_with_images: Vec<String>,
        interactive_allowed: bool,
        headless_allowed: bool,
    ) -> Self {
        Self {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            version: env!("CARGO_PKG_VERSION"),
            runtime_kind,
            host,
            agents_with_images,
            skills: Vec::new(),
            interactive_allowed,
            headless_allowed,
        }
    }

    pub fn with_skills(mut self, skills: Vec<String>) -> Self {
        self.skills = skills;
        self
    }

    /// Every reported label, each under `awman/`.
    pub fn reported_labels(&self) -> BTreeMap<String, String> {
        let mut labels = BTreeMap::new();
        let mut put = |k: String, v: &str| {
            labels.insert(format!("{RESERVED_PREFIX}{k}"), v.to_owned());
        };
        put("os".into(), self.os);
        put("arch".into(), self.arch);
        put("version".into(), self.version);
        if let Some(kind) = self.runtime_kind {
            put("runtime".into(), kind.as_str());
        }
        put("host".into(), self.host.as_str());
        for agent in &self.agents_with_images {
            // Agent names allow characters label keys do not (such as `_`).
            // Such an agent is left unreported rather than failing every
            // registration with an invalid key.
            let key = format!("agent.{}", agent.to_ascii_lowercase());
            if awman_wsp::labels::validate_key(&format!("{RESERVED_PREFIX}{key}")).is_ok() {
                put(key, "true");
            }
        }
        if self.interactive_allowed {
            put("interaction.interactive".into(), "true");
        }
        if self.headless_allowed {
            put("interaction.headless".into(), "true");
        }
        for name in &self.skills {
            if let Some((key, value)) = awman_wsp::labels::skill_label(name) {
                labels.insert(key, value);
            }
        }
        labels
    }

    /// Reported plus configured labels; configured `awman/` keys are refused.
    pub fn worker_labels(
        &self,
        configured: &BTreeMap<String, String>,
    ) -> Result<WorkerLabels, LabelError> {
        WorkerLabels::new(self.reported_labels(), configured.clone())
    }
}

#[cfg(test)]
mod lease_skill_tests {
    use super::*;

    #[test]
    fn reviewed_skills_have_reserved_labels_and_invalid_label_keys_are_omitted() {
        let facts = HostFacts::for_this_build(
            Some(RuntimeKind::Docker),
            WorkerHostKind::Daemon,
            vec![],
            false,
            true,
        )
        .with_skills(vec![
            "team-planner".into(),
            "awman/plan".into(),
            "BAD_NAME".into(),
        ]);
        let labels = facts.reported_labels();
        assert_eq!(
            labels.get("awman/skill.team-planner").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            labels.get("awman/skill.awman.plan").map(String::as_str),
            Some("true")
        );
        assert!(!labels.contains_key("awman/skill.BAD_NAME"));
    }
}

#[cfg(test)]
mod runtime_label_tests {
    use super::*;
    use crate::data::config::runtime::RuntimeKind as Backend;

    #[test]
    fn every_backend_has_its_own_label_and_the_retired_sbx_spelling_is_no_kind() {
        for (backend, label) in [
            (Backend::Docker, "docker"),
            (Backend::AppleContainers, "apple"),
            (Backend::BuiltinExperimental, "builtin"),
        ] {
            assert_eq!(RuntimeKind::from_backend(backend).as_str(), label);
        }
        // A peer still reporting the removed Docker Sandboxes kind reads as
        // unknown: an error, never a panic and never another backend.
        for retired in ["sbx", "docker-sbx-experimental", "sandbox"] {
            assert!(serde_json::from_value::<RuntimeKind>(serde_json::json!(retired)).is_err());
        }
    }

    #[test]
    fn an_unknown_runtime_reports_no_runtime_label_rather_than_a_guess() {
        let facts = HostFacts::for_this_build(None, WorkerHostKind::Tui, vec![], true, true);
        assert!(!facts.reported_labels().contains_key("awman/runtime"));
        let facts = HostFacts::for_this_build(
            Some(RuntimeKind::Builtin),
            WorkerHostKind::Tui,
            vec![],
            true,
            true,
        );
        assert_eq!(
            facts
                .reported_labels()
                .get("awman/runtime")
                .map(String::as_str),
            Some("builtin")
        );
    }
}
