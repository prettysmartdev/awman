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
    EngineCatalogue,
    EnginePrompts,
    EngineLaunchContextsList,
    EngineLaunchContextsCreate,
    EngineLaunchContextsRefresh,
    EngineLaunchContextsDelete,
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
    // WI 0159: browser pairing and grants.
    BrowserLinksCreate,
    BrowserLinksPoll,
    BrowserLinksLookup,
    BrowserLinksDecide,
    BrowsersList,
    BrowsersDelete,
    BrowserTicketsCreate,
    // WI 0160: reload-safe reauthorization (anonymous but Origin/Host gated).
    BrowserReauthChallenge,
    BrowserReauthComplete,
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
            | Self::EngineCatalogue
            | Self::EnginePrompts
            | Self::EngineLaunchContextsList
            | Self::EngineLaunchContextsCreate
            | Self::EngineLaunchContextsRefresh
            | Self::EngineLaunchContextsDelete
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
            Self::WorkerRunsCreate => Feature::Worker,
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
            Self::BrowserLinksCreate
            | Self::BrowserLinksPoll
            | Self::BrowserLinksLookup
            | Self::BrowserLinksDecide
            | Self::BrowserTicketsCreate
            | Self::BrowserReauthChallenge
            | Self::BrowserReauthComplete => Feature::Engine,
            Self::BrowsersList | Self::BrowsersDelete => Feature::Core,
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
            Self::EngineCatalogue => "engine.catalogue",
            Self::EnginePrompts => "engine.prompts",
            Self::EngineUiRequests => "engine.ui.requests",
            Self::EngineLaunchContextsList => "engine.launch_contexts.list",
            Self::EngineLaunchContextsCreate => "engine.launch_contexts.create",
            Self::EngineLaunchContextsRefresh => "engine.launch_contexts.refresh",
            Self::EngineLaunchContextsDelete => "engine.launch_contexts.delete",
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
            Self::BrowserLinksCreate => "browser.links.create",
            Self::BrowserLinksPoll => "browser.links.poll",
            Self::BrowserLinksLookup => "browser.links.lookup",
            Self::BrowserLinksDecide => "browser.links.decide",
            Self::BrowsersList => "browsers.list",
            Self::BrowsersDelete => "browsers.delete",
            Self::BrowserTicketsCreate => "browser.tickets.create",
            Self::BrowserReauthChallenge => "browser.reauth.challenge",
            Self::BrowserReauthComplete => "browser.reauth.complete",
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
            Self::EngineLaunchContextsCreate
                | Self::EngineLaunchContextsRefresh
                | Self::EngineLaunchContextsDelete
                | Self::EngineProjectsApprove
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
                | Self::BrowserLinksLookup
                | Self::BrowserLinksDecide
                | Self::BrowsersList
                | Self::BrowsersDelete
        ) || self.pull()
            || self.owner_local_automation()
    }
    /// WI 0070: owner-local automation records. A network caller gets 403
    /// (a known owner-only operation), not a disguised 404.
    pub fn owner_local_automation(self) -> bool {
        matches!(
            self,
            Self::WorkerSessionsAgentCapabilities
                | Self::WorkerCommandsTurns
                | Self::WorkerCommandsCredentialsUpdate
                | Self::WorkerCommandsCredentialsGet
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
    /// Served only to browser requests on a browser listener: the pairing
    /// routes and upgrade tickets. Never reachable with an API key or on
    /// the owner socket.
    pub fn browser_only(self) -> bool {
        matches!(
            self,
            Self::BrowserLinksCreate
                | Self::BrowserLinksPoll
                | Self::BrowserTicketsCreate
                | Self::BrowserReauthChallenge
                | Self::BrowserReauthComplete
        )
    }
    /// Squad env routes carry secrets; owner and API keys only (D11).
    pub fn is_squad_env(self) -> bool {
        matches!(
            self,
            Self::SquadEnvGet | Self::SquadEnvPut | Self::SquadEnvClear
        )
    }
    pub fn unauthenticated(self) -> bool {
        self == Self::CoreHealth
    }
}

impl Operation {
    /// Listener-local authority; feature lifecycle admission is evaluated by
    /// the runtime as well. API keys never reach browser-only routes; browser
    /// grants reach only engine routes plus read-only status/terminal routes,
    /// squad (minus env secrets) where served, and never worker (WI 0159).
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
                    && !self.browser_only()
                    && self
                        .owner()
                        .feature_name()
                        .is_none_or(|f| settings.features.contains(&f))
            }
            crate::data::daemon_state::Principal::Browser { .. } => {
                use crate::data::daemon_state::FeatureName;
                settings.enabled
                    && settings.transport
                        == crate::data::config::network::ListenerTransport::LoopbackHttp
                    && settings.features.contains(&FeatureName::Engine)
                    && !self.local_only()
                    && match self.owner() {
                        Feature::Engine => true,
                        Feature::Core => matches!(
                            self,
                            Self::CoreStatus
                                | Self::CoreTerminalsList
                                | Self::CoreTerminalsGet
                                | Self::CoreHealth
                        ),
                        Feature::Squad => {
                            settings.features.contains(&FeatureName::Squad) && !self.is_squad_env()
                        }
                        Feature::Worker => false,
                    }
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
