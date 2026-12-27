//! Layer 2 async session-setup orchestration.
//!
//! Multi-session frontends (the API server today; desktop apps, editor
//! extensions, or k8s operators tomorrow) all need the same *behavior* after a
//! [`SessionCreatePlan`](crate::command::session_create::SessionCreatePlan) has
//! been validated: clone the remote repo's default branch, check out (or
//! create) the requested branch, open the [`Session`], run the ready checks —
//! and, on any failure along the way, delete a remote session's partially
//! cloned directory so no orphaned clone is left on disk.
//!
//! Per Tenet 2 of the grand architecture that ordered sequence, and in
//! particular the remote-clone failure-cleanup rule, must not live in a
//! frontend — it lives here so every frontend gets it for free and cannot
//! drift.
//!
//! The frontend supplies a [`SessionSetupPresenter`], which does exactly three
//! things: write a line to the frontend's log, broadcast a
//! [`SetupEventPayload`], and vend the two sinks the run needs. It does not
//! persist anything. Before WI 0114 F-41 the trait also demanded
//! `persist_status`, `register_session` and `persist_and_cleanup` of every
//! frontend, so each one had to re-implement where a setup status is stored,
//! when it is written relative to on-disk clone cleanup, and how the
//! `SessionSetupState` transitions work. All of that is now here or in Layer 0:
//! [`SessionSetup`] owns the session store, the setup-state snapshot and the
//! [`SessionManager`], and every state transition is a method on
//! [`SessionSetupState`].

use crate::data::session::SessionKind;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::command::commands::launch_policy::LaunchPolicy;
use crate::command::daemon_api::session_snapshots::hash_of;
use crate::command::daemon_api::snapshot_start::SnapshotStart;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::session_create::SessionCreatePlan;
use crate::data::fs::api_db::SqliteSessionStore;
use crate::data::fs::api_paths::ApiPaths;
use crate::data::fs::work_tree::WorkTree;
use crate::data::session::{SessionOpenOptions, SessionType};
use crate::data::session_manager::SessionManager;
use crate::data::session_setup_event::{SessionSetupState, SessionSetupStatus, SetupEventPayload};
use crate::engine::error::EngineError;
use crate::engine::git::transport::TransportGuard;
use crate::engine::git::{GitFrontend, MergeRefOutcome};
use crate::engine::ready::frontend::ReadyFrontend;
use crate::engine::ready::{ReadyEngine, ReadyEngineOptions};

/// `error.stage` of a setup abandoned through [`SessionSetup::with_cancellation`].
pub const SETUP_CANCELLED_STAGE: &str = "cancelled";

/// Presentation-only side effects the [`SessionSetup`] orchestrator delegates
/// to the calling frontend.
///
/// Deliberately small. Every state transition has already been applied to the
/// shared [`SessionSetupState`] by the orchestrator before a presenter method
/// is called, and every persistence decision — which store column, which file,
/// in what order relative to deleting a partial clone — belongs to the
/// orchestrator. A presenter surfaces what happened; it never decides what it
/// means (WI 0114 F-41).
#[async_trait]
pub trait SessionSetupPresenter: Send {
    /// Append a line to the frontend's session-scoped setup log.
    fn log(&mut self, line: &str);

    /// Broadcast one setup event to whatever is watching this session.
    ///
    /// The single broadcast method replaces the old trait's
    /// `stage_changed` / `mark_failed` / `set_ready` triple: with the state
    /// mutation gone, those differed only in which [`SetupEventPayload`] they
    /// built, so building it is the orchestrator's job and sending it is the
    /// frontend's.
    fn emit(&mut self, event: SetupEventPayload);

    /// Vend the ready-checks frontend used to drive [`ReadyEngine`].
    fn ready_frontend(&mut self) -> Box<dyn ReadyFrontend>;

    /// Vend a message sink that captures git clone/branch output.
    fn git_log_sink(&mut self) -> Box<dyn GitFrontend + Send>;

    /// The run has reached a terminal state and the orchestrator has finished
    /// persisting. Frontends use this to retire per-session broadcast
    /// machinery; nothing about the session's recorded outcome depends on it.
    async fn finished(&mut self);
}

/// Layer 2 orchestrator that drives a validated [`SessionCreatePlan`] through
/// clone → branch → open → ready, delegating presentation to a
/// [`SessionSetupPresenter`].
pub struct SessionSetup {
    session_id: String,
    plan: SessionCreatePlan,
    engines: Engines,
    sessions: Arc<SessionManager>,
    /// The live setup snapshot. Shared with the frontend, which serves and
    /// streams it; only this orchestrator and the ready frontend write to it,
    /// and only through [`SessionSetupState`]'s own transition methods.
    setup_state: Arc<std::sync::RwLock<SessionSetupState>>,
    /// The session row whose `setup_status` column this run advances.
    store: Arc<SqliteSessionStore>,
    /// Where the terminal `setup_state.json` snapshot is written.
    paths: ApiPaths,
    /// Fired to abandon the setup (a cancelled `/v1/worker/runs` command). Never fires
    /// unless the caller installs one with [`SessionSetup::with_cancellation`].
    cancel: tokio_util::sync::CancellationToken,
}

impl SessionSetup {
    pub fn new(
        session_id: String,
        plan: SessionCreatePlan,
        engines: Engines,
        sessions: Arc<SessionManager>,
        setup_state: Arc<std::sync::RwLock<SessionSetupState>>,
        store: Arc<SqliteSessionStore>,
        paths: ApiPaths,
    ) -> Self {
        Self {
            session_id,
            plan,
            engines,
            sessions,
            setup_state,
            store,
            paths,
            cancel: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Observe `token`: between stages, and around the ready checks. A fired
    /// token records `failed` with `error.stage = "cancelled"`,
    /// `message = "session setup cancelled"`, deletes a remote clone, persists
    /// `"failed"` and finishes. A blocking git operation already running is
    /// not interrupted; the token is honoured at the next check.
    pub fn with_cancellation(mut self, token: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = token;
        self
    }

    /// Apply one transition to the shared setup state. Every write this
    /// orchestrator makes goes through here, so the lock is never held across
    /// an await and the transition rules stay in Layer 0.
    fn state<T>(&self, apply: impl FnOnce(&mut SessionSetupState) -> T) -> T {
        let mut state = self
            .setup_state
            .write()
            .expect("session setup state lock poisoned");
        apply(&mut state)
    }

    /// Enter a lifecycle status and persist it to the session row.
    fn enter_status(&self, status: SessionSetupStatus) {
        self.state(|s| s.enter_status(status));
        self.save_status(status);
    }

    /// Persist `status` to the session row. The in-memory state (and the
    /// `setup_state.json` written at finish) stays authoritative for this
    /// run, so a failed row write is logged rather than ending the setup.
    fn save_status(&self, status: SessionSetupStatus) {
        if let Err(e) = self.store.update_setup_status(&self.session_id, status) {
            tracing::error!(
                session_id = %self.session_id,
                ?status,
                error = %e,
                "Failed to persist the session setup status"
            );
        }
    }

    /// Record a terminal failure in the state and broadcast it. The caller
    /// still decides when to persist the `"failed"` status relative to
    /// deleting a partial clone.
    fn mark_failed(&self, presenter: &mut dyn SessionSetupPresenter, stage: &str, error: &str) {
        self.state(|s| s.mark_failed(stage, error));
        presenter.emit(SetupEventPayload::SetupFailed {
            stage: stage.to_string(),
            error: error.to_string(),
        });
    }

    /// Set the human-readable stage line and broadcast the machine-keyed
    /// stage change together, which is how every stage in the run reports.
    fn stage(&self, presenter: &mut dyn SessionSetupPresenter, stage: &str, message: &str) {
        self.state(|s| s.set_stage(message));
        presenter.emit(SetupEventPayload::StageChanged {
            stage: stage.to_string(),
            message: message.to_string(),
        });
    }

    /// Save the terminal snapshot before publishing the terminal row status.
    /// Command admission reads this snapshot rather than the frontend's live
    /// bus, so publishing `failed` first can lose its reason during the gap.
    fn persist_status(&self, status: SessionSetupStatus) {
        if status == SessionSetupStatus::Failed {
            self.engines
                .ephemeral_secrets
                .remove_session_git_auth(&self.session_id);
        }
        // Command admission can observe the row immediately. Publish the
        // snapshot first, so it never sees a terminal row without its source
        // while finish() is still pending.
        self.save_snapshot();
        self.save_status(status);
    }

    /// The authority this session is opened with: the plan's, for a local
    /// session; for a remote session, awman's clone inside this session's
    /// own directory and nothing else.
    fn mount_authority(
        &self,
    ) -> Result<crate::data::mount_authority::MountAuthority, crate::data::error::DataError> {
        let refused = |reason: String| crate::data::error::DataError::InvalidPath {
            path: self.plan.resolved_workdir.clone(),
            reason,
        };
        match (self.plan.kind, &self.plan.mount_authority) {
            (SessionKind::Local, Some(authority)) => Ok(authority.clone()),
            (SessionKind::Local, None) => Err(refused(
                "the session plan carries no mount authority".into(),
            )),
            (SessionKind::Remote, _) => {
                let clone = self
                    .plan
                    .cloned_path
                    .as_deref()
                    .unwrap_or(&self.plan.resolved_workdir);
                crate::data::mount_authority::MountAuthority::remote_clone(
                    clone,
                    &self.paths.session_dir(&self.session_id),
                )
                .map_err(|e| refused(e.to_string()))
            }
        }
    }

    fn save_snapshot(&self) {
        let snapshot = self
            .setup_state
            .read()
            .expect("session setup state lock poisoned")
            .clone();
        if let Err(e) = self.paths.save_setup_state(&self.session_id, &snapshot) {
            tracing::error!(
                session_id = %self.session_id,
                error = %e,
                "Failed to persist setup_state.json"
            );
        }
    }

    /// Write the final snapshot and let the frontend retire its machinery.
    /// This also retries a failed pre-publication snapshot write.
    async fn finish(&self, presenter: &mut dyn SessionSetupPresenter) {
        self.save_snapshot();
        presenter.finished().await;
    }

    /// Delete a remote session's cloned directory on the failure paths that
    /// must not leave an orphaned clone behind. Runs the blocking filesystem
    /// removal off the async runtime. The setup has already failed with its
    /// own error, so a failed removal is logged, not returned.
    async fn delete_clone(&self) {
        if let Some(dest) = self.plan.cloned_path.clone() {
            let git = Arc::clone(&self.engines.git_engine);
            let path = dest.clone();
            let removed = tokio::task::spawn_blocking(move || git.delete_directory(&dest))
                .await
                .map_err(|e| e.to_string())
                .and_then(|result| result.map_err(|e| e.to_string()));
            if let Err(error) = removed {
                tracing::error!(
                    session_id = %self.session_id,
                    path = %path.display(),
                    %error,
                    "Failed to delete the partial session clone"
                );
            }
        }
    }

    /// Record a remote-stage failure and retire the run: broadcast it, delete
    /// the partial clone, persist `"failed"`, then finish. Every failure in
    /// [`Self::prepare_clone`] ends here so none can leave a clone behind.
    async fn fail_remote(
        &self,
        presenter: &mut dyn SessionSetupPresenter,
        stage: &str,
        error: &str,
    ) {
        self.fail_remote_coded(presenter, stage, None, error).await
    }

    /// [`Self::fail_remote`] with an explicit stable `setup_error.code`.
    async fn fail_remote_coded(
        &self,
        presenter: &mut dyn SessionSetupPresenter,
        stage: &str,
        code: Option<&str>,
        error: &str,
    ) {
        self.mark_failed(presenter, stage, error);
        if let Some(code) = code {
            self.state(|s| {
                if let Some(error) = &mut s.error {
                    error.code = Some(code.to_string());
                }
            });
        }
        // A failed setup never runs a command: release the credential now.
        self.engines
            .ephemeral_secrets
            .remove_session_git_auth(&self.session_id);
        self.delete_clone().await;
        self.persist_status(SessionSetupStatus::Failed);
        self.finish(presenter).await;
    }

    /// Record a cancelled setup and retire the run: broadcast it, delete a
    /// remote session's clone, persist `"failed"`, then finish.
    async fn fail_cancelled(&self, presenter: &mut dyn SessionSetupPresenter) {
        tracing::info!(session_id = %self.session_id, "Session setup cancelled");
        self.engines
            .ephemeral_secrets
            .remove_session_git_auth(&self.session_id);
        self.mark_failed(presenter, SETUP_CANCELLED_STAGE, "session setup cancelled");
        if self.plan.kind == SessionKind::Remote {
            self.delete_clone().await;
        }
        self.persist_status(SessionSetupStatus::Failed);
        self.finish(presenter).await;
    }

    /// The session's transport (WI 0145): its in-memory credential through
    /// the daemon socket when the row carries a `git_auth` marker.
    fn session_transport(
        &self,
    ) -> Result<crate::engine::git::transport::HostGitTransport, crate::command::error::CommandError>
    {
        let marker = self
            .store
            .get_session(&self.session_id)
            .map_err(crate::command::error::CommandError::Data)?
            .and_then(|row| row.git_auth_kind);
        crate::command::session_git_transport::session_transport(
            &self.engines,
            &self.session_id,
            marker.as_deref(),
        )
    }

    /// One cancellation check point: `true` once the token has fired, after
    /// the cancel has been recorded and the run retired; the caller stops.
    /// Setup never goes on from something else if `from` can't be used.
    async fn start_from_snapshot(
        &self,
        presenter: &mut dyn SessionSetupPresenter,
    ) -> Result<(), ()> {
        let Some(snapshots) = self.plan.snapshots.clone() else {
            return Ok(());
        };
        if snapshots.from.is_some() {
            let message = "Starting from the workspace snapshot...";
            self.stage(presenter, "restoring_snapshot", message);
        }
        let cancel = self.cancel.clone();
        let started = match self.session_transport() {
            Err(error) => Err(error),
            Ok(transport) => {
                let url = self.plan.repo_url.clone().unwrap_or_default();
                let start = SnapshotStart {
                    store: self.store.clone(),
                    session: self.session_id.clone(),
                    clone: self.plan.resolved_workdir.clone(),
                    branch: self.plan.branch.clone(),
                    snapshots,
                    method: self.engines.git_engine.snapshot_store(url, transport),
                };
                tokio::task::spawn_blocking(move || start.run(&TransportGuard::new(cancel)))
                    .await
                    .unwrap_or_else(|error| Err(CommandError::Other(error.to_string())))
            }
        };
        if self.cancelled_here(presenter).await {
            return Err(());
        }
        if let Err(error) = started {
            tracing::error!(session_id = %self.session_id, %error, "Could not start from the snapshot");
            // Only if it isn't there. A caller may give it up for that, and not
            // for a remote that it can't reach at the moment.
            let gone = matches!(
                error,
                CommandError::SnapshotNotFound { .. }
                    | CommandError::Engine(EngineError::SnapshotNotFound { .. })
            );
            let code = gone.then_some("snapshot_not_found");
            self.fail_remote_coded(presenter, "snapshot", code, &error.to_string())
                .await;
            return Err(());
        }
        Ok(())
    }

    /// Only for a session with snapshots, which must not hold awman's files.
    async fn untracked_files(&self) -> Option<Vec<String>> {
        self.plan.snapshots.as_ref()?;
        let root = self.plan.resolved_workdir.clone();
        let listed = self
            .blocking_git("list files", move |git| git.untracked_files(&root))
            .await;
        listed
            .inspect_err(|error| {
                tracing::error!(session_id = %self.session_id, %error, "Failed to list the clone's files")
            })
            .ok()
    }

    async fn record_placed_files(&self, before: &[String]) {
        let after = self.untracked_files().await.unwrap_or_default();
        let Ok(root) = WorkTree::open(&self.plan.resolved_workdir) else {
            return;
        };
        let placed: std::collections::BTreeMap<_, _> = after
            .into_iter()
            .filter(|path| !before.contains(path))
            .filter_map(|path| hash_of(&root, &path).map(|hash| (path, hash)))
            .collect();
        if placed.is_empty() {
            return;
        }
        if let Err(error) = self.store.set_placed_files(&self.session_id, &placed) {
            tracing::error!(session_id = %self.session_id, %error, "Failed to record awman's own files");
        }
    }

    async fn cancelled_here(&self, presenter: &mut dyn SessionSetupPresenter) -> bool {
        if !self.cancel.is_cancelled() {
            return false;
        }
        self.fail_cancelled(presenter).await;
        true
    }

    /// Run one blocking git operation off the async runtime, turning a panic
    /// in the task into an [`EngineError::Git`] naming `what`.
    async fn blocking_git<T: Send + 'static>(
        &self,
        what: &'static str,
        op: impl FnOnce(&crate::engine::git::GitEngine) -> Result<T, EngineError> + Send + 'static,
    ) -> Result<T, EngineError> {
        let git = Arc::clone(&self.engines.git_engine);
        tokio::task::spawn_blocking(move || op(&git))
            .await
            .unwrap_or_else(|join_err| {
                Err(EngineError::Git(format!(
                    "{what} task panicked: {join_err}"
                )))
            })
    }

    /// The remote-only stages: clone the default branch, set up the session
    /// branch, then merge `merge_refs` into it. `Err(())` means a stage failed
    /// and the failure has already been recorded, the clone deleted and the
    /// run finished; the caller just stops.
    pub(crate) async fn prepare_clone(
        &self,
        presenter: &mut dyn SessionSetupPresenter,
    ) -> Result<(), ()> {
        let session_id = &self.session_id;

        // ── Stage 1: clone repository ────────────────────────────────────────
        self.enter_status(SessionSetupStatus::CloningRepository);
        let msg = format!(
            "Cloning {}...",
            crate::data::git_transport::SafeRemote::from_url(
                self.plan.repo_url.as_deref().unwrap_or("")
            )
        );
        self.stage(presenter, "cloning_repository", &msg);
        presenter.log(&format!(
            "state → {:?}: clone stage",
            SessionSetupStatus::CloningRepository
        ));

        let url = self.plan.repo_url.clone().unwrap_or_default();
        let dest = self
            .plan
            .cloned_path
            .clone()
            .expect("remote sessions have cloned_path");
        tracing::info!(
            session_id = %session_id,
            repo_url = %crate::data::git_transport::SafeRemote::from_url(&url),
            dest = %dest.display(),
            "Cloning remote repository (default branch)"
        );
        let dest_for_clone = dest.clone();
        let mut clone_sink = presenter.git_log_sink();
        // Clone the repository's default branch regardless of `plan.branch`.
        // A full clone, so every remote branch is available as
        // `origin/<name>` to the branch and merge stages below. A cancel kills
        // the clone, which may otherwise wait on an unresponsive origin forever.
        let cancel = self.cancel.clone();
        let transport = match self.session_transport() {
            Ok(transport) => transport,
            Err(error) => {
                // `credentials_lost` (or an unreadable row): nothing is cloned.
                self.fail_remote_coded(
                    presenter,
                    error.stage(),
                    Some(error.code()),
                    &error.to_string(),
                )
                .await;
                return Err(());
            }
        };
        let clone_result = self
            .blocking_git("clone", move |git| {
                git.clone_with_transport(
                    &url,
                    None,
                    &dest_for_clone,
                    &transport,
                    &mut *clone_sink,
                    &crate::engine::git::transport::TransportGuard::new(cancel),
                )
            })
            .await;
        if self.cancelled_here(presenter).await {
            return Err(());
        }
        if let Err(e) = clone_result {
            tracing::error!(session_id = %session_id, error = %e, "Clone failed");
            self.fail_remote(
                presenter,
                if matches!(e, EngineError::GitAuth { .. }) {
                    "git_auth"
                } else {
                    "clone"
                },
                &e.to_string(),
            )
            .await;
            return Err(());
        }
        tracing::info!(session_id = %session_id, "Repository cloned");
        presenter.emit(SetupEventPayload::StageChanged {
            stage: "cloning_repository_done".to_string(),
            message: "Repository cloned".to_string(),
        });

        // ── Stage 2: set up branch ───────────────────────────────────────────
        let Some(branch) = self.plan.branch.clone() else {
            return Ok(());
        };
        self.enter_status(SessionSetupStatus::SettingUpBranch);
        let msg = format!("Checking out branch '{branch}'...");
        self.stage(presenter, "setting_up_branch", &msg);
        presenter.log(&format!(
            "state → {:?}: branch={branch}",
            SessionSetupStatus::SettingUpBranch
        ));
        tracing::info!(session_id = %session_id, branch = %branch, "Setting up branch");

        match self.setup_branch(presenter, &dest, &branch).await {
            Ok(disposition) => {
                tracing::info!(
                    session_id = %session_id,
                    branch = %branch,
                    disposition = %disposition,
                    "Branch ready"
                );
                presenter.emit(SetupEventPayload::StageChanged {
                    stage: "branch_ready".to_string(),
                    message: format!("Branch '{branch}' {disposition}"),
                });
            }
            Err(e) => {
                tracing::error!(session_id = %session_id, error = %e, "Branch setup failed");
                self.fail_remote(presenter, "branch", &e).await;
                return Err(());
            }
        }
        if self.cancelled_here(presenter).await {
            return Err(());
        }

        // ── Stage 2b: merge refs ─────────────────────────────────────────────
        if self.plan.merge_refs.is_empty() {
            return Ok(());
        }
        self.enter_status(SessionSetupStatus::MergingRefs);
        presenter.log(&format!(
            "state → {:?}: merge_refs={:?}",
            SessionSetupStatus::MergingRefs,
            self.plan.merge_refs
        ));
        if let Err(e) = self.merge_refs(presenter, &dest).await {
            tracing::error!(session_id = %session_id, error = %e, "Merging refs failed");
            self.fail_remote(
                presenter,
                if matches!(e, EngineError::GitAuth { .. }) {
                    "git_auth"
                } else {
                    "merging_refs"
                },
                &e.to_string(),
            )
            .await;
            return Err(());
        }
        Ok(())
    }

    /// Put the clone on `branch`. A branch already on origin is checked out
    /// (and refuses a `base_ref`, which would otherwise be silently ignored);
    /// a new one is cut from `base_ref` or `origin/HEAD`. Returns how the
    /// branch was obtained, for the `branch_ready` message.
    async fn setup_branch(
        &self,
        presenter: &mut dyn SessionSetupPresenter,
        dest: &std::path::Path,
        branch: &str,
    ) -> Result<String, String> {
        let exists_on_origin = {
            let (dest, branch) = (dest.to_path_buf(), branch.to_string());
            self.blocking_git("branch", move |git| {
                // A failed Git query is an error, never "absent on origin".
                Ok(git.try_remote_ref_sha(&dest, "origin", &branch)?.is_some())
            })
            .await
            .map_err(|e| e.to_string())?
        };
        let base_ref = self.plan.base_ref.clone();
        let (dest, branch) = (dest.to_path_buf(), branch.to_string());
        let mut sink = presenter.git_log_sink();
        match (exists_on_origin, base_ref) {
            (true, Some(_)) => Err(format!(
                "branch '{branch}' already exists on origin; omit base_ref to continue it"
            )),
            (true, None) => self
                .blocking_git("branch", move |git| {
                    git.checkout_remote_branch_logged(&dest, &branch, &mut *sink)
                })
                .await
                .map(str::to_string)
                .map_err(|e| e.to_string()),
            (false, base_ref) => self
                .blocking_git("branch", move |git| {
                    let start = match base_ref {
                        Some(base) => git.resolve_base_ref_logged(&dest, &base, &mut *sink)?,
                        None => "refs/remotes/origin/HEAD".to_string(),
                    };
                    git.create_branch_from_logged(&dest, &branch, &start, &mut *sink)?;
                    Ok(format!("created from {start}"))
                })
                .await
                .map_err(|e| e.to_string()),
        }
    }

    /// Merge each `merge_refs` entry, in order, with a merge commit for each.
    /// The first missing ref or conflict stops the stage; the engine leaves the
    /// clone as it was, and its error names the conflicting paths.
    async fn merge_refs(
        &self,
        presenter: &mut dyn SessionSetupPresenter,
        dest: &std::path::Path,
    ) -> Result<(), EngineError> {
        let (repo, url, refs, cancel) = (
            dest.to_path_buf(),
            self.plan.repo_url.clone().unwrap_or_default(),
            self.plan.merge_refs.clone(),
            self.cancel.clone(),
        );
        let mut fetch_sink = presenter.git_log_sink();
        let transport = self
            .session_transport()
            .map_err(|e| EngineError::Config(e.to_string()))?;
        self.blocking_git("fetch", move |git| {
            git.fetch_missing_merge_refs(
                &repo,
                &url,
                &refs,
                &transport,
                &mut *fetch_sink,
                &crate::engine::git::transport::TransportGuard::new(cancel),
            )
        })
        .await?;
        // The clone may have no `user.name` / `user.email` (a fresh server);
        // the engine supplies awman's fallback for exactly the missing keys.
        let identity = {
            let dest = dest.to_path_buf();
            self.blocking_git("merge", move |git| git.commit_identity(&dest))
                .await?
        };
        presenter.log(&identity.describe());

        let total = self.plan.merge_refs.len();
        for (i, merge_ref) in self.plan.merge_refs.iter().enumerate() {
            let msg = format!("Merging origin/{merge_ref} ({}/{total})...", i + 1);
            self.stage(presenter, "merging_refs", &msg);
            let (dest, r, id) = (dest.to_path_buf(), merge_ref.clone(), identity.clone());
            let mut sink = presenter.git_log_sink();
            let outcome = self
                .blocking_git("merge", move |git| {
                    git.merge_ref_logged(&dest, &r, &id, &mut *sink)
                })
                .await?;
            let message = match outcome {
                MergeRefOutcome::Merged { sha } => {
                    format!("Merged origin/{merge_ref} ({})", &sha[..sha.len().min(8)])
                }
                MergeRefOutcome::AlreadyUpToDate => format!("origin/{merge_ref} already merged"),
            };
            tracing::info!(session_id = %self.session_id, merge_ref = %merge_ref, "{message}");
            presenter.emit(SetupEventPayload::StageChanged {
                stage: "merge_ref_done".to_string(),
                message,
            });
        }
        Ok(())
    }

    /// Run the full setup sequence, reporting progress and terminal state via
    /// `presenter`. Returns when setup reaches a terminal state (ready or
    /// failed), the snapshot is on disk, and the frontend has been told to
    /// retire its per-session machinery.
    pub async fn run(&self, presenter: &mut dyn SessionSetupPresenter) {
        // Covers every failed return, dropped future and unwind after clone.
        struct RetireFailed<'a>(&'a SessionSetup);
        impl Drop for RetireFailed<'_> {
            fn drop(&mut self) {
                let ready = self
                    .0
                    .setup_state
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .status
                    == SessionSetupStatus::Ready;
                if !ready {
                    self.0
                        .engines
                        .ephemeral_secrets
                        .remove_session_git_auth(&self.0.session_id);
                }
            }
        }
        let _retire_failed = RetireFailed(self);
        let session_id = &self.session_id;

        // Delay setup work briefly so the frontend's acknowledgement (the API's
        // 202) can be flushed before any setup work runs. Critical when the
        // tokio runtime is single-threaded (e.g. `#[tokio::test]`).
        tokio::time::sleep(Duration::from_millis(50)).await;
        if self.cancelled_here(presenter).await {
            return;
        }

        tracing::info!(
            session_id = %session_id,
            session_type = %self.plan.kind,
            workdir = %self.plan.resolved_workdir.display(),
            repo_url = %crate::data::git_transport::SafeRemote::from_url(self.plan.repo_url.as_deref().unwrap_or("")),
            branch = self.plan.branch.as_deref().unwrap_or(""),
            "Beginning session setup"
        );

        presenter.log(&format!(
            "state → {:?}: starting setup (type={}, workdir={})",
            SessionSetupStatus::Initializing,
            self.plan.kind,
            self.plan.resolved_workdir.display()
        ));

        // ── [remote only] Stages 1-2b: clone, branch, merges ─────────────────
        if self.plan.kind == SessionKind::Remote
            && (self.prepare_clone(presenter).await.is_err()
                || self.start_from_snapshot(presenter).await.is_err())
        {
            return;
        }
        // After the merges (or straight after the clone/branch when there are
        // none), and before the session is opened.
        if self.cancelled_here(presenter).await {
            return;
        }

        // ── Stage 3 (all): open Session ──────────────────────────────────────
        self.enter_status(SessionSetupStatus::RunningReady);
        self.state(|s| s.set_stage("Opening session..."));
        presenter.emit(SetupEventPayload::StageChanged {
            stage: "running_ready".to_string(),
            message: "Opening session and running ready checks...".to_string(),
        });
        presenter.log(&format!(
            "state → {:?}: opening session at {}",
            SessionSetupStatus::RunningReady,
            self.plan.resolved_workdir.display()
        ));
        tracing::info!(
            session_id = %session_id,
            workdir = %self.plan.resolved_workdir.display(),
            "Opening session"
        );

        // The session may mount only what admission authorized. A remote
        // session's authority is derived from awman's own clone, which exists
        // only now. Opening fails if the root the session would resolve is
        // anything else (an enclosing checkout, a path replaced since
        // admission): never a silent widening to a parent.
        let opened = self.mount_authority().and_then(|authority| {
            self.sessions
                .open_or_create_with_key(
                    Some(self.session_id.clone()),
                    self.plan.resolved_workdir.clone(),
                    SessionOpenOptions {
                        mount_authority: Some(authority.clone()),
                        project: self.plan.project.as_ref().map(|p| p.pin.membership()),
                        ..Default::default()
                    },
                )
                .map(|session| (session, authority))
        });
        // WI 0045: pin the admitted project now, so every later invocation
        // re-pins within exactly these authorities, and persist it.
        let opened = opened.and_then(|(session, authority)| {
            if let Some(admission) = &self.plan.project {
                let mut guard = session.try_write().map_err(|_| {
                    crate::data::error::DataError::Other("new session is locked".into())
                })?;
                guard.pin_project(admission.pin.clone(), &admission.record)?;
                drop(guard);
                self.store.set_project_membership(
                    &self.session_id,
                    Some(admission.pin.project_id),
                    Some(&admission.pin),
                )?;
            }
            Ok((session, authority))
        });
        // Persisted with the row so a restart can revalidate it; a session
        // whose authority is not durable is not set up.
        let opened = opened.and_then(|(session, authority)| {
            self.store
                .set_mount_authority(&self.session_id, &authority)
                .map(|()| session)
        });
        let session = match opened {
            Ok(session) => session,
            Err(e) => {
                tracing::error!(
                    session_id = %session_id,
                    error = %e,
                    "Session setup failed: could not open session"
                );
                self.mark_failed(presenter, "session_open", &e.to_string());
                if self.plan.kind == SessionKind::Remote {
                    self.delete_clone().await;
                }
                self.persist_status(SessionSetupStatus::Failed);
                self.finish(presenter).await;
                return;
            }
        };

        crate::command::context::session_binding::apply(
            &mut *session.write().await,
            self.plan.context_key.as_ref().map(|k| k.as_str()),
        );

        // For remote sessions, replace the default Local session_type so that
        // downstream consumers (e.g. worktree suppression in ExecWorkflowCommand)
        // see the correct variant.
        if self.plan.kind == SessionKind::Remote {
            if let Some(cloned_path) = self.plan.cloned_path.clone() {
                let repo_url = self.plan.repo_url.clone().unwrap_or_default();
                let branch = self.plan.branch.clone().unwrap_or_default();
                session.write().await.set_session_type(SessionType::Remote {
                    repo_url,
                    branch,
                    cloned_path,
                });
            }
        }

        // The session is registered by `open_or_create_with_key` above; this
        // is the assertion the API observer used to make on the orchestrator's
        // behalf (WI 0114 F-41). `session` is held for the ready stage below.
        if self.sessions.get_by_key(session_id).is_none() {
            tracing::error!(session_id = %session_id, "SessionSetup did not register its session");
        }
        tracing::info!(session_id = %session_id, "Session opened, running ReadyEngine");

        // ── Stage 4 (all): run ReadyEngine ───────────────────────────────────
        // Use the same agent name and idempotency semantics as the CLI/TUI
        // `awman ready` (no `--build`, no `--refresh`): the engine checks
        // `image_exists` and `Dockerfile.<agent>` on disk and skips re-building
        // / re-downloading when they're already present. The agent is read from
        // the cloned repo's `.awman/config.json` (with global-config and
        // hard-coded "claude" fallbacks), matching the CLI/TUI path — anything
        // else mis-targets the per-agent Dockerfile lookup and re-downloads the
        // template every session.
        let session_guard = session.read().await;
        //
        // A session created with `agents` prepares those instead. A cloned
        // repository can define some of them, so they are resolved here.
        let resolved = match self.plan.agents.first() {
            None => LaunchPolicy::for_session(&session_guard)
                .resolve_agent(&None)
                .map_err(|e| e.to_string()),
            Some(first) => self
                .plan
                .agents
                .iter()
                .try_for_each(|agent| {
                    crate::engine::agent::AgentRegistry::resolve_for_session(&session_guard, agent)
                        .map(drop)
                })
                .map(|()| first.clone())
                .map_err(|e| e.to_string()),
        };
        let agent = match resolved {
            Ok(a) => a,
            Err(e) => {
                drop(session_guard);
                tracing::error!(session_id = %session_id, error = %e, "Failed to resolve agent");
                self.mark_failed(presenter, "resolve_agent", &e.to_string());
                self.persist_status(SessionSetupStatus::Failed);
                self.finish(presenter).await;
                return;
            }
        };
        // ReadyEngine drives the image flow through the container runtime
        // handle; an engine bundle without one is reported, never a panic.
        let container_runtime = match self.engines.require_container_runtime() {
            Ok(rt) => Arc::clone(rt),
            Err(e) => {
                drop(session_guard);
                tracing::error!(session_id = %session_id, error = %e, "Runtime unsupported for session setup");
                self.mark_failed(presenter, "ready", &e.to_string());
                self.persist_status(SessionSetupStatus::Failed);
                self.finish(presenter).await;
                return;
            }
        };
        let ready_options = ReadyEngineOptions {
            agent,
            only_agents: self.plan.agents.clone(),
            refresh: None,
            // API setup builds missing or stale source images without
            // forcing a rebuild.
            image_policy: crate::engine::image_prep::BuildPolicy::SessionSetup,
            // Default session setup keeps its full checks; only an explicit
            // `ready --prepare-only` selects image-only preparation.
            preparation: crate::data::preparation::PreparationPolicy::Full,
            cancel: self.cancel.clone(),
        };
        let (resolved_builtin, data_home) = match ReadyEngine::builtin_inputs(
            &session_guard,
            container_runtime.as_ref(),
        )
        .and_then(|resolved| {
            crate::data::fs::data_paths::data_home(session_guard.effective_config().env())
                .map(|data_home| (resolved, data_home))
        }) {
            Ok(resolved) => resolved,
            Err(e) => {
                drop(session_guard);
                tracing::error!(session_id = %session_id, error = %e, "Invalid builtin configuration");
                self.mark_failed(presenter, "ready", &e.to_string());
                self.persist_status(SessionSetupStatus::Failed);
                self.finish(presenter).await;
                return;
            }
        };
        let mut ready_engine = ReadyEngine::new(
            resolved_builtin,
            data_home.into(),
            Arc::new(session_guard.clone()),
            container_runtime,
            Arc::clone(&self.engines.agent_engine),
            ready_options,
        );
        drop(session_guard);

        // What the ready run adds to the clone is awman's, not the agent's.
        let before = self.untracked_files().await;
        let mut setup_frontend = presenter.ready_frontend();

        // Cap ReadyEngine at 10 minutes — any legitimate run, including a clean
        // base-image build, completes well within this. If the wall-clock exceeds
        // the cap (e.g. Docker daemon is unresponsive), mark the setup as failed
        // so the session row reaches a terminal state and the bus is cleaned up.
        //
        // A cancel drops the ready future, which cancels an in-flight import.
        let ready_fut = ready_engine.run_to_completion(&mut *setup_frontend);
        let cancel = self.cancel.clone();
        let ready_outcome = tokio::select! {
            // A cancel and a finished ready run that are both ready: the
            // cancel wins (and is rechecked below before `ready` is published).
            biased;
            _ = cancel.cancelled() => {
                self.fail_cancelled(presenter).await;
                return;
            }
            outcome = tokio::time::timeout(Duration::from_secs(600), ready_fut) => outcome,
        };
        if self.cancelled_here(presenter).await {
            return;
        }

        match ready_outcome {
            // The engine records a failed build or import as a summary row,
            // not an error. Such a session must not be announced as ready:
            // its agent would run on a stale (or no) image.
            Ok(Ok(summary)) if !summary.is_ready() => {
                let reason = summary
                    .not_ready_reason()
                    .unwrap_or_else(|| "a required image stage did not complete".to_string());
                tracing::error!(
                    session_id = %session_id,
                    error = %reason,
                    "Session setup did not prepare its images"
                );
                // Keep the summary so clients can show which stage failed.
                self.state(|s| s.ready_summary = Some(summary.clone()));
                self.mark_failed(presenter, "ready", &reason);
                if self.plan.kind == SessionKind::Remote {
                    self.delete_clone().await;
                }
                self.persist_status(SessionSetupStatus::Failed);
            }
            Ok(Ok(summary)) => {
                if let Some(before) = before {
                    self.record_placed_files(&before).await;
                }
                self.state(|s| s.set_ready(summary.clone()));
                presenter.emit(SetupEventPayload::SetupComplete {
                    ready_summary: Box::new(summary),
                });
                self.persist_status(SessionSetupStatus::Ready);
                tracing::info!(session_id = %session_id, "Session setup complete");
            }
            Ok(Err(e)) => {
                tracing::error!(
                    session_id = %session_id,
                    error = %e,
                    "Session setup failed during ready"
                );
                self.mark_failed(presenter, "ready", &e.to_string());
                if self.plan.kind == SessionKind::Remote {
                    self.delete_clone().await;
                }
                self.persist_status(SessionSetupStatus::Failed);
            }
            Err(_elapsed) => {
                let msg = "ReadyEngine exceeded the 600s setup deadline".to_string();
                tracing::error!(session_id = %session_id, "{msg}");
                self.mark_failed(presenter, "ready_timeout", &msg);
                if self.plan.kind == SessionKind::Remote {
                    self.delete_clone().await;
                }
                self.persist_status(SessionSetupStatus::Failed);
            }
        }

        self.finish(presenter).await;
    }
}

/// Reopen a persisted API session after a restart, holding it to its saved
/// mount authority.
///
/// The saved authority is an upper bound: the current `policy` must still
/// grant the saved workdir at the same canonical path
/// ([`revalidate_restored_authority`](crate::command::session_create::revalidate_restored_authority)).
/// A row with no saved authority (written before authorities were recorded),
/// one the policy no longer grants, or one whose path changed is still
/// restored, so status and close keep working, but with its authority
/// withdrawn: every launch is refused with
/// `mount_authority_revalidation_required`. Nothing is inferred from the
/// workdir or from Git discovery. The session is rooted at its saved workdir
/// exactly; restore never walks up to an enclosing checkout.
pub fn restore_session(
    store: &SqliteSessionStore,
    record: &crate::data::fs::api_db::SessionRecord,
    policy: &crate::command::session_create::SessionCreatePolicy,
    env: &crate::data::config::env::EnvSnapshot,
    git: &dyn crate::data::session::GitRootResolver,
) -> Result<crate::data::session::Session, crate::data::error::DataError> {
    use crate::data::session::{Session, SessionMountAuthority, StaticGitRootResolver};
    let workdir = std::path::PathBuf::from(&record.workdir);
    let kind = if record.session_type == SessionKind::Remote.as_str() {
        SessionKind::Remote
    } else {
        SessionKind::Local
    };
    let saved = store.mount_authority(&record.id).unwrap_or_else(|error| {
        tracing::error!(session_id = %record.id, %error, "Failed to read saved mount authority");
        None
    });
    let authority = crate::command::session_create::revalidate_restored_authority(
        policy,
        kind,
        &workdir,
        saved.as_deref(),
        git,
    );
    let resolver = StaticGitRootResolver::new(&workdir);
    let open = |mount_authority| {
        Session::open_or_workdir_fallback(
            workdir.clone(),
            &resolver,
            SessionOpenOptions {
                env: Some(env.clone()),
                mount_authority,
                ..Default::default()
            },
        )
    };
    let withdrawn = |reason: String| {
        open(None).map(|mut session| {
            session.require_mount_revalidation(reason);
            session
        })
    };
    let session = match authority {
        Ok(authority) => open(Some(authority)).or_else(|error| withdrawn(error.to_string())),
        Err(reason) => withdrawn(reason),
    }?;
    let session = restore_project(store, record, policy, env, git, session);
    if let SessionMountAuthority::RevalidationRequired { reason } = session.mount_authority() {
        tracing::warn!(session_id = %record.id, workdir = %record.workdir, %reason, "Restored session needs its mount authority revalidated; launches are refused");
    }
    Ok(session)
}

/// WI 0045: restore a named-project session's membership and re-admit its
/// pin under the current policy. A record without a project ID is Default.
/// A present but unusable project never becomes Default: the session keeps
/// its membership when known and every launch is refused until repaired.
fn restore_project(
    store: &SqliteSessionStore,
    record: &crate::data::fs::api_db::SessionRecord,
    policy: &crate::command::session_create::SessionCreatePolicy,
    env: &crate::data::config::env::EnvSnapshot,
    git: &dyn crate::data::session::GitRootResolver,
    mut session: crate::data::session::Session,
) -> crate::data::session::Session {
    use crate::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    use crate::data::project::{ProjectPin, ProjectStore};
    let Some(project_id) = record.project_id.as_deref() else {
        return session;
    };
    let pin = store
        .project_pin(&record.id)
        .ok()
        .flatten()
        .and_then(|text| ProjectPin::from_persisted(&text).ok())
        .filter(|pin| pin.project_id.to_string() == project_id);
    let Some(pin) = pin else {
        session.require_mount_revalidation(format!(
            "project {project_id}: the saved project pin is missing or unreadable"
        ));
        return session;
    };
    let membership = pin.membership();
    if let Err(e) = session.set_project_membership(membership.clone()) {
        session.require_mount_revalidation(format!("project {project_id}: {e}"));
        return session;
    }
    let admitted = ProjectStore::from_env(env)
        .map_err(crate::command::error::CommandError::from)
        .and_then(|projects| {
            ProjectSessionBinder::with_resolver(&projects, git)
                .with_env(env)
                .resolve_pin(&membership, &BindingAuthorizer::ApiPolicy { policy, git })
        })
        .and_then(|(fresh, current)| {
            // Never widen: the restored session keeps its admitted roots.
            if fresh
                .bindings
                .iter()
                .any(|b| !pin.bindings.iter().any(|o| o.host_root == b.host_root))
            {
                return Err(
                    crate::command::error::CommandError::ProjectBindingUnauthorized {
                        slug: fresh.primary_binding().slug.to_string(),
                        reason: "the project gained bindings after this session was admitted"
                            .into(),
                    },
                );
            }
            session
                .pin_project(fresh, &current)
                .map_err(crate::command::error::CommandError::from)
        });
    if let Err(e) = admitted {
        session.require_mount_revalidation(format!("project {project_id}: {e}"));
    }
    session
}

#[cfg(test)]
mod persistence_contracts {
    use super::*;

    #[tokio::test]
    async fn failed_status_retains_its_reason_before_finish() {
        let s = awman_test_support::TestSandbox::for_test(
            awman_test_support::TestCase::component(
                "command::session_setup::persistence_contracts::failed_status_retains_its_reason_before_finish",
            ),
        );
        let env = crate::data::config::EnvSnapshot::from_instance_env(
            s.env()
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
            s.work(),
            vec![],
        );
        let engines = Engines::for_env(env.clone()).unwrap();
        let paths = ApiPaths::from_env(&env).unwrap();
        let store = Arc::new(SqliteSessionStore::open(&s.work()).unwrap());
        let sessions = Arc::new(SessionManager::in_memory(env));
        let id = crate::data::ids::WorkerSessionId::new().to_string();
        store
            .insert_session(&id, s.work().to_str().unwrap(), "2026-12-10T00:00:00Z")
            .unwrap();
        let setup = SessionSetup::new(
            id.clone(),
            SessionCreatePlan {
                context_key: None,
                kind: SessionKind::Local,
                resolved_workdir: s.work(),
                cloned_path: None,
                repo_url: None,
                branch: None,
                base_ref: None,
                merge_refs: vec![],
                push: false,
                mount_authority: None,
                project: None,
                snapshots: None,
                agents: vec![],
            },
            engines.clone(),
            sessions.clone(),
            Arc::new(std::sync::RwLock::new(SessionSetupState::new())),
            store.clone(),
            paths.clone(),
        );
        setup.state(|state| state.mark_failed("ready", "Dockerfile outside the git root"));
        setup.persist_status(SessionSetupStatus::Failed);
        // Another request can observe the terminal row before finish() runs.
        // It must already have the setup source, rather than a generic refusal.
        assert_eq!(
            store.get_session(&id).unwrap().unwrap().setup_status,
            SessionSetupStatus::Failed
        );
        let readiness = crate::command::commands::api_server::ApiSessionLifecycle::new(
            store, engines, sessions, paths,
        )
        .setup_readiness(&id)
        .await;
        assert!(!readiness.is_ready());
        assert_eq!(
            readiness.error().unwrap()["message"],
            "Dockerfile outside the git root"
        );
    }
}
