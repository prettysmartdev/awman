use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    Core,
    Squad,
    Worker,
    Engine,
}
impl Feature {
    pub const ALL: [Self; 3] = [Self::Squad, Self::Worker, Self::Engine];
    pub fn name(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Squad => "squad",
            Self::Worker => "worker",
            Self::Engine => "engine",
        }
    }
}
pub use crate::data::daemon_state::FeatureState;
#[derive(Debug, Clone)]
pub struct FeatureSet(pub std::collections::HashMap<Feature, FeatureState>);
impl FeatureSet {
    pub fn only(feature: Feature) -> Self {
        Self([(feature, FeatureState::On)].into())
    }
    pub fn state(&self, feature: Feature) -> FeatureState {
        if feature == Feature::Core {
            FeatureState::On
        } else {
            self.0.get(&feature).copied().unwrap_or(FeatureState::Off)
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operation {
    CoreContextsList,
    CoreContextFilesGet,
    CoreContextFilesPut,
    CoreContextFilesDelete,
    WorkerCommandsContextChanges,
    WorkerCommandsContext,
    WorkerCommandsContextFile,

    EngineInstancesList,
    EngineInstancesCreate,
    EngineInstancesGet,
    EngineInstancesDelete,
    EngineInstancesPatch,
    EngineInstancesFrontend,
    EngineTabsList,
    EngineTabsGet,
    EngineTabsPatch,
    EngineDialogsList,
    EngineDialogsAnswer,
    EngineUiRequests,
    // WI 0045 projects.
    EngineProjectsList,
    EngineProjectsValidate,
    EngineProjectsCreate,
    EngineProjectsGet,
    EngineProjectsEdit,
    EngineProjectsApprove,
    EngineProjectsDelete,
    // WI 0118 project editor and approval review.
    EngineProjectsEditorOpen,
    EngineProjectsEditorPreview,
    EngineProjectsEditorSave,
    EngineProjectsApprovalReview,
    // WI 0118 target-issued admission for queued and remote project jobs.
    WorkerProjectsAdmit,

    CoreHealth,
    CoreFeaturesPatch,
    CoreKeysList,
    CoreKeysCreate,
    CoreKeysDelete,
    CoreStatus,
    CoreShutdown,
    CoreConfigGet,
    CoreConfigReload,
    CoreFeaturesList,
    CoreFeaturesGet,
    CoreGrantsList,
    CoreGrantsDelete,
    CoreTerminalsList,
    CoreTerminalsGet,
    WorkerWorkdirs,
    WorkerSessionsList,
    WorkerSessionsCreate,
    WorkerSessionsGet,
    WorkerSessionsDelete,
    WorkerSessionsQueue,
    WorkerCommandsList,
    WorkerCommandsCreate,
    WorkerCommandsGet,
    WorkerCommandsCancel,
    WorkerCommandsEvents,
    WorkerCommandsWorkflow,
    WorkerCommandsOutputs,
    WorkerCommandsOutput,
    // WI 0070 owner-local automation records.
    WorkerSessionsAgentCapabilities,
    WorkerCommandsTurns,
    WorkerCommandsCredentialsUpdate,
    WorkerCommandsCredentialsGet,
    WorkerRunsCreate,
    WorkerSessionsLeasePut,
    WorkerSessionsLeaseDelete,
    WorkerSnapshotsRelease,
    WorkerSessionsSnapshotsTake,
    WorkerSessionsSnapshotsGet,
    WorkerServersList,
    WorkerServersGet,
    WorkerQueueList,
    WorkerQueueClaim,
    WorkerLeasesList,
    WorkerLeasesGet,
    WorkerLeasesRelease,
    WorkerLeasesEvents,
    WorkerLeasesTerminal,
    WorkerLeasesResult,
    WorkerLeasesCheckout,
    SquadTaskEditorOpen,
    SquadTaskEditorPreview,
    SquadTaskEditorSave,
    SquadTaskEditorReconcile,
    SquadTasksList,
    SquadTasksCreate,
    SquadTasksGet,
    SquadTasksUpdate,
    SquadTasksDelete,
    SquadTasksWorkflow,
    SquadRunsWorkflow,
    SquadRunsCreate,
    SquadRunsList,
    SquadRunsCancel,
    SquadEnvGet,
    SquadEnvPut,
    SquadEnvClear,
}
impl Operation {
    pub fn owner(self) -> Feature {
        match self {
            Self::CoreContextsList => Feature::Core,
            Self::CoreContextFilesGet => Feature::Core,
            Self::CoreContextFilesPut => Feature::Core,
            Self::CoreContextFilesDelete => Feature::Core,
            Self::WorkerCommandsContextChanges => Feature::Worker,
            Self::WorkerCommandsContext => Feature::Worker,
            Self::WorkerCommandsContextFile => Feature::Worker,

            Self::EngineInstancesList
            | Self::EngineInstancesCreate
            | Self::EngineInstancesGet
            | Self::EngineInstancesDelete
            | Self::EngineInstancesPatch
            | Self::EngineInstancesFrontend
            | Self::EngineTabsList
            | Self::EngineTabsGet
            | Self::EngineTabsPatch
            | Self::EngineDialogsList
            | Self::EngineDialogsAnswer
            | Self::EngineUiRequests
            | Self::EngineProjectsList
            | Self::EngineProjectsValidate
            | Self::EngineProjectsCreate
            | Self::EngineProjectsGet
            | Self::EngineProjectsEdit
            | Self::EngineProjectsApprove
            | Self::EngineProjectsDelete
            | Self::EngineProjectsEditorOpen
            | Self::EngineProjectsEditorPreview
            | Self::EngineProjectsEditorSave
            | Self::EngineProjectsApprovalReview => Feature::Engine,
            Self::WorkerProjectsAdmit => Feature::Worker,
            Self::CoreHealth
            | Self::CoreFeaturesPatch
            | Self::CoreKeysList
            | Self::CoreKeysCreate
            | Self::CoreKeysDelete => Feature::Core,
            Self::CoreStatus => Feature::Core,
            Self::CoreShutdown => Feature::Core,
            Self::CoreConfigGet => Feature::Core,
            Self::CoreConfigReload => Feature::Core,
            Self::CoreFeaturesList => Feature::Core,
            Self::CoreFeaturesGet => Feature::Core,
            Self::CoreGrantsList => Feature::Core,
            Self::CoreGrantsDelete => Feature::Core,
            // A terminal is reached through its owner's rules, not a feature gate:
            // Layer 2 (`command::terminals::AccessPolicy`) admits each viewer.
            Self::CoreTerminalsList | Self::CoreTerminalsGet => Feature::Core,
            Self::WorkerWorkdirs => Feature::Worker,
            Self::WorkerSessionsList => Feature::Worker,
            Self::WorkerSessionsCreate => Feature::Worker,
            Self::WorkerSessionsGet => Feature::Worker,
            Self::WorkerSessionsDelete => Feature::Worker,
            Self::WorkerSessionsQueue => Feature::Worker,
            Self::WorkerCommandsList => Feature::Worker,
            Self::WorkerCommandsCreate => Feature::Worker,
            Self::WorkerCommandsGet => Feature::Worker,
            Self::WorkerSessionsAgentCapabilities
            | Self::WorkerCommandsTurns
            | Self::WorkerCommandsCredentialsUpdate
            | Self::WorkerCommandsCredentialsGet => Feature::Worker,
            Self::WorkerCommandsCancel => Feature::Worker,
            Self::WorkerCommandsEvents => Feature::Worker,
            Self::WorkerCommandsWorkflow => Feature::Worker,
            Self::WorkerCommandsOutputs => Feature::Worker,
            Self::WorkerCommandsOutput => Feature::Worker,
            Self::WorkerRunsCreate
            | Self::WorkerSessionsLeasePut
            | Self::WorkerSessionsLeaseDelete
            | Self::WorkerSnapshotsRelease
            | Self::WorkerSessionsSnapshotsTake
            | Self::WorkerSessionsSnapshotsGet => Feature::Worker,
            Self::WorkerServersList
            | Self::WorkerServersGet
            | Self::WorkerQueueList
            | Self::WorkerQueueClaim
            | Self::WorkerLeasesList
            | Self::WorkerLeasesGet
            | Self::WorkerLeasesRelease
            | Self::WorkerLeasesEvents
            | Self::WorkerLeasesTerminal
            | Self::WorkerLeasesResult
            | Self::WorkerLeasesCheckout => Feature::Worker,
            Self::SquadTaskEditorOpen => Feature::Squad,
            Self::SquadTaskEditorPreview => Feature::Squad,
            Self::SquadTaskEditorSave => Feature::Squad,
            Self::SquadTaskEditorReconcile => Feature::Squad,
            Self::SquadTasksList => Feature::Squad,
            Self::SquadTasksCreate => Feature::Squad,
            Self::SquadTasksGet => Feature::Squad,
            Self::SquadTasksUpdate => Feature::Squad,
            Self::SquadTasksDelete => Feature::Squad,
            Self::SquadTasksWorkflow => Feature::Squad,
            Self::SquadRunsWorkflow => Feature::Squad,
            Self::SquadRunsCreate => Feature::Squad,
            Self::SquadRunsList => Feature::Squad,
            Self::SquadRunsCancel => Feature::Squad,
            Self::SquadEnvGet => Feature::Squad,
            Self::SquadEnvPut => Feature::Squad,
            Self::SquadEnvClear => Feature::Squad,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::CoreContextsList => "core.contexts.list",
            Self::CoreContextFilesGet => "core.contexts.files.get",
            Self::CoreContextFilesPut => "core.contexts.files.put",
            Self::CoreContextFilesDelete => "core.contexts.files.delete",
            Self::WorkerCommandsContextChanges => "worker.commands.context_changes",
            Self::WorkerCommandsContext => "worker.commands.context",
            Self::WorkerCommandsContextFile => "worker.commands.context_file",

            Self::EngineInstancesList => "engine.instances.list",
            Self::EngineInstancesCreate => "engine.instances.create",
            Self::EngineInstancesGet => "engine.instances.get",
            Self::EngineInstancesDelete => "engine.instances.delete",
            Self::EngineInstancesPatch => "engine.instances.patch",
            Self::EngineInstancesFrontend => "engine.instances.frontend",
            Self::EngineTabsList => "engine.tabs.list",
            Self::EngineTabsGet => "engine.tabs.get",
            Self::EngineTabsPatch => "engine.tabs.patch",
            Self::EngineDialogsList => "engine.dialogs.list",
            Self::EngineDialogsAnswer => "engine.dialogs.answer",
            Self::EngineUiRequests => "engine.ui.requests",
            Self::EngineProjectsList => "engine.projects.list",
            Self::EngineProjectsValidate => "engine.projects.validate",
            Self::EngineProjectsCreate => "engine.projects.create",
            Self::EngineProjectsGet => "engine.projects.get",
            Self::EngineProjectsEdit => "engine.projects.edit",
            Self::EngineProjectsApprove => "engine.projects.approve",
            Self::EngineProjectsDelete => "engine.projects.delete",
            Self::EngineProjectsEditorOpen => "engine.projects.editor.open",
            Self::EngineProjectsEditorPreview => "engine.projects.editor.preview",
            Self::EngineProjectsEditorSave => "engine.projects.editor.save",
            Self::EngineProjectsApprovalReview => "engine.projects.approval.review",
            Self::WorkerProjectsAdmit => "worker.projects.admit",

            Self::CoreHealth => "core.health",
            Self::CoreFeaturesPatch => "core.features.patch",
            Self::CoreKeysList => "core.keys.list",
            Self::CoreKeysCreate => "core.keys.create",
            Self::CoreKeysDelete => "core.keys.delete",
            Self::CoreStatus => "core.status",
            Self::CoreShutdown => "core.shutdown",
            Self::CoreConfigGet => "core.config.get",
            Self::CoreConfigReload => "core.config.reload",
            Self::CoreFeaturesList => "core.features.list",
            Self::CoreFeaturesGet => "core.features.get",
            Self::CoreGrantsList => "core.grants.list",
            Self::CoreGrantsDelete => "core.grants.delete",
            Self::CoreTerminalsList => "core.terminals.list",
            Self::CoreTerminalsGet => "core.terminals.get",
            Self::WorkerWorkdirs => "worker.workdirs",
            Self::WorkerSessionsList => "worker.sessions.list",
            Self::WorkerSessionsCreate => "worker.sessions.create",
            Self::WorkerSessionsGet => "worker.sessions.get",
            Self::WorkerSessionsDelete => "worker.sessions.delete",
            Self::WorkerSessionsQueue => "worker.sessions.queue",
            Self::WorkerCommandsList => "worker.commands.list",
            Self::WorkerCommandsCreate => "worker.commands.create",
            Self::WorkerCommandsGet => "worker.commands.get",
            Self::WorkerSessionsAgentCapabilities => "worker.sessions.agent_capabilities",
            Self::WorkerCommandsTurns => "worker.commands.turns",
            Self::WorkerCommandsCredentialsUpdate => "worker.commands.credentials.update",
            Self::WorkerCommandsCredentialsGet => "worker.commands.credentials.get",
            Self::WorkerCommandsCancel => "worker.commands.cancel",
            Self::WorkerCommandsEvents => "worker.commands.events",
            Self::WorkerCommandsWorkflow => "worker.commands.workflow",
            Self::WorkerCommandsOutputs => "worker.commands.outputs",
            Self::WorkerCommandsOutput => "worker.commands.output",
            Self::WorkerRunsCreate => "worker.runs.create",
            Self::WorkerSessionsLeasePut => "worker.sessions.lease.put",
            Self::WorkerSessionsLeaseDelete => "worker.sessions.lease.delete",
            Self::WorkerSnapshotsRelease => "worker.snapshots.release",
            Self::WorkerSessionsSnapshotsTake => "worker.sessions.snapshots.take",
            Self::WorkerSessionsSnapshotsGet => "worker.sessions.snapshots.get",
            Self::WorkerServersList => "worker.servers.list",
            Self::WorkerServersGet => "worker.servers.get",
            Self::WorkerQueueList => "worker.queue.list",
            Self::WorkerQueueClaim => "worker.queue.claim",
            Self::WorkerLeasesList => "worker.leases.list",
            Self::WorkerLeasesGet => "worker.leases.get",
            Self::WorkerLeasesRelease => "worker.leases.release",
            Self::WorkerLeasesEvents => "worker.leases.events",
            Self::WorkerLeasesTerminal => "worker.leases.terminal",
            Self::WorkerLeasesResult => "worker.leases.result",
            Self::WorkerLeasesCheckout => "worker.leases.checkout",
            Self::SquadTaskEditorOpen => "squad.task_editor.open",
            Self::SquadTaskEditorPreview => "squad.task_editor.preview",
            Self::SquadTaskEditorSave => "squad.task_editor.save",
            Self::SquadTaskEditorReconcile => "squad.task_editor.reconcile",
            Self::SquadTasksList => "squad.tasks.list",
            Self::SquadTasksCreate => "squad.tasks.create",
            Self::SquadTasksGet => "squad.tasks.get",
            Self::SquadTasksUpdate => "squad.tasks.update",
            Self::SquadTasksDelete => "squad.tasks.delete",
            Self::SquadTasksWorkflow => "squad.tasks.workflow",
            Self::SquadRunsWorkflow => "squad.runs.workflow",
            Self::SquadRunsCreate => "squad.runs.create",
            Self::SquadRunsList => "squad.runs.list",
            Self::SquadRunsCancel => "squad.runs.cancel",
            Self::SquadEnvGet => "squad.env.get",
            Self::SquadEnvPut => "squad.env.put",
            Self::SquadEnvClear => "squad.env.clear",
        }
    }
    pub fn creates(self) -> bool {
        matches!(
            self,
            Self::EngineInstancesCreate
                | Self::EngineInstancesFrontend
                | Self::WorkerSessionsCreate
                | Self::WorkerCommandsCreate
                | Self::WorkerRunsCreate
                // Reaches a caller-named remote, so it is gated like a session.
                | Self::WorkerSnapshotsRelease
                | Self::WorkerSessionsSnapshotsTake
                | Self::WorkerQueueClaim
                | Self::SquadTasksCreate
                | Self::SquadRunsCreate
                | Self::EngineProjectsCreate
        )
    }
}
impl From<crate::data::daemon_state::FeatureName> for Feature {
    fn from(f: crate::data::daemon_state::FeatureName) -> Self {
        match f {
            crate::data::daemon_state::FeatureName::Squad => Self::Squad,
            crate::data::daemon_state::FeatureName::Worker => Self::Worker,
            crate::data::daemon_state::FeatureName::Engine => Self::Engine,
        }
    }
}
impl Feature {
    pub fn feature_name(self) -> Option<crate::data::daemon_state::FeatureName> {
        crate::data::daemon_state::FeatureName::parse(self.name())
    }
}
impl Operation {
    pub fn local_only(self) -> bool {
        matches!(
            self,
            Self::EngineProjectsApprove
                | Self::EngineProjectsDelete
                | Self::EngineProjectsApprovalReview
                | Self::CoreConfigGet
                | Self::CoreConfigReload
                | Self::CoreShutdown
                | Self::CoreFeaturesPatch
                | Self::CoreKeysList
                | Self::CoreKeysCreate
                | Self::CoreKeysDelete
                | Self::CoreGrantsList
                | Self::CoreGrantsDelete
                // The editor answers with the operator's own configuration
                // (global overlays, leader and pool), like `CoreConfigGet`.
                | Self::SquadTaskEditorOpen
                | Self::SquadTaskEditorPreview
                | Self::SquadTaskEditorSave
                | Self::SquadTaskEditorReconcile
        ) || self.pull()
            || self.owner_local_automation()
    }
    /// WI 0070: owner-local automation records, workspace snapshots and
    /// session leases. A network caller gets 403 (a known owner-only operation), not a disguised
    /// 404.
    pub fn owner_local_automation(self) -> bool {
        matches!(
            self,
            Self::WorkerSessionsAgentCapabilities
                | Self::WorkerCommandsTurns
                | Self::WorkerCommandsCredentialsUpdate
                | Self::WorkerCommandsCredentialsGet
                | Self::WorkerSessionsLeasePut
                | Self::WorkerSessionsLeaseDelete
                | Self::WorkerSnapshotsRelease
                | Self::WorkerSessionsSnapshotsTake
                | Self::WorkerSessionsSnapshotsGet
        )
    }
    /// The pull routes (WI 0143) remain owner-socket only.
    pub fn pull(self) -> bool {
        matches!(
            self,
            Self::WorkerServersList
                | Self::WorkerServersGet
                | Self::WorkerQueueList
                | Self::WorkerQueueClaim
                | Self::WorkerLeasesList
                | Self::WorkerLeasesGet
                | Self::WorkerLeasesRelease
                | Self::WorkerLeasesEvents
                | Self::WorkerLeasesTerminal
                | Self::WorkerLeasesResult
                | Self::WorkerLeasesCheckout
        )
    }
    pub fn unauthenticated(self) -> bool {
        self == Self::CoreHealth
    }
}

impl Operation {
    /// Listener-local authority; the runtime also evaluates feature lifecycle.
    pub fn allowed_for(
        self,
        principal: &crate::data::daemon_state::Principal,
        settings: &crate::data::config::daemon::ListenerSettings,
    ) -> bool {
        match principal {
            crate::data::daemon_state::Principal::Owner => true,
            crate::data::daemon_state::Principal::ApiKey { .. } => {
                settings.enabled
                    && !self.local_only()
                    && self
                        .owner()
                        .feature_name()
                        .is_none_or(|f| settings.features.contains(&f))
            }
        }
    }
}

impl Operation {
    pub fn requires_feature(self) -> Option<Feature> {
        match self {
            Self::CoreContextsList
            | Self::CoreContextFilesGet
            | Self::CoreContextFilesPut
            | Self::CoreContextFilesDelete => Some(Feature::Worker),
            _ => None,
        }
    }
}
