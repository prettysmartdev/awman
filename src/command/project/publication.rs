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
