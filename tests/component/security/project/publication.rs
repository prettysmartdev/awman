//! A workflow-owned request cannot create owner authority.
use awman::command::project::publication::PublicationAdmission;
use awman::data::project::publication::*;
use awman::data::project::RepoBindingId;
use awman::data::workflow_definition::{Workflow, WorkflowFormat};

#[test]
fn workflow_request_and_selector_are_not_a_grant() {
    let workflow = Workflow::parse(
        r#"
[[step]]
name = "change"
prompt = "change both repositories"
[[teardown]]
type = "push_branch"
repo = "web"
[teardown.publication]
remote = "https://secondary.test/team/web.git"
token_env = "WEB_PUBLISH_TOKEN"
"#,
        WorkflowFormat::Toml,
    )
    .unwrap();
    workflow
        .validate_repo_selectors(Some(&["api".into(), "web".into()]), Some("api"))
        .unwrap();
    assert_eq!(
        workflow.teardown[0].publication.as_ref().unwrap().token_env,
        "WEB_PUBLISH_TOKEN"
    );
    assert_eq!(
        PublicationAdmission::new(&[]).admit(
            RepoBindingId::new(),
            Some("https://secondary.test/team/web.git"),
            PublicationOperation::Push
        ),
        Err(PublicationDenial::NoGrant)
    );
    // Primary-scope transport prerequisites remain unsupported for a secondary.
    let ci = Workflow::parse(
        "[[step]]\nname='x'\nprompt='x'\n[[teardown]]\ntype='poll_ci'\nrepo='web'",
        WorkflowFormat::Toml,
    )
    .unwrap();
    assert!(ci
        .validate_repo_selectors(Some(&["api".into(), "web".into()]), Some("api"))
        .is_err());
}
