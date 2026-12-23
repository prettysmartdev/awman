//! `CleanCommand`: remove what earlier awman runs left behind.
//!
//! One flow, one plan:
//!   1. **Discover.** Collect the reference roots, then run every cleanup
//!      source of this host, whatever `runtime.kind` selects, and merge what
//!      they list into one [`CleanupPlan`]. Read-only.
//!   2. **Show.** The same plan for `--dry-run`, the confirmation and
//!      `--yes`: what would go, what is kept and why, what was skipped.
//!   3. **Confirm**, unless `--yes`. No lock is held while the user decides.
//!   4. **Delete** in stage order. The plan grants nothing by itself: the
//!      roots are collected again and each source revalidates the reviewed
//!      identity under its producer's lock. One failure stops nothing else.
//!
//! The mechanics and the safety rules live in `engine::cleanup`; this module
//! decides which sources run and authorizes the deletion.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::command::commands::Command;
use crate::command::dispatch::{BuildContext, Engines};
use crate::command::error::CommandError;
use crate::data::cleanup::{
    CleanupCandidate, CleanupCategory, CleanupPlan, CleanupReport, CleanupStore, ProtectedImages,
    RemovalOutcome, ResourceIdentity, RetainKind, Retention, StoreKind, StoreStatus,
};
use crate::data::error::DataError;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::Session;
use crate::engine::agent_runtime::AgentRuntimeEngine;
use crate::engine::cleanup::{
    api_sessions::ApiSessionCleanup, apple::AppleCleanup, builtin_store::BuiltinStoreCleanup,
    docker::DockerCleanup, migration_backups::MigrationBackupCleanup, roots, roots::RootInputs,
    workflow_context::WorkflowContextCleanup, workflow_state::WorkflowStateCleanup,
    worktrees::WorktreeCleanup, CleanupControl, CleanupRequest, CleanupSource,
};
use crate::engine::container::ContainerRuntime;
use crate::engine::squad::env_store::cleanup::SquadEnvironmentCleanup;

mod lease_images;
#[cfg(test)]
mod tests;

/// Bound for one whole store inventory or root collection. Each runtime
/// probe inside one has its own, shorter bound.
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(60);

/// Flags parsed for `awman clean`.
#[derive(Debug, Clone, Default)]
pub struct CleanFlags {
    /// Skip the confirmation prompt (for scripting).
    pub yes: bool,
    /// Show the plan without deleting anything.
    pub dry_run: bool,
    /// Also offer the squad environment saved in the OS keychain.
    pub squad_env: bool,
}

/// Serializable outcome returned by `CleanCommand::run_with_frontend`.
#[derive(Debug, Clone, Serialize)]
pub struct CleanOutcome {
    pub dry_run: bool,
    pub nothing_to_clean: bool,
    pub deleted: usize,
    /// Deletions that were attempted and failed. Non-zero is exit code 1.
    pub errors: usize,
    /// Every plan entry with its result. Additive: a peer that does not know
    /// the field still has the counts above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<CleanupReport>,
}

/// Frontend hooks specific to `awman clean`. The wording comes from
/// [`CleanupReport`]; a frontend chooses only where it goes.
pub trait CleanCommandFrontend: UserMessageSink + Send + Sync {
    /// Display the plan. Called for every run, also when nothing will be
    /// asked (`--dry-run`, `--yes`, nothing eligible).
    fn show_summary(&mut self, plan: &CleanupReport) {
        for line in plan.render_plan().lines() {
            self.write_message(UserMessage {
                level: MessageLevel::Info,
                text: line.to_string(),
            });
        }
    }

    /// Confirm the deletion. Returns `Ok(true)` to proceed, `Ok(false)` to
    /// abort. Implementations may error (e.g. the CLI aborts when stdin is not
    /// a TTY).
    ///
    /// Only called when the user has *not* already answered with `--yes`;
    /// [`CleanCommand`] owns that rule, so no frontend re-reads the flag.
    fn confirm_deletion(&mut self, plan: &CleanupReport) -> Result<bool, CommandError>;

    /// Report what happened to each entry `plan` proposed, and the totals.
    fn report_results(&mut self, plan: &CleanupReport, result: &CleanupReport) {
        let lines = result.render_results(plan);
        let last = lines.len().saturating_sub(1);
        for (index, line) in lines.into_iter().enumerate() {
            let level = match (line.failed, index == last) {
                (true, _) => MessageLevel::Error,
                (false, true) if result.has_failures() => MessageLevel::Warning,
                (false, true) => MessageLevel::Success,
                (false, false) => MessageLevel::Info,
            };
            self.write_message(UserMessage {
                level,
                text: line.text,
            });
        }
    }
}

pub struct CleanCommand {
    flags: CleanFlags,
    engines: Engines,
    session: Session,
    cancel: CancellationToken,
}

/// The sources of one run. The same ones preview and delete, so a store
/// resolved for the review is the store that is deleted from.
struct Sources {
    inputs: RootInputs,
    /// `None`: its configuration is unreadable, so what the builtin builder
    /// needs from the runtime stores is not known.
    builtin: Option<Arc<BuiltinStoreCleanup>>,
    all: Vec<Arc<dyn CleanupSource>>,
    /// Stores that could not even be constructed.
    skipped: Vec<StoreStatus>,
}

impl CleanCommand {
    pub fn new(flags: CleanFlags, engines: Engines, session: Session) -> Self {
        Self {
            flags,
            engines,
            session,
            cancel: CancellationToken::new(),
        }
    }

    /// Stop between two entries once `cancel` fires.
    pub fn with_cancellation(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Construct from the catalogue-resolved input (WI 0113 F-10).
    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        Ok(Self::new(
            CleanFlags {
                yes: ctx.flags.bool("yes"),
                dry_run: ctx.flags.bool("dry-run"),
                squad_env: ctx.flags.bool("squad-env"),
            },
            ctx.engines.clone(),
            ctx.session.clone(),
        )
        .with_cancellation(ctx.cancel.clone()))
    }

    pub fn flags(&self) -> &CleanFlags {
        &self.flags
    }

    fn check_cancelled(&self) -> Result<(), CommandError> {
        match self.cancel.is_cancelled() {
            true => Err(CommandError::Aborted),
            false => Ok(()),
        }
    }

    /// Every store this host may have. Blocks: resolving the Docker endpoint
    /// asks its CLI.
    fn sources(&self, control: &CleanupControl) -> Sources {
        let env = self.session.env().clone();
        let mut skipped = Vec::new();
        let builtin = match BuiltinStoreCleanup::from_config(&self.session.effective_config()) {
            Ok(builtin) => Some(Arc::new(builtin)),
            Err(e) => {
                let store = CleanupStore::new(StoreKind::Builtin, "");
                skipped.push(StoreStatus::unavailable(store, e.to_string()));
                None
            }
        };
        let root = self.session.git_root();
        let inputs = RootInputs {
            env: env.clone(),
            invoking_repo: Some(root.canonicalize().unwrap_or_else(|_| root.to_path_buf())),
            builtin_state_dir: builtin.as_ref().map(|b| b.state_dir().to_path_buf()),
        };

        let docker = Arc::new(DockerCleanup::resolve(env.clone(), control));
        let mut all: Vec<Arc<dyn CleanupSource>> = vec![docker.clone()];
        if AppleCleanup::possible(&env) || self.engines.runtime.runtime_name() == "apple-containers"
        {
            all.push(Arc::new(AppleCleanup::with_env(env.clone())));
        }
        for runtime in self.lease_image_runtimes() {
            let name = runtime.display_name();
            let injected = self.engines.container_runtime.is_none()
                && Arc::ptr_eq(&runtime, &self.engines.runtime);
            match lease_images::LeaseImageCleanup::new(
                runtime,
                env.clone(),
                (!injected).then(|| docker.clone()),
            ) {
                Ok(source) => all.extend(source.map(|s| Arc::new(s) as Arc<dyn CleanupSource>)),
                Err(e) => skipped.push(StoreStatus {
                    category: Some(CleanupCategory::LeaseImage),
                    ..StoreStatus::unavailable(
                        CleanupStore::new(StoreKind::DataHome, name),
                        e.to_string(),
                    )
                }),
            }
        }
        all.extend(builtin.clone().map(|b| b as Arc<dyn CleanupSource>));

        let mut data_home =
            |source: Result<Arc<dyn CleanupSource>, DataError>, what: &str| match source {
                Ok(source) => all.push(source),
                Err(e) => skipped.push(StoreStatus::unavailable(
                    CleanupStore::new(StoreKind::DataHome, what),
                    e.to_string(),
                )),
            };
        data_home(
            WorktreeCleanup::with_inputs(inputs.clone()).map(|s| Arc::new(s) as _),
            "worktrees",
        );
        // Before the workflow state: for a run that did not record where its
        // state is, only that state proves that it finished.
        data_home(
            WorkflowContextCleanup::with_inputs(inputs.clone()).map(|s| Arc::new(s) as _),
            "workflow context",
        );
        if let Some(state) = WorkflowStateCleanup::with_inputs(inputs.clone()) {
            data_home(Ok(Arc::new(state)), "workflow state");
        }
        data_home(
            ApiSessionCleanup::with_inputs(inputs.clone()).map(|s| Arc::new(s) as _),
            "API sessions",
        );
        data_home(
            MigrationBackupCleanup::from_env(&env).map(|s| Arc::new(s) as _),
            "database backups",
        );
        if self.flags.squad_env {
            data_home(
                crate::data::fs::SquadPaths::from_env(&env).map(|paths| {
                    Arc::new(SquadEnvironmentCleanup::host(paths.root().to_path_buf())) as _
                }),
                "squad environment",
            );
        }
        Sources {
            inputs,
            builtin,
            all,
            skipped,
        }
    }

    /// The selected runtime, then the other families a worker may have built
    /// lease images in.
    fn lease_image_runtimes(&self) -> Vec<Arc<dyn AgentRuntimeEngine>> {
        let env = self.session.env();
        let selected = self.engines.runtime.clone();
        let mut others: Vec<Arc<dyn AgentRuntimeEngine>> =
            vec![ContainerRuntime::docker_handle(env.clone())];
        if cfg!(target_os = "macos") {
            others.push(ContainerRuntime::apple_handle(env.clone()));
        }
        others.retain(|other| other.runtime_name() != selected.runtime_name());
        others.insert(0, selected);
        others
    }

    /// What is alive right now. Taken once for the preview and again after
    /// the confirmation.
    async fn request(&self, sources: &Sources) -> CleanupRequest {
        let control = CleanupControl::new(self.cancel.clone());
        let bounded = control.with_timeout(INVENTORY_TIMEOUT);
        let inputs = sources.inputs.clone();
        // Listing the readers opens the shared database.
        let readers = tokio::task::spawn_blocking(move || roots::readers(&inputs)).await;
        let live = match readers {
            Ok(readers) => roots::collect(readers, bounded.clone()).await,
            Err(_panicked) => Default::default(),
        };
        let request = CleanupRequest::new(live, Arc::new(ProtectedImages::none()), bounded);
        let protected = match sources.builtin.clone() {
            Some(builtin) => {
                let request = request.clone();
                tokio::task::spawn_blocking(move || builtin.builder_source_images(&request))
                    .await
                    .ok()
            }
            None => None,
        };
        let protected = protected.unwrap_or_else(|| {
            let mut all = ProtectedImages::none();
            for store in [StoreKind::Docker, StoreKind::Apple, StoreKind::Builtin] {
                all.protect_store(store, "the builtin configuration could not be read");
            }
            all
        });
        CleanupRequest::new(request.roots, Arc::new(protected), control)
    }

    /// Run every inventory at once and merge them in source order.
    async fn discover(&self, sources: &Sources) -> CleanupPlan {
        let request = self.request(sources).await;
        let inventories = sources.all.iter().map(|source| {
            let request = CleanupRequest {
                control: request.control.with_timeout(INVENTORY_TIMEOUT),
                ..request.clone()
            };
            crate::engine::cleanup::inventory(source.clone(), request)
        });
        let mut plan = CleanupPlan::default();
        plan.merge(Vec::new(), sources.skipped.clone());
        for inventory in futures_util::future::join_all(inventories).await {
            inventory.merge_into(&mut plan);
        }
        drop_duplicate_lease_images(&mut plan);
        plan
    }

    /// Remove the eligible entries of `plan`, recording each result.
    async fn delete(&self, sources: &Sources, plan: &CleanupPlan, report: &mut CleanupReport) {
        for candidate in plan.deletion_order() {
            if self.cancel.is_cancelled() {
                break;
            }
            // Even another removal in this stage may have taken a long time.
            let request = self.request(sources).await;
            let outcome = match owner(&sources.all, candidate) {
                Some(source) => {
                    crate::engine::cleanup::remove(source, candidate.clone(), request).await
                }
                None => RemovalOutcome::Retained(Retention::new(
                    RetainKind::NotOwned,
                    "no store owns this entry",
                )),
            };
            report.record(&candidate.id, outcome);
        }
        report.retain_remaining("clean was cancelled before reaching it");
    }

    fn outcome(&self, report: CleanupReport, nothing_to_clean: bool) -> CleanOutcome {
        let totals = report.totals();
        CleanOutcome {
            dry_run: self.flags.dry_run,
            nothing_to_clean,
            deleted: totals.deleted,
            errors: totals.failed,
            report: Some(report),
        }
    }
}

/// The source that listed `candidate`.
fn owner(
    sources: &[Arc<dyn CleanupSource>],
    candidate: &CleanupCandidate,
) -> Option<Arc<dyn CleanupSource>> {
    sources
        .iter()
        .find(|s| s.store() == candidate.store && s.categories().contains(&candidate.category))
        .cloned()
}

/// A lease image is listed from the worker's record. Its entry in the
/// runtime's own image list is the same object.
fn drop_duplicate_lease_images(plan: &mut CleanupPlan) {
    let leased: HashSet<(StoreKind, String)> = plan
        .candidates
        .iter()
        .filter(|c| c.category == CleanupCategory::LeaseImage)
        .filter_map(|c| match &c.identity {
            ResourceIdentity::StoreRecord { revision, .. } => {
                Some((c.store.kind, revision.clone()?))
            }
            _ => None,
        })
        .collect();
    plan.candidates.retain(|c| match &c.identity {
        ResourceIdentity::RuntimeObject { id, .. }
            if c.category == CleanupCategory::RuntimeImage && !c.is_eligible() =>
        {
            !leased.contains(&(c.store.kind, id.clone()))
        }
        _ => true,
    });
}

#[async_trait]
impl Command for CleanCommand {
    type Frontend = Box<dyn CleanCommandFrontend>;
    type Outcome = CleanOutcome;

    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let command = Arc::new(self);
        let sources = {
            let command = command.clone();
            let control = CleanupControl::new(command.cancel.clone());
            tokio::task::spawn_blocking(move || command.sources(&control))
                .await
                .map_err(|_panicked| CommandError::Other("clean: discovery failed".into()))?
        };
        let plan = command.discover(&sources).await;
        // An interrupted inventory is incomplete, so it is not shown.
        command.check_cancelled()?;
        let preview = CleanupReport::preview(&plan);
        frontend.show_summary(&preview);

        if preview.nothing_eligible() {
            emit(frontend.as_mut(), "Nothing to clean.".to_string());
            return Ok(command.outcome(preview, true));
        }
        if command.flags.dry_run {
            emit(
                frontend.as_mut(),
                format!(
                    "Dry run: {} item(s) would be removed. Nothing was deleted.",
                    preview.totals().eligible
                ),
            );
            return Ok(command.outcome(preview, false));
        }
        if !command.flags.yes && !frontend.confirm_deletion(&preview)? {
            emit(
                frontend.as_mut(),
                "Aborted. Nothing was deleted.".to_string(),
            );
            let mut declined = preview;
            declined.retain_remaining("the deletion was declined");
            return Ok(command.outcome(declined, false));
        }
        command.check_cancelled()?;

        let mut report = preview.clone();
        command.delete(&sources, &plan, &mut report).await;
        frontend.report_results(&preview, &report);
        command.check_cancelled()?;
        Ok(command.outcome(report, false))
    }
}

/// Emit a message on a `CleanCommandFrontend` trait object. `write_message` is
/// object-safe, unlike the `Sized`-bounded `UserMessageSink::info` helpers.
fn emit(sink: &mut dyn CleanCommandFrontend, text: String) {
    sink.write_message(UserMessage {
        level: MessageLevel::Info,
        text,
    });
}
