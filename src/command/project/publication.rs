//! Admission of explicit secondary-repository publication (WI 0118, F17).
//!
//! Selector, grant and outcome types are in `data::project::publication`.
//! Contract (`aspec/architecture/security.md`, "Secondary repository
//! publication"): a `repo` selector is not authority; Layer 2 admits one
//! explicit action after checking the binding's current remote, the allowed
//! operation and a matching per-binding grant with its own credential. The
//! primary repository's credential is never used for a secondary, and
//! automatic merge, push and pull-request creation stay primary-only.
//! `WorkflowEngine` owns step state; `GitEngine` performs the Git mechanics.
use crate::data::project::{
    publication::{PublicationDenial, PublicationOperation, SecondaryPublicationGrant},
    RepoBindingId,
};

/// Decides whether one explicit publication action is admitted.
pub struct PublicationAdmission<'a> {
    grants: &'a [SecondaryPublicationGrant],
}

impl<'a> PublicationAdmission<'a> {
    pub fn new(grants: &'a [SecondaryPublicationGrant]) -> Self {
        Self { grants }
    }

    /// The grant that authorizes `operation` on `binding`, whose current
    /// normalized remote is `current_remote`. No grant for the binding is a
    /// denial; another binding's grant never applies.
    pub fn admit(
        &self,
        binding: RepoBindingId,
        current_remote: Option<&str>,
        operation: PublicationOperation,
    ) -> Result<&'a SecondaryPublicationGrant, PublicationDenial> {
        let grant = self
            .grants
            .iter()
            .find(|grant| grant.check(binding, current_remote, operation).is_ok())
            .or_else(|| {
                self.grants
                    .iter()
                    .find(|grant| grant.binding == binding && grant.operations.contains(&operation))
            })
            .or_else(|| self.grants.iter().find(|grant| grant.binding == binding))
            .ok_or(PublicationDenial::NoGrant)?;
        grant.check(binding, current_remote, operation)?;
        Ok(grant)
    }
}

/// Owner-local grant management. Workflow content can select a binding but
/// cannot call this operation or create authority in repository config.
pub fn replace_owner_grants(
    session: &crate::data::session::Session,
    authorizer: &super::session::BindingAuthorizer<'_>,
    grants: Vec<SecondaryPublicationGrant>,
) -> Result<(), crate::command::error::CommandError> {
    use crate::command::error::CommandError;
    use crate::data::project::publication::PublicationGrantFile;
    if !authorizer.is_local_owner() {
        return Err(CommandError::Other(
            "secondary publication grants require the local owner".into(),
        ));
    }
    let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
    for grant in &grants {
        if grant.binding == pin.primary || !pin.bindings.iter().any(|b| b.id == grant.binding) {
            return Err(CommandError::Other(
                "publication grant must name a secondary binding of the pinned project".into(),
            ));
        }
        if grant.operations.is_empty()
            || grant.remote.is_empty()
            || crate::data::workflow_prerequisites::GitRemoteUrl::parse(&grant.remote).redacted
                != grant.remote
        {
            return Err(CommandError::Other(
                "invalid secondary publication grant".into(),
            ));
        }
    }
    let home = crate::data::fs::data_paths::data_home(session.env())?;
    // Preserve grants for other projects; replace only this project's bindings.
    PublicationGrantFile::update(&home, |file| {
        file.grants
            .retain(|g| !pin.bindings.iter().any(|b| b.id == g.binding));
        file.grants.extend(grants);
    })?;
    Ok(())
}

/// Resolve a workflow selector once against its invocation pin. Slugs are
/// presentation; persisted state always uses the stable binding identity.
pub fn resolve_selector(
    pin: &crate::data::project::ProjectPin,
    selector: &crate::data::project::publication::BoundRepoSelector,
) -> Option<RepoBindingId> {
    use crate::data::project::publication::BoundRepoSelector;
    match selector {
        BoundRepoSelector::Primary => Some(pin.primary),
        BoundRepoSelector::Binding(id) => pin.bindings.iter().find(|b| b.id == *id).map(|b| b.id),
        BoundRepoSelector::Slug(slug) => pin
            .bindings
            .iter()
            .find(|b| b.slug.as_str().eq_ignore_ascii_case(slug))
            .map(|b| b.id),
    }
}

impl PublicationAdmission<'_> {
    /// Resolve only the credential named by the matching secondary grant.
    /// There is deliberately no default resolver or primary-token fallback.
    pub fn token_grant(
        &self,
        binding: RepoBindingId,
        remote: &crate::data::workflow_prerequisites::GitRemoteUrl,
        operation: PublicationOperation,
        primary: &[crate::data::secret::SecretString],
        resolve: impl FnOnce(&str) -> Option<crate::data::secret::SecretString>,
    ) -> Result<crate::engine::workflow::prerequisite_grants::TokenGrant, PublicationDenial> {
        use crate::data::project::publication::PublicationCredentialRef;
        use crate::data::workflow_prerequisites::GitRemoteKind;
        use crate::engine::workflow::prerequisite_grants::{TokenGrant, TokenGrantSource};
        let grant = self.admit(binding, Some(&remote.redacted), operation)?;
        let PublicationCredentialRef::TokenEnv { name } = &grant.credential else {
            return Err(PublicationDenial::CredentialUnavailable);
        };
        if !crate::data::project::publication::is_publication_token_env(name) {
            return Err(PublicationDenial::CredentialUnavailable);
        }
        let GitRemoteKind::Https { host } = &remote.kind else {
            return Err(PublicationDenial::CredentialUnavailable);
        };
        // The existing gh overlay uses the host's default HTTPS endpoint.
        // Do not lend a non-default-port grant to a different endpoint.
        if operation == PublicationOperation::PullRequest
            && remote.redacted.split_once("://").is_some_and(|(_, rest)| {
                rest.split('/')
                    .next()
                    .is_some_and(|authority| authority.contains(':'))
            })
        {
            return Err(PublicationDenial::RemoteMismatch);
        }
        let secret = resolve(name)
            .filter(|secret| !secret.expose().is_empty())
            .ok_or(PublicationDenial::CredentialUnavailable)?;
        if primary.iter().any(|token| token == &secret) {
            return Err(PublicationDenial::CredentialUnavailable);
        }
        Ok(TokenGrant {
            secret,
            host: host.clone(),
            source: TokenGrantSource::Env(name.clone()),
            acquire: None,
        })
    }
}

/// A user-facing result for one binding, in the project's binding order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRunLine {
    pub slug: String,
    pub is_primary: bool,
    pub text: String,
    pub level: crate::data::message::MessageLevel,
}

/// Combine publication facts with observed finalization. Never print a raw
/// publication error (it can contain credentials), or infer publication from
/// commits in a different binding. The primary's merge result is reported by
/// its existing lifecycle; callers may replace that binding's fallback line.
pub fn repository_summary(
    bindings: &[(RepoBindingId, String, bool)],
    publications: &[crate::data::project::publication::RepoPublicationOutcome],
    retained: &[crate::command::commands::worktree_lifecycle::RetainedCheckout],
    removed: &[RepoBindingId],
) -> Vec<RepoRunLine> {
    use crate::data::message::MessageLevel::{Info, Warning};
    use crate::data::project::publication::PublicationStatus;
    let mut lines = Vec::with_capacity(bindings.len());
    for (binding, slug, is_primary) in bindings {
        let publication = publications.iter().find(|p| p.binding == *binding);
        let checkout = retained.iter().find(|c| c.slug == *slug);
        let path = checkout
            .map(|c| c.path.display().to_string())
            .or_else(|| publication.and_then(|p| p.retained_checkout.clone()));
        let retained_note = path
            .as_ref()
            .map(|p| format!("; retained at {p}"))
            .unwrap_or_default();
        // Work the checkout gained after its publication is not on the remote.
        let unpublished_note = |published: &str| match checkout {
            Some(c) => {
                let moved = c.head.as_deref().is_some_and(|h| h != published);
                match (c.dirty, moved) {
                    (true, true) => "; new commits and uncommitted changes since publication",
                    (true, false) => "; uncommitted changes since publication",
                    (false, true) => "; new commits since publication",
                    (false, false) => "",
                }
            }
            None => "",
        };
        let earlier_note = match publication.and_then(|p| p.last_published.as_ref()) {
            Some(
                PublicationStatus::Pushed { branch, head }
                | PublicationStatus::PullRequest { branch, head, .. },
            ) => format!(
                "; branch {branch} was published earlier at {}",
                head.chars().take(12).collect::<String>()
            ),
            _ => String::new(),
        };
        let (detail, level) = match publication.map(|p| &p.status) {
            Some(PublicationStatus::Pushed { branch, head }) => (
                format!(
                    "published branch {branch} at {}{}{retained_note}",
                    head.chars().take(12).collect::<String>(),
                    unpublished_note(head)
                ),
                Info,
            ),
            Some(PublicationStatus::PullRequest {
                branch, head, url, ..
            }) => (
                format!(
                    "published branch {branch} at {}, pull request {url}{}{retained_note}",
                    head.chars().take(12).collect::<String>(),
                    unpublished_note(head)
                ),
                Info,
            ),
            Some(PublicationStatus::Denied { reason }) => (
                format!(
                    "publication denied ({}){earlier_note}{retained_note}",
                    reason.code()
                ),
                Warning,
            ),
            Some(PublicationStatus::Failed { .. }) => (
                format!("publication failed{earlier_note}{retained_note}"),
                Warning,
            ),
            _ => match checkout {
                Some(c) => {
                    let state = match (c.dirty, c.ahead) {
                        (true, true) => "new commits and uncommitted changes",
                        (true, false) => "uncommitted changes",
                        (false, true) => "new commits",
                        (false, false) => "unchanged",
                    };
                    (
                        format!(
                            "retained at {} (branch {}; {state}); not merged, pushed or published",
                            c.path.display(),
                            c.branch
                        ),
                        Warning,
                    )
                }
                None if removed.contains(binding) => ("unchanged; worktree removed".into(), Info),
                None => match path.as_deref() {
                    Some(path) => (
                        format!("retained at {path}; not merged, pushed or published"),
                        Warning,
                    ),
                    None => ("no publication requested".into(), Info),
                },
            },
        };
        lines.push(RepoRunLine {
            slug: slug.clone(),
            is_primary: *is_primary,
            text: format!("Repository {slug}: {detail}"),
            level,
        });
    }
    lines
}
