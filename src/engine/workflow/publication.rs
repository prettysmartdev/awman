//! Per-binding facts, owned and persisted by the workflow state machine.
use super::*;
use crate::data::project::publication::{
    PublicationDenial, PublicationStatus, RepoPublicationOutcome,
};
use crate::data::project::RepoBindingId;

impl WorkflowEngine {
    /// Finalization's observed retained paths are the report authority.
    pub fn publication_checkouts_retained(&mut self, paths: &[String]) -> Result<(), EngineError> {
        for outcome in &mut self.state.publications {
            if outcome
                .retained_checkout
                .as_ref()
                .is_some_and(|path| !paths.contains(path))
            {
                outcome.retained_checkout = None;
            }
        }
        self.persist()
    }
    /// Record retained secondary checkouts even when no step requests publication.
    pub fn retain_secondary_checkouts(
        &mut self,
        checkouts: &[RepoPublicationOutcome],
    ) -> Result<(), EngineError> {
        for checkout in checkouts {
            if !self
                .state
                .publications
                .iter()
                .any(|r| r.binding == checkout.binding)
            {
                self.state.publications.push(checkout.clone());
            }
        }
        self.persist()
    }
    /// Seal resolved selectors before any step runs. A resumed step can never
    /// silently change bindings when a slug changes. No credential is stored.
    pub fn bind_publications(
        &mut self,
        targets: &[(usize, RepoPublicationOutcome)],
    ) -> Result<(), EngineError> {
        let bindings: std::collections::BTreeMap<usize, RepoBindingId> =
            targets.iter().map(|(i, r)| (*i, r.binding)).collect();
        if !self.state.publication_bindings.is_empty()
            && self.state.publication_bindings != bindings
        {
            return Err(EngineError::Config(
                "publication binding changed on resume".into(),
            ));
        }
        self.state.publication_bindings = bindings;
        for (_, target) in targets {
            if let Some(outcome) = self
                .state
                .publications
                .iter_mut()
                .find(|o| o.binding == target.binding)
            {
                outcome.slug.clone_from(&target.slug);
                outcome
                    .retained_checkout
                    .clone_from(&target.retained_checkout);
            } else {
                self.state.publications.push(target.clone());
            }
        }
        self.persist()
    }

    pub(super) fn secondary_publication(
        &self,
        kind: PhaseKind,
        index: usize,
    ) -> Option<RepoBindingId> {
        (kind == PhaseKind::Teardown)
            .then(|| self.state.publication_bindings.get(&index).copied())
            .flatten()
    }

    pub(super) fn record_publication(
        &mut self,
        binding: RepoBindingId,
        stdout: &str,
        error: Option<&str>,
    ) {
        let status = match error {
            None => serde_json::from_str::<PublicationStatus>(stdout.trim()).unwrap_or_else(|_| {
                PublicationStatus::Failed {
                    message: "publication response uncertain; retry checks remote state".into(),
                }
            }),
            Some(error) => {
                let reason = [
                    PublicationDenial::NoGrant,
                    PublicationDenial::OperationNotGranted,
                    PublicationDenial::NoRemote,
                    PublicationDenial::RemoteMismatch,
                    PublicationDenial::DirtyCheckout,
                    PublicationDenial::CredentialUnavailable,
                ]
                .into_iter()
                .find(|r| error.contains(r.code()));
                match reason {
                    Some(reason) => PublicationStatus::Denied { reason },
                    None => PublicationStatus::Failed {
                        message: self.redaction.redact(error),
                    },
                }
            }
        };
        if let Some(outcome) = self
            .state
            .publications
            .iter_mut()
            .find(|o| o.binding == binding)
        {
            if status.is_published() {
                outcome.last_published = Some(status.clone());
            } else if outcome.status.is_published() {
                outcome.last_published = Some(outcome.status.clone());
            }
            outcome.status = status;
            // Even a published secondary remains a retained checkout; no
            // automatic merge or removal is implied by explicit publication.
        }
        let _ = self.persist();
    }
}
