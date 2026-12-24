//! What one agent-window launch is: its identity, what runs in it, where it
//! runs and how awman talks to it.
//!
//! Layer 2 resolves these facts once, when it launches or attaches to an
//! execution, and publishes the same value to every consumer (the local TUI,
//! the daemon relay, a remote viewer). A consumer formats them; it never
//! resolves an agent or a runtime itself and never fills a gap from an earlier
//! launch, from its own configuration or with a default.
//!
//! Every fact that a producer may not have is optional or has an `Unknown`
//! value, and stays unknown across the wire. A value this build does not
//! recognise (a peer newer than this one) reads as unknown instead of failing
//! the frame that carries it.

use serde::{Deserialize, Deserializer, Serialize};

use crate::data::config::agents::LaunchMode;
use crate::data::config::runtime::{RuntimeIsolation, RuntimeKind};
use crate::data::session::AgentName;

/// Identity of one launch into an agent window.
///
/// A window is reused across launches (sequential workflow steps, a retry of
/// the same step name), so updates are matched to the launch, not the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LaunchId(pub uuid::Uuid);

impl LaunchId {
    /// A fresh identity for a new launch.
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}

impl Default for LaunchId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for LaunchId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The agent a launch runs: the name it was selected and configured under.
/// A custom agent keeps its own name; it is never renamed to the executable
/// it wraps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentIdentity {
    pub name: AgentName,
    /// The model the launch resolved, when one was chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// What runs in the window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaunchSubject {
    /// The producer did not say (an older peer, or metadata not yet known).
    #[default]
    Unknown,
    /// An agent.
    Agent(AgentIdentity),
    /// A workflow setup or teardown step. No agent runs; the step's own title
    /// names the window.
    Phase { title: String },
}

impl LaunchSubject {
    /// The subject for an agent known only by a recorded name (a terminal
    /// record, an older snapshot). A name that is not an agent name, such as
    /// an empty string or a placeholder, is unknown.
    pub fn recorded_agent(name: &str, model: Option<String>) -> Self {
        match AgentName::new(name) {
            Ok(name) => Self::Agent(AgentIdentity { name, model }),
            Err(_) => Self::Unknown,
        }
    }

    /// The agent, when one runs.
    pub fn agent(&self) -> Option<&AgentIdentity> {
        match self {
            Self::Agent(agent) => Some(agent),
            Self::Unknown | Self::Phase { .. } => None,
        }
    }

    /// What to call the window: the agent's name or the phase step's title.
    /// `None` when unknown, so a presenter shows its own placeholder.
    pub fn label(&self) -> Option<&str> {
        match self {
            Self::Unknown => None,
            Self::Agent(agent) => Some(agent.name.as_str()),
            Self::Phase { title } => Some(title),
        }
    }
}

/// What Layer 2 resolved about one launch, before it has an identity: the
/// value a command hands its frontend at the point it knows the agent (or
/// phase step), the transport and the runtime it is about to run on.
///
/// The default is "nothing known".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchFacts {
    #[serde(default, deserialize_with = "known_or_default")]
    pub subject: LaunchSubject,
    /// The backend the launch runs in; `None` when the producer did not say.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "known_or_default"
    )]
    pub runtime: Option<RuntimeKind>,
    /// How awman talks to the agent process. Separate from `runtime`: ACP is
    /// a transport, not an isolation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "known_or_default"
    )]
    pub transport: Option<LaunchMode>,
    /// The workflow step this launch runs, when it is a workflow step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
}

impl LaunchFacts {
    /// An agent launch, under the name it was resolved as. Chain
    /// [`on_runtime`](Self::on_runtime), [`via`](Self::via) and
    /// [`for_step`](Self::for_step) for the rest of what the producer knows.
    pub fn agent(name: AgentName, model: Option<String>) -> Self {
        Self {
            subject: LaunchSubject::Agent(AgentIdentity { name, model }),
            ..Self::default()
        }
    }

    /// A workflow setup or teardown step: no agent, the step's own title.
    pub fn phase(title: impl Into<String>) -> Self {
        Self {
            subject: LaunchSubject::Phase {
                title: title.into(),
            },
            ..Self::default()
        }
    }

    /// A workflow setup or teardown step, titled `[<Kind>] <description>`
    /// (the description is the one `on_phase_step_started` carries).
    pub fn phase_step(kind: crate::data::workflow_state::PhaseKind, description: &str) -> Self {
        Self::phase(format!("[{}] {description}", kind.label()))
    }

    /// The backend the launch runs in, as the runtime reported it.
    pub fn on_runtime(mut self, runtime: Option<RuntimeKind>) -> Self {
        self.runtime = runtime;
        self
    }

    /// How awman talks to the agent process.
    pub fn via(mut self, transport: LaunchMode) -> Self {
        self.transport = Some(transport);
        self
    }

    /// The workflow step (or leader/repair role) the launch runs.
    pub fn for_step(mut self, step: impl Into<String>) -> Self {
        self.step = Some(step.into());
        self
    }

    /// How the launch is isolated, when its runtime is known.
    pub fn isolation(&self) -> Option<RuntimeIsolation> {
        self.runtime.map(RuntimeKind::isolation)
    }

    /// Whether the launch is known to use ACP.
    pub fn is_acp(&self) -> bool {
        self.transport == Some(LaunchMode::Acp)
    }
}

/// One launch as every consumer sees it: its identity and its facts.
///
/// The launch's owner assigns the identity when it binds the facts to the
/// launch's I/O; later updates for the launch quote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchMetadata {
    pub launch_id: LaunchId,
    #[serde(flatten)]
    pub facts: LaunchFacts,
}

impl LaunchMetadata {
    pub fn new(launch_id: LaunchId, facts: LaunchFacts) -> Self {
        Self { launch_id, facts }
    }

    /// A launch about which nothing but its identity is known yet.
    pub fn unknown(launch_id: LaunchId) -> Self {
        Self::new(launch_id, LaunchFacts::default())
    }
}

/// Read a value, or its default when this build does not recognise it.
///
/// Also used for launch facts carried on other wire records (a terminal
/// record's runtime), so one new enum value on a newer peer never fails the
/// frame that carries it.
pub fn known_or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "0a0b0c0d-0000-4000-8000-000000000001";

    fn id() -> LaunchId {
        LaunchId(uuid::Uuid::parse_str(ID).unwrap())
    }

    #[test]
    fn each_backend_has_one_isolation_label() {
        let cases = [
            (RuntimeKind::Docker, "containerized"),
            (RuntimeKind::AppleContainers, "containerized"),
            (RuntimeKind::BuiltinExperimental, "microvm"),
        ];
        assert_eq!(cases.len(), RuntimeKind::ALL.len());
        for (runtime, label) in cases {
            let launch = LaunchFacts {
                runtime: Some(runtime),
                ..LaunchFacts::default()
            };
            assert_eq!(launch.isolation().map(|i| i.as_str()), Some(label));
            assert_eq!(runtime.isolation().to_string(), label);
        }
    }

    #[test]
    fn engine_names_round_trip_and_unknown_names_have_no_backend() {
        for runtime in RuntimeKind::ALL {
            assert_eq!(
                RuntimeKind::from_engine_name(runtime.engine_name()),
                Some(*runtime)
            );
        }
        // Config spellings, test doubles and the removed Docker Sandboxes
        // engine name are not engine names of any backend.
        for name in [
            "",
            "apple",
            "sbx",
            "docker-sbx-experimental",
            "test",
            "Docker",
            "docker ",
        ] {
            assert_eq!(RuntimeKind::from_engine_name(name), None, "{name:?}");
        }
    }

    #[test]
    fn an_unknown_runtime_has_no_isolation_label() {
        let launch = LaunchFacts::default();
        assert_eq!(launch.isolation(), None);
        assert_eq!(launch.subject.label(), None);
        assert!(!launch.is_acp());
    }

    #[test]
    fn acp_is_a_transport_and_leaves_the_isolation_alone() {
        let launch = LaunchFacts {
            runtime: Some(RuntimeKind::BuiltinExperimental),
            transport: Some(LaunchMode::Acp),
            ..LaunchFacts::default()
        };
        assert!(launch.is_acp());
        assert_eq!(launch.isolation(), Some(RuntimeIsolation::Microvm));
    }

    #[test]
    fn the_label_is_the_agent_name_or_the_phase_title() {
        let agent = LaunchSubject::recorded_agent("my-reviewer", Some("opus".into()));
        assert_eq!(agent.label(), Some("my-reviewer"));
        assert_eq!(agent.agent().and_then(|a| a.model.as_deref()), Some("opus"));
        let phase = LaunchSubject::Phase {
            title: "install deps".into(),
        };
        assert_eq!(phase.label(), Some("install deps"));
        assert_eq!(phase.agent(), None);
    }

    #[test]
    fn a_recorded_name_that_is_not_an_agent_name_is_unknown() {
        for name in ["", "attached agent", "Agent!", " "] {
            assert_eq!(
                LaunchSubject::recorded_agent(name, None),
                LaunchSubject::Unknown,
                "{name:?}"
            );
        }
    }

    #[test]
    fn the_wire_form_omits_what_is_unknown() {
        assert_eq!(
            serde_json::to_value(LaunchMetadata::unknown(id())).unwrap(),
            json!({ "launch_id": ID, "subject": { "kind": "unknown" } })
        );
        let full = LaunchMetadata::new(
            id(),
            LaunchFacts {
                subject: LaunchSubject::recorded_agent("claude", None),
                runtime: Some(RuntimeKind::BuiltinExperimental),
                transport: Some(LaunchMode::Acp),
                step: Some("review".into()),
            },
        );
        let wire = serde_json::to_value(&full).unwrap();
        assert_eq!(
            wire,
            json!({
                "launch_id": ID,
                "subject": { "kind": "agent", "name": "claude" },
                "runtime": "builtin",
                "transport": "acp",
                "step": "review",
            })
        );
        assert_eq!(
            serde_json::from_value::<LaunchMetadata>(wire).unwrap(),
            full
        );
    }

    #[test]
    fn missing_and_unrecognised_facts_read_as_unknown() {
        let cases = [
            json!({ "launch_id": ID }),
            json!({ "launch_id": ID, "runtime": null, "transport": null }),
            json!({
                "launch_id": ID,
                "subject": { "kind": "swarm", "size": 3 },
                "runtime": "firecracker",
                "transport": "grpc",
                "later_field": true,
            }),
            json!({ "launch_id": ID, "subject": { "kind": "agent" }, "runtime": 7 }),
            // A launch an older awman recorded on the removed Docker
            // Sandboxes runtime stays readable; its runtime is unknown,
            // never another backend.
            json!({ "launch_id": ID, "runtime": "sbx" }),
            json!({ "launch_id": ID, "runtime": "docker-sbx-experimental" }),
        ];
        for wire in cases {
            let launch: LaunchMetadata = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(launch, LaunchMetadata::unknown(id()), "{wire}");
        }
    }

    #[test]
    fn producers_build_facts_from_what_they_resolved() {
        let agent = LaunchFacts::agent(AgentName::new("my-reviewer").unwrap(), Some("opus".into()))
            .on_runtime(Some(RuntimeKind::BuiltinExperimental))
            .via(LaunchMode::Stdio)
            .for_step("review");
        assert_eq!(agent.subject.label(), Some("my-reviewer"));
        assert_eq!(agent.isolation(), Some(RuntimeIsolation::Microvm));
        assert_eq!(agent.step.as_deref(), Some("review"));
        assert!(!agent.is_acp());
        let phase = LaunchFacts::phase("[Setup] install").on_runtime(None);
        assert_eq!(phase.subject.label(), Some("[Setup] install"));
        assert_eq!(phase.subject.agent(), None);
        assert_eq!(phase.runtime, None);
    }

    #[test]
    fn a_slot_snapshot_carries_its_launch_and_derives_the_legacy_fields_from_it() {
        use crate::data::instance_snapshot::{SlotId, SlotSnapshot};
        let launch = LaunchMetadata::new(
            id(),
            LaunchFacts::agent(AgentName::new("codex").unwrap(), Some("gpt-5".into()))
                .on_runtime(Some(RuntimeKind::BuiltinExperimental))
                .for_step("review"),
        );
        let slot =
            SlotSnapshot::for_launch(SlotId(uuid::Uuid::new_v4()), launch.clone(), None, false);
        assert_eq!(slot.launch_metadata(), launch);
        assert_eq!(
            (
                slot.step_name.as_str(),
                slot.agent_display_name.as_str(),
                slot.model.as_deref()
            ),
            ("review", "codex", Some("gpt-5"))
        );
        // No selectable runtime is sandboxed: the legacy bool stays false.
        assert!(!slot.sandboxed);
        let phase = SlotSnapshot::for_launch(
            SlotId(id().0),
            LaunchMetadata::new(id(), LaunchFacts::phase("[setup] install")),
            None,
            false,
        );
        assert_eq!(phase.phase_step_title.as_deref(), Some("[setup] install"));
        assert_eq!(
            phase.step_name, "[setup] install",
            "older viewers title by it"
        );
        assert!(!phase.sandboxed);
        // The wire round trip keeps the launch.
        let wire = serde_json::to_value(&slot).unwrap();
        let read: SlotSnapshot = serde_json::from_value(wire).unwrap();
        assert_eq!(read.launch_metadata(), launch);
    }

    #[test]
    fn an_older_daemons_slot_keeps_only_its_own_name_and_an_unknown_runtime() {
        use crate::data::instance_snapshot::{SlotId, SlotSnapshot};
        let mut slot =
            SlotSnapshot::for_launch(SlotId(id().0), LaunchMetadata::unknown(id()), None, false);
        let mut wire = serde_json::to_value(&slot).unwrap();
        let object = wire.as_object_mut().unwrap();
        object.remove("launch");
        object.insert("agent_display_name".into(), json!("claude"));
        object.insert("sandboxed".into(), json!(false));
        slot = serde_json::from_value(wire.clone()).unwrap();
        let read = slot.launch_metadata();
        assert_eq!(read.launch_id, id());
        assert_eq!(read.facts.subject.label(), Some("claude"));
        assert_eq!(
            read.facts.runtime, None,
            "`sandboxed: false` names no backend"
        );
        // A placeholder name is not an agent; `sandboxed` may be absent.
        let object = wire.as_object_mut().unwrap();
        object.insert("agent_display_name".into(), json!("attached agent"));
        object.remove("sandboxed");
        let slot: SlotSnapshot = serde_json::from_value(wire).unwrap();
        assert_eq!(slot.launch_metadata().facts, LaunchFacts::default());
    }

    #[test]
    fn a_terminal_record_supplies_its_own_launch_facts() {
        use crate::data::terminal::{TerminalOwner, TerminalRecord, TerminalState};
        let source = crate::data::execution_event::EventSource::step(
            crate::data::execution_event::EventSourcePhase::Main,
            "build",
            0,
        );
        let record = TerminalRecord {
            credential_updates: None,
            automation: None,
            id: crate::data::ids::TerminalId::new(),
            owner_id: TerminalOwner::Tab(crate::data::ids::TabId::new()),
            feature: crate::data::daemon_state::FeatureName::Engine,
            source: Some(source),
            agent: "my-reviewer".into(),
            model: Some("opus".into()),
            runtime: Some(RuntimeKind::BuiltinExperimental),
            launch: None,
            attempt: 1,
            cols: 80,
            rows: 24,
            state: TerminalState::Open,
            exit_code: None,
            created_at: awman_time::Utc::now(),
            allow_remote_input: false,
        };
        let facts = record.launch_facts();
        assert_eq!(facts.subject.label(), Some("my-reviewer"));
        assert_eq!(facts.runtime, Some(RuntimeKind::BuiltinExperimental));
        assert_eq!(facts.step.as_deref(), Some("build"));
        let wire = serde_json::to_value(&record).unwrap();
        assert_eq!(wire["runtime"], json!("builtin"));
        // An older daemon (no runtime) and a newer one (an unknown runtime)
        // both read as unknown, never as the viewer's runtime.
        for runtime in [None, Some(json!("firecracker"))] {
            let mut wire = wire.clone();
            match runtime {
                Some(value) => wire["runtime"] = value,
                None => {
                    wire.as_object_mut().unwrap().remove("runtime");
                }
            }
            let parsed: TerminalRecord = serde_json::from_value(wire).unwrap();
            assert_eq!(parsed.launch_facts().runtime, None);
        }
        // A record without an agent name names no agent.
        let unnamed = TerminalRecord {
            agent: String::new(),
            ..record
        };
        assert_eq!(unnamed.launch_facts().subject, LaunchSubject::Unknown);
    }

    #[test]
    fn a_launch_without_an_identity_is_rejected() {
        assert!(serde_json::from_value::<LaunchMetadata>(json!({ "runtime": "docker" })).is_err());
    }
}
