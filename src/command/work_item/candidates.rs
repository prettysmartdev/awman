//! Shared named-project lookup. Discovery is read-only; incomplete results need
//! explicit selection through workflow prerequisites or an exact reference.
use super::*;
use crate::data::config::file::repo_config_path;
use crate::data::config::{ConfigFile, FileKind};
use crate::data::project::{RepoBindingId, SetupSource};
use crate::data::work_item_ref::{ScopedWorkItemRef, WorkItemScope};
use std::collections::HashMap;

#[derive(Debug)]
pub struct WorkItemSourceDesc {
    pub label: String,
    pub binding: Option<RepoBindingId>,
    pub is_effective: bool,
    pub kind: Result<WorkItemSource, WorkItemConfigError>,
    pub local_root: PathBuf,
    pub local_dir: PathBuf,
    pub git_root: Option<PathBuf>,
    /// The project source's own GitHub issues repository
    /// (`workItems.github.repository`); it replaces the origin lookup.
    pub github_repository: Option<crate::data::work_item_ref::GithubRepository>,
    // Config-file errors are deliberately not echoed: they may contain values
    // from unrelated settings, credentials or arbitrary repository text.
    lookup_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorkItemCandidate {
    pub item: ResolvedWorkItem,
    pub labels: Vec<String>,
    pub kind: String,
    pub identity: String,
    pub select_ref: String,
    pub source_id: String,
}

#[derive(Debug, Clone)]
pub struct CandidateRow {
    pub index: usize,
    pub labels: Vec<String>,
    pub kind: String,
    pub identity: String,
    pub title: String,
    pub select_ref: String,
}
impl std::fmt::Display for CandidateRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "  {}. [{}] {} {} — {}  (--work-item {})",
            self.index + 1,
            self.labels.join(", "),
            self.kind,
            self.identity,
            self.title,
            self.select_ref
        )
    }
}
impl WorkItemCandidate {
    pub fn row(&self, index: usize) -> CandidateRow {
        CandidateRow {
            index,
            labels: self.labels.clone(),
            kind: self.kind.clone(),
            identity: self.identity.clone(),
            title: safe_line(&self.item.title).chars().take(80).collect(),
            select_ref: self.select_ref.clone(),
        }
    }
    pub fn freeze(self, chosen_from: usize) -> FrozenWorkItem {
        let origin_note = if self.labels.is_empty() {
            self.item.launch_notice()
        } else {
            format!(
                "Work item: [{}] {} — {}",
                self.labels.join(", "),
                self.identity,
                self.item.title
            )
        };
        FrozenWorkItem {
            item: self.item,
            origin_note,
            source_id: self.source_id,
            chosen_from,
            select_ref: self.select_ref,
        }
    }
}

/// The selection, including its content, is held for the entire invocation.
#[derive(Debug, Clone)]
pub struct FrozenWorkItem {
    pub item: ResolvedWorkItem,
    pub origin_note: String,
    pub source_id: String,
    pub chosen_from: usize,
    /// Safe, exact reference for a subsequent invocation (never the ambiguous input).
    pub select_ref: String,
}

#[derive(Debug)]
pub enum SourceOutcome {
    Found(usize),
    NotFound,
    /// A provider said "not found". Providers answer the same way when the
    /// caller lacks access, so this is not proof of absence when another
    /// source matched.
    RemoteNotFound,
    NotApplicable(&'static str),
    Failed(String),
}
impl std::fmt::Display for SourceOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Found(n) => write!(f, "{n} match(es)"),
            Self::NotFound | Self::RemoteNotFound => write!(f, "not found"),
            Self::NotApplicable(reason) => write!(f, "not applicable ({reason})"),
            Self::Failed(reason) => write!(f, "{reason}"),
        }
    }
}

#[derive(Debug)]
pub enum WorkItemDiscovery {
    None,
    Unique(Box<WorkItemCandidate>),
    Ambiguous {
        reference: String,
        candidates: Vec<WorkItemCandidate>,
        /// Some sources could not be verified. Selecting a known candidate
        /// is allowed only after the prerequisite frontend shows these gaps.
        unavailable: Vec<(String, String)>,
    },
}

impl WorkItemDiscovery {
    pub(super) fn require_unique(
        self,
        project: &str,
    ) -> Result<Option<Box<WorkItemCandidate>>, WorkItemError> {
        match self {
            Self::None => Ok(None),
            Self::Unique(candidate) => Ok(Some(candidate)),
            Self::Ambiguous {
                reference,
                candidates,
                unavailable,
            } => Err(selection_error(
                &reference,
                project,
                &candidates,
                unavailable,
            )),
        }
    }
}

fn selection_error(
    reference: &str,
    project: &str,
    candidates: &[WorkItemCandidate],
    unavailable: Vec<(String, String)>,
) -> WorkItemError {
    let rows = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| c.row(i))
        .collect::<Vec<_>>();
    if unavailable.is_empty() {
        WorkItemError::AmbiguousProjectWorkItem {
            reference: reference.into(),
            project: project.into(),
            rows,
        }
    } else {
        WorkItemError::LookupFailed {
            reference: reference.into(),
            failed: unavailable,
            matched: candidates.iter().flat_map(|c| c.labels.clone()).collect(),
            hint: format!(
                "Choose a verified item explicitly to continue:\n{}",
                rows.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        }
    }
}

/// The refusal of an ambiguous work item when nobody can choose (headless,
/// check-only or a frontend that cannot ask): it names every verified
/// candidate's exact reference. Shown, then returned.
pub fn refuse_ambiguous_work_item(
    discovery: WorkItemDiscovery,
    project: &str,
    sink: &mut dyn crate::data::message::UserMessageSink,
) -> crate::command::error::CommandError {
    let WorkItemDiscovery::Ambiguous {
        reference,
        candidates,
        unavailable,
    } = discovery
    else {
        return crate::command::error::CommandError::Other(
            "the work item reference is not ambiguous".into(),
        );
    };
    refuse_ambiguous(&reference, project, &candidates, unavailable, sink)
}

fn refuse_ambiguous(
    reference: &str,
    project: &str,
    candidates: &[WorkItemCandidate],
    unavailable: Vec<(String, String)>,
    sink: &mut dyn crate::data::message::UserMessageSink,
) -> crate::command::error::CommandError {
    let error = selection_error(reference, project, candidates, unavailable);
    sink.write_message(UserMessage {
        level: MessageLevel::Error,
        text: error.to_string(),
    });
    error.into()
}

/// Select only through the workflow prerequisite frontend. This function is
/// shared by static and dynamic commands and never performs I/O or allocation.
pub fn review_discovered_work_item(
    discovery: WorkItemDiscovery,
    project: &str,
    check_only: bool,
    named_project: bool,
    frontend: &mut dyn crate::command::commands::workflow_prerequisites::WorkflowPrerequisiteFrontend,
) -> Result<Option<FrozenWorkItem>, crate::command::error::CommandError> {
    use crate::command::error::CommandError;
    let (candidate, count) = match discovery {
        WorkItemDiscovery::None => return Ok(None),
        WorkItemDiscovery::Unique(candidate) => (*candidate, 1),
        WorkItemDiscovery::Ambiguous {
            reference,
            mut candidates,
            unavailable,
        } => {
            if check_only || !frontend.can_ask_prerequisites() {
                return Err(refuse_ambiguous(
                    &reference,
                    project,
                    &candidates,
                    unavailable,
                    frontend,
                ));
            }
            let rows = candidates
                .iter()
                .enumerate()
                .map(|(i, c)| c.row(i))
                .collect::<Vec<_>>();
            let mut body = format!(
                "Project: {project}\nReference: {reference}\n\nMore than one source may match. Choose the work item to use for this run."
            );
            if !unavailable.is_empty() {
                body.push_str("\n\nSources that could not be verified:");
                for (source, reason) in &unavailable {
                    body.push_str(&format!("\n  {}: {}", safe_line(source), safe_line(reason)));
                }
                body.push_str("\nOnly verified candidates are listed below.");
            }
            let count = candidates.len();
            let labels = rows
                .iter()
                .map(|row| {
                    format!(
                        "{}\n    Source: {} ({})\n    Location: {}\n    Exact reference: {}",
                        row.title,
                        row.labels.join(", "),
                        row.kind,
                        row.identity,
                        row.select_ref
                    )
                })
                .collect::<Vec<_>>();
            let selected = crate::command::commands::workflow_prerequisites::select_prerequisite(
                &format!("Choose the work item for {reference:?}"),
                &body,
                &labels,
                frontend,
            )?;
            if selected >= count {
                return Err(CommandError::Aborted);
            }
            (candidates.remove(selected), count)
        }
    };
    let frozen = candidate.freeze(count);
    // The Default resolver already emitted its historical notice.
    if named_project || count > 1 {
        frontend.write_message(UserMessage {
            level: MessageLevel::Info,
            text: if count == 1 {
                frozen.origin_note.clone()
            } else {
                format!(
                    "{} (chosen from {} candidates)",
                    frozen.origin_note, frozen.chosen_from
                )
            },
        });
    }
    Ok(Some(frozen))
}

/// Single line; strip URL secrets even in titles and malformed scoped inputs.
/// Provider-supplied bodies and error details never enter candidate diagnostics.
fn safe_line(value: &str) -> String {
    value
        .split_whitespace()
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            if let Some(start) = lower.find("https://").or_else(|| lower.find("http://")) {
                format!(
                    "{}{}",
                    &word[..start],
                    crate::data::issue::display_url(&word[start..])
                )
            } else if word.contains("://") {
                crate::data::issue::display_url(word)
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control() && !is_invisible_format(*c))
        .collect()
}

struct QuietSink;
impl UserMessageSink for QuietSink {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}

// Free-form provider diagnostics may quote a response body or authenticated
// request. Keep their typed exit/code, but replace untrusted detail.
fn safe_remote_error(error: WorkItemError) -> WorkItemError {
    match error {
        WorkItemError::Provider(error) => {
            let reason = safe_provider_error(&error);
            WorkItemError::Provider(match error {
                IssueSourceError::ProviderError { provider, .. } => {
                    IssueSourceError::ProviderError {
                        provider: safe_line(&provider),
                        detail: reason,
                    }
                }
                IssueSourceError::Network { provider, .. } => IssueSourceError::Network {
                    provider: safe_line(&provider),
                    detail: reason,
                },
                IssueSourceError::Unauthorized { provider, .. } => IssueSourceError::Unauthorized {
                    provider: safe_line(&provider),
                    hint: reason,
                },
                IssueSourceError::Forbidden { provider, .. } => IssueSourceError::Forbidden {
                    provider: safe_line(&provider),
                    hint: reason,
                },
                IssueSourceError::InvalidRef {
                    provider, input, ..
                } => IssueSourceError::InvalidRef {
                    provider: safe_line(&provider),
                    input: safe_line(&input),
                    hint: reason,
                },
                IssueSourceError::UnsafeUrl { provider, .. } => IssueSourceError::UnsafeUrl {
                    provider: safe_line(&provider),
                    reason,
                },
                other => other,
            })
        }
        other => other,
    }
}

impl WorkItemResolver {
    /// Resolve provider-routing ambiguity through the same read-only
    /// prerequisite frontend used for candidate selection.
    pub async fn discover_for_workflow(
        &self,
        reference: Option<&str>,
        check_only: bool,
        frontend: &mut dyn crate::command::commands::workflow_prerequisites::WorkflowPrerequisiteFrontend,
    ) -> Result<WorkItemDiscovery, crate::command::error::CommandError> {
        let result = self.discover(reference, frontend).await;
        let Err(WorkItemError::Provider(IssueSourceError::AmbiguousProvider { providers })) =
            &result
        else {
            return result.map_err(Into::into);
        };
        let input = reference.expect("URL routing requires a reference");
        let scoped = ScopedWorkItemRef::parse(input).map_err(WorkItemError::from)?;
        let WorkItemRef::HttpUrl(url) = scoped.reference else {
            return result.map_err(Into::into);
        };
        let prefix = match scoped.scope {
            Some(WorkItemScope::Repo(slug)) => format!("repo:{slug}:"),
            Some(WorkItemScope::Project) => "project:".into(),
            None => String::new(),
        };
        let refs: Vec<_> = providers
            .iter()
            .map(|provider| format!("{prefix}{provider}:{}", url.as_str()))
            .collect();
        if check_only || !frontend.can_ask_prerequisites() {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!(
                    "More than one HTTP provider owns this URL. Pass one of:\n{}",
                    refs.iter()
                        .map(|r| format!("  --work-item {}", safe_line(r)))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            });
            return result.map_err(Into::into);
        }
        let selected = crate::command::commands::workflow_prerequisites::select_prerequisite(
            "Choose the work item provider", "More than one configured provider owns this URL. Choose the provider to fetch it from.", providers, frontend,
        )?;
        self.discover(Some(&refs[selected]), frontend)
            .await
            .map_err(Into::into)
    }

    pub fn sources(&self) -> Result<Vec<WorkItemSourceDesc>, WorkItemError> {
        self.project_sources(true, None)
    }

    fn project_sources(
        &self,
        config_needed: bool,
        scope: Option<&WorkItemScope>,
    ) -> Result<Vec<WorkItemSourceDesc>, WorkItemError> {
        let config = self.session.effective_config();
        let root = self.local_work_root();
        let pin = self.session.project();
        let effective_binding = pin
            .filter(|p| {
                p.setup_source == SetupSource::PrimaryRepo && root == p.primary_binding().host_root
            })
            .map(|p| p.primary);
        let effective_label = match pin {
            Some(_) if effective_binding.is_none() => "project".into(),
            Some(p) => p.primary_binding().slug.as_str().into(),
            None => "repository".into(),
        };
        let mut sources = vec![WorkItemSourceDesc {
            label: effective_label,
            binding: effective_binding,
            is_effective: true,
            kind: Ok(WorkItemSource::Local),
            local_dir: config.work_items_dir(self.session.git_root()),
            local_root: root,
            git_root: Some(self.session.git_root().into()),
            github_repository: config.github_repository(),
            lookup_error: None,
        }];
        if let Some(pin) = pin {
            for b in &pin.bindings {
                if Some(b.id) == effective_binding {
                    continue;
                }
                sources.push(WorkItemSourceDesc {
                    label: b.slug.as_str().into(),
                    binding: Some(b.id),
                    is_effective: false,
                    kind: Ok(WorkItemSource::Local),
                    local_root: b.host_root.clone(),
                    local_dir: b.host_root.join("aspec/work-items"),
                    git_root: b.is_git.then(|| b.host_root.clone()),
                    github_repository: None,
                    lookup_error: None,
                });
            }
        }
        if let Some(scope) = scope {
            match scope {
                WorkItemScope::Repo(slug) => {
                    if !sources
                        .iter()
                        .any(|s| s.binding.is_some() && s.label == *slug)
                    {
                        return Err(WorkItemError::UnknownScopeRepo {
                            slug: safe_line(slug),
                            bound: pin
                                .map(|p| {
                                    p.bindings
                                        .iter()
                                        .map(|b| b.slug.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                })
                                .unwrap_or_default(),
                        });
                    }
                    sources.retain(|s| s.binding.is_some() && s.label == *slug);
                }
                WorkItemScope::Project => {
                    if pin.is_none() {
                        return Err(WorkItemError::NoProjectSource);
                    }
                    sources.retain(|s| s.is_effective);
                }
            }
        }
        if config_needed {
            for source in &mut sources {
                if !self.source_authorized(source) {
                    source.lookup_error =
                        Some("project source is no longer authorized at its pinned root".into());
                    continue;
                }
                if source.is_effective
                    || pin.is_some_and(|p| source.binding == Some(p.primary))
                        && source.local_root == self.local_work_root()
                {
                    source.kind = config.work_item_source();
                    source.github_repository = config.github_repository();
                } else {
                    match ConfigFile::load(&repo_config_path(&source.local_root), FileKind::Repo) {
                        Ok(file) => {
                            let (kind, dir) = config.sibling_work_items(&file);
                            source.kind = kind;
                            source.local_dir = source.local_root.join(dir);
                            source.github_repository = config.sibling_github_repository(&file);
                        }
                        Err(_) => {
                            source.lookup_error = Some(
                                "cannot read or validate repository work-item configuration".into(),
                            )
                        }
                    }
                }
            }
        }
        // Both labels refer to the primary's selected directory, including a
        // project override. Apply this for explicit paths too, so their frozen
        // identity matches a numeric selection in the same directory.
        for source in &mut sources {
            if pin.is_some_and(|p| source.binding == Some(p.primary))
                && source.local_root == self.local_work_root()
            {
                source.local_dir = config.work_items_dir(self.session.git_root());
                source.github_repository = config.github_repository();
            }
        }
        Ok(sources)
    }

    /// The work-item stage of workflow prerequisite review. Does not allocate
    /// worktrees, stages, images or containers, and does not emit candidate content.
    pub async fn discover(
        &self,
        reference: Option<&str>,
        sink: &mut dyn UserMessageSink,
    ) -> Result<WorkItemDiscovery, WorkItemError> {
        if self.session.project().is_none() || self.staged_inline().is_some() || reference.is_none()
        {
            let result = if self.session.project().is_some() {
                self.resolve(reference, &mut QuietSink).await
            } else {
                self.resolve(reference, sink).await
            };
            if let Err(WorkItemError::AmbiguousWorkItem { number, .. }) = &result {
                let sources = self.project_sources(true, None)?;
                let mut candidates = vec![];
                if matches!(
                    self.local_candidates(&sources[0], *number, &mut candidates),
                    SourceOutcome::Found(_)
                ) {
                    return Ok(WorkItemDiscovery::Ambiguous {
                        reference: reference.unwrap_or_default().into(),
                        candidates,
                        unavailable: vec![],
                    });
                }
            }
            return Ok(match result? {
                None => WorkItemDiscovery::None,
                Some(item) => {
                    WorkItemDiscovery::Unique(Box::new(self.direct_candidate(item, vec![])))
                }
            });
        }
        let input = reference.expect("checked above");
        let scoped = ScopedWorkItemRef::parse(input)?;
        let direct = !matches!(
            &scoped.reference,
            WorkItemRef::Bare(_)
                | WorkItemRef::LocalNumber(_)
                | WorkItemRef::Github {
                    repository: None,
                    ..
                }
        );
        let config_needed = matches!(
            &scoped.reference,
            WorkItemRef::Bare(_) | WorkItemRef::LocalNumber(_) | WorkItemRef::Github { .. }
        ) || scoped.scope.is_some()
            && matches!(
                &scoped.reference,
                WorkItemRef::Http { .. } | WorkItemRef::HttpUrl(_) | WorkItemRef::Linear { .. }
            );
        let sources = self.project_sources(config_needed, scoped.scope.as_ref())?;
        if direct {
            let candidate = match scoped.reference {
                WorkItemRef::LocalPath(path) => {
                    self.project_local_path(&path, &sources, scoped.scope.is_some())?
                }
                mut remote => {
                    if scoped.scope.is_some() {
                        if let Some(source) = sources.iter().find(|s| s.lookup_error.is_some()) {
                            return Err(WorkItemError::LookupFailed {
                                reference: safe_line(input),
                                failed: vec![(source.label.clone(), source.lookup_error.clone().expect("checked"))],
                                matched: vec![],
                                hint: "Repair the scoped source's configuration or use an unscoped exact reference.".into(),
                            });
                        }
                    }
                    if let (Some(_), WorkItemRef::HttpUrl(url)) = (&scoped.scope, &remote) {
                        if let Some(WorkItemSource::Http { name }) =
                            sources.first().and_then(|s| s.kind.as_ref().ok())
                        {
                            remote = WorkItemRef::Http {
                                provider: name.clone(),
                                id: url.to_string(),
                            };
                        } else {
                            return Err(WorkItemError::ScopeMismatch {
                                reference: safe_line(input),
                            });
                        }
                    }
                    let mut labels = Vec::new();
                    if let WorkItemRef::Github {
                        repository: Some(repo),
                        ..
                    } = &remote
                    {
                        let router = self.router()?;
                        for source in &sources {
                            if !self.source_authorized(source) || source.lookup_error.is_some() {
                                continue;
                            }
                            let found = match &source.github_repository {
                                Some(configured) => repo.same_as(configured),
                                None => source.git_root.as_ref().is_some_and(|r| {
                                    router
                                        .github_repository(r)
                                        .is_ok_and(|found| repo.same_as(&found))
                                }),
                            };
                            if found {
                                labels.push(source.label.clone());
                            }
                        }
                    }
                    if scoped.scope.is_some() && !matches!(&remote, WorkItemRef::Github { .. }) {
                        let provider = self
                            .router()?
                            .route(&remote)
                            .map_err(|e| safe_remote_error(WorkItemError::Provider(e)))?
                            .provider;
                        for source in &sources {
                            if !self.source_authorized(source) || source.lookup_error.is_some() {
                                return Err(WorkItemError::LookupFailed { reference: safe_line(input), failed: vec![(source.label.clone(), "cannot read the scoped work-item source; check its configuration and repository access".into())], matched: vec![], hint: "Repair the source or remove the scope to fetch the explicit provider reference.".into() });
                            }
                            if source
                                .kind
                                .as_ref()
                                .is_ok_and(|kind| kind.as_config_value() == provider)
                            {
                                labels.push(source.label.clone());
                            }
                        }
                    }
                    // A scope must name the source the exact reference belongs
                    // to; otherwise it would be silently ignored.
                    if scoped.scope.is_some() && labels.is_empty() {
                        return Err(WorkItemError::ScopeMismatch {
                            reference: safe_line(input),
                        });
                    }
                    let item = self
                        .resolve_remote(RemoteRequest::Explicit(remote.clone()), &mut QuietSink)
                        .await
                        .map_err(safe_remote_error)?;
                    self.direct_candidate(item, labels)
                }
            };
            return Ok(WorkItemDiscovery::Unique(Box::new(candidate)));
        }
        let mut candidates: Vec<WorkItemCandidate> = Vec::new();
        let mut outcomes = Vec::new();
        // A request is fetched once; both failures and successes are cached.
        let mut fetched: HashMap<String, Result<Option<usize>, String>> = HashMap::new();
        for source in &sources {
            let outcome = self
                .lookup_source(
                    source,
                    &scoped.reference,
                    &mut candidates,
                    &mut fetched,
                    sink,
                )
                .await;
            let kind = match &scoped.reference {
                WorkItemRef::LocalNumber(_) => "local".into(),
                WorkItemRef::Github { .. } => "github".into(),
                _ => source
                    .kind
                    .as_ref()
                    .map(|k| k.as_config_value())
                    .unwrap_or_else(|_| "invalid".into()),
            };
            outcomes.push((source.label.clone(), safe_line(&kind), outcome));
        }
        // A provider "not found" cannot be told apart from "no access" (GitHub
        // and most trackers answer 404 for a repository the caller cannot see).
        // When another source matched, that answer must not turn the other
        // match into a silent unique selection.
        let unconfirmed = !candidates.is_empty();
        let failed: Vec<_> = outcomes
            .iter()
            .filter_map(|(label, _, o)| match o {
                SourceOutcome::Failed(reason) => Some((label.clone(), reason.clone())),
                SourceOutcome::RemoteNotFound if unconfirmed => Some((
                    label.clone(),
                    "provider reported not found, which it also reports without access".into(),
                )),
                _ => None,
            })
            .collect();
        let reference = safe_line(input);
        if !failed.is_empty() {
            if !candidates.is_empty() {
                return Ok(WorkItemDiscovery::Ambiguous {
                    reference,
                    candidates,
                    unavailable: failed,
                });
            }
            let unscoped = safe_line(rest_of_scope(input));
            let project_scope = self
                .session
                .project()
                .is_some_and(|p| p.setup_source == SetupSource::Project);
            let hint = if scoped.scope.is_some() {
                format!("the scoped source could not be checked; fix it or choose another source, for example repo:<slug>:{unscoped}")
            } else if project_scope {
                format!("use repo:<slug>:{unscoped} or project:{unscoped} to consult one source")
            } else {
                format!("use repo:<slug>:{unscoped} to consult one source")
            };
            return Err(WorkItemError::LookupFailed {
                reference,
                failed,
                matched: candidates.iter().flat_map(|c| c.labels.clone()).collect(),
                hint,
            });
        }
        if candidates.is_empty() {
            if matches!(scoped.reference, WorkItemRef::Github { .. })
                && outcomes
                    .iter()
                    .all(|(_, _, o)| matches!(o, SourceOutcome::NotApplicable(_)))
            {
                return Err(WorkItemError::NoRemoteDetected {
                    source: "github".into(),
                });
            }
            return Err(WorkItemError::NoCandidates {
                reference,
                project: self.project_name(),
                consulted: outcomes
                    .into_iter()
                    .map(|(l, k, o)| (l, k, o.to_string()))
                    .collect(),
            });
        }
        if candidates.len() == 1 {
            Ok(WorkItemDiscovery::Unique(Box::new(candidates.remove(0))))
        } else {
            Ok(WorkItemDiscovery::Ambiguous {
                reference,
                candidates,
                unavailable: vec![],
            })
        }
    }

    pub fn project_name(&self) -> String {
        self.session
            .project()
            .map(|p| safe_line(p.name.as_str()))
            .unwrap_or_else(|| "Default".into())
    }

    fn source_authorized(&self, source: &WorkItemSourceDesc) -> bool {
        if let Some(binding) = self.session.project().and_then(|pin| {
            pin.bindings
                .iter()
                .find(|b| b.host_root == source.local_root)
        }) {
            return binding
                .authority
                .check_workspace(&binding.host_root)
                .is_ok();
        }
        match (self.session.project(), source.binding) {
            (Some(pin), Some(id)) => pin
                .binding(id)
                .is_some_and(|b| b.authority.check_workspace(&b.host_root).is_ok()),
            _ => !std::fs::symlink_metadata(&source.local_root)
                .is_ok_and(|m| m.file_type().is_symlink()),
        }
    }

    async fn lookup_source(
        &self,
        source: &WorkItemSourceDesc,
        reference: &WorkItemRef,
        candidates: &mut Vec<WorkItemCandidate>,
        fetched: &mut HashMap<String, Result<Option<usize>, String>>,
        _sink: &mut dyn UserMessageSink,
    ) -> SourceOutcome {
        if !self.source_authorized(source) {
            return SourceOutcome::Failed(
                "project source is no longer authorized at its pinned root".into(),
            );
        }
        if let Some(reason) = &source.lookup_error {
            return SourceOutcome::Failed(reason.clone());
        }
        let request = match reference {
            WorkItemRef::LocalNumber(n) => return self.local_candidates(source, *n, candidates),
            WorkItemRef::Bare(value) => match &source.kind {
                Err(_) | Ok(WorkItemSource::Invalid(_)) => {
                    return SourceOutcome::Failed(
                        "invalid workItems.source or unavailable trusted provider".into(),
                    )
                }
                Ok(WorkItemSource::Local) => match strict_local_number(value) {
                    Some(n) => return self.local_candidates(source, n, candidates),
                    None => return SourceOutcome::NotApplicable("local source needs a number"),
                },
                Ok(WorkItemSource::Github) => match parse_github_number(value) {
                    Ok(number) => WorkItemRef::Github {
                        repository: None,
                        number,
                    },
                    Err(_) => {
                        return SourceOutcome::NotApplicable(
                            "GitHub source needs a positive number",
                        )
                    }
                },
                Ok(WorkItemSource::Http { name }) => WorkItemRef::Http {
                    provider: name.clone(),
                    id: value.clone(),
                },
                Ok(WorkItemSource::Linear) => match parse_linear_bare(value) {
                    Ok(issue) => WorkItemRef::Linear {
                        issue,
                        workspace: None,
                    },
                    Err(_) => {
                        return SourceOutcome::NotApplicable(
                            "linear source needs a team-qualified identifier",
                        )
                    }
                },
            },
            other => other.clone(),
        };
        let router = match self.router() {
            Ok(r) => r,
            Err(_) => return SourceOutcome::Failed("cannot initialize work-item provider".into()),
        };
        let request = if let WorkItemRef::Github {
            repository: None,
            number,
        } = request
        {
            if let Some(repository) = &source.github_repository {
                WorkItemRef::Github {
                    repository: Some(repository.clone()),
                    number,
                }
            } else {
                let Some(root) = &source.git_root else {
                    return SourceOutcome::NotApplicable("no GitHub origin");
                };
                // Only an absent origin or a parseable non-GitHub origin is "not
                // applicable"; a source whose origin cannot be read is unverified.
                match self.git_engine.remote_url_state(root, "origin") {
                    Ok(None) => return SourceOutcome::NotApplicable("no origin remote"),
                    Ok(Some(url)) => {
                        if !crate::data::fs::remote_slug::RemoteSlug::parse(&url)
                            .is_some_and(|slug| slug.is_host("github.com"))
                        {
                            return SourceOutcome::NotApplicable("origin is not on github.com");
                        }
                    }
                    Err(_) => return SourceOutcome::Failed("cannot read origin remote".into()),
                }
                match router.github_repository(root) {
                    Ok(repository) => WorkItemRef::Github {
                        repository: Some(repository),
                        number,
                    },
                    Err(IssueSourceError::NoRemoteDetected { .. }) => {
                        return SourceOutcome::NotApplicable("no GitHub origin")
                    }
                    Err(_) => return SourceOutcome::Failed("cannot inspect GitHub origin".into()),
                }
            }
        } else {
            request
        };
        let routed = match router.route(&request) {
            Ok(r) => r,
            Err(e) => return SourceOutcome::Failed(safe_provider_error(&e)),
        };
        let cache_key = canonical_source_id(&routed.provider, &routed.input);
        let result = if let Some(result) = fetched.get(&cache_key) {
            result.clone()
        } else {
            let result = match self
                .resolve_remote(RemoteRequest::Explicit(request), &mut QuietSink)
                .await
            {
                Ok(item) => {
                    let canonical = canonical_source_id(
                        &routed.provider,
                        &item.source_id(self.session.git_root()),
                    );
                    if let Some(index) = candidates.iter().position(|c| {
                        !c.item.is_local()
                            && canonical_source_id(
                                &routed.provider,
                                &c.item.source_id(self.session.git_root()),
                            ) == canonical
                    }) {
                        Ok(Some(index))
                    } else {
                        let index = candidates.len();
                        candidates.push(self.direct_candidate(item, vec![]));
                        Ok(Some(index))
                    }
                }
                Err(WorkItemError::Provider(IssueSourceError::NotFound { .. })) => Ok(None),
                Err(WorkItemError::Provider(e)) => Err(safe_provider_error(&e)),
                Err(_) => Err("cannot resolve work-item provider response".into()),
            };
            fetched.insert(cache_key, result.clone());
            result
        };
        match result {
            Ok(Some(index)) => {
                let labels = &mut candidates[index].labels;
                if !labels.contains(&source.label) {
                    labels.push(source.label.clone());
                }
                SourceOutcome::Found(1)
            }
            Ok(None) => SourceOutcome::RemoteNotFound,
            Err(reason) => SourceOutcome::Failed(reason),
        }
    }

    fn local_candidates(
        &self,
        source: &WorkItemSourceDesc,
        number: u32,
        candidates: &mut Vec<WorkItemCandidate>,
    ) -> SourceOutcome {
        // Reject even a missing escaped directory, before treating ENOENT as absence.
        if !lexical_under(&source.local_root, &source.local_dir) {
            return SourceOutcome::Failed(
                format!("workItems.dir ({}) leaves its authorized root ({}); set a directory inside that root", safe_line(&source.local_dir.display().to_string()), safe_line(&source.local_root.display().to_string())),
            );
        }
        let files = match crate::data::fs::work_item_files::read_matching_work_item_files(
            &source.local_root,
            &source.local_dir,
            number,
        ) {
            Ok(files) => files,
            Err(_) => {
                return SourceOutcome::Failed(format!("cannot safely list or read local work items in {}; check permissions, file sizes and symlinks", safe_line(&source.local_dir.display().to_string())))
            }
        };
        let count = files.len();
        for file in files {
            // The effective project directory can inherit the primary's
            // directory. Reading that same file through both sources must not
            // turn a unique item into an ambiguous choice.
            if let Some(candidate) = candidates.iter_mut().find(|c| {
                matches!(&c.item.origin, WorkItemOrigin::Local { path, .. } if path == &file.path)
            }) {
                if !candidate.labels.contains(&source.label) {
                    candidate.labels.push(source.label.clone());
                }
                continue;
            }
            candidates.push(self.local_candidate(
                source,
                Some(number),
                file.path,
                file.content,
                count == 1,
            ));
        }
        if count == 0 {
            SourceOutcome::NotFound
        } else {
            SourceOutcome::Found(count)
        }
    }

    fn project_local_path(
        &self,
        path: &Path,
        sources: &[WorkItemSourceDesc],
        scoped: bool,
    ) -> Result<WorkItemCandidate, WorkItemError> {
        let cwd = if scoped {
            &sources[0].local_root
        } else {
            self.session.working_dir()
        };
        let joined = cwd.join(path);
        let canonical = crate::data::fs::path_guard::canonicalize_lenient(&joined);
        let source = sources
            .iter()
            .find(|s| {
                canonical.starts_with(crate::data::fs::path_guard::canonicalize_lenient(
                    &s.local_root,
                ))
            })
            .ok_or_else(|| LocalWorkItemFileError::OutsideCheckout {
                path: joined.clone(),
            })?;
        if !self.source_authorized(source) {
            return Err(LocalWorkItemFileError::OutsideCheckout { path: joined }.into());
        }
        let file = crate::data::fs::work_item_files::read_project_work_item(
            &source.local_root,
            cwd,
            path,
        )?;
        let number = file
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(leading_file_number);
        // A path selection keeps the numeric identity only when it is the one
        // file with that number in the source's work-item directory, so
        // `project:local:42` and its path name the same run.
        let unique_number = number.is_some_and(|n| {
            lexical_under(&source.local_root, &source.local_dir)
                && crate::data::fs::work_item_files::read_matching_work_item_files(
                    &source.local_root,
                    &source.local_dir,
                    n,
                )
                .is_ok_and(|files| {
                    let chosen = crate::data::fs::path_guard::canonicalize_lenient(&file.path);
                    files.len() == 1
                        && crate::data::fs::path_guard::canonicalize_lenient(&files[0].path)
                            == chosen
                })
        });
        Ok(self.local_candidate(source, number, file.path, file.content, unique_number))
    }

    fn local_candidate(
        &self,
        source: &WorkItemSourceDesc,
        number: Option<u32>,
        path: PathBuf,
        content: String,
        unique_number: bool,
    ) -> WorkItemCandidate {
        let relative = repo_relative_display(&source.local_root, &path);
        let mut item = local_item(&source.local_root, number, path.clone(), content);
        let inherited_primary = self.session.project().is_some_and(|pin| {
            source.binding == Some(pin.primary)
                && source.local_dir
                    == self
                        .session
                        .effective_config()
                        .work_items_dir(self.session.git_root())
        });
        let source_id = if !source.is_effective && !inherited_primary {
            let id = source.binding.expect("non-effective source is a binding");
            item.key = local_path_work_item_key(&format!("@{id}/{relative}"));
            item.slug = Some(slugify(
                &format!(
                    "{}-{}",
                    source.label,
                    number
                        .map(|n| format!("wi-{n:04}"))
                        .unwrap_or_else(|| relative.clone())
                ),
                MAX_SLUG_LEN,
            ));
            format!("local:@{}/{relative}", source.label)
        } else {
            if number.is_some() && !unique_number {
                // Several files share this number: the number alone would
                // give them one state key, worktree and dynamic workflow path.
                item.key = local_path_work_item_key(&relative);
                item.slug = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|stem| slugify(stem, MAX_SLUG_LEN))
                    .filter(|s| !s.is_empty());
            }
            format!("local:{relative}")
        };
        item.title = safe_line(&item.title);
        let prefix = if self.session.project().is_none() {
            String::new()
        } else if source.binding.is_none() {
            "project:".to_owned()
        } else {
            format!("repo:{}:", source.label)
        };
        let select_ref = if unique_number {
            format!("{prefix}local:{}", number.expect("number lookup"))
        } else if self.session.project().is_none() {
            path.display().to_string()
        } else {
            // Force the path grammar even for a root-level extensionless file.
            format!("{prefix}./{relative}")
        };
        WorkItemCandidate {
            item,
            labels: vec![source.label.clone()],
            kind: "local".into(),
            identity: safe_line(&relative),
            select_ref: safe_line(&select_ref),
            source_id,
        }
    }

    fn direct_candidate(
        &self,
        mut item: ResolvedWorkItem,
        labels: Vec<String>,
    ) -> WorkItemCandidate {
        if self.session.project().is_some() {
            item.title = safe_line(&item.title);
            if !item.is_local()
                && !matches!(&item.origin, WorkItemOrigin::Remote { provider, .. } if provider == "linear")
            {
                item.slug = Some(slugify(&item.title, MAX_SLUG_LEN)).filter(|s| !s.is_empty());
            }
        }
        let kind = match &item.origin {
            WorkItemOrigin::Local { .. } => "local".into(),
            WorkItemOrigin::Remote { provider, .. } => provider.clone(),
        };
        let source_id = if item.is_local() {
            item.source_id(&self.local_work_root())
        } else {
            crate::data::issue::display_url(&item.source_id(self.session.git_root()))
        };
        let select_ref = if kind.starts_with("http:") {
            item.issue
                .as_ref()
                .filter(|i| {
                    !i.id.contains(['?', '#'])
                        && !i.id.contains("://")
                        && !i.id.chars().any(char::is_whitespace)
                })
                .map(|i| safe_line(&format!("{kind}:{}", i.id)))
                .unwrap_or_else(|| safe_line(&format!("{kind}:{}", seed_reference(&item))))
        } else {
            safe_line(&seed_reference(&item))
        };
        let identity = if kind == "github" {
            select_ref.clone()
        } else if item.is_local() {
            source_id.trim_start_matches("local:").into()
        } else {
            safe_line(&item.source_label())
        };
        WorkItemCandidate {
            item,
            labels,
            kind,
            identity,
            select_ref,
            source_id,
        }
    }
}

fn safe_provider_error(error: &IssueSourceError) -> String {
    // These error categories preserve useful failures without trusting a
    // provider's free-form detail (which may quote its request or response).
    match error {
        IssueSourceError::Unauthorized { .. } => "provider authentication failed",
        IssueSourceError::Forbidden { .. } => "provider access forbidden",
        IssueSourceError::RateLimited { .. } => "provider rate limited",
        IssueSourceError::Timeout { .. } => "provider request timed out",
        IssueSourceError::Network { .. } => "provider network failure",
        IssueSourceError::UnsafeUrl { .. } => "unsafe provider URL",
        IssueSourceError::ResponseTooLarge { .. } => "provider response too large",
        _ => "work-item provider lookup failed",
    }
    .into()
}

fn lexical_under(root: &Path, path: &Path) -> bool {
    fn normalize(path: &Path) -> PathBuf {
        let mut normalized = PathBuf::new();
        for c in path.components() {
            match c {
                Component::CurDir => {}
                Component::ParentDir => {
                    normalized.pop();
                }
                _ => normalized.push(c.as_os_str()),
            }
        }
        normalized
    }
    normalize(path).starts_with(normalize(root))
}

/// In a named project a bare value is offered to every local source, so only a
/// plain number (optionally `#`-prefixed) counts. Lenient digit extraction would
/// turn `web-42` or a mistyped scope into an unscoped `42`.
fn strict_local_number(value: &str) -> Option<u32> {
    let digits = value.trim();
    let digits = digits.strip_prefix('#').unwrap_or(digits);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The reference without a leading `repo:<slug>:` or `project:` scope.
fn rest_of_scope(input: &str) -> &str {
    let input = input.trim();
    let lower = input.to_ascii_lowercase();
    if lower.starts_with("repo:") {
        input[5..]
            .split_once(':')
            .map(|(_, rest)| rest)
            .unwrap_or(input)
    } else if lower.starts_with("project:") {
        &input[8..]
    } else {
        input
    }
}
