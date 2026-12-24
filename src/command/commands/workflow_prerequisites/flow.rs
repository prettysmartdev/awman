//! `WorkflowPrerequisiteFlow` — turns a prerequisite report, the resolved
//! policy and a frontend into the run's `PrerequisiteGrants`.
//!
//! The engine (`PrerequisitePreflight`) only probes and reports. Every
//! decision is made here, in one order for every credential:
//!
//! 1. an explicit `--prerequisite-*` flag (a flag value *is* a grant, so the
//!    question is skipped, on a TTY too; `--yes` never grants);
//! 2. a `deny` policy, which is never asked about;
//! 3. a remembered decision from `~/.awman/prerequisite-grants.json`;
//! 4. an `allow` policy (only global config, a squad task or a flag can set
//!    one for a secret; repo config only narrows);
//! 5. a question, when a person is at the frontend;
//! 6. otherwise the headless answer, which is always "deny".
//!
//! Grants live in [`PreparedPrerequisites`], held by `ExecWorkflowCommand`
//! for the run and passed down. They are never put on a `Session`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::command::commands::agent_trust::TrustDecision;
use crate::command::dispatch::catalogue::FrontendKind;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::headless::HeadlessDefaults;
use crate::data::config::flags::{IdentityFlag, PrerequisiteFlags, SshFlag, TokenFlag};
use crate::data::config::workflows::{
    AcquirePolicy, CredentialUse, PolicySource, PrerequisitePolicy, UnresolvedMode,
};
use crate::data::fs::agent_trust::{TrustKey, TrustStore};
use crate::data::fs::prerequisite_grants::{
    GrantKey, PrerequisiteGrantStore, RememberedGrant, RememberedKind,
};
use crate::data::fs::ssh_keys::SshKeyInventory;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::prompt::Prompt;
use crate::data::session::{Session, SessionType};
use crate::data::workflow_definition::Workflow;
use crate::data::workflow_prerequisites::{
    AcquireScope, GitRemoteUrl, PrerequisiteCheck, PrerequisiteOrigin, PrerequisitePhase,
    PrerequisiteStatus, Remediation, WorkflowPrerequisite, WorkflowPrerequisiteReport,
    WorkflowPrerequisites,
};
use crate::engine::auth::credential::SecretString;
use crate::engine::auth::github_token::{
    GitHubTokenResolver, GitHubTokenResolverOptions, GITHUB_TOKEN_PROBE_TIMEOUT,
};
use crate::engine::auth::host_secret_command::{HostSecretCommand, HostStdin};
use crate::engine::auth::redaction::RedactionSet;
use crate::engine::workflow::prerequisite_grants::{
    DroppedGrant, GitIdentityGrant, IdentitySource, PrerequisiteGrants, SshGrant, TokenGrant,
    TokenGrantSource,
};
use crate::engine::workflow::prerequisites::{
    PreflightSources, PrerequisitePreflight, PrerequisitePreflightOptions, RememberedGrants,
};

use super::frontend::{
    GapChoice, IdentityChoice, IdentityPersist, PrerequisiteReportNext, SshChoice, TokenConsent,
    TokenSourceChoice, ToolChoice, WorkflowPrerequisiteFrontend,
};
use super::scope::PrerequisiteScope;

/// The trust-store name a repository's `acquire` command is approved under,
/// keyed by repo root + the SHA-256 of its JSON argv.
pub const ACQUIRE_TRUST_NAME: &str = "workflows.prerequisites.githubToken.acquire";

/// How many times the token-source question is asked after a source fails.
const TOKEN_SOURCE_ATTEMPTS: usize = 3;

/// Everything the flow needs that is fixed for one run.
#[derive(Debug, Clone)]
pub struct WorkflowPrerequisiteFlowOptions {
    /// The answer profile for questions without an operator.
    pub headless: HeadlessDefaults,
    pub origin: PrerequisiteOrigin,
    /// The resolved policy, flags already merged (`EffectiveConfig::prerequisite_policy`).
    pub policy: PrerequisitePolicy,
    pub flags: PrerequisiteFlags,
    pub git_root: PathBuf,
    pub worktree: Option<PathBuf>,
    pub worktree_planned: bool,
    pub phase_image: Option<String>,
    /// Every custom agent definition's binary (and name): refused by
    /// `HostSecretCommand` so a token command can never launch an agent.
    pub custom_agent_binaries: Vec<String>,
    /// "repo config mounts ~/.ssh into every step" and similar.
    pub repo_overlay_notes: Vec<String>,
    /// Which requirements apply to the run's root (WI 0088). `Repository`
    /// (the default) keeps every requirement; a captured plain-directory root
    /// omits the Git/PR-only ones before the Layer 1 preflight sees them.
    pub scope: PrerequisiteScope,
    /// `false` for a draft review: it collects future task grants without
    /// writing Git config, and dismissal cancels the draft's decisions.
    pub persist_repo_identity: bool,
}

impl WorkflowPrerequisiteFlowOptions {
    /// Options for `session` with `flags` (and a squad task's stored policy)
    /// layered by the one Layer 0 merge.
    pub fn for_session(
        session: &Session,
        frontend_kind: FrontendKind,
        flags: &PrerequisiteFlags,
        stored_policy: Option<&PrerequisitePolicy>,
        origin: PrerequisiteOrigin,
        phase_image: Option<String>,
    ) -> Self {
        Self {
            headless: headless_for(frontend_kind),
            origin,
            policy: policy_for(session, flags, stored_policy),
            flags: flags.clone(),
            git_root: session.git_root().to_path_buf(),
            worktree: None,
            worktree_planned: false,
            phase_image,
            custom_agent_binaries: custom_agent_binaries(session),
            repo_overlay_notes: repo_overlay_notes(session),
            scope: PrerequisiteScope::Repository,
            persist_repo_identity: true,
        }
    }
}

/// The headless profile a frontend kind answers from.
pub fn headless_for(kind: FrontendKind) -> HeadlessDefaults {
    match kind {
        // An engine instance answers like the TUI it serves (WI 0142).
        FrontendKind::Daemon { .. } if kind.is_engine_local() => HeadlessDefaults::cli(),
        FrontendKind::Daemon { .. } => HeadlessDefaults::api(),
        // A relayed CLI or TUI answers like the frontend relaying it.
        FrontendKind::Cli | FrontendKind::Tui | FrontendKind::Relayed { .. } => {
            HeadlessDefaults::cli()
        }
    }
}

/// `session`'s prerequisite policy with `flags` and `stored_policy` as the top
/// layers. The merge itself is Layer 0's; this only supplies the layers.
pub fn policy_for(
    session: &Session,
    flags: &PrerequisiteFlags,
    stored_policy: Option<&PrerequisitePolicy>,
) -> PrerequisitePolicy {
    let mut session = session.clone();
    let mut config = session.flags().clone();
    config.prerequisites = flags.clone();
    config.stored_prerequisite_policy = stored_policy.cloned();
    session.set_flags(config);
    session.prerequisite_policy()
}

/// The fixed identity `policy` grants to every container of a run: only
/// `gitIdentity.use = "allow"` with a `fixed` name and email (a config
/// value, `--prerequisite-identity "Name <email>"`, or a lease's
/// `exec.prerequisites.git_identity`, which admission turns into that flag).
/// `deny`, `host` and an unset identity give `None`, keeping the
/// container's own identity and then the `awman <awman@localhost>`
/// fallback. Push and lease runs both resolve the identity here; the lease
/// runner's leftover commit uses the same answer.
pub fn granted_fixed_identity(policy: &PrerequisitePolicy) -> Option<GitIdentityGrant> {
    let identity = &policy.git_identity;
    let fixed = identity.fixed.as_ref()?;
    if identity.use_ != CredentialUse::Allow
        || super::flags::validate_identity(&fixed.name, &fixed.email).is_err()
    {
        return None;
    }
    Some(GitIdentityGrant {
        name: fixed.name.clone(),
        email: fixed.email.clone(),
        source: match identity.source {
            PolicySource::Repo => IdentitySource::RepoConfig,
            PolicySource::Flag => IdentitySource::Flag,
            _ => IdentitySource::GlobalConfig,
        },
    })
}

/// Every custom agent definition's binary and name, for the host-command
/// refusal list. First-party agents are refused by `HostSecretCommand` itself.
pub fn custom_agent_binaries(session: &Session) -> Vec<String> {
    use crate::engine::agent::registry::AgentRegistry;
    let env = session.env();
    let root = session.definition_root();
    let listing = AgentRegistry::list(env, Some(root));
    let mut out = Vec::new();
    for custom in &listing.custom {
        out.push(custom.name.clone());
        let Ok(name) = crate::data::session::AgentName::new(&custom.name) else {
            continue;
        };
        if let Ok(untrusted) = AgentRegistry::load_untrusted(env, &name, Some(root)) {
            let def = untrusted.definition();
            let mut binaries: Vec<String> = def
                .interactive_entrypoint
                .first()
                .cloned()
                .into_iter()
                .collect();
            if let crate::engine::agent::definition::AgentImageSource::Rendered { spec } =
                &def.image
            {
                binaries.push(spec.binary.clone());
            }
            for binary in binaries {
                if !binary.is_empty() && !out.contains(&binary) {
                    out.push(binary);
                }
            }
        }
    }
    out
}

/// Credential-bearing overlays the repository's `.awman/config.json` adds to
/// every step, so the summary shows what the checkout itself mounts.
pub fn repo_overlay_notes(session: &Session) -> Vec<String> {
    let effective = session.effective_config();
    let Some(overlays) = effective.layers().repo.overlays.as_ref() else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    for overlay in overlays {
        let trimmed = overlay.trim();
        if trimmed.starts_with("ssh(") {
            notes.push("repo config mounts ~/.ssh into every step (overlay ssh())".to_string());
        } else if let Some(rest) = trimmed.strip_prefix("env(") {
            let name = rest.trim_end_matches(')').trim();
            if looks_like_secret_name(name) {
                notes.push(format!(
                    "repo config passes the host variable {name} into every step (overlay env({name}))"
                ));
            }
        }
    }
    notes
}

fn looks_like_secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["TOKEN", "SECRET", "KEY", "PASSWORD", "PASS", "CREDENTIAL"]
        .iter()
        .any(|marker| upper.contains(marker))
}

/// What one prerequisite came to after the flow.
pub struct PrerequisiteOutcome {
    /// The report with every granted check marked satisfied.
    pub report: WorkflowPrerequisiteReport,
    pub grants: PrerequisiteGrants,
    /// Still missing or awaiting consent after prompts and policy.
    pub unresolved: Vec<WorkflowPrerequisite>,
}

/// The prerequisites of one run, carried by `PreparedRun`. Grants live here
/// for the run and nowhere else.
pub struct PreparedPrerequisites {
    /// The needs after classification (`PushAuth` resolved to SSH/HTTPS).
    pub needs: WorkflowPrerequisites,
    pub report: WorkflowPrerequisiteReport,
    pub grants: PrerequisiteGrants,
    /// Preserve initial primary token identity across refresh/narrowing; never secondary authority.
    pub(crate) primary_tokens: Vec<SecretString>,
    pub flow: WorkflowPrerequisiteFlow,
    /// The run's single redaction set: every granted token value is in it.
    pub redaction: RedactionSet,
    /// Remote name (or URL) → credential-stripped URL, for grant targets.
    pub remotes: BTreeMap<String, GitRemoteUrl>,
}

impl PreparedPrerequisites {
    /// The classified URL of a step's remote: a remote name, or a URL given
    /// directly (`clone_repo`).
    pub fn remote(&self, remote_or_url: &str) -> Option<GitRemoteUrl> {
        self.remotes
            .get(remote_or_url)
            .cloned()
            .or_else(|| is_url_like(remote_or_url).then(|| GitRemoteUrl::parse(remote_or_url)))
    }
}

impl std::fmt::Debug for PreparedPrerequisites {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedPrerequisites")
            .field("needs", &self.needs)
            .field("grants", &self.grants)
            .finish_non_exhaustive()
    }
}

fn is_url_like(remote: &str) -> bool {
    remote.contains("://") || remote.contains(':') || remote.starts_with(['/', '.'])
}

/// What resolving one check did to it.
enum Resolution {
    /// Satisfied now; `Some` replaces the explanation.
    Satisfied(Option<String>),
    /// Declined or impossible; the check becomes `Missing` with this text.
    Declined(String),
    /// Leave the check as the preflight reported it.
    Unchanged,
}

pub struct WorkflowPrerequisiteFlow {
    workflow_git_source: Option<crate::engine::git::remote_push::WorkflowGitSource>,
    decision_remote: String,
    engines: Engines,
    session: Session,
    options: WorkflowPrerequisiteFlowOptions,
    grant_store: Option<PrerequisiteGrantStore>,
    data_home: Option<PathBuf>,
    home: PathBuf,
}

impl WorkflowPrerequisiteFlow {
    pub fn new(
        engines: &Engines,
        session: &Session,
        options: WorkflowPrerequisiteFlowOptions,
    ) -> Self {
        let data_home = crate::data::fs::data_paths::data_home(session.env())
            .ok()
            .map(PathBuf::from);
        let grant_store = data_home.as_deref().map(PrerequisiteGrantStore::load);
        let home = session
            .env()
            .home_dir()
            .map_or_else(|| PathBuf::from("/"), PathBuf::from);
        Self {
            workflow_git_source: Self::capture_git_source(
                engines,
                &options,
                options.worktree.as_deref(),
            ),
            decision_remote: "origin".into(),
            engines: engines.clone(),
            session: session.clone(),
            options,
            grant_store,
            data_home,
            home,
        }
    }

    pub fn options(&self) -> &WorkflowPrerequisiteFlowOptions {
        &self.options
    }

    /// The Git source a workflow is cut from. A plain-directory root has
    /// none of its own, so an enclosing checkout is never captured for it.
    fn capture_git_source(
        engines: &Engines,
        options: &WorkflowPrerequisiteFlowOptions,
        worktree: Option<&Path>,
    ) -> Option<crate::engine::git::remote_push::WorkflowGitSource> {
        if options.scope.is_directory() {
            return None;
        }
        engines
            .git_engine
            .capture_workflow_git_source(worktree.unwrap_or(&options.git_root))
            .ok()
    }

    /// `needs` without the requirements that do not apply to this root.
    pub fn applicable(&self, needs: &WorkflowPrerequisites) -> WorkflowPrerequisites {
        self.options.scope.project(needs, &self.options.policy)
    }

    /// Point the probes at the run's worktree once it exists.
    pub fn set_worktree(&mut self, worktree: Option<PathBuf>) {
        if self.options.worktree != worktree {
            self.workflow_git_source =
                Self::capture_git_source(&self.engines, &self.options, worktree.as_deref());
        }
        self.options.worktree = worktree;
    }

    pub fn workflow_git_source(
        &self,
    ) -> Option<&crate::engine::git::remote_push::WorkflowGitSource> {
        self.workflow_git_source.as_ref()
    }

    /// `--check-prerequisites`: 1 when anything is missing, else 0.
    pub fn check_only_exit_code(report: &WorkflowPrerequisiteReport) -> i32 {
        if report
            .checks
            .iter()
            .any(|c| c.status != PrerequisiteStatus::Satisfied)
        {
            1
        } else {
            0
        }
    }

    fn repo(&self) -> &Path {
        self.options
            .worktree
            .as_deref()
            .unwrap_or(&self.options.git_root)
    }

    /// The credential-stripped URL of `remote`: the session's `repo_url` for
    /// a remote API session, otherwise `git remote get-url`.
    fn remote_url(&self, remote: &str) -> Option<GitRemoteUrl> {
        if is_url_like(remote) {
            return Some(GitRemoteUrl::parse(remote));
        }
        if self.options.scope.is_directory() {
            // A plain-directory root has no remotes; an enclosing checkout's
            // are not this root's.
            return None;
        }
        if let SessionType::Remote { repo_url, .. } = self.session.session_type() {
            return (remote == "origin").then(|| GitRemoteUrl::parse(repo_url));
        }
        self.engines
            .git_engine
            .remote_url_redacted(self.repo(), remote)
            .ok()
            .flatten()
            .map(|url| GitRemoteUrl::parse(&url))
    }

    fn grant_key(&self, kind: RememberedKind) -> GrantKey {
        GrantKey {
            git_root: std::fs::canonicalize(&self.options.git_root)
                .unwrap_or_else(|_| self.options.git_root.clone()),
            remote_url: self
                .remote_url(&self.decision_remote)
                .map(|u| u.redacted)
                .unwrap_or_default(),
            prerequisite: kind,
        }
    }

    fn remembered(&self) -> RememberedGrants {
        let mut out = RememberedGrants::default();
        let Some(store) = &self.grant_store else {
            return out;
        };
        match store.lookup(&self.grant_key(RememberedKind::Ssh)) {
            Some(RememberedGrant::SshKey { key }) => out.ssh_key = Some(key.clone()),
            Some(RememberedGrant::SshDir) => out.ssh_dir = true,
            _ => {}
        }
        if let Some(RememberedGrant::TokenEnv { var }) =
            store.lookup(&self.grant_key(RememberedKind::GithubToken))
        {
            out.token_env = Some(var.clone());
        }
        if let Some(RememberedGrant::Identity { name, email }) =
            store.lookup(&self.grant_key(RememberedKind::GitIdentity))
        {
            out.identity = Some((name.clone(), email.clone()));
        }
        out
    }

    fn remember(
        &mut self,
        kind: RememberedKind,
        grant: RememberedGrant,
        sink: &mut dyn WorkflowPrerequisiteFrontend,
    ) {
        let key = self.grant_key(kind);
        let Some(store) = self.grant_store.as_mut() else {
            sink.write_message(warning(
                "could not locate ~/.awman to remember this decision; it applies to this run only",
            ));
            return;
        };
        match store.remember(key, grant) {
            Err(e) => sink.write_message(warning(format!(
                "could not remember this decision ({e}); it applies to this run only"
            ))),
            Ok(()) => sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!(
                    "Tip: this repo's prerequisite preference is stored in {}",
                    PrerequisiteGrantStore::path_for(
                        self.data_home
                            .as_deref()
                            .expect("grant store has a data home")
                    )
                    .display()
                ),
            }),
        }
    }

    fn trust_store(&self) -> Option<TrustStore> {
        self.data_home.as_deref().map(TrustStore::load)
    }

    fn acquire_trust_key(&self) -> TrustKey {
        TrustKey::Repo {
            git_root: self.options.git_root.clone(),
            name: ACQUIRE_TRUST_NAME.to_string(),
        }
    }

    /// Whether a repository-scoped `acquire` command is approved for its
    /// current content hash.
    fn repo_acquire_approved(&self) -> bool {
        let Some(acquire) = &self.options.policy.github_token.acquire else {
            return false;
        };
        if acquire.scope != AcquireScope::Repo {
            return false;
        }
        self.resolver("github.com")
            .acquire_command(
                acquire,
                HostStdin::Null,
                &self.options.custom_agent_binaries,
            )
            .ok()
            .is_some_and(|cmd| {
                self.trust_store()
                    .is_some_and(|store| store.is_trusted(&self.acquire_trust_key(), &cmd.sha256()))
            })
    }

    fn notes(&self) -> Vec<String> {
        let policy = &self.options.policy;
        let mut notes: Vec<String> = policy.warnings.clone();
        if policy.git_identity.use_ == CredentialUse::Allow
            && policy.git_identity.fixed.is_some()
            && policy.git_identity.source == PolicySource::Repo
        {
            notes.push("identity from repo config".to_string());
        }
        if let Some(acquire) = &policy.github_token.acquire {
            let rendered = shell_words::join(&acquire.argv);
            match acquire.scope {
                AcquireScope::Global => notes.push(format!(
                    "global token command (runs ON YOUR HOST when needed): {rendered}"
                )),
                AcquireScope::Repo => notes.push(format!(
                    "repo token command (needs your approval; runs ON YOUR HOST): {rendered}"
                )),
            }
        }
        notes.extend(self.options.repo_overlay_notes.iter().cloned());
        notes
    }

    fn resolver(&self, host: &str) -> GitHubTokenResolver {
        self.engines
            .auth_engine
            .github_token_resolver(GitHubTokenResolverOptions {
                host: host.to_string(),
                env_vars: self.options.policy.github_token.env_vars.clone(),
                verify: self.options.policy.github_token.verify,
                timeout: GITHUB_TOKEN_PROBE_TIMEOUT,
            })
            .with_env_snapshot(self.session.env().clone())
            .with_refused_binaries(self.options.custom_agent_binaries.clone())
            .with_repository_root(self.options.git_root.clone())
    }

    /// The preflight for `needs`, with production sources.
    pub fn build_preflight(
        &self,
        needs: WorkflowPrerequisites,
        phase: PrerequisitePhase,
        can_ask: bool,
        existing_grants: Option<PrerequisiteGrants>,
    ) -> PrerequisitePreflight {
        // Layer 1 probes exactly what applies to this root.
        let needs = self.applicable(&needs);
        let mut options = PrerequisitePreflightOptions::for_session(
            needs,
            &self.session,
            std::sync::Arc::clone(&self.engines.runtime),
            self.engines.container_runtime.clone(),
            self.options.policy.clone(),
        );
        options.phase = phase;
        options.root = self.options.scope.root();
        options.worktree_planned = self.options.worktree_planned;
        options.git_root = self.options.git_root.clone();
        options.worktree = self.options.worktree.clone();
        options.phase_image = self.options.phase_image.clone();
        options.remembered = self.remembered();
        options.repo_acquire_approved = self.repo_acquire_approved();
        options.can_ask = can_ask;
        options.existing_grants = existing_grants;
        // The caller's own Git credential lease belongs to the caller's
        // repository, never to a plain-directory root.
        options.session_git_scope = self
            .engines
            .ephemeral_secrets
            .container_git_socket()
            .filter(|_| !self.options.scope.is_directory())
            .map(|listener| listener.scope().clone());
        options.notes = self.notes();
        let cache = self
            .data_home
            .as_deref()
            .map(crate::data::fs::phase_tools_cache::PhaseToolsCache::load)
            .unwrap_or_else(crate::data::fs::phase_tools_cache::PhaseToolsCache::in_memory);
        let sources = PreflightSources::production(
            std::sync::Arc::clone(&self.engines.git_engine),
            self.home.clone(),
            self.resolver("github.com"),
            self.engines.container_runtime.clone(),
            cache,
        );
        let mut preflight = PrerequisitePreflight::new(options, sources);
        // Check-only has no acceptance or remediation stage: even a disposable
        // tool probe would create a container and write its cache receipt.
        if self.options.flags.check_only {
            preflight.defer_phase_tools();
        }
        preflight
    }

    /// Probe `needs` and return the report. Never asks anything.
    pub fn preflight(
        &self,
        needs: &WorkflowPrerequisites,
        can_ask: bool,
    ) -> WorkflowPrerequisiteReport {
        self.build_preflight(needs.clone(), PrerequisitePhase::Start, can_ask, None)
            .run()
    }

    pub fn preflight_with_messages(
        &self,
        needs: &WorkflowPrerequisites,
        can_ask: bool,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> WorkflowPrerequisiteReport {
        Self::announce_preflight(self.applicable(needs).needs.len(), frontend);
        let mut preflight =
            self.build_preflight(needs.clone(), PrerequisitePhase::Start, can_ask, None);
        if can_ask && self.options.worktree_planned {
            preflight.defer_phase_tools();
        }
        Self::run_preflight_with_messages(&preflight, frontend)
    }

    fn announce_preflight(count: usize, frontend: &mut dyn WorkflowPrerequisiteFrontend) {
        frontend.begin_workflow_prerequisites();
        frontend.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!("Checking {count} workflow prerequisites…"),
        });
    }

    fn run_preflight_with_messages(
        preflight: &PrerequisitePreflight,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> WorkflowPrerequisiteReport {
        preflight.run_with_progress(&mut |need, checks| match checks {
            None => frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!("Checking prerequisite: {}…", need.label()),
            }),
            Some(checks) => {
                if checks.is_empty() {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: format!("Prerequisite: {} — not required", need.label()),
                    });
                }
                for check in checks {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: format!(
                            "Prerequisite: {} — {}",
                            check.prerequisite.label(),
                            check.status.label()
                        ),
                    });
                }
            }
        })
    }

    /// Run the whole start-of-run flow: probe, show, ask, apply policy.
    /// Returns everything the run carries, or the error that stops it before
    /// any container starts.
    pub fn prepare(
        self,
        needs: &WorkflowPrerequisites,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> Result<PreparedPrerequisites, CommandError> {
        let can_ask = frontend.can_ask_prerequisites();
        Self::announce_preflight(self.applicable(needs).needs.len(), frontend);
        let preflight =
            self.build_preflight(needs.clone(), PrerequisitePhase::Start, can_ask, None);
        let report = Self::run_preflight_with_messages(&preflight, frontend);
        self.prepare_report(report, frontend, true)
    }

    /// Resolve an already collected report. Workflow startup combines image
    /// checks with the engine probes and presents it once before decisions.
    pub(crate) fn prepare_report(
        mut self,
        report: WorkflowPrerequisiteReport,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
        show: bool,
    ) -> Result<PreparedPrerequisites, CommandError> {
        let resolved_needs = WorkflowPrerequisites {
            origin: report.origin,
            needs: report
                .checks
                .iter()
                .filter(|check| {
                    !matches!(
                        check.prerequisite,
                        WorkflowPrerequisite::AgentImage { .. }
                            | WorkflowPrerequisite::WorkItemSelection
                    )
                })
                .map(
                    |check| crate::data::workflow_prerequisites::PrerequisiteNeed {
                        prerequisite: check.prerequisite.clone(),
                        needed_by: check.needed_by.clone(),
                    },
                )
                .collect(),
            advisories: report.advisories.clone(),
        };
        let redaction = RedactionSet::new();
        self.engines
            .ephemeral_secrets
            .register_current_git_redaction(&redaction);
        if let Some(secrets) = self.engines.command_secrets() {
            for secret in secrets.values() {
                redaction.add(secret.clone());
            }
        }
        let outcome = self.resolve_report(report, &redaction, frontend, show)?;
        let remotes = self.remotes_for(&resolved_needs);
        Ok(PreparedPrerequisites {
            needs: resolved_needs,
            report: outcome.report,
            primary_tokens: outcome
                .grants
                .token
                .iter()
                .map(|t| t.secret.clone())
                .collect(),
            grants: outcome.grants,
            flow: self,
            redaction,
            remotes,
        })
    }

    pub fn remotes_for(&self, needs: &WorkflowPrerequisites) -> BTreeMap<String, GitRemoteUrl> {
        let mut names = vec!["origin".to_string()];
        for need in &needs.needs {
            match &need.prerequisite {
                WorkflowPrerequisite::GitRemote { remote }
                | WorkflowPrerequisite::PushAuth { remote }
                | WorkflowPrerequisite::PushAuthSsh { remote, .. }
                | WorkflowPrerequisite::PushAuthHttps { remote, .. } => {
                    if !names.contains(remote) {
                        names.push(remote.clone());
                    }
                }
                _ => {}
            }
        }
        names
            .into_iter()
            .filter_map(|name| self.remote_url(&name).map(|url| (name, url)))
            .collect()
    }

    /// Show the report, decide every check, then apply `unresolved`.
    ///
    /// `Fail` ⇒ `Err(WorkflowPrerequisitesUnresolved)`; `Warn` ⇒ one warning
    /// per unresolved prerequisite. An `Abort` answer ⇒ `Err(Aborted)`. Every
    /// granted token is added to `redaction`.
    pub fn resolve(
        &mut self,
        report: WorkflowPrerequisiteReport,
        redaction: &RedactionSet,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> Result<PrerequisiteOutcome, CommandError> {
        self.resolve_report(report, redaction, frontend, true)
    }

    fn resolve_report(
        &mut self,
        report: WorkflowPrerequisiteReport,
        redaction: &RedactionSet,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
        show: bool,
    ) -> Result<PrerequisiteOutcome, CommandError> {
        let default = if frontend.can_ask_prerequisites() {
            UnresolvedMode::Warn
        } else {
            self.options
                .headless
                .prerequisite_unresolved(self.options.origin)
        };
        let outcome = self.decide(
            report,
            PrerequisiteGrants::default(),
            redaction,
            frontend,
            show,
        )?;
        let mode = self.options.policy.unresolved_or(default);
        if !outcome.unresolved.is_empty() {
            if mode == UnresolvedMode::Fail {
                return Err(CommandError::WorkflowPrerequisitesUnresolved {
                    report: Box::new(outcome.report),
                });
            }
            for check in outcome
                .report
                .needs_attention()
                .into_iter()
                .filter(|check| {
                    !matches!(check.prerequisite, WorkflowPrerequisite::AgentImage { .. })
                        && !self.options.scope.is_optional(&check.prerequisite)
                })
            {
                frontend.write_message(warning(format!(
                    "workflow prerequisite not satisfied: {}: {}",
                    check.prerequisite.label(),
                    check.explanation
                )));
            }
        }
        Ok(outcome)
    }

    /// In a draft review, dismissal cancels the whole set of decisions.
    /// Applying a run's default decline could silently replace a stored
    /// task policy when the operator was only trying to leave a question.
    fn cancellable_task_question<D>(&self, mut prompt: Prompt<D>) -> Prompt<D> {
        if !self.options.persist_repo_identity {
            prompt.default_on_dismiss = None;
        }
        prompt
    }

    /// Decide every check of `report`, starting from `grants`.
    fn decide(
        &mut self,
        mut report: WorkflowPrerequisiteReport,
        mut grants: PrerequisiteGrants,
        redaction: &RedactionSet,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
        show: bool,
    ) -> Result<PrerequisiteOutcome, CommandError> {
        let can_ask = frontend.can_ask_prerequisites();
        // A fixed identity the policy grants is the run's, whatever its needs.
        grants.run_identity = if self.options.policy.git_identity.scope
            == crate::data::config::workflows::IdentityGrantScope::Run
        {
            granted_fixed_identity(&self.options.policy)
        } else {
            None
        };
        if show && can_ask {
            let unresolved = self.options.policy.unresolved_or(UnresolvedMode::Warn);
            let decision = frontend.show_workflow_prerequisites(
                &report,
                PrerequisiteReportNext::Questions { unresolved },
            )?;
            // Cancelling a draft review must leave the draft as it was; the
            // other callers go on to the questions.
            if !self.options.persist_repo_identity
                && decision == crate::data::naming_review::PrerequisiteReviewDecision::Cancel
            {
                return Err(CommandError::Aborted);
            }
        }
        // One token serves both `GitHubToken` and `PushAuthHttps`: once it is
        // declined, the second check is not asked about again.
        let mut token_declined = false;
        for index in 0..report.checks.len() {
            let check = report.checks[index].clone();
            self.decision_remote = match &check.prerequisite {
                WorkflowPrerequisite::PushAuthSsh { remote, .. }
                | WorkflowPrerequisite::PushAuthHttps { remote, .. } => remote.clone(),
                _ => "origin".into(),
            };
            let resolution = match &check.prerequisite {
                WorkflowPrerequisite::AgentImage { .. } | WorkflowPrerequisite::WorkItemSelection => Resolution::Unchanged,
                WorkflowPrerequisite::GitIdentity => {
                    self.resolve_identity(&check, &mut grants, frontend, can_ask)?
                }
                WorkflowPrerequisite::PushAuthSsh { remote, .. } => {
                    self.resolve_ssh(&check, remote, &mut grants, frontend, can_ask)?
                }
                WorkflowPrerequisite::PushAuthHttps { remote, .. }
                    if self.remote_url(remote).is_some_and(|url| self.engines.ephemeral_secrets.container_git_socket().is_some_and(|listener| listener.matches_url(&url.redacted)))
                        && check.needed_by.iter().all(|step| matches!(step.kind, crate::data::workflow_prerequisites::PrerequisiteStepKind::PushBranch | crate::data::workflow_prerequisites::PrerequisiteStepKind::PullBranch)) =>
                {
                    Resolution::Satisfied(Some("session Git credential available through the private helper".into()))
                }
                WorkflowPrerequisite::GitHubToken { host }
                | WorkflowPrerequisite::PushAuthHttps { host, .. } => {
                    if token_declined && grants.token.is_none() {
                        Resolution::Declined("no GitHub token was granted (declined above)".into())
                    } else {
                        let resolution =
                            self.resolve_token(&check, host, &mut grants, frontend, can_ask)?;
                        token_declined |= matches!(resolution, Resolution::Declined(_));
                        resolution
                    }
                }
                WorkflowPrerequisite::ContainerTool { .. } => {
                    if check.status == PrerequisiteStatus::Missing {
                        let choice = if can_ask {
                            frontend.ask_prerequisite_tool(&self.cancellable_task_question(
                                crate::command::prompts::prerequisite_missing_tool(&check),
                            ))?
                        } else {
                            self.options.headless.prerequisite_tool()
                        };
                        if choice == ToolChoice::Abort {
                            return Err(CommandError::Aborted);
                        }
                    }
                    Resolution::Unchanged
                }
                WorkflowPrerequisite::GitRemote { .. }
                | WorkflowPrerequisite::PushAuth { .. }
                | WorkflowPrerequisite::PushedBranch
                | WorkflowPrerequisite::NotDetachedHead => {
                    if check.status == PrerequisiteStatus::Missing {
                        let choice = if can_ask {
                            frontend.ask_prerequisite_gap(&self.cancellable_task_question(
                                crate::command::prompts::prerequisite_gap(&check),
                            ))?
                        } else {
                            self.options.headless.prerequisite_gap()
                        };
                        if choice == GapChoice::Abort {
                            return Err(CommandError::Aborted);
                        }
                    }
                    Resolution::Unchanged
                }
            };
            let slot = &mut report.checks[index];
            match resolution {
                Resolution::Satisfied(explanation) => {
                    if let Some(remote) = self.remote_url(&self.decision_remote) {
                        match check.prerequisite {
                            WorkflowPrerequisite::PushAuthSsh { .. } if grants.ssh.is_some() => {
                                if let Ok(transport) = self
                                    .engines
                                    .git_engine
                                    .workflow_ssh_destination(self.repo(), &self.decision_remote)
                                {
                                    grants
                                        .ssh_transports
                                        .insert(remote.redacted.clone(), transport);
                                }
                                grants.ssh_destinations.insert(remote.redacted);
                            }
                            WorkflowPrerequisite::PushAuthHttps { .. }
                            | WorkflowPrerequisite::GitHubToken { .. }
                                if grants.token.is_some() =>
                            {
                                grants.token_destinations.insert(remote.redacted);
                            }
                            _ => {}
                        }
                    }
                    slot.status = PrerequisiteStatus::Satisfied;
                    if let Some(text) = explanation {
                        slot.explanation = text;
                    }
                    slot.remediations.clear();
                }
                Resolution::Declined(text) => {
                    slot.status = PrerequisiteStatus::Missing;
                    slot.explanation = text;
                }
                Resolution::Unchanged => {}
            }
        }
        for secret in grants.redaction_secrets() {
            redaction.add(secret);
        }
        let report = PrerequisitePreflight::redact_report(report, redaction);
        if show && !can_ask {
            frontend.show_workflow_prerequisites(&report, PrerequisiteReportNext::Decided)?;
        }
        let unresolved = report
            .needs_attention()
            .into_iter()
            .filter(|c| !matches!(c.prerequisite, WorkflowPrerequisite::AgentImage { .. }))
            // An optional choice left unmade is a decision, not a gap.
            .filter(|c| !self.options.scope.is_optional(&c.prerequisite))
            .map(|c| c.prerequisite.clone())
            .collect();
        Ok(PrerequisiteOutcome {
            report,
            grants,
            unresolved,
        })
    }

    // ─── Identity ───────────────────────────────────────────────────────────

    fn resolve_identity(
        &mut self,
        check: &PrerequisiteCheck,
        grants: &mut PrerequisiteGrants,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
        can_ask: bool,
    ) -> Result<Resolution, CommandError> {
        let grant = |grants: &mut PrerequisiteGrants, name: &str, email: &str, source| {
            grants.identity = Some(GitIdentityGrant {
                name: name.to_string(),
                email: email.to_string(),
                source,
            });
            let reach = if grants.run_identity == grants.identity {
                "every workflow container"
            } else {
                "commit_changes containers"
            };
            // The values stay out of the report: it reaches events and logs.
            Resolution::Satisfied(Some(format!(
                "the granted git identity was injected into {reach}"
            )))
        };
        if grants.identity.is_some() {
            return Ok(Resolution::Satisfied(None));
        }
        match &self.options.flags.identity {
            Some(IdentityFlag::Deny) => {
                return Ok(if check.status == PrerequisiteStatus::Satisfied {
                    Resolution::Unchanged
                } else {
                    Resolution::Declined(
                        "identity injection denied by --prerequisite-identity deny; commit_changes will fail"
                            .into(),
                    )
                })
            }
            Some(IdentityFlag::Fixed { name, email }) => {
                return Ok(grant(grants, name, email, IdentitySource::Flag))
            }
            Some(IdentityFlag::Host) => {
                return Ok(match self.host_identity() {
                    Some((name, email)) => grant(grants, &name, &email, IdentitySource::Flag),
                    None => Resolution::Declined(
                        "--prerequisite-identity host: the host has no global user.name/user.email"
                            .into(),
                    ),
                })
            }
            None => {}
        }
        let policy = self.options.policy.git_identity.clone();
        if policy.use_ == CredentialUse::Deny {
            return Ok(Resolution::Unchanged);
        }
        if policy.use_ == CredentialUse::Allow {
            if let Some(fixed) = &policy.fixed {
                let source = if policy.source == PolicySource::Repo {
                    IdentitySource::RepoConfig
                } else {
                    IdentitySource::GlobalConfig
                };
                return Ok(grant(grants, &fixed.name, &fixed.email, source));
            }
        }
        if let Some((name, email)) = self.remembered().identity {
            return Ok(grant(grants, &name, &email, IdentitySource::Remembered));
        }
        if check.status == PrerequisiteStatus::Satisfied {
            // The container sees a repository-local identity already.
            return Ok(Resolution::Unchanged);
        }
        if policy.use_ == CredentialUse::Allow {
            if let Some((name, email)) = self.host_identity() {
                return Ok(grant(grants, &name, &email, IdentitySource::Host));
            }
        }
        if !can_ask || check.status == PrerequisiteStatus::Unknown {
            return Ok(if can_ask {
                Resolution::Unchanged
            } else {
                headless_declined(check, "git identity")
            });
        }
        let mut identity_check = check.clone();
        if !self.options.persist_repo_identity {
            identity_check
                .remediations
                .retain(|remediation| !matches!(remediation, Remediation::SetLocalIdentity { .. }));
        }
        let prompt =
            self.cancellable_task_question(crate::command::prompts::prerequisite_identity(
                &identity_check,
                self.options.scope.is_optional(&check.prerequisite),
            ));
        match frontend.ask_prerequisite_identity(&prompt)? {
            IdentityChoice::UseHost { name, email } => {
                Ok(grant(grants, &name, &email, IdentitySource::Host))
            }
            IdentityChoice::Enter => {
                let Some(name) = frontend.ask_prerequisite_identity_text(
                    &crate::command::prompts::prerequisite_identity_name(),
                )?
                else {
                    if !self.options.persist_repo_identity {
                        return Err(CommandError::Aborted);
                    }
                    return Ok(declined_identity());
                };
                let Some(email) = frontend.ask_prerequisite_identity_text(
                    &crate::command::prompts::prerequisite_identity_email(),
                )?
                else {
                    if !self.options.persist_repo_identity {
                        return Err(CommandError::Aborted);
                    }
                    return Ok(declined_identity());
                };
                let (name, email) = (name.trim().to_string(), email.trim().to_string());
                if let Err(reason) = super::flags::validate_identity(&name, &email) {
                    frontend.write_message(warning(format!(
                        "identity not used: {reason}; commit_changes will fail"
                    )));
                    return Ok(declined_identity());
                }
                Ok(grant(grants, &name, &email, IdentitySource::Entered))
            }
            // A plain-directory root has no repository config of its own; a
            // write would land in whatever checkout encloses it. Use the
            // identity for the run instead (the choice is never offered there).
            IdentityChoice::SetLocalFromHost { name, email }
                if self.options.scope.is_directory() || !self.options.persist_repo_identity =>
            {
                Ok(grant(grants, &name, &email, IdentitySource::Host))
            }
            IdentityChoice::SetLocalFromHost { name, email } => {
                let command = check
                    .remediations
                    .iter()
                    .find_map(|r| match r {
                        Remediation::SetLocalIdentity { command, .. } => Some(command.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| {
                        crate::engine::git::GitEngine::set_local_identity_command_display(
                            self.repo(),
                            &name,
                            &email,
                        )
                    });
                let persist = frontend.ask_prerequisite_identity_persist(
                    &crate::command::prompts::prerequisite_identity_persist(&command),
                )?;
                if persist == IdentityPersist::RunOnly {
                    return Ok(grant(grants, &name, &email, IdentitySource::Host));
                }
                match self
                    .engines
                    .git_engine
                    .set_local_identity(self.repo(), &name, &email)
                {
                    Ok(()) => Ok(Resolution::Satisfied(Some(format!(
                        "identity \"{name} <{email}>\" written to the repository's .git/config"
                    )))),
                    Err(e) => {
                        frontend.write_message(warning(format!(
                            "could not write the identity to .git/config ({e}); using it for this run only"
                        )));
                        Ok(grant(grants, &name, &email, IdentitySource::Host))
                    }
                }
            }
            IdentityChoice::Continue => {
                // Declining an optional identity is a decision, not a gap.
                if !self
                    .options
                    .scope
                    .is_optional(&WorkflowPrerequisite::GitIdentity)
                {
                    frontend.write_message(warning(
                        "continuing without a git identity: commit_changes will fail",
                    ));
                }
                Ok(declined_identity())
            }
        }
    }

    fn host_identity(&self) -> Option<(String, String)> {
        let identity = self.engines.git_engine.host_identity().ok()?;
        match (identity.name, identity.email) {
            (Some(name), Some(email)) if !name.trim().is_empty() && !email.trim().is_empty() => {
                Some((name, email))
            }
            _ => None,
        }
    }

    // ─── SSH ────────────────────────────────────────────────────────────────

    fn ssh_key_grant(&self, requested: &Path) -> Result<SshGrant, String> {
        let path = SshKeyInventory::validate_key_path(&self.home, requested)
            .map_err(|e| format!("SSH key {} cannot be used: {e}", requested.display()))?;
        let inventory = SshKeyInventory::scan(&self.home);
        let passphrase_protected = inventory.find(&path).and_then(|k| k.passphrase_protected);
        Ok(SshGrant::Key {
            key_path: path,
            known_hosts: inventory.known_hosts.clone(),
            passphrase_protected,
        })
    }

    fn whole_ssh_dir(&self) -> SshGrant {
        SshGrant::WholeDir {
            ssh_dir: self.home.join(".ssh"),
        }
    }

    fn resolve_ssh(
        &mut self,
        check: &PrerequisiteCheck,
        remote: &str,
        grants: &mut PrerequisiteGrants,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
        can_ask: bool,
    ) -> Result<Resolution, CommandError> {
        if grants.ssh.is_some()
            && self
                .remote_url(remote)
                .is_some_and(|u| grants.allows_ssh(&u.redacted))
        {
            return Ok(Resolution::Satisfied(None));
        }
        let granted = |grants: &mut PrerequisiteGrants, grant: SshGrant| {
            let text = match &grant {
                SshGrant::Key { key_path, .. } => format!(
                    "SSH key {} mounted read-only into push containers",
                    key_path.display()
                ),
                SshGrant::WholeDir { .. } => {
                    "~/.ssh mounted read-only into push containers".to_string()
                }
            };
            if grants.ssh.as_ref() != Some(&grant) {
                grants.ssh_destinations.clear();
            }
            grants.ssh = Some(grant);
            Resolution::Satisfied(Some(text))
        };
        match &self.options.flags.ssh {
            Some(SshFlag::Deny) => {
                return Ok(Resolution::Declined(
                    "SSH keys denied by --prerequisite-ssh deny; push_branch will fail".into(),
                ))
            }
            Some(SshFlag::All) => return Ok(granted(grants, self.whole_ssh_dir())),
            Some(SshFlag::Key(path)) => {
                return Ok(match self.ssh_key_grant(path) {
                    Ok(grant) => granted(grants, grant),
                    Err(reason) => Resolution::Declined(reason),
                })
            }
            None => {}
        }
        let policy = self.options.policy.ssh.clone();
        if policy.use_ == CredentialUse::Deny {
            return Ok(Resolution::Unchanged);
        }
        let remembered = self.remembered();
        if remembered.ssh_dir {
            return Ok(granted(grants, self.whole_ssh_dir()));
        }
        if let Some(key) = &remembered.ssh_key {
            if let Ok(grant) = self.ssh_key_grant(key) {
                return Ok(granted(grants, grant));
            }
            frontend.write_message(warning(
                "remembered SSH key is no longer usable; select a key again",
            ));
        }
        if policy.use_ == CredentialUse::Allow {
            if policy.whole_dir {
                return Ok(granted(grants, self.whole_ssh_dir()));
            }
            if let (Some(key), false) = (&policy.key, policy.key_is_suggestion) {
                match self.ssh_key_grant(key) {
                    Ok(grant) => return Ok(granted(grants, grant)),
                    Err(reason) => frontend.write_message(warning(reason)),
                }
            }
            if policy.key.is_none() && !policy.whole_dir {
                frontend.write_message(warning(
                    "ssh.use: allow needs ssh.key (or an explicit whole-directory grant)",
                ));
            }
        }
        if !can_ask {
            return Ok(headless_declined(check, "SSH key"));
        }
        if !check.remediations.iter().any(|r| {
            matches!(
                r,
                Remediation::MountSshKey { .. } | Remediation::MountSshDir
            )
        }) {
            return Ok(Resolution::Unchanged);
        }
        let remote_display = self
            .remote_url(remote)
            .map(|u| u.redacted)
            .unwrap_or_else(|| remote.to_string());
        let home = self.session.env().home_dir();
        let prompt = self.cancellable_task_question(crate::command::prompts::prerequisite_ssh(
            check,
            &remote_display,
            home.as_deref(),
        ));
        match frontend.ask_prerequisite_ssh(&prompt)? {
            SshChoice::Key { path, remember } => match self.ssh_key_grant(&path) {
                Ok(grant) => {
                    if remember {
                        if let SshGrant::Key { key_path, .. } = &grant {
                            let key = key_path.clone();
                            self.remember(
                                RememberedKind::Ssh,
                                RememberedGrant::SshKey { key },
                                frontend,
                            );
                        }
                    }
                    Ok(granted(grants, grant))
                }
                Err(reason) => {
                    frontend.write_message(warning(format!("{reason}; push_branch will fail")));
                    Ok(Resolution::Declined(reason))
                }
            },
            SshChoice::WholeDir => Ok(granted(grants, self.whole_ssh_dir())),
            SshChoice::Decline => {
                frontend.write_message(warning(
                    "continuing without SSH keys: push_branch will fail",
                ));
                Ok(Resolution::Declined(
                    "SSH keys declined; push_branch will fail".into(),
                ))
            }
        }
    }

    // ─── GitHub token ───────────────────────────────────────────────────────

    fn env_grant(&self, host: &str, var: &str) -> Option<TokenGrant> {
        if let Some(secret) = self
            .engines
            .command_secrets()
            .and_then(|secrets| secrets.get(var).cloned())
        {
            return Some(TokenGrant {
                secret,
                source: TokenGrantSource::ApiSecret(var.to_string()),
                host: host.to_string(),
                acquire: None,
            });
        }
        self.resolver(host).env_token(var).map(|secret| TokenGrant {
            secret,
            source: TokenGrantSource::Env(var.to_string()),
            host: host.to_string(),
            acquire: None,
        })
    }

    fn resolve_token(
        &mut self,
        check: &PrerequisiteCheck,
        host: &str,
        grants: &mut PrerequisiteGrants,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
        can_ask: bool,
    ) -> Result<Resolution, CommandError> {
        let rejected = check
            .remediations
            .contains(&Remediation::ReplaceRejectedToken);
        if rejected {
            grants.token = None;
            grants.token_destinations.clear();
        }
        if grants.token.as_ref().is_some_and(|t| t.host == host)
            && self
                .remote_url(&self.decision_remote)
                .is_some_and(|u| grants.allows_token(&u.redacted))
        {
            return Ok(Resolution::Satisfied(None));
        }
        // A non-GitHub host or GHE: no token grant can help in this version.
        if check
            .remediations
            .iter()
            .any(|r| matches!(r, Remediation::AddOverlayHint { .. }))
        {
            return Ok(Resolution::Unchanged);
        }
        let granted = |grants: &mut PrerequisiteGrants, grant: TokenGrant| {
            let text = match &grant.source {
                TokenGrantSource::Env(var) => {
                    format!("token from {var} granted to workflow steps that need it")
                }
                TokenGrantSource::Pasted => {
                    "pasted token granted to workflow steps that need it".to_string()
                }
                TokenGrantSource::HostCommand(label) => {
                    format!("token from {label} granted to workflow steps that need it")
                }
                TokenGrantSource::ApiSecret(name) => {
                    format!("token from secret {name} granted to workflow steps that need it")
                }
                TokenGrantSource::GhAuthToken => {
                    "token from gh auth token granted to workflow steps that need it".to_string()
                }
            };
            if grants
                .token
                .as_ref()
                .is_some_and(|old| old.host != grant.host || old.secret != grant.secret)
            {
                grants.token_destinations.clear();
            }
            grants.token = Some(grant);
            Resolution::Satisfied(Some(text))
        };
        if !rejected {
            match &self.options.flags.token {
                Some(TokenFlag::Deny) => {
                    return Ok(Resolution::Declined(
                        "GitHub token denied by --prerequisite-token deny".into(),
                    ))
                }
                Some(TokenFlag::Env(var)) => {
                    return Ok(match self.env_grant(host, var) {
                        Some(grant) => granted(grants, grant),
                        None => Resolution::Declined(format!(
                            "--prerequisite-token env:{var}: {var} is not set"
                        )),
                    })
                }
                Some(TokenFlag::Acquire) => {
                    let Some(acquire) = self.options.policy.github_token.acquire.clone() else {
                        return Ok(Resolution::Declined(
                        "--prerequisite-token acquire: no workflows.prerequisites.githubToken.acquire command is configured"
                            .into(),
                    ));
                    };
                    return Ok(
                        match self.acquire_token(&acquire, host, frontend, can_ask)? {
                            Some(grant) => granted(grants, grant),
                            None => Resolution::Declined(
                                "the configured token command did not produce a token".into(),
                            ),
                        },
                    );
                }
                Some(TokenFlag::Secret(name)) => {
                    return Err(CommandError::PrerequisiteFlagUnsupported {
                        flag: format!("--prerequisite-token secret:{name}"),
                    })
                }
                None => {}
            }
        }
        let policy = self.options.policy.github_token.clone();
        if policy.use_ == CredentialUse::Deny {
            return Ok(Resolution::Unchanged);
        }
        if let Some(var) = self.remembered().token_env.filter(|_| !rejected) {
            if policy.env_vars.contains(&var) {
                if let Some(grant) = self.env_grant(host, &var) {
                    return Ok(granted(grants, grant));
                }
            }
        }
        let resolver = self.resolver(host);
        let env_var = if rejected {
            None
        } else {
            resolver.env_token_name()
        };
        if !rejected && policy.use_ == CredentialUse::Allow && host == "github.com" {
            if let Some(var) = &env_var {
                if let Some(grant) = self.env_grant(host, var) {
                    return Ok(granted(grants, grant));
                }
            }
            if let Some(acquire) = policy.acquire.clone() {
                if let Some(grant) = self.acquire_token(&acquire, host, frontend, can_ask)? {
                    return Ok(granted(grants, grant));
                }
            }
        }
        if check.status == PrerequisiteStatus::Satisfied {
            // poll_ci only, through an authenticated host gh.
            return Ok(Resolution::Unchanged);
        }
        if !can_ask {
            return Ok(headless_declined(check, "GitHub token"));
        }
        if let Some(var) = env_var {
            let prompt = self.cancellable_task_question(
                crate::command::prompts::prerequisite_token_consent(check, &var),
            );
            match frontend.ask_prerequisite_token_consent(&prompt)? {
                TokenConsent::ThisRun => {
                    if let Some(grant) = self.env_grant(host, &var) {
                        return Ok(granted(grants, grant));
                    }
                }
                TokenConsent::Remember => {
                    if let Some(grant) = self.env_grant(host, &var) {
                        self.remember(
                            RememberedKind::GithubToken,
                            RememberedGrant::TokenEnv { var: var.clone() },
                            frontend,
                        );
                        return Ok(granted(grants, grant));
                    }
                }
                TokenConsent::Decline => {}
            }
        }
        let mut source_check = check.clone();
        source_check
            .remediations
            .retain(|r| !matches!(r, Remediation::UseEnvToken { .. }));
        if !source_check.remediations.iter().any(|r| {
            matches!(
                r,
                Remediation::PasteToken
                    | Remediation::RunGhAuthToken { .. }
                    | Remediation::RunGhAuthLogin { .. }
                    | Remediation::RunAcquireCommand { .. }
            )
        }) {
            source_check.remediations.insert(0, Remediation::PasteToken);
        }
        let prompt = self.cancellable_task_question(
            crate::command::prompts::prerequisite_token_source(&source_check),
        );
        for _ in 0..TOKEN_SOURCE_ATTEMPTS {
            let grant = match frontend.ask_prerequisite_token_source(&prompt)? {
                TokenSourceChoice::Paste => self.pasted_token(host, frontend)?,
                TokenSourceChoice::GhAuthToken => self.gh_auth_token(host, frontend)?,
                TokenSourceChoice::GhAuthLogin => self.gh_auth_login(host, frontend)?,
                TokenSourceChoice::Acquire => match policy.acquire.clone() {
                    Some(acquire) => self.acquire_token(&acquire, host, frontend, can_ask)?,
                    None => None,
                },
                TokenSourceChoice::Decline => {
                    frontend.write_message(warning(
                        "continuing without a GitHub token: create_pull_request will fail; \
                         poll_ci will fall back to unauthenticated, rate-limited requests",
                    ));
                    return Ok(Resolution::Declined(
                        "GitHub token declined; create_pull_request will fail".into(),
                    ));
                }
            };
            if let Some(grant) = grant {
                return Ok(granted(grants, grant));
            }
        }
        Ok(Resolution::Declined(
            "no GitHub token was obtained; create_pull_request will fail".into(),
        ))
    }

    fn pasted_token(
        &mut self,
        host: &str,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> Result<Option<TokenGrant>, CommandError> {
        let Some(secret) = frontend
            .ask_prerequisite_secret(&crate::command::prompts::prerequisite_token_paste())?
        else {
            if !self.options.persist_repo_identity {
                return Err(CommandError::Aborted);
            }
            return Ok(None);
        };
        let value = secret.expose().trim();
        if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
            frontend.write_message(warning(
                "the pasted value is not a token (empty, or contains whitespace)",
            ));
            return Ok(None);
        }
        let secret = if value.len() == secret.expose().len() {
            secret
        } else {
            SecretString::new(value)
        };
        Ok(Some(TokenGrant {
            secret,
            source: TokenGrantSource::Pasted,
            host: host.to_string(),
            acquire: None,
        }))
    }

    /// Run a token command, attached to the terminal when a person is there.
    fn run_host_command(
        &self,
        command: &HostSecretCommand,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
        attached: bool,
    ) -> Option<SecretString> {
        let review = command.review();
        let result = if attached {
            frontend.with_terminal_released(&review.label, &mut || command.run())
        } else {
            command.run()
        };
        match result {
            Ok(output) => {
                if !output.stderr.trim().is_empty() {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: format!("{}: {}", review.label, output.stderr.trim()),
                    });
                }
                if output.extra_lines > 0 {
                    frontend.write_message(warning(format!(
                        "{} printed {} extra line(s); only the first non-empty line was used",
                        review.label, output.extra_lines
                    )));
                }
                output.secret
            }
            Err(e) => {
                frontend.write_message(warning(format!("{e}")));
                None
            }
        }
    }

    fn gh_auth_token(
        &mut self,
        host: &str,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> Result<Option<TokenGrant>, CommandError> {
        let command = match self.resolver(host).gh_auth_token_command(HostStdin::Tty) {
            Ok(command) => command,
            Err(e) => {
                frontend.write_message(warning(format!("{e}")));
                return Ok(None);
            }
        };
        Ok(self
            .run_host_command(&command, frontend, true)
            .map(|secret| TokenGrant {
                secret,
                source: TokenGrantSource::GhAuthToken,
                host: host.to_string(),
                acquire: None,
            }))
    }

    fn gh_auth_login(
        &mut self,
        host: &str,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> Result<Option<TokenGrant>, CommandError> {
        match self.resolver(host).gh_auth_login_command() {
            Ok(command) => {
                let _ = self.run_host_command(&command, frontend, true);
            }
            Err(e) => {
                frontend.write_message(warning(format!("{e}")));
                return Ok(None);
            }
        }
        self.gh_auth_token(host, frontend)
    }

    /// Run the configured `acquire` command. A repository-scoped command
    /// runs only after approval for its exact hash (stored in the trust
    /// store); a frontend with nobody at it never approves one.
    fn acquire_token(
        &mut self,
        acquire: &AcquirePolicy,
        host: &str,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
        can_ask: bool,
    ) -> Result<Option<TokenGrant>, CommandError> {
        let stdin = if can_ask {
            HostStdin::Tty
        } else {
            HostStdin::Null
        };
        let command = match self.resolver(host).acquire_command(
            acquire,
            stdin,
            &self.options.custom_agent_binaries,
        ) {
            Ok(command) => command,
            Err(e) => {
                frontend.write_message(warning(format!("token command not run: {e}")));
                return Ok(None);
            }
        };
        if command.resolved_path().starts_with(&self.options.git_root) {
            frontend.write_message(warning(
                "token commands must be installed outside the workflow repository",
            ));
            return Ok(None);
        }
        if acquire.scope == AcquireScope::Repo && !self.repo_acquire_approved() {
            if !can_ask {
                frontend.write_message(warning(
                    "the repository's token command (workflows.prerequisites.githubToken.acquire) \
                     is not approved; skipped. Approve it by running the workflow interactively.",
                ));
                return Ok(None);
            }
            let review = command.review();
            let prompt = self.cancellable_task_question(
                crate::command::prompts::prerequisite_acquire_approval(&review),
            );
            match frontend.confirm_prerequisite_host_command(&review, &prompt)? {
                TrustDecision::Approve => {
                    let recorded = self.trust_store().map(|mut store| {
                        store.approve(
                            self.acquire_trust_key(),
                            ACQUIRE_TRUST_NAME,
                            &command.sha256(),
                        )
                    });
                    if !matches!(recorded, Some(Ok(()))) {
                        frontend.write_message(warning(
                            "could not record the approval; you will be asked again next run",
                        ));
                    }
                }
                TrustDecision::Decline => {
                    frontend.write_message(warning(
                        "the repository's token command was not approved; skipped",
                    ));
                    return Ok(None);
                }
            }
        }
        Ok(self
            .run_host_command(&command, frontend, can_ask)
            .map(|secret| TokenGrant {
                secret,
                source: TokenGrantSource::HostCommand(command.review().label),
                host: host.to_string(),
                acquire: Some(acquire.clone()),
            }))
    }

    // ─── Later phases ───────────────────────────────────────────────────────

    /// The headless re-check just before teardown: verifies granted
    /// env vars are still set and re-runs a `refresh: "beforeTeardown"`
    /// token command. Writes **one** warning when anything is not satisfied.
    pub fn recheck_before_teardown(
        &self,
        needs: &WorkflowPrerequisites,
        grants: &mut PrerequisiteGrants,
        redaction: &RedactionSet,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> WorkflowPrerequisiteReport {
        let preflight = self.build_preflight(
            needs.clone(),
            PrerequisitePhase::BeforeTeardown,
            false,
            Some(grants.clone()),
        );
        let report = preflight.recheck_before_teardown(
            grants,
            redaction,
            &self.options.custom_agent_binaries,
        );
        let gaps: Vec<String> = report
            .checks
            .iter()
            .filter(|c| c.status != PrerequisiteStatus::Satisfied)
            .map(|c| format!("{} ({})", c.prerequisite.label(), c.explanation))
            .collect();
        if !gaps.is_empty() {
            frontend.write_message(warning(format!(
                "workflow prerequisites before teardown: {} not satisfied: {}",
                gaps.len(),
                gaps.join("; ")
            )));
        }
        frontend.report_workflow_prerequisites_recheck(&report);
        report
    }

    /// Dynamic runs: recompute the needs from the generated workflow, drop
    /// grants nothing uses, warn about newly needed prerequisites that were
    /// not granted, without asking again, and warn when a
    /// generated step's own overlays ask for a credential the user declined.
    pub fn narrow_after_generation(
        &mut self,
        workflow: &Workflow,
        initial_report: &WorkflowPrerequisiteReport,
        prepared_grants: &mut PrerequisiteGrants,
        redaction: &RedactionSet,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) -> Result<(WorkflowPrerequisites, WorkflowPrerequisiteReport), CommandError> {
        let mut needs = self.applicable(&WorkflowPrerequisites::from_workflow(
            &crate::command::commands::exec_workflow::project::primary_prerequisite_workflow(
                workflow,
                &self.session,
            ),
        ));
        let destinations: std::collections::BTreeSet<_> = self
            .remotes_for(&needs)
            .into_values()
            .map(|u| u.redacted)
            .collect();
        let changed_ssh = !prepared_grants.ssh_destinations.is_empty()
            && !needs
                .needs
                .iter()
                .filter_map(|n| match &n.prerequisite {
                    WorkflowPrerequisite::PushAuth { remote }
                    | WorkflowPrerequisite::PushAuthSsh { remote, .. } => self.remote_url(remote),
                    _ => None,
                })
                .all(|u| prepared_grants.allows_ssh(&u.redacted));
        let changed_token = needs.needs.iter().any(|n| match &n.prerequisite {
            WorkflowPrerequisite::PushAuth { remote }
            | WorkflowPrerequisite::PushAuthHttps { remote, .. } => {
                self.remote_url(remote).is_some_and(|u| {
                    matches!(
                        u.kind,
                        crate::data::workflow_prerequisites::GitRemoteKind::Https { .. }
                    ) && !prepared_grants.allows_token(&u.redacted)
                })
            }
            _ => false,
        });
        prepared_grants
            .ssh_destinations
            .retain(|u| destinations.contains(u));
        prepared_grants
            .token_destinations
            .retain(|u| destinations.contains(u));
        if changed_ssh {
            prepared_grants.ssh = None;
        }
        if changed_token {
            prepared_grants.token = None;
        }
        // Classify the generated requirements, but never repeat the probes or
        // obtain new grants. An unreviewed destination stays unavailable.
        needs.needs.retain_mut(|need| {
            if let WorkflowPrerequisite::PushAuth { remote } = &need.prerequisite {
                if let Some(url) = self.remote_url(remote) {
                    need.prerequisite = match url.kind {
                        crate::data::workflow_prerequisites::GitRemoteKind::Ssh { host } => {
                            WorkflowPrerequisite::PushAuthSsh {
                                remote: remote.clone(),
                                host,
                            }
                        }
                        crate::data::workflow_prerequisites::GitRemoteKind::Https { host } => {
                            WorkflowPrerequisite::PushAuthHttps {
                                remote: remote.clone(),
                                host,
                            }
                        }
                        crate::data::workflow_prerequisites::GitRemoteKind::File => return false,
                        _ => return true,
                    };
                }
            }
            true
        });
        let ssh_needs: Vec<_> = needs
            .needs
            .iter()
            .filter(|need| matches!(need.prerequisite, WorkflowPrerequisite::PushAuthSsh { .. }))
            .map(
                |need| crate::data::workflow_prerequisites::PrerequisiteNeed {
                    prerequisite: WorkflowPrerequisite::ContainerTool { name: "ssh".into() },
                    needed_by: need.needed_by.clone(),
                },
            )
            .collect();
        for need in ssh_needs {
            needs.merge_needs(need);
        }
        if let Some(host) = self
            .remote_url("origin")
            .and_then(|url| url.host().map(str::to_owned))
        {
            for need in &mut needs.needs {
                if let WorkflowPrerequisite::GitHubToken { host: token_host } =
                    &mut need.prerequisite
                {
                    *token_host = host.clone();
                }
            }
        }
        let mut report = initial_report.narrow_to(&needs);
        for check in &mut report.checks {
            let invalidated = match &check.prerequisite {
                WorkflowPrerequisite::PushAuthSsh { .. } => changed_ssh,
                WorkflowPrerequisite::PushAuthHttps { .. }
                | WorkflowPrerequisite::GitHubToken { .. } => changed_token,
                _ => false,
            };
            if invalidated {
                check.status = PrerequisiteStatus::Missing;
                check.explanation =
                    "destination was not authorized during workflow preflight".into();
            }
        }
        let resolved = needs;
        for dropped in prepared_grants.retain_for(&resolved) {
            frontend.write_message(warning(match dropped {
                DroppedGrant::Identity => "granted but unused: git identity (not injected)",
                DroppedGrant::Ssh => "granted but unused: SSH key (not mounted)",
                DroppedGrant::Token => "granted but unused: GitHub token (not passed)",
            }));
            report.notes.push(
                match dropped {
                    DroppedGrant::Identity => "granted but unused: git identity (not injected)",
                    DroppedGrant::Ssh => "granted but unused: SSH key (not mounted)",
                    DroppedGrant::Token => "granted but unused: GitHub token (not passed)",
                }
                .to_string(),
            );
        }
        self.warn_generated_overlays(workflow, prepared_grants, frontend);
        if !report.needs_attention().is_empty() {
            for check in report.needs_attention() {
                frontend.write_message(warning(format!(
                    "the generated workflow needs {}, which was not granted: {}",
                    check.prerequisite.label(),
                    check.explanation
                )));
            }
        }
        let unresolved = report
            .needs_attention()
            .into_iter()
            .map(|c| c.prerequisite.clone())
            .collect();
        let outcome = PrerequisiteOutcome {
            report,
            grants: prepared_grants.clone(),
            unresolved,
        };
        // The need was assumed until now, so only an explicit `fail` stops
        // the run after the leader has designed it.
        if !outcome.unresolved.is_empty()
            && self.options.policy.unresolved_or(UnresolvedMode::Warn) == UnresolvedMode::Fail
        {
            return Err(CommandError::WorkflowPrerequisitesUnresolved {
                report: Box::new(outcome.report),
            });
        }
        *prepared_grants = outcome.grants;
        for secret in prepared_grants.redaction_secrets() {
            redaction.add(secret);
        }
        Ok((resolved, outcome.report))
    }

    fn warn_generated_overlays(
        &self,
        workflow: &Workflow,
        grants: &PrerequisiteGrants,
        frontend: &mut dyn WorkflowPrerequisiteFrontend,
    ) {
        let token_vars = &self.options.policy.github_token.env_vars;
        let mut lists: Vec<(String, &Vec<String>)> = Vec::new();
        for step in &workflow.steps {
            if let Some(overlays) = &step.overlays {
                lists.push((format!("step '{}'", step.name), overlays));
            }
        }
        for (i, entry) in workflow.setup.iter().enumerate() {
            if let Some(overlays) = &entry.overlays {
                lists.push((format!("setup step {i}"), overlays));
            }
        }
        for (i, entry) in workflow.teardown.iter().enumerate() {
            if let Some(overlays) = &entry.overlays {
                lists.push((format!("teardown step {i}"), overlays));
            }
        }
        for (owner, overlays) in lists {
            for overlay in overlays {
                let trimmed = overlay.trim();
                if trimmed.starts_with("ssh(") && grants.ssh.is_none() {
                    frontend.write_message(warning(format!(
                        "generated workflow {owner} requests '{trimmed}', which mounts ~/.ssh; \
                         SSH keys were not granted to this run"
                    )));
                }
                if let Some(rest) = trimmed.strip_prefix("env(") {
                    let name = rest.trim_end_matches(')').trim();
                    if token_vars.iter().any(|v| v == name) && grants.token.is_none() {
                        frontend.write_message(warning(format!(
                            "generated workflow {owner} requests '{trimmed}', a GitHub token \
                             variable this run was not granted"
                        )));
                    }
                }
            }
        }
    }
}

fn warning(text: impl Into<String>) -> UserMessage {
    UserMessage {
        level: MessageLevel::Warning,
        text: text.into(),
    }
}

fn declined_identity() -> Resolution {
    Resolution::Declined("no git identity granted; commit_changes will fail".into())
}

/// The headless answer (`HeadlessDefaults::prerequisite_credential_use` is
/// always `Deny`) applied to a check that needed consent.
fn headless_declined(check: &PrerequisiteCheck, what: &str) -> Resolution {
    match check.status {
        PrerequisiteStatus::NeedsConsent => Resolution::Declined(format!(
            "{}; nobody to ask, so the {what} was not used (pass a --prerequisite-* flag or set \
             workflows.prerequisites in ~/.awman/config.json)",
            check.explanation
        )),
        _ => Resolution::Unchanged,
    }
}

#[cfg(test)]
mod granted_identity_tests {
    use super::*;
    use crate::data::config::workflows::FixedIdentity;

    fn policy(use_: CredentialUse, source: PolicySource, email: &str) -> PrerequisitePolicy {
        let mut policy = PrerequisitePolicy::default();
        policy.git_identity.use_ = use_;
        policy.git_identity.source = source;
        policy.git_identity.fixed = Some(FixedIdentity {
            name: "Lease Bot".into(),
            email: email.into(),
        });
        policy
    }

    #[test]
    fn only_an_allowed_valid_fixed_identity_reaches_the_whole_run() {
        let granted = granted_fixed_identity(&policy(
            CredentialUse::Allow,
            PolicySource::Flag,
            "bot@x.test",
        ))
        .expect("granted");
        assert_eq!(
            (
                granted.name.as_str(),
                granted.email.as_str(),
                granted.source
            ),
            ("Lease Bot", "bot@x.test", IdentitySource::Flag)
        );
        assert_eq!(
            granted_fixed_identity(&policy(
                CredentialUse::Allow,
                PolicySource::Repo,
                "bot@x.test"
            ))
            .map(|g| g.source),
            Some(IdentitySource::RepoConfig)
        );
        // `deny` (and `host`/unset, which carry no fixed value) keep the
        // container's own identity; a malformed value is never injected.
        assert_eq!(
            granted_fixed_identity(&policy(
                CredentialUse::Deny,
                PolicySource::Flag,
                "bot@x.test"
            )),
            None
        );
        assert_eq!(
            granted_fixed_identity(&policy(CredentialUse::Allow, PolicySource::Flag, "bot\n@x")),
            None
        );
        assert_eq!(granted_fixed_identity(&PrerequisitePolicy::default()), None);
    }
}
