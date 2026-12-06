//! Secondary publication admission uses one binding, operation, remote and token.
use super::launch_plan::fixture;
use awman::command::project::publication::{resolve_selector, PublicationAdmission};
use awman::data::project::publication::*;
use awman::data::secret::SecretString;
use awman::data::workflow_prerequisites::GitRemoteUrl;

#[test]
fn a_selector_never_lends_the_primary_credential_and_resume_rechecks_grants() {
    let s = crate::support::sandbox("command::project::publication::a_selector_never_lends_the_primary_credential_and_resume_rechecks_grants");
    let f = fixture(&s, false, false);
    let secondary = f.pin.bindings[1].id;
    assert_eq!(
        resolve_selector(&f.pin, &BoundRepoSelector::Slug("WEB".into())),
        Some(secondary)
    );
    assert_eq!(
        resolve_selector(&f.pin, &BoundRepoSelector::Binding(secondary)),
        Some(secondary)
    );
    let remote = GitRemoteUrl::parse("https://secondary.test/team/web.git");
    let primary = SecretString::new("test-secret-primary-token");
    let secondary_token = SecretString::new("test-secret-secondary-token");
    let grant = SecondaryPublicationGrant {
        binding: secondary,
        remote: remote.redacted.clone(),
        operations: vec![PublicationOperation::Push],
        credential: PublicationCredentialRef::TokenEnv {
            name: "WEB_PUBLISH_TOKEN".into(),
        },
    };
    let admission = PublicationAdmission::new(std::slice::from_ref(&grant));
    let token = admission
        .token_grant(
            secondary,
            &remote,
            PublicationOperation::Push,
            std::slice::from_ref(&primary),
            |name| {
                assert_eq!(name, "WEB_PUBLISH_TOKEN");
                Some(secondary_token.clone())
            },
        )
        .unwrap();
    assert_eq!(token.secret, secondary_token);
    assert_ne!(token.secret, primary);
    assert_eq!(
        admission
            .token_grant(
                secondary,
                &remote,
                PublicationOperation::Push,
                &[
                    primary.clone(),
                    SecretString::new("test-secret-rotated-primary")
                ],
                |_| Some(primary.clone())
            )
            .unwrap_err(),
        PublicationDenial::CredentialUnavailable
    );
    // No implicit fallback, even when a resolver finds the primary value.
    assert_eq!(
        admission
            .token_grant(
                secondary,
                &remote,
                PublicationOperation::Push,
                std::slice::from_ref(&primary),
                |_| Some(primary.clone())
            )
            .unwrap_err(),
        PublicationDenial::CredentialUnavailable
    );
    assert_eq!(
        admission
            .token_grant(
                secondary,
                &remote,
                PublicationOperation::Push,
                std::slice::from_ref(&primary),
                |_| None
            )
            .unwrap_err(),
        PublicationDenial::CredentialUnavailable
    );
    assert_eq!(
        admission.admit(secondary, None, PublicationOperation::Push),
        Err(PublicationDenial::NoRemote)
    );
    assert_eq!(
        admission.admit(
            secondary,
            Some("https://primary.test/team/api.git"),
            PublicationOperation::Push
        ),
        Err(PublicationDenial::RemoteMismatch)
    );
    assert_eq!(
        admission.admit(
            secondary,
            Some(&remote.redacted),
            PublicationOperation::PullRequest
        ),
        Err(PublicationDenial::OperationNotGranted)
    );
    // Saved publication success is no authority: a resumed invocation must
    // construct admission from fresh grants and re-resolve the credential.
    assert_eq!(
        PublicationAdmission::new(&[]).admit(
            secondary,
            Some(&remote.redacted),
            PublicationOperation::Push
        ),
        Err(PublicationDenial::NoGrant)
    );
    let home = awman::data::fs::data_paths::data_home(&f.env).unwrap();
    PublicationGrantFile {
        grants: vec![grant],
    }
    .save(&home)
    .unwrap();
    assert_eq!(PublicationGrantFile::load(&home).unwrap().grants.len(), 1);
    PublicationGrantFile::default().save(&home).unwrap();
    assert!(PublicationGrantFile::load(&home).unwrap().grants.is_empty());
}

#[test]
fn separate_push_and_pr_grants_for_one_binding_match_the_operation() {
    let id = awman::data::project::RepoBindingId::new();
    let grants: Vec<_> = [
        PublicationOperation::Push,
        PublicationOperation::PullRequest,
    ]
    .into_iter()
    .map(|operation| SecondaryPublicationGrant {
        binding: id,
        remote: "https://secondary.test/team/web.git".into(),
        operations: vec![operation],
        credential: PublicationCredentialRef::TokenEnv {
            name: "WEB_PUBLISH_TOKEN".into(),
        },
    })
    .collect();
    let admission = PublicationAdmission::new(&grants);
    assert_eq!(
        admission
            .admit(
                id,
                Some(&grants[0].remote),
                PublicationOperation::PullRequest
            )
            .unwrap()
            .operations,
        vec![PublicationOperation::PullRequest]
    );
}

#[test]
fn denied_publication_keeps_an_unchanged_checkout_available_for_retry() {
    use awman::command::commands::worktree_lifecycle::{ProjectWorktreePlan, WorktreeName};
    use awman::data::{message::RecordingMessageSink, workspace::WorkspaceAccess};
    use std::sync::Arc;
    let s = crate::support::sandbox("command::project::publication::denied_publication_keeps_an_unchanged_checkout_available_for_retry");
    let f = fixture(&s, false, false);
    let git = Arc::new(awman::engine::git::GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &WorktreeName::Workflow("publish-retry".into()),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let primary = set.primary_lifecycle().unwrap();
    let mut sink = RecordingMessageSink::new();
    git.create_worktree_logged(
        &f.pin.primary_binding().host_root,
        primary.worktree_path(),
        primary.branch(),
        &mut sink,
    )
    .unwrap();
    let checkouts = set
        .after_primary(primary.worktree_path().to_path_buf(), true, &mut sink)
        .unwrap();
    let secondary = checkouts
        .iter()
        .find(|c| c.binding != f.pin.primary)
        .unwrap();
    assert!(git.is_clean(&secondary.run_checkout).unwrap());
    let retained = set.finalize_secondaries_retaining(&[secondary.binding], &mut sink);
    assert_eq!(retained.retained.len(), 1);
    assert_eq!(retained.retained[0].path, secondary.run_checkout);
    assert!(secondary.run_checkout.exists());
}

#[test]
fn a_pr_grant_is_not_lent_to_a_different_https_endpoint() {
    let binding = awman::data::project::RepoBindingId::new();
    let remote = GitRemoteUrl::parse("https://secondary.test:8443/team/web.git");
    let grants = [SecondaryPublicationGrant {
        binding,
        remote: remote.redacted.clone(),
        operations: vec![PublicationOperation::PullRequest],
        credential: PublicationCredentialRef::TokenEnv {
            name: "WEB_PUBLISH_TOKEN".into(),
        },
    }];
    assert_eq!(
        PublicationAdmission::new(&grants)
            .token_grant(
                binding,
                &remote,
                PublicationOperation::PullRequest,
                &[],
                |_| panic!("no credential lookup for an unsupported endpoint")
            )
            .unwrap_err(),
        PublicationDenial::RemoteMismatch
    );
}

/// Review finding M1: a workflow can name only a variable the owner dedicated
/// to publication (`*_PUBLISH_TOKEN`). An unrelated process secret such as an
/// API key or cloud credential is never resolved or sent to a Git host.
#[test]
fn only_a_dedicated_publish_token_variable_can_be_granted() {
    let s = crate::support::sandbox(
        "command::project::publication::only_a_dedicated_publish_token_variable_can_be_granted",
    );
    let f = fixture(&s, false, false);
    let secondary = f.pin.bindings[1].id;
    let remote = GitRemoteUrl::parse("https://secondary.test/team/web.git");
    for name in [
        "ANTHROPIC_API_KEY",
        "AWS_SECRET_ACCESS_KEY",
        "GITHUB_TOKEN",
        "_PUBLISH_TOKEN",
    ] {
        let grant = SecondaryPublicationGrant {
            binding: secondary,
            remote: remote.redacted.clone(),
            operations: vec![PublicationOperation::Push],
            credential: PublicationCredentialRef::TokenEnv { name: name.into() },
        };
        let denied = PublicationAdmission::new(std::slice::from_ref(&grant)).token_grant(
            secondary,
            &remote,
            PublicationOperation::Push,
            &[],
            |_| panic!("{name} must never be resolved"),
        );
        assert_eq!(
            denied.unwrap_err(),
            PublicationDenial::CredentialUnavailable,
            "{name}"
        );
    }
    assert!(is_publication_token_env("WEB_PUBLISH_TOKEN"));
}

#[test]
fn explicit_secondary_push_and_pull_request_remain_valid_with_publication_requests() {
    use awman::data::workflow_definition::{Workflow, WorkflowFormat};
    for action in ["push_branch", "create_pull_request"] {
        let definition = format!(
            "[[step]]\nname='change'\nprompt='change'\n[[teardown]]\ntype='{action}'\nrepo='web'\n[teardown.publication]\nremote='https://secondary.test/team/web.git'\ntoken_env='WEB_PUBLISH_TOKEN'\n"
        );
        let workflow = Workflow::parse(&definition, WorkflowFormat::Toml).unwrap();
        workflow
            .validate_repo_selectors(Some(&["api".into(), "web".into()]), Some("api"))
            .unwrap();
        assert!(workflow.teardown[0].publication.is_some());
    }
}
