//! Owner-aware crash-lease reconciliation (WI 0118, M3b).
//!
//! Evidence and verdict types are in `data::project::reconcile`. Contract
//! (`aspec/architecture/security.md`, "Crash-lease reconciliation"): on
//! startup and before a project mutation or deletion, enumerate the private
//! markers, and for each one prove under the lifecycle lock that its owner
//! is gone *and* that the runtime has no container labeled for this project.
//! Runtime inspection goes through `AgentRuntimeEngine` capability methods.
//! Only then is the exact marker removed; every uncertainty keeps it and
//! reports a recovery hint.
//!
//! Owner absence is the marker's owner lock (the process that wrote a marker
//! holds it for as long as it uses the project) *and*, for a session, no live
//! instance (one whose owner lock is held) still listing it. The lock is
//! necessary, never sufficient on its own. Runtime evidence is accepted only
//! from the endpoint the marker recorded when its launch acquired the lease
//! (for Docker, the daemon ID): a different runtime, `DOCKER_HOST` or context
//! cannot prove a container absent. Runtime absence is
//! asked for the whole project (`awman.project=<id>`), not for one
//! invocation. That is a superset of the marker's own containers, so it stays
//! correct for every container a lease covers (agents, workflow setup and
//! teardown phases, worktree sessions). It costs nothing: a marker is only
//! examined under the exclusive lifecycle lock, which no live use of the
//! project allows.
use crate::{
    data::{
        config::env::EnvSnapshot,
        error::DataError,
        fs::data_paths::DataPaths,
        project::{
            instance_state::InstanceProjectStateStore,
            lease::{CrashedUseAttempt, ProjectLeaseStore, ProjectUseOwner},
            reconcile::{
                OwnerEvidence, ReconcileBlocked, ReconcileReport, ReconcileVerdict, ReconciledUse,
                RuntimeEvidence,
            },
            ProjectId, ProjectUseRecord,
        },
    },
    engine::agent_runtime::AgentRuntimeEngine,
};
use std::sync::Arc;

/// The seam project operations call before a mutation or deletion. Project
/// management holds a `&dyn ProjectUseReconciler`; it never inspects a
/// runtime or a marker itself.
pub trait ProjectUseReconciler: Send + Sync {
    /// Reconcile every crashed use of `project` that can be proven gone and
    /// report what remains.
    fn reconcile(&self, project: ProjectId) -> ReconcileReport;
}

/// Reconciles one project's crashed uses.
pub struct LeaseReconciler {
    leases: ProjectLeaseStore,
    instances: InstanceProjectStateStore,
    runtime: Arc<dyn AgentRuntimeEngine>,
}

impl LeaseReconciler {
    pub fn new(env: &EnvSnapshot, runtime: Arc<dyn AgentRuntimeEngine>) -> Result<Self, DataError> {
        Ok(Self {
            leases: ProjectLeaseStore::from_env(env)?,
            instances: InstanceProjectStateStore::new(&DataPaths::from_env(env)?),
            runtime,
        })
    }

    fn hint(blocked: ReconcileBlocked) -> String {
        match blocked {
            ReconcileBlocked::OwnerLive => {
                "Close the active project session or job, then retry.".into()
            }
            ReconcileBlocked::OwnerAmbiguous => {
                "awman could not check who owns this project use; check private lease storage permissions and retry.".into()
            }
            ReconcileBlocked::RuntimeLive => {
                "Stop and remove the matching project container, then retry.".into()
            }
            ReconcileBlocked::RuntimeUnqueryable => {
                "Restore access to the runtime that launched this project use (the same Docker daemon) and retry; awman could not prove its container is absent."
                    .into()
            }
            ReconcileBlocked::MarkerChanged => {
                "Retry recovery; the lifecycle marker changed during inspection.".into()
            }
        }
    }

    /// Owner evidence beyond the marker's owner lock (which
    /// `examine_crashed_use` already holds): a session a live instance still
    /// lists is live. The lock is necessary, never sufficient on its own.
    fn owner_evidence(&self, record: &ProjectUseRecord) -> OwnerEvidence {
        match &record.owner {
            ProjectUseOwner::Session(session) => match self.instances.session_is_live(*session) {
                Ok(false) => OwnerEvidence::ProvenGone,
                Ok(true) => OwnerEvidence::Live,
                Err(_) => OwnerEvidence::Ambiguous,
            },
            // No other live state names these owners; their lock is held
            // for their whole lifetime.
            ProjectUseOwner::Invocation(_)
            | ProjectUseOwner::Job(_)
            | ProjectUseOwner::Operation(_)
            | ProjectUseOwner::WritableSetup(_) => OwnerEvidence::ProvenGone,
        }
    }

    /// Runtime evidence, taken only from the endpoint the marker recorded.
    /// A launching owner with no recorded endpoint (or an endpoint the
    /// current runtime cannot confirm) is never proven absent.
    fn runtime_evidence(&self, record: &ProjectUseRecord) -> RuntimeEvidence {
        let same_endpoint = match (&record.runtime, &record.owner) {
            (Some(expected), _) => self
                .runtime
                .project_runtime_endpoint()
                .is_ok_and(|current| &current == expected),
            // Uses that start no container of their own.
            (None, ProjectUseOwner::Operation(_) | ProjectUseOwner::WritableSetup(_)) => true,
            (None, _) => false,
        };
        if !same_endpoint {
            return RuntimeEvidence::Unqueryable;
        }
        match self.runtime.project_resources_present(record.project_id) {
            Ok(true) => RuntimeEvidence::Present,
            Ok(false) => RuntimeEvidence::ProvenAbsent,
            Err(_) => RuntimeEvidence::Unqueryable,
        }
    }

    fn reconcile_record(&self, record: ProjectUseRecord) -> ReconciledUse {
        let mut runtime = None;
        let mut owner = None;
        let attempt = self.leases.examine_crashed_use(&record, || {
            // The owner lock and the exclusive lifecycle lock are held here.
            let owner_evidence = self.owner_evidence(&record);
            owner = Some(owner_evidence);
            if owner_evidence != OwnerEvidence::ProvenGone {
                return Ok(false);
            }
            let evidence = self.runtime_evidence(&record);
            runtime = Some(evidence);
            Ok(ReconcileVerdict::decide(owner_evidence, evidence) == ReconcileVerdict::Clear)
        });
        let blocked = match attempt {
            Ok(CrashedUseAttempt::Removed) => None,
            Ok(CrashedUseAttempt::OwnerLive) => Some(ReconcileBlocked::OwnerLive),
            Ok(CrashedUseAttempt::MarkerChanged) => Some(ReconcileBlocked::MarkerChanged),
            Ok(CrashedUseAttempt::Unproven) => Some(match (owner, runtime) {
                (Some(OwnerEvidence::Live), _) => ReconcileBlocked::OwnerLive,
                (Some(OwnerEvidence::Ambiguous), _) => ReconcileBlocked::OwnerAmbiguous,
                (_, Some(RuntimeEvidence::Present)) => ReconcileBlocked::RuntimeLive,
                _ => ReconcileBlocked::RuntimeUnqueryable,
            }),
            Err(_) => Some(ReconcileBlocked::OwnerAmbiguous),
        };
        ReconciledUse {
            record,
            blocked,
            recovery_hint: blocked.map(Self::hint),
        }
    }
}

impl ProjectUseReconciler for LeaseReconciler {
    fn reconcile(&self, project: ProjectId) -> ReconcileReport {
        match self.leases.outstanding_uses(project) {
            Ok(records) => ReconcileReport {
                uses: records
                    .into_iter()
                    .map(|record| self.reconcile_record(record))
                    .collect(),
            },
            Err(_) => ReconcileReport {
                uses: vec![ReconciledUse {
                    record: ProjectUseRecord {
                        version: 1,
                        id: uuid::Uuid::nil(),
                        project_id: project,
                        owner: ProjectUseOwner::Operation(uuid::Uuid::nil()),
                        runtime: None,
                    },
                    blocked: Some(ReconcileBlocked::OwnerAmbiguous),
                    recovery_hint: Some(
                        "Project markers could not be read; check private lease storage permissions and retry."
                            .into(),
                    ),
                }],
            },
        }
    }
}
