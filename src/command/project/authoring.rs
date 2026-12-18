//! Admitted authoring targets for `edit` and `new spec|workflow|skill|agent`
//! in a named project (WI 0118, F10).
//!
//! Target, staging and guest paths derive from the invocation's pinned setup
//! root and its resolved launch plan. Bindings, definition and Dockerfile
//! trust, the writable setup lease and the agent launch are resolved and
//! authorized before any local seed or remote draft is created. Explicit
//! global authoring and Default behavior are unchanged.
//!
//! Order:
//! 0. [`require_authoring_runtime`]: authoring launches only on a
//!    container-class runtime. Each command calls it first, before it asks
//!    a question or looks anything up.
//!
//! Then [`prepare_authoring`], before a seed, a stage or a remote draft
//! exists:
//! 1. the agent-independent refusals: a command that writes the workspace
//!    under a read-only mount, and the mount-access step every launch uses;
//!    then the mount-scope question (`require_repository_mount`): a Default
//!    session below its Git root must mount the whole repository;
//! 2. agent selection, then its definition trust (a pending custom definition
//!    is reviewed through the frontend or refused);
//! 3. the policy step every launch uses (strict modes, modes the agent
//!    cannot deliver);
//! 4. [`admit_launch_plan`]: every binding's current authorization, the
//!    setup Dockerfile containment and the mount layout, and that the agent
//!    can launch with this layout;
//! 5. the project use lease and, for a project-owned setup mount, the
//!    writable setup lease;
//! 6. a fresh read of the project record under those leases: still Ready, at
//!    the pinned revision and metadata digest.
//!
//! Default sessions skip steps 4–6. Steps 3–6 read definitions, Git and the
//! project store, so they run off the executor. Credentials are resolved by
//! the launch itself, after its image is ready (`run_agent_session`).

use crate::data::project::ProjectErrorCode;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::command::commands::launch_policy::agent_session::resolve_agent;
use crate::command::commands::launch_policy::{
    AgentPolicyOutcome, AgentPolicyRequest, LaunchModeDecision, LaunchPolicy, ModeRequest,
};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::launch::LaunchReportFrontend;
use crate::command::project::launch_plan::{admit_launch_plan_for, LaunchPlanRequest};
use crate::data::agent_policy::ResolvedAgentPolicy;
use crate::data::config::LaunchMode;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::project::{
    ProjectStatus, ProjectStore, ProjectUseLease, ProjectUseOwner, ResolvedProjectWorkspace,
    SetupRoot,
};
use crate::data::session::{AgentName, Session};
use crate::data::workspace::WorkspaceAccess;
use crate::engine::agent::AgentRunOptions;

/// Stable code for every authoring admission refusal that has no more
/// specific project error.
pub const AUTHORING_REFUSED: ProjectErrorCode = ProjectErrorCode::ProjectAuthoringRefused;

/// Where `edit`/`new` read and write repository-scope artifacts: the pinned
/// setup root of a named project, else the session's repository checkout.
pub fn authoring_setup_root(session: &Session) -> SetupRoot {
    crate::engine::image_prep::image_setup_root(session)
}

/// Explicit skill scope asserts the invocation's pinned project, without
/// inferring membership or falling back to a repository authoring root.
pub(crate) fn require_project_skill_scope(session: &Session) -> Result<SetupRoot, CommandError> {
    if session.project_membership().is_none() {
        return Err(refused(
            "new skill --project requires a current named project with project-owned settings; open such a project, or omit --project for ordinary skill authoring".into(),
        ));
    }
    let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
    if session.project_membership() != Some(&pin.membership()) {
        return Err(refused(
            "new skill --project: session membership differs from the pinned project".into(),
        ));
    }
    if !pin.setup_root.is_project_owned() {
        return Err(refused(format!(
            "new skill --project requires project-owned settings; the current setup source is primary repository {}. Omit --project to author in the selected primary repository, or use a project with project-owned settings",
            pin.setup_root.path().display()
        )));
    }
    Ok(pin.setup_root.clone())
}

/// The one runtime rule for every authoring path (local and remote specs,
/// workflows, skills, agents): a container-class runtime. Each authoring
/// command calls it first, before it asks a question or looks anything up.
pub fn require_authoring_runtime(
    engines: &Engines,
    label: &str,
    frontend: &mut (impl UserMessageSink + ?Sized),
) -> Result<(), CommandError> {
    engines
        .require_container_runtime()
        .map(|_| ())
        .map_err(|e| {
            let error = CommandError::from(e);
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("{label}: {error}"),
            });
            error
        })
}

/// Everything a named-project authoring launch was admitted with. Holding it
/// keeps the project's use (and writable setup) leases until it is dropped.
pub struct AdmittedAuthoring {
    plan: Arc<ResolvedProjectWorkspace>,
    setup_root: SetupRoot,
    _leases: Vec<ProjectUseLease>,
}

impl std::fmt::Debug for AdmittedAuthoring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmittedAuthoring")
            .field("project", &self.plan.project_id())
            .field("setup_root", &self.setup_root)
            .finish_non_exhaustive()
    }
}

impl AdmittedAuthoring {
    pub fn plan(&self) -> &Arc<ResolvedProjectWorkspace> {
        &self.plan
    }

    pub fn access(&self) -> WorkspaceAccess {
        self.plan.access()
    }

    pub fn setup_root(&self) -> &SetupRoot {
        &self.setup_root
    }

    /// Re-read the approved record while this admission still holds its
    /// leases. Authoring questions can leave time for out-of-band edits.
    pub(crate) async fn revalidate(&self, session: &Session) -> Result<(), CommandError> {
        let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
        if session.project_membership() != Some(&pin.membership())
            || self.plan.pin() != pin
            || self.setup_root != pin.setup_root
        {
            return Err(refused(
                "the authoring admission differs from the current project scope".into(),
            ));
        }
        let session = session.clone();
        crate::command::launch::off_executor(move || verify_authoring_pin(&session)).await
    }

    /// Refuse a host path outside the selected setup source. A sibling bound
    /// repository is never an authoring destination.
    pub fn require_in_setup(&self, host: &Path) -> Result<(), CommandError> {
        if within(host, self.setup_root.path()) {
            return Ok(());
        }
        Err(refused(format!(
            "{} is outside the project's selected setup source {}; only that source is authored",
            host.display(),
            self.setup_root.path().display()
        )))
    }

    /// The guest path the agent opens for `host`, from the admitted plan's
    /// mount map (never `/workspace` in a named project).
    pub fn guest_path(&self, host: &Path) -> Result<String, CommandError> {
        let guest = self.plan.guest_path_for(host).or_else(|| {
            let canonical = crate::data::fs::path_guard::canonicalize_lenient(host);
            self.plan.guest_path_for(&canonical).or_else(|| {
                // Plan roots keep the pin's spelling; compare canonically.
                let mounts = self
                    .plan
                    .repos()
                    .iter()
                    .map(|r| (&r.host_path, &r.guest_path))
                    .chain(
                        self.plan
                            .setup_mount()
                            .into_iter()
                            .map(|s| (&s.host_path, &s.guest_path)),
                    );
                mounts
                    .filter_map(|(root, guest)| {
                        let root = crate::data::fs::path_guard::canonicalize_lenient(root);
                        canonical.strip_prefix(&root).ok().map(|rel| {
                            (
                                root.components().count(),
                                crate::data::project::paths::guest_path_join(guest, rel),
                            )
                        })
                    })
                    .max_by_key(|(len, _)| *len)
                    .map(|(_, p)| p)
            })
        });
        guest
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .ok_or_else(|| {
                refused(format!(
                    "{} is not mounted by the admitted project launch; choose a destination inside a mounted repository, or use project-owned setup to author files in the project folder",
                    host.display()
                ))
            })
    }

    /// Check the admitted layout still accepts these overlay destinations.
    pub fn check_layout(&self, other_guest_paths: &[PathBuf]) -> Result<(), CommandError> {
        self.plan
            .validate_layout(other_guest_paths)
            .map_err(|e| refused(e.to_string()))
    }

    /// Bind the run to the admitted plan.
    pub fn apply(&self, run: &mut AgentRunOptions) {
        run.workspace_plan = Some(Arc::clone(&self.plan));
    }
}

/// The agent and (in a named project) the admission, all decided before an
/// authoring command creates anything.
pub struct PreparedAuthoring {
    pub agent: AgentName,
    pub project: Option<AdmittedAuthoring>,
    /// What the policy step decided.
    policy: AgentPolicyOutcome,
    /// The definition the policy step judged (WI 0142): the image, options
    /// and build come from it.
    definition: crate::engine::agent::ResolvedAgent,
}

impl PreparedAuthoring {
    /// The `LaunchPolicy` workspace access a named-project launch declares.
    pub fn workspace_access(&self) -> Option<WorkspaceAccess> {
        self.project.as_ref().map(AdmittedAuthoring::access)
    }

    /// The policy step's decision, reported by the build step.
    pub fn policy(&self) -> ResolvedAgentPolicy {
        self.policy.policy
    }

    /// The admitted definition every later stage builds from.
    pub fn definition(&self) -> crate::engine::agent::ResolvedAgent {
        self.definition.clone()
    }

    /// Bind run options to the admission: the admitted plan (a named
    /// project) and the effective permission modes the policy step decided.
    pub fn apply(&self, run: &mut AgentRunOptions) {
        if let Some(project) = &self.project {
            project.apply(run);
        }
        self.policy.apply_modes(run);
    }
}

pub struct AuthoringRequest<'a> {
    /// Message prefix, e.g. `new workflow`.
    pub label: &'a str,
    /// `--agent`, or `None` for the configured default.
    pub agent: &'a Option<String>,
    /// Container destinations of directory overlays the launch adds.
    pub other_guest_paths: Vec<PathBuf>,
    /// What the command asked for; the policy step decides what applies.
    pub modes: AuthoringModes,
    /// The agent writes into the workspace mount (an in-place edit, a local
    /// work item, a new repository artifact). Such a launch is refused under
    /// a read-only workspace; a staged or remote draft is not.
    pub writes_workspace: bool,
}

/// The permission modes and route facts an authoring command requests.
#[derive(Debug, Clone, Copy, Default)]
pub struct AuthoringModes {
    pub yolo: ModeRequest,
    pub auto: ModeRequest,
    pub allow_docker: bool,
    pub non_interactive: bool,
    pub model_requested: bool,
}

/// Refuse, resolve the agent, run the policy step and admit a named-project
/// launch (see the module docs). Nothing is created on disk except the
/// private lease markers, which are released when the result is dropped.
pub async fn prepare_authoring(
    engines: &Engines,
    session: &Session,
    request: AuthoringRequest<'_>,
    frontend: &mut dyn LaunchReportFrontend,
) -> Result<PreparedAuthoring, CommandError> {
    let label = request.label;
    let mut modes = request.modes;
    let collected = session
        .effective_config()
        .collected_overlays(Vec::new(), None, None)?;
    modes.allow_docker |= collected.docker.effective();
    crate::command::commands::launch_policy::report_docker_requests(&collected.docker, frontend);
    let report = |frontend: &mut dyn LaunchReportFrontend, error: CommandError| {
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: format!("{label}: {error}"),
        });
        error
    };
    // Agent-independent refusals, before anyone is asked to trust an agent.
    if request.writes_workspace && engines.agent_engine.read_only_workspace() {
        return Err(report(
            frontend,
            CommandError::AuthoringWorkspaceReadOnly {
                command: label.to_string(),
            },
        ));
    }
    // Authoring writes: it asks for a writable workspace, made read-only by
    // a read-only engine (a staged or remote draft still works there).
    let access = crate::command::commands::workspace_access::admit_workspace_access(
        WorkspaceAccess::ReadWrite,
        modes.allow_docker,
        &engines.agent_engine,
    )
    .map_err(|e| report(frontend, e))?;
    // Every authoring session mounts the whole repository: the mount-scope
    // question comes after the refusals and before any agent question.
    crate::command::commands::edit::require_repository_mount(session, frontend, label)?;
    let agent = resolve_agent(session, request.agent, label, frontend)?;
    // Review a custom definition before anything resolves it, for every
    // session: a Default authoring launch prompts exactly as chat does. The
    // definition is read off the executor; the review is asked here.
    let (session_for, agent_for) = (session.clone(), agent.clone());
    crate::command::launch::off_executor(move || {
        crate::command::commands::agent_trust::check_agent_trust(&session_for, &agent_for)
    })
    .await
    .and_then(|check| check.ask(frontend))
    .map_err(|e| report(frontend, e))?;
    // The policy step every launch uses, then a named project's admission:
    // definitions, Git and the project store are read off the executor.
    let (engines_for, session_for, agent_for) = (engines.clone(), session.clone(), agent.clone());
    let other_guest_paths = request.other_guest_paths;
    // The policy refuses through the outer error; a named project's
    // admission refusal is carried out separately to be reported as such.
    let (policy, project, definition) = crate::command::launch::off_executor(move || {
        let definition = engines_for
            .agent_engine
            .resolve_definition(&session_for, &agent_for)?;
        let policy = LaunchPolicy::resolve_agent_policy_for(
            AgentPolicyRequest {
                agent: &agent_for,
                plan: false,
                yolo: modes.yolo,
                auto: modes.auto,
                workspace_access: access,
                launch: LaunchModeDecision::Stdio,
                non_interactive: modes.non_interactive,
                model_requested: modes.model_requested,
                allow_docker: modes.allow_docker,
            },
            &definition,
            &engines_for.agent_engine,
        )?;
        let project = admit_authoring(
            &engines_for,
            &session_for,
            &agent_for,
            &definition,
            access,
            other_guest_paths,
        );
        Ok((policy, project, definition))
    })
    .await
    .map_err(|e| report(frontend, e))?;
    let project = project.inspect_err(|e| {
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: format!("{label}: project launch was not admitted: {e}"),
        });
    })?;
    for notice in &policy.notices {
        frontend.write_message(notice.clone());
    }
    Ok(PreparedAuthoring {
        agent,
        project,
        policy,
        definition,
    })
}

/// Steps 4–6 of the module docs for a named project; `None` for Default.
fn admit_authoring(
    engines: &Engines,
    session: &Session,
    agent: &AgentName,
    definition: &crate::engine::agent::ResolvedAgent,
    access: WorkspaceAccess,
    other_guest_paths: Vec<PathBuf>,
) -> Result<Option<AdmittedAuthoring>, CommandError> {
    if session.project_membership().is_none() {
        return Ok(None);
    }
    let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
    let plan = admit_launch_plan_for(
        session,
        &engines.agent_engine,
        &engines.git_engine,
        LaunchPlanRequest {
            access,
            agent: Some(agent),
            other_guest_paths,
            checkouts: &[],
        },
        Some(definition),
        LaunchMode::Stdio,
    )?
    .ok_or(CommandError::ProjectPlanMissing)?;
    let setup_root = pin.setup_root.clone();
    if setup_root.is_project_owned() && plan.setup_mount().is_none() {
        return Err(refused(
            "the project-owned setup source is not mounted by the launch plan".into(),
        ));
    }
    let leases = crate::command::project::agent_launch::leases_for(
        ProjectUseOwner::Invocation(uuid::Uuid::new_v4()),
        session,
        Some(&plan),
        engines.runtime.as_ref(),
    )?;
    // Under the leases nothing can edit or delete the project; prove the pin
    // still names the current approved record.
    verify_authoring_pin(session)?;
    Ok(Some(AdmittedAuthoring {
        plan,
        setup_root,
        _leases: leases,
    }))
}

fn verify_authoring_pin(session: &Session) -> Result<(), CommandError> {
    let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
    let record = ProjectStore::from_env(session.env())?
        .find(pin.project_id)
        .map_err(|e| CommandError::ProjectUnavailable {
            name: pin.name.to_string(),
            code: e.code(),
            reason: e.to_string(),
        })?;
    if record.status != ProjectStatus::Ready {
        return Err(CommandError::ProjectNeedsApproval {
            name: record.metadata.name.to_string(),
        });
    }
    if record.revision != pin.config_revision || record.metadata.digest() != pin.metadata_digest {
        return Err(CommandError::ProjectRevisionConflict {
            name: record.metadata.name.to_string(),
        });
    }
    Ok(())
}

fn refused(message: String) -> CommandError {
    CommandError::Project(crate::command::error::ProjectOpErrorData {
        code: AUTHORING_REFUSED,
        message,
    })
}

fn within(host: &Path, root: &Path) -> bool {
    let host = crate::data::fs::path_guard::canonicalize_lenient(host);
    let root = crate::data::fs::path_guard::canonicalize_lenient(root);
    host.starts_with(root)
}

/// Remove the files (and then the empty directories) one authoring attempt
/// created, but only while each file still holds exactly what was written:
/// the agent never ran, so nothing user-authored can be lost. Returns the
/// paths that had to be kept, for the caller to report.
pub fn remove_unused_seed(files: &[(PathBuf, Vec<u8>)], created_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut kept = Vec::new();
    // A directory that no longer resolves to itself was replaced (for example
    // by a link to another repository) after the seed was written; nothing
    // is removed through it.
    let resolves_to_itself = |dir: &Path| {
        std::fs::canonicalize(dir).is_ok_and(|resolved| {
            if resolved == dir {
                return true;
            }
            #[cfg(windows)]
            {
                use std::path::{Component, Prefix};
                // Canonicalization adds a verbatim drive prefix. Accept only
                // that spelling change; resolving a link must still refuse
                // cleanup even when it leads to identical seed contents.
                let mut canonical = resolved.components();
                let mut given = dir.components();
                let same_drive = matches!(
                    (canonical.next(), given.next()),
                    (Some(Component::Prefix(a)), Some(Component::Prefix(b)))
                        if matches!((a.kind(), b.kind()),
                            (Prefix::VerbatimDisk(a), Prefix::Disk(b)) if a == b)
                );
                same_drive && canonical.eq(given)
            }
            #[cfg(not(windows))]
            false
        })
    };
    for (path, written) in files {
        let unchanged = path.parent().is_some_and(resolves_to_itself)
            && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
            && std::fs::read(path).is_ok_and(|bytes| &bytes == written);
        if (!unchanged || std::fs::remove_file(path).is_err())
            && std::fs::symlink_metadata(path).is_ok()
        {
            kept.push(path.clone());
        }
    }
    // Deepest first; `remove_dir` refuses anything that is not empty.
    let mut dirs = created_dirs.to_vec();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        if resolves_to_itself(&dir) {
            let _ = std::fs::remove_dir(&dir);
        }
    }
    kept
}

/// Directories `create_dir_all(dir)` would create, shallowest first.
pub fn missing_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut missing: Vec<PathBuf> = dir
        .ancestors()
        .take_while(|d| std::fs::symlink_metadata(d).is_err())
        .map(Path::to_path_buf)
        .collect();
    missing.reverse();
    missing
}

#[cfg(test)]
mod tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};

    fn sandbox(name: &'static str) -> TestSandbox {
        TestSandbox::for_test(TestCase::component(name))
    }

    #[test]
    fn unused_seed_is_removed_but_edited_or_foreign_files_are_kept() {
        let s = sandbox(concat!(
            module_path!(),
            "::unused_seed_is_removed_but_edited_or_foreign_files_are_kept"
        ));
        let root = s.work().canonicalize().unwrap();
        let dir = root.join("a/b");
        let created = missing_dirs(&dir);
        assert_eq!(created, vec![root.join("a"), root.join("a/b")]);
        std::fs::create_dir_all(&dir).unwrap();
        let seed = dir.join("seed.toml");
        std::fs::write(&seed, "title = 'x'\n").unwrap();
        let kept = remove_unused_seed(&[(seed.clone(), b"title = 'x'\n".to_vec())], &created);
        assert!(kept.is_empty());
        assert!(!root.join("a").exists(), "created directories are removed");

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&seed, "edited\n").unwrap();
        let kept = remove_unused_seed(&[(seed.clone(), b"title = 'x'\n".to_vec())], &created);
        assert_eq!(kept, vec![seed.clone()]);
        assert_eq!(std::fs::read_to_string(&seed).unwrap(), "edited\n");
        assert!(dir.exists(), "a non-empty directory is never removed");

        #[cfg(windows)]
        {
            // Project-owned setup roots can retain their non-verbatim spelling.
            let plain_dir = s.work().join("plain");
            std::fs::create_dir_all(&plain_dir).unwrap();
            let plain_seed = plain_dir.join("seed.toml");
            std::fs::write(&plain_seed, "seed").unwrap();
            assert!(remove_unused_seed(
                &[(plain_seed.clone(), b"seed".to_vec())],
                std::slice::from_ref(&plain_dir),
            )
            .is_empty());
            assert!(!plain_seed.exists());
            assert!(!plain_dir.exists());
        }

        #[cfg(unix)]
        {
            // Matching contents do not authorize deleting through a new link.
            let foreign = root.join("foreign");
            std::fs::create_dir(&foreign).unwrap();
            std::fs::write(foreign.join("seed.toml"), "title = 'x'\n").unwrap();
            std::fs::rename(&dir, root.join("original")).unwrap();
            std::os::unix::fs::symlink(&foreign, &dir).unwrap();
            assert_eq!(
                remove_unused_seed(&[(seed.clone(), b"title = 'x'\n".to_vec())], &created),
                vec![seed]
            );
            assert_eq!(
                std::fs::read_to_string(foreign.join("seed.toml")).unwrap(),
                "title = 'x'\n"
            );
        }
    }

    #[test]
    fn containment_is_judged_canonically() {
        let s = sandbox(concat!(
            module_path!(),
            "::containment_is_judged_canonically"
        ));
        let root = s.work().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("setup/.awman")).unwrap();
        std::fs::create_dir_all(root.join("sibling")).unwrap();
        assert!(within(&root.join("setup/.awman/x"), &root.join("setup")));
        assert!(!within(&root.join("sibling/x"), &root.join("setup")));
        assert!(!within(
            &root.join("setup/../sibling/x"),
            &root.join("setup")
        ));
    }
}
