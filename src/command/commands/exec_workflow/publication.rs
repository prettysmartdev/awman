//! Admission and container wiring for explicit secondary publication.
use super::*;
use crate::command::project::publication::{resolve_selector, PublicationAdmission};
use crate::data::project::publication::*;
use crate::data::project::{RepoBindingId, ResolvedProjectWorkspace};
use crate::data::workflow_definition::{TeardownStep, TeardownStepEntry};
use crate::data::workflow_prerequisites::{GitRemoteKind, GitRemoteUrl, PrerequisiteStepKind};
use crate::engine::agent_runtime::background::{AgentExec, ExecOutput};
use crate::engine::git::remote_push::WorkflowGitSource;
use crate::engine::workflow::prerequisite_grants::PrerequisiteGrants;
use crate::engine::workflow::step_commands::StepCommandOptions;
use std::collections::BTreeMap;

pub(crate) type GitSources = BTreeMap<RepoBindingId, CapturedGitSource>;

/// One binding's Git metadata layout and remote URLs, captured before any
/// agent ran.
pub(crate) struct CapturedGitSource {
    source: WorkflowGitSource,
    /// Remote name to its effective URL. An agent that rewrites
    /// `remote.<name>.url` in a writable checkout cannot choose where a
    /// granted credential is sent: publication requires the same URL.
    remotes: BTreeMap<String, String>,
    allocated_branch: Option<String>,
}

/// Pin every Git metadata layout and remote URL before the first agent
/// (including a dynamic leader). Do not rediscover writable .git indirection
/// or remotes after agent execution.
pub(crate) fn capture_sources(
    plan: &ResolvedProjectWorkspace,
    git: &crate::engine::git::GitEngine,
) -> Result<GitSources, CommandError> {
    plan.repos()
        .iter()
        .filter(|r| r.is_git)
        .map(|r| {
            let source = git.capture_workflow_git_source(&r.host_path)?;
            // A failed Git query is an error: pinning an empty remote set would
            // later deny publication with a misleading remote mismatch.
            let mut remotes = std::collections::BTreeMap::new();
            for name in git.remote_names(&r.host_path)? {
                if let Some(url) = git.try_remote_effective_url(&r.host_path, &name)? {
                    remotes.insert(name, url);
                }
            }
            Ok((
                r.binding,
                CapturedGitSource {
                    source,
                    remotes,
                    allocated_branch: plan
                        .checkouts()
                        .iter()
                        .find(|c| c.binding == r.binding)
                        .map(|c| c.branch.clone()),
                },
            ))
        })
        .collect()
}

pub(crate) fn targets(
    workflow: &Workflow,
    plan: &ResolvedProjectWorkspace,
) -> Vec<(usize, RepoPublicationOutcome)> {
    workflow
        .teardown
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| {
            operation(&entry.step)?;
            let selector = entry.repo.as_ref().map_or(BoundRepoSelector::Primary, |s| {
                BoundRepoSelector::Slug(s.clone())
            });
            let binding = resolve_selector(plan.pin(), &selector)?;
            let repo = plan
                .repos()
                .iter()
                .find(|r| r.binding == binding && !r.is_primary)?;
            Some((
                i,
                RepoPublicationOutcome {
                    binding,
                    slug: repo.slug.to_string(),
                    status: PublicationStatus::NotRequested,
                    retained_checkout: Some(repo.host_path.display().to_string()),
                    last_published: None,
                },
            ))
        })
        .collect()
}

fn operation(step: &TeardownStep) -> Option<PublicationOperation> {
    match step {
        TeardownStep::PushBranch { .. } => Some(PublicationOperation::Push),
        TeardownStep::CreatePullRequest { .. } => Some(PublicationOperation::PullRequest),
        _ => None,
    }
}
fn denial(reason: PublicationDenial) -> EngineError {
    EngineError::Config(reason.code().into())
}

/// Refuse a checkout with changes, and name what was not checked for them.
fn require_clean_checkout<S: UserMessageSink + ?Sized>(
    git: &crate::engine::git::GitEngine,
    checkout: &Path,
    sink: &mut S,
) -> Result<(), EngineError> {
    if !git.is_clean(checkout)? {
        return Err(denial(PublicationDenial::DirtyCheckout));
    }
    git.nested_repositories(checkout)?.report(sink);
    Ok(())
}

/// Runs for each actual attempt, after the main agents and again on resume.
/// No inherited env, overlays, socket or primary credential enters this path.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build(
    engines: &Engines,
    session: &Session,
    prepared: &PreparedPrerequisites,
    owner: bool,
    plan: &ResolvedProjectWorkspace,
    sources: &GitSources,
    ephemeral: &[SecondaryPublicationGrant],
    entry: &TeardownStepEntry,
    factory: &super::phase_container::PhaseContainerFactory<'_>,
    step_ref: &crate::engine::workflow::PhaseStepRef,
) -> Result<Box<dyn AgentExec>, EngineError> {
    if !owner
        || prepared.flow.options().policy.github_token.use_
            == crate::data::config::workflows::CredentialUse::Deny
    {
        return Err(denial(PublicationDenial::NoGrant));
    }
    let selector = entry.repo.as_ref().map_or(BoundRepoSelector::Primary, |s| {
        BoundRepoSelector::Slug(s.clone())
    });
    let binding = resolve_selector(plan.pin(), &selector)
        .ok_or_else(|| denial(PublicationDenial::NoGrant))?;
    let repo = plan
        .repos()
        .iter()
        .find(|r| r.binding == binding && !r.is_primary)
        .ok_or_else(|| denial(PublicationDenial::NoGrant))?;
    plan.verify_sources()
        .map_err(|e| EngineError::Config(e.to_string()))?;
    let source = sources
        .get(&binding)
        .ok_or_else(|| denial(PublicationDenial::NoRemote))?;
    engines
        .git_engine
        .ensure_workflow_git_source_unchanged(&source.source)?;
    if repo.access.is_read_only() {
        return Err(denial(PublicationDenial::NoGrant));
    }
    let remote_name = match &entry.step {
        TeardownStep::PushBranch { remote, .. } => remote.as_deref().unwrap_or("origin"),
        _ => "origin",
    };
    // Only configured names are accepted, never a workflow-supplied URL.
    if remote_name.starts_with('-') || remote_name.contains(['/', ':']) {
        return Err(denial(PublicationDenial::RemoteMismatch));
    }
    let raw = engines
        .git_engine
        .try_remote_effective_url(&repo.host_path, remote_name)?
        .ok_or_else(|| denial(PublicationDenial::NoRemote))?;
    if crate::data::git_transport::SafeRemote::url_has_credentials(&raw)
        || crate::data::git_transport::SafeRemote::url_has_parameters(&raw)
    {
        return Err(denial(PublicationDenial::RemoteMismatch));
    }
    // The remote must be the one this binding had before any agent ran.
    if source.remotes.get(remote_name) != Some(&raw) {
        return Err(denial(PublicationDenial::RemoteMismatch));
    }
    let remote = GitRemoteUrl::parse(&raw);
    // Only this run's consented answer to the step's explicit request
    // authorizes it. A bare `repo` selector (no publication block) is never
    // authority, and a remembered decision never stands in for this run's
    // consent: it is keyed by binding only and would let any workflow,
    // including an agent-generated one, publish without a prompt.
    if entry.publication.is_none() {
        return Err(denial(PublicationDenial::NoGrant));
    }
    let file = PublicationGrantFile {
        grants: ephemeral.to_vec(),
    };
    let op =
        operation(&entry.step).ok_or_else(|| denial(PublicationDenial::OperationNotGranted))?;
    let mut primary_tokens = prepared.primary_tokens.clone();
    primary_tokens.extend(prepared.grants.token.iter().map(|t| t.secret.clone()));
    let token = PublicationAdmission::new(&file.grants)
        .token_grant(binding, &remote, op, &primary_tokens, |name| {
            engines
                .command_secrets()
                .and_then(|s| s.get(name).cloned())
                .or_else(|| {
                    session
                        .env()
                        .get(name)
                        .map(crate::data::secret::SecretString::new)
                })
        })
        .map_err(denial)?;
    prepared.redaction.add(token.secret.clone());
    require_clean_checkout(
        &engines.git_engine,
        &repo.host_path,
        &mut **factory.frontend.lock().unwrap(),
    )?;
    let branch = engines
        .git_engine
        .try_current_branch(&repo.host_path)?
        .ok_or_else(|| denial(PublicationDenial::DirtyCheckout))?;
    if source
        .allocated_branch
        .as_ref()
        .is_some_and(|expected| expected != &branch)
    {
        return Err(denial(PublicationDenial::OperationNotGranted));
    }
    engines
        .git_engine
        .validate_branch_name(&repo.host_path, &branch)?;
    if let TeardownStep::PushBranch {
        branch: Some(requested),
        ..
    } = &entry.step
    {
        if requested != "HEAD" && requested != &branch {
            return Err(denial(PublicationDenial::OperationNotGranted));
        }
    }
    let head = engines.git_engine.head_sha(&repo.host_path)?;
    let grants = PrerequisiteGrants {
        token: Some(token),
        token_destinations: [remote.redacted.clone()].into_iter().collect(),
        ..Default::default()
    };
    let container_home = match engines.container_runtime.as_ref() {
        Some(rt) => rt.image_home_dir(factory.image)?,
        None => None,
    };
    let overlays = engines.overlay_engine.prerequisite_grant_overlays(
        &crate::engine::overlay::prerequisite_grants::GrantTarget {
            repo: Some(&repo.host_path),
            git_source: Some(&source.source),
            step_kind: PrerequisiteStepKind::of_teardown(&entry.step),
            phase: PhaseKind::Teardown,
            container_home: container_home.as_deref(),
            remote: Some(&remote),
            session_git_socket: None,
        },
        &grants,
    )?;
    let options = StepCommandOptions {
        remote_url: Some(remote.redacted),
        push_auth: overlays.push_auth.clone(),
    };
    let mut env = super::prepare::PhaseEnvironment::default();
    // Git metadata lives on the host; the checked-out files are at the
    // binding's guest path. Never use its host path as the container cwd.
    let work_tree = (
        "GIT_WORK_TREE".to_string(),
        repo.guest_path.display().to_string(),
    );
    env.add_grant_literals(
        overlays
            .env_literals
            .iter()
            .chain(std::iter::once(&work_tree)),
    );
    env.secret_env.clone_from(&overlays.secret_env);
    let isolated_factory = super::phase_container::PhaseContainerFactory {
        secret_env: &[],
        transport: overlays.transport.as_ref(),
        git_cache_seed: None,
        interactive: false,
        ..*factory
    };
    let container = isolated_factory.build(step_ref, &env, &overlays.overlays)?;
    Ok(Box::new(PublicationContainer {
        container,
        _overlays: overlays,
        step: entry.step.clone(),
        options,
        branch,
        head,
    }))
}

struct PublicationContainer {
    container: Box<dyn AgentExec>,
    _overlays: crate::engine::overlay::prerequisite_grants::GrantOverlays,
    step: TeardownStep,
    options: StepCommandOptions,
    branch: String,
    head: String,
}
impl AgentExec for PublicationContainer {
    fn exec(
        &self,
        _: &str,
        _: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        let status = crate::engine::git::GitEngine::publish_in_container(
            &*self.container,
            &self.step,
            &self.options,
            &self.branch,
            &self.head,
        )?;
        Ok(ExecOutput {
            stdout: serde_json::to_string(&status)
                .map_err(|e| EngineError::Other(e.to_string()))?,
            stderr: String::new(),
            exit_code: 0,
        })
    }
    fn exec_streaming(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
        _: &mut dyn FnMut(&str),
    ) -> Result<ExecOutput, EngineError> {
        self.exec(command, env)
    }
}

pub(crate) fn prepare_requests(
    workflow: &Workflow,
    plan: &ResolvedProjectWorkspace,
    owner: bool,
    agent_authored: bool,
    frontend: &mut dyn ExecWorkflowCommandFrontend,
) -> Result<Vec<SecondaryPublicationGrant>, CommandError> {
    use crate::command::commands::workflow_prerequisites::TokenConsent;
    use crate::data::prompt::{Choice, Prompt};
    let mut grants = Vec::new();
    for entry in &workflow.teardown {
        let Some(request) = &entry.publication else {
            continue;
        };
        refuse_agent_authored_request(agent_authored)?;
        let selector = entry.repo.as_ref().map_or(BoundRepoSelector::Primary, |s| {
            BoundRepoSelector::Slug(s.clone())
        });
        let binding =
            resolve_selector(plan.pin(), &selector).ok_or(CommandError::ProjectPlanMissing)?;
        let op = operation(&entry.step).ok_or_else(|| {
            CommandError::Other(
                "publication requests are valid only for explicit secondary push/PR steps".into(),
            )
        })?;
        if binding == plan.pin().primary
            || !crate::data::project::publication::is_publication_token_env(&request.token_env)
        {
            return Err(CommandError::Other(format!(
                "publication request requires a secondary repository and a token_env named *{}",
                crate::data::project::publication::PUBLICATION_TOKEN_ENV_SUFFIX
            )));
        }
        let remote = GitRemoteUrl::parse(&request.remote);
        if remote.redacted != request.remote || !matches!(remote.kind, GitRemoteKind::Https { .. })
        {
            return Err(CommandError::Other(
                "secondary publication request requires a credential-free HTTPS remote".into(),
            ));
        }
        if !owner || !frontend.can_ask_prerequisites() {
            continue;
        }
        let prompt = Prompt::new(
            "Authorize secondary repository publication",
            format!("Repository {} ({binding}) requests {op:?} to host {} ({}) using the token in environment variable {} of this awman process. This grant applies to this run. A repo selector alone grants nothing.", entry.repo.as_deref().unwrap_or_default(), match &remote.kind { GitRemoteKind::Https { host } => host.as_str(), _ => "?" }, remote.redacted, request.token_env),
            vec![Choice::new('a', "Authorize this operation for this run", TokenConsent::ThisRun), Choice::new('d', "Leave this repository unpublished", TokenConsent::Decline)],
            Some(TokenConsent::Decline),
        );
        if matches!(
            frontend.ask_prerequisite_token_consent(&prompt)?,
            TokenConsent::ThisRun
        ) {
            grants.push(SecondaryPublicationGrant {
                binding,
                remote: remote.redacted,
                operations: vec![op],
                credential: PublicationCredentialRef::TokenEnv {
                    name: request.token_env.clone(),
                },
            });
        }
    }
    Ok(grants)
}

/// A dynamic leader wrote the workflow: agent-authored content never requests
/// a credential, however the owner would answer a prompt.
fn refuse_agent_authored_request(agent_authored: bool) -> Result<(), CommandError> {
    if agent_authored {
        return Err(CommandError::Other(
            "secondary publication requests in an agent-generated (dynamic) workflow are refused; publish the retained checkout yourself".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_publication_names_the_submodule_that_was_not_checked() {
        use awman_test_support::{fixtures::RepoBuilder, TestCase, TestSandbox};
        #[cfg(windows)]
        crate::engine::git::transport::install_windows_spawn(awman_host_shims::spawn_git);
        let s = TestSandbox::for_test(TestCase::component(
            "command::commands::exec_workflow::publication::tests::a_publication_names_the_submodule_that_was_not_checked",
        ));
        let env: BTreeMap<_, _> = (s.env().iter())
            .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
            .collect();
        let git = crate::engine::git::GitEngine::with_env(
            crate::data::config::env::EnvSnapshot::from_full_env(env),
        );
        let repo = RepoBuilder::new(&s, "web").file("a", "a").init();
        let sub = RepoBuilder::at(&s, repo.path().join("sub"))
            .file("f", "f")
            .init();
        repo.commit("record sub");
        let mut sink = crate::data::message::RecordingMessageSink::new();

        sub.write("f", "edited inside");
        require_clean_checkout(&git, repo.path(), &mut sink).unwrap();
        let messages = sink.all();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(messages[0].level, MessageLevel::Warning);
        let notice = "sub: awman did not check inside";
        assert!(messages[0].text.starts_with(notice), "{messages:?}");

        repo.write("a", "edited");
        let error = require_clean_checkout(&git, repo.path(), &mut sink).unwrap_err();
        let code = PublicationDenial::DirtyCheckout.code();
        assert!(error.to_string().contains(code), "{error}");
        assert_eq!(sink.all().len(), 1);
    }

    /// Review finding M1: a publication request a dynamic leader generated is
    /// refused before any consent prompt.
    #[test]
    fn an_agent_generated_publication_request_is_refused() {
        let error = refuse_agent_authored_request(true).unwrap_err();
        assert!(error.to_string().contains("agent-generated"));
        assert!(refuse_agent_authored_request(false).is_ok());
    }
}
