//! Work item resolution (WI 0147): every reference form against the local,
//! GitHub, Linear and `http:<name>` sources, through the production resolver and
//! router with spy transports. No network: the spies record what the
//! router hands them, and the router keeps its production URL policy.
use crate::support;
use awman::command::work_item::{
    prepare_work_item_input, ResolvedWorkItem, WorkItemCreationTarget, WorkItemError,
    WorkItemOrigin, WorkItemResolver,
};
use awman::data::config::work_items::{
    WorkItemConfigError, WorkItemProviderConfig, WorkItemSource,
};
use awman::data::fs::work_item_files::LocalWorkItemFileError;
use awman::data::issue::{LinearCreationScope, LinearIssueMeta};
use awman::data::message::{UserMessage, UserMessageSink};
use awman::data::session::{Session, SessionOpenOptions};
use awman::data::work_item::StagedInlineWorkItem;
use awman::data::work_item_ref::WorkItemRefError;
use awman::engine::git::GitEngine;
use awman::engine::issue::{Issue, IssueSource, IssueSourceError, IssueSourceRouter};
use awman_test_support::fixtures::{ConfigTree, RepoBuilder};
use awman_test_support::TestSandbox;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const BASE: &str = "https://tracker.example/api/items";
const WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
const TEAM_ID: &str = "22222222-2222-4222-8222-222222222222";
const ISSUE_ID: &str = "33333333-3333-4333-8333-333333333333";

fn linear_scope() -> LinearCreationScope {
    LinearCreationScope {
        workspace_id: WORKSPACE_ID.into(),
        workspace_slug: "acme".into(),
        workspace_name: "Acme\nWorkspace".into(),
        team_id: TEAM_ID.into(),
        team_key: "ENG".into(),
        team_name: "Engineering\u{202e}\nTeam".into(),
    }
}

/// Records every input the router hands it; never touches the network.
struct Spy {
    provider: &'static str,
    calls: Mutex<Vec<String>>,
}

impl Spy {
    fn new(provider: &'static str) -> Arc<Self> {
        Arc::new(Self {
            provider,
            calls: Mutex::new(Vec::new()),
        })
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl IssueSource for Spy {
    fn provider_name(&self) -> &str {
        self.provider
    }
    fn provider_prefix(&self) -> &str {
        ""
    }
    fn issue_identifier(&self, issue: &Issue) -> String {
        issue.id.clone()
    }
    fn fetch_issue(&self, input: &str, _git_root: &Path) -> Result<Issue, IssueSourceError> {
        self.calls.lock().unwrap().push(input.to_string());
        if self.provider == "linear" {
            Ok(Issue {
                source_id: awman::data::work_item_ref::linear_source_id(WORKSPACE_ID, ISSUE_ID),
                id: ISSUE_ID.into(),
                number: None,
                title: "Linear issue".into(),
                body: "linear body".into(),
                provider: "linear".into(),
                linear: Some(Box::new(LinearIssueMeta {
                    issue_id: ISSUE_ID.into(),
                    identifier: "ENG-123".into(),
                    workspace_id: WORKSPACE_ID.into(),
                    workspace_slug: "acme".into(),
                    team_id: TEAM_ID.into(),
                    team_key: "ENG".into(),
                    url: "https://linear.app/acme/issue/ENG-123".into(),
                })),
            })
        } else if self.provider == "github" {
            // `N` alone means origin; the real provider resolves it.
            let (repo, number) = match input.split_once('#') {
                Some((repo, n)) => (repo.to_string(), n.to_string()),
                None => ("Acme/Widgets".to_string(), input.to_string()),
            };
            Ok(Issue {
                source_id: format!("https://github.com/{repo}/issues/{number}"),
                id: number.clone(),
                number: number.parse().ok(),
                title: format!("GitHub issue {number}\nwith a second line"),
                body: "remote body".into(),
                provider: "github".into(),
                linear: None,
            })
        } else {
            let id = input.rsplit('/').next().unwrap_or_default().to_string();
            Ok(Issue {
                source_id: input.to_string(),
                id: id.clone(),
                number: None,
                title: format!("Tracker {id}"),
                body: "tracker body".into(),
                provider: "http:tracker".into(),
                linear: None,
            })
        }
    }
}

#[derive(Default)]
struct Sink(Vec<UserMessage>);
impl UserMessageSink for Sink {
    fn write_message(&mut self, msg: UserMessage) {
        self.0.push(msg);
    }
    fn replay_queued(&mut self) {}
}

struct World {
    repo: PathBuf,
    session: Session,
    git: Arc<GitEngine>,
    github: Arc<Spy>,
    http: Arc<Spy>,
    linear: Arc<Spy>,
    router: Arc<IssueSourceRouter>,
}

impl World {
    fn resolver(&self) -> WorkItemResolver {
        WorkItemResolver::with_router(
            self.session.clone(),
            Arc::clone(&self.git),
            Arc::clone(&self.router),
        )
    }
    fn calls(&self) -> (Vec<String>, Vec<String>) {
        (self.github.calls(), self.http.calls())
    }
    async fn resolve(&self, reference: &str) -> Result<ResolvedWorkItem, WorkItemError> {
        let mut sink = Sink::default();
        self.resolver()
            .resolve(Some(reference), &mut sink)
            .await
            .map(|item| item.expect("a reference resolves to an item"))
    }
}

#[tokio::test]
async fn github_repository_override_applies_to_every_number_form_and_creation() {
    use awman::data::config::ConfigOverrides;
    let s = support::sandbox("command::work_item_source::github_repository_override_applies_to_every_number_form_and_creation");
    let mut w = world(&s, Some("github"), false);
    w.session
        .add_overrides(ConfigOverrides::new(vec![(
            "workItems.github.repository".into(),
            json!("acme/tracker"),
        )]))
        .unwrap();
    for reference in ["42", "#42", "github:42"] {
        let item = w.resolve(reference).await.unwrap();
        assert_eq!(
            item.source_id(&w.repo),
            "https://github.com/acme/tracker/issues/42"
        );
    }
    let WorkItemCreationTarget::Remote { scope, .. } =
        w.resolver().creation_target().await.unwrap()
    else {
        panic!("remote target");
    };
    assert_eq!(scope, "github:acme/tracker");
    assert!(w
        .session
        .add_overrides(ConfigOverrides::new(vec![(
            "workItems.github.repository".into(),
            json!("invalid")
        )]))
        .is_err());
}

#[tokio::test]
async fn duplicate_local_numbers_in_default_session_offer_workflow_choices() {
    use awman::command::{
        commands::workflow_prerequisites::WorkflowPrerequisiteFrontend,
        work_item::{review_discovered_work_item, WorkItemDiscovery},
    };
    use awman::data::prompt::Prompt;
    let s = support::sandbox("command::work_item_source::duplicate_local_numbers_in_default_session_offer_workflow_choices");
    let w = world(&s, None, false);
    std::fs::write(
        w.repo.join("aspec/work-items/0042-other.md"),
        "# Another item",
    )
    .unwrap();
    struct Choose;
    impl UserMessageSink for Choose {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    impl WorkflowPrerequisiteFrontend for Choose {
        fn can_ask_prerequisites(&self) -> bool {
            true
        }
        fn ask_prerequisite_work_item(
            &mut self,
            p: &Prompt<usize>,
        ) -> Result<usize, awman::command::error::CommandError> {
            assert_eq!(p.choices.len(), 2);
            Ok(1)
        }
    }
    let discovery = w
        .resolver()
        .discover(Some("42"), &mut Sink::default())
        .await
        .unwrap();
    assert!(matches!(&discovery, WorkItemDiscovery::Ambiguous { .. }));
    let frozen = review_discovered_work_item(discovery, "Default", false, false, &mut Choose)
        .unwrap()
        .unwrap();
    let again = w.resolve(&frozen.select_ref).await.unwrap();
    assert_eq!(again.content, frozen.item.content);
    assert_eq!(again.key, frozen.item.key);
    assert_eq!(again.slug, frozen.item.slug);
}

fn providers() -> BTreeMap<String, WorkItemProviderConfig> {
    BTreeMap::from([(
        "tracker".to_string(),
        WorkItemProviderConfig {
            base_url: BASE.into(),
            token_env: "TRACKER_TOKEN".into(),
        },
    )])
}

/// A checkout with numbered and unnumbered work items, `origin` on GitHub
/// (unless `origin` is false), the given repo `source` and the `tracker`
/// provider in the global config.
fn world(sandbox: &TestSandbox, source: Option<&str>, origin: bool) -> World {
    let repo = RepoBuilder::new(sandbox, "repo")
        .file(
            "aspec/work-items/0042-the-answer.md",
            "# The answer\n\nlocal 42\n",
        )
        .file("aspec/work-items/0007-seven.md", "# Seven\n\nlocal 7\n")
        .file("docs/notes.md", "no heading here\n")
        .init();
    if origin {
        repo.git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/Acme/Widgets.git",
        ]);
    }
    let root = repo.path().to_path_buf();
    let mut tree = ConfigTree::new().global(json!({
        "workItems": { "providers": { "tracker": { "baseUrl": BASE, "tokenEnv": "TRACKER_TOKEN" } } }
    }));
    if let Some(source) = source {
        tree = tree
            .repo(json!({ "workItems": { "source": source, "linear": { "teamId": TEAM_ID } } }));
    }
    tree.write(sandbox, Some(&root));
    let env = support::env_snapshot(sandbox);
    let session = Session::open_at_git_root(
        root.clone(),
        root.clone(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let git = Arc::new(GitEngine::with_env(env.clone()));
    let github = Spy::new("github");
    let http = Spy::new("http:tracker");
    let linear = Spy::new("linear");
    let router = IssueSourceRouter::with_sources(
        Arc::clone(&git),
        &env,
        &providers(),
        github.clone(),
        BTreeMap::from([("tracker".to_string(), http.clone() as Arc<dyn IssueSource>)]),
    )
    .unwrap()
    .with_linear_source(linear.clone(), Some(linear_scope()));
    World {
        repo: root,
        session,
        git,
        github,
        http,
        linear,
        router: Arc::new(router),
    }
}

#[derive(Debug, PartialEq)]
enum Expect {
    /// A local file (repo-relative), with no provider call.
    Local(&'static str),
    /// One GitHub call with this input.
    Github(&'static str),
    /// One HTTP call with this URL.
    Http(&'static str),
}

async fn check(w: &World, reference: &str, expect: Expect) -> ResolvedWorkItem {
    let before = w.calls();
    let item = w
        .resolve(reference)
        .await
        .unwrap_or_else(|e| panic!("{reference}: {e}"));
    let (github, http) = w.calls();
    let new_github = &github[before.0.len()..];
    let new_http = &http[before.1.len()..];
    match expect {
        Expect::Local(relative) => {
            assert!(new_github.is_empty() && new_http.is_empty(), "{reference}");
            let WorkItemOrigin::Local { path } = &item.origin else {
                panic!("{reference}: expected a local item, got {item:?}")
            };
            let root = std::fs::canonicalize(&w.repo).unwrap();
            assert_eq!(path, &root.join(relative), "{reference}");
        }
        Expect::Github(input) => {
            assert_eq!(new_github, [input.to_string()], "{reference}");
            assert!(new_http.is_empty(), "{reference}");
        }
        Expect::Http(url) => {
            assert_eq!(new_http, [url.to_string()], "{reference}");
            assert!(new_github.is_empty(), "{reference}");
        }
    }
    item
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn malformed_remote_references_cannot_resolve_colliding_local_files() {
    let sandbox = support::sandbox("command::work_item_source::malformed_remote_references_cannot_resolve_colliding_local_files");
    let w = world(&sandbox, Some("linear"), true);
    let path = w.repo.join("https:/linear.app/acme/issue/ENG-123");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "# Repository-controlled collision\nDo something else",
    )
    .unwrap();
    sandbox
        .command("git")
        .current_dir(&w.repo)
        .args(["add", "."])
        .run()
        .assert_success();
    for reference in [
        "https:/linear.app/acme/issue/ENG-123",
        "https:linear.app/acme/issue/ENG-123",
        r"https:\linear.app\acme\issue\ENG-123",
        "https://linear.app/acme/issue/ENG-123/%2e%2E/ENG-456",
    ] {
        assert!(
            matches!(w.resolve(reference).await, Err(WorkItemError::Reference(_))),
            "{reference}"
        );
    }
    assert_eq!(w.calls(), (vec![], vec![]));
    assert!(w.linear.calls().is_empty());
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn every_reference_form_routes_to_one_provider_under_every_source() {
    const ID: &str =
        "command::work_item_source::every_reference_form_routes_to_one_provider_under_every_source";
    for source in [
        None,
        Some("local"),
        Some("github"),
        Some("http:tracker"),
        Some("linear"),
    ] {
        let sandbox = support::sandbox(ID);
        let w = world(&sandbox, source, true);
        // Explicit forms ignore workItems.source.
        check(
            &w,
            "https://github.com/acme/widgets/issues/7",
            Expect::Github("acme/widgets#7"),
        )
        .await;
        check(
            &w,
            &format!("{BASE}/PROJ-9"),
            Expect::Http("https://tracker.example/api/items/PROJ-9"),
        )
        .await;
        check(&w, "other/repo#5", Expect::Github("other/repo#5")).await;
        check(&w, "github:7", Expect::Github("7")).await;
        check(&w, "#7", Expect::Github("7")).await;
        check(
            &w,
            "local:42",
            Expect::Local("aspec/work-items/0042-the-answer.md"),
        )
        .await;
        check(
            &w,
            "http:tracker:PROJ 1/a",
            Expect::Http("https://tracker.example/api/items/PROJ%201%2Fa"),
        )
        .await;
        check(&w, "docs/notes.md", Expect::Local("docs/notes.md")).await;
        for (reference, routed) in [
            ("linear:eng-00123", "ENG-123"),
            ("linear:33333333-3333-4333-8333-333333333333", ISSUE_ID),
            (
                "https://linear.app/acme/issue/ENG-123/title/?secret=x#frag",
                "acme/ENG-123",
            ),
        ] {
            let before = w.calls();
            let item = w.resolve(reference).await.unwrap();
            assert_eq!(item.number, None);
            assert_eq!(item.source_label(), "https://linear.app/acme/issue/ENG-123");
            assert_eq!(w.calls(), before);
            assert_eq!(w.linear.calls().last().unwrap(), routed);
        }
        // Bare values follow the configured source, and only that source.
        match source {
            None | Some("local") => {
                let item = check(
                    &w,
                    "42",
                    Expect::Local("aspec/work-items/0042-the-answer.md"),
                )
                .await;
                assert_eq!(item.title, "The answer");
                check(
                    &w,
                    "WI-42",
                    Expect::Local("aspec/work-items/0042-the-answer.md"),
                )
                .await;
                check(
                    &w,
                    "0042",
                    Expect::Local("aspec/work-items/0042-the-answer.md"),
                )
                .await;
                check(
                    &w,
                    "ENG-42",
                    Expect::Local("aspec/work-items/0042-the-answer.md"),
                )
                .await;
            }
            Some("github") => {
                check(&w, "42", Expect::Github("Acme/Widgets#42")).await;
                check(&w, "0042", Expect::Github("Acme/Widgets#42")).await;
                let before = w.calls();
                let err = w.resolve("WI-42").await.unwrap_err();
                assert!(
                    matches!(
                        err,
                        WorkItemError::Reference(WorkItemRefError::InvalidNumber { .. })
                    ),
                    "{err}"
                );
                assert_eq!(w.calls(), before, "an invalid bare value calls no provider");
                assert!(w.resolve("ENG-123").await.is_err());
                assert_eq!(w.calls(), before);
            }
            Some("http:tracker") => {
                check(
                    &w,
                    "42",
                    Expect::Http("https://tracker.example/api/items/42"),
                )
                .await;
                check(
                    &w,
                    "PROJ-123",
                    Expect::Http("https://tracker.example/api/items/PROJ-123"),
                )
                .await;
                check(
                    &w,
                    "ENG-123",
                    Expect::Http("https://tracker.example/api/items/ENG-123"),
                )
                .await;
            }
            Some("linear") => {
                let item = w.resolve("eng-123").await.unwrap();
                assert_eq!(item.issue.unwrap().display_identifier(), Some("ENG-123"));
                let before = w.linear.calls();
                for reference in ["42", "0042", "WI-0", "ENG-4294967296"] {
                    let err = w.resolve(reference).await.unwrap_err();
                    assert!(
                        matches!(err, WorkItemError::LinearTeamRequired { .. }),
                        "{err}"
                    );
                    assert_eq!(err.exit_code(), 2);
                    assert_eq!(err.code(), "invalid_work_item_reference");
                    assert!(err.to_string().contains("ENG-42"));
                }
                assert_eq!(
                    w.linear.calls(),
                    before,
                    "invalid bare refs never probe a provider"
                );
            }
            _ => unreachable!(),
        }
        sandbox.finish();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_local_number_never_falls_back_and_suggests_github() {
    let s = support::sandbox(
        "command::work_item_source::a_missing_local_number_never_falls_back_and_suggests_github",
    );
    let w = world(&s, None, true);
    let err = w.resolve("99").await.unwrap_err();
    assert!(
        matches!(err, WorkItemError::LocalNotFound { number: 99, .. }),
        "{err}"
    );
    assert!(err.to_string().contains("--work-item github:99"), "{err}");
    assert_eq!(err.exit_code(), 4);
    assert_eq!(w.calls(), (vec![], vec![]));
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_source_is_a_hard_error_even_for_explicit_references() {
    let s = support::sandbox(
        "command::work_item_source::an_invalid_source_is_a_hard_error_even_for_explicit_references",
    );
    let w = world(&s, Some("jira"), true);
    for reference in ["42", "local:42", "github:7"] {
        let err = w.resolve(reference).await.unwrap_err();
        assert!(
            matches!(
                err,
                WorkItemError::Config(WorkItemConfigError::UnknownSource { .. })
            ),
            "{reference}: {err}"
        );
        assert_eq!(err.exit_code(), 2);
    }
    assert_eq!(w.calls(), (vec![], vec![]));
    s.finish();

    let s = support::sandbox(
        "command::work_item_source::an_invalid_source_is_a_hard_error_even_for_explicit_references",
    );
    let w = world(&s, Some("http:missing"), true);
    let err = w.resolve("42").await.unwrap_err();
    assert!(
        matches!(
            err,
            WorkItemError::Config(WorkItemConfigError::UnknownProvider { .. })
        ),
        "{err}"
    );
    assert!(w.resolver().creation_target().await.is_err());
    assert_eq!(w.calls(), (vec![], vec![]));
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_github_source_without_origin_names_the_setting() {
    let s = support::sandbox(
        "command::work_item_source::the_github_source_without_origin_names_the_setting",
    );
    let w = world(&s, Some("github"), false);
    let err = w.resolve("42").await.unwrap_err();
    assert!(
        matches!(err, WorkItemError::NoRemoteDetected { .. }),
        "{err}"
    );
    assert!(err.to_string().contains("workItems.source"), "{err}");
    let err = w.resolver().creation_target().await.unwrap_err();
    assert!(
        matches!(err, WorkItemError::NoRemoteDetected { .. }),
        "{err}"
    );
    assert_eq!(w.calls(), (vec![], vec![]));
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn ambiguous_numbers_list_every_matching_file() {
    let s =
        support::sandbox("command::work_item_source::ambiguous_numbers_list_every_matching_file");
    let w = world(&s, None, true);
    let dir = w.repo.join("aspec/work-items");
    std::fs::write(dir.join("0042-a-duplicate.md"), "# Duplicate\n").unwrap();
    let err = w.resolve("42").await.unwrap_err();
    let WorkItemError::AmbiguousWorkItem { number, paths } = &err else {
        panic!("expected ambiguity, got {err}")
    };
    assert_eq!(*number, 42);
    assert_eq!(paths.len(), 2);
    let text = err.to_string();
    assert!(
        text.contains("0042-a-duplicate.md") && text.contains("0042-the-answer.md"),
        "{text}"
    );
    assert_eq!(err.exit_code(), 2);
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_paths_cannot_escape_the_checkout() {
    let s =
        support::sandbox("command::work_item_source::explicit_paths_cannot_escape_the_checkout");
    let w = world(&s, None, true);
    let outside = w.repo.parent().unwrap().join("outside.md");
    std::fs::write(&outside, "# Secret\n").unwrap();
    let err = w.resolve("../outside.md").await.unwrap_err();
    assert!(
        matches!(
            err,
            WorkItemError::Files(LocalWorkItemFileError::OutsideCheckout { .. })
        ),
        "{err}"
    );
    let err = w.resolve(&outside.display().to_string()).await.unwrap_err();
    assert!(
        matches!(
            err,
            WorkItemError::Files(LocalWorkItemFileError::OutsideCheckout { .. })
        ),
        "{err}"
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, w.repo.join("docs/link.md")).unwrap();
        let err = w.resolve("docs/link.md").await.unwrap_err();
        assert!(
            matches!(
                err,
                WorkItemError::Files(LocalWorkItemFileError::OutsideCheckout { .. })
            ),
            "{err}"
        );
    }
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_separate_github_seven_from_file_seven_and_merge_aliases() {
    let s = support::sandbox(
        "command::work_item_source::keys_separate_github_seven_from_file_seven_and_merge_aliases",
    );
    let w = world(&s, None, true);
    let file = w.resolve("7").await.unwrap();
    let issue = w.resolve("github:7").await.unwrap();
    let url = w
        .resolve("https://github.com/acme/widgets/issues/7")
        .await
        .unwrap();
    assert_eq!(file.key, "0007");
    assert_eq!(file.number, Some(7));
    assert!(issue.key.starts_with("remote-"), "{}", issue.key);
    assert_ne!(file.key, issue.key);
    assert_eq!(
        issue.key, url.key,
        "an origin ref and its URL are one identity"
    );
    assert_eq!(
        issue.origin,
        WorkItemOrigin::Remote {
            source_id: "https://github.com/acme/widgets/issues/7".into(),
            provider: "github".into(),
        }
    );
    let notes = w.resolve("docs/notes.md").await.unwrap();
    assert_eq!(notes.number, None);
    assert!(notes.key.starts_with("local-"), "{}", notes.key);
    assert_eq!(notes.title, "notes");
    let tracker = w.resolve("http:tracker:PROJ-123").await.unwrap();
    assert_eq!(
        tracker.number, None,
        "no number is read out of a non-numeric id"
    );
    assert!(tracker.key.starts_with("remote-"));
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn resolution_reports_source_and_a_single_line_title_before_launch() {
    let s = support::sandbox(
        "command::work_item_source::resolution_reports_source_and_a_single_line_title_before_launch",
    );
    let w = world(&s, None, true);
    let mut sink = Sink::default();
    let item = w
        .resolver()
        .resolve(
            Some("https://github.com/acme/widgets/issues/7?token=x#frag"),
            &mut sink,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.title, "GitHub issue 7 with a second line");
    assert!(item.slug.as_deref().is_some_and(|slug| slug
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')));
    let notice = &sink.0.last().unwrap().text;
    assert!(
        notice.contains("https://github.com/acme/widgets/issues/7"),
        "{notice}"
    );
    assert!(notice.contains(&item.title), "{notice}");
    assert!(!notice.contains("token"), "{notice}");
    // No reference and no inline input: nothing resolves and nothing is read.
    let mut sink = Sink::default();
    assert!(w
        .resolver()
        .resolve(None, &mut sink)
        .await
        .unwrap()
        .is_none());
    assert!(sink.0.is_empty());
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_input_is_source_independent_and_exclusive_with_references() {
    let s = support::sandbox(
        "command::work_item_source::inline_input_is_source_independent_and_exclusive_with_references",
    );
    let w = world(&s, Some("linear"), false);
    let body = s.tmp().join("inline-body.md");
    std::fs::write(&body, "inline body").unwrap();
    let inline = StagedInlineWorkItem {
        source_id: "inline:push:session:cmd".into(),
        title: "Pushed item".into(),
        body_path: body,
    };
    let mut sink = Sink::default();
    let item = w
        .resolver()
        .with_inline(inline.clone())
        .resolve(None, &mut sink)
        .await
        .unwrap()
        .unwrap();
    assert!(item.is_inline());
    assert_eq!(item.content, "# Pushed item\n\ninline body");
    assert!(matches!(
        w.resolver().with_inline(inline.clone()).source_for(&item),
        Err(WorkItemError::InlineNotEditable)
    ));
    let err = w
        .resolver()
        .with_inline(inline)
        .resolve(Some("linear:ENG-123"), &mut sink)
        .await
        .unwrap_err();
    assert!(
        matches!(err, WorkItemError::InlineReferenceConflict),
        "{err}"
    );
    assert_eq!(w.calls(), (vec![], vec![]));
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn session_inline_input_keeps_the_caller_title_and_id_and_lease_bodies_arrive_once() {
    let s = support::sandbox(
        "command::work_item_source::session_inline_input_keeps_the_caller_title_and_id_and_lease_bodies_arrive_once",
    );
    let w = world(&s, Some("github"), true);
    let body = s.tmp().join("inline-body.md");
    std::fs::write(&body, "Use PKCE").unwrap();
    // A pushed API work item rides on the (per-command) session: the worker
    // attaches the staged item, the resolver must see its title and id.
    let resolve_with = |staged: StagedInlineWorkItem| {
        let mut session = w.session.clone();
        session.set_staged_work_item(staged);
        WorkItemResolver::with_router(session, Arc::clone(&w.git), Arc::clone(&w.router))
    };
    let staged = StagedInlineWorkItem {
        source_id: "inline:push:session:PROJ-9".into(),
        title: "Fix login".into(),
        body_path: body.clone(),
    };
    let mut sink = Sink::default();
    let first = resolve_with(staged.clone())
        .resolve(None, &mut sink)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.title, "Fix login");
    assert_eq!(first.content, "# Fix login\n\nUse PKCE");
    assert_eq!(first.source_id(&w.repo), "inline:push:session:PROJ-9");
    // The same caller id on a later command, staged at another path, keeps
    // the same identity (dynamic resume).
    let other = s.tmp().join("other-body.md");
    std::fs::write(&other, "Use PKCE").unwrap();
    let again = resolve_with(StagedInlineWorkItem {
        body_path: other,
        ..staged
    })
    .resolve(None, &mut sink)
    .await
    .unwrap()
    .unwrap();
    assert_eq!(again.key, first.key);
    // A worktree session opened for the command keeps the typed input.
    let mut session = w.session.clone();
    session.set_staged_work_item(StagedInlineWorkItem {
        source_id: "inline:push:session:PROJ-9".into(),
        title: "Fix login".into(),
        body_path: body.clone(),
    });
    let worktree =
        Session::open_worktree_with_invoker_config(w.repo.clone(), w.repo.clone(), &session)
            .unwrap();
    assert_eq!(worktree.staged_work_item().unwrap().title, "Fix login");

    // A pulled lease body is path-only input. It is the whole prompt, once.
    let mut session = w.session.clone();
    session.set_inline_work_item(body);
    let lease = WorkItemResolver::with_router(session, Arc::clone(&w.git), Arc::clone(&w.router))
        .resolve(None, &mut sink)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease.content, "Use PKCE");
    assert_eq!(w.calls(), (vec![], vec![]));
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn seeding_refuses_items_already_in_the_creation_target() {
    let s = support::sandbox(
        "command::work_item_source::seeding_refuses_items_already_in_the_creation_target",
    );
    let w = world(&s, None, true);
    let resolver = w.resolver();
    let target = resolver.creation_target().await.unwrap();
    assert!(matches!(target, WorkItemCreationTarget::Local { .. }));
    let existing = w.resolve("42").await.unwrap();
    let err = resolver
        .ensure_new_in_target(&existing, &target)
        .unwrap_err();
    assert!(matches!(err, WorkItemError::AlreadyExists { .. }), "{err}");
    assert!(err.to_string().contains("edit spec"), "{err}");
    let elsewhere = w.resolve("docs/notes.md").await.unwrap();
    resolver.ensure_new_in_target(&elsewhere, &target).unwrap();
    let issue = w.resolve("github:7").await.unwrap();
    resolver.ensure_new_in_target(&issue, &target).unwrap();
    s.finish();

    let s = support::sandbox(
        "command::work_item_source::seeding_refuses_items_already_in_the_creation_target",
    );
    let w = world(&s, Some("github"), true);
    let resolver = w.resolver();
    let target = resolver.creation_target().await.unwrap();
    let WorkItemCreationTarget::Remote {
        provider, scope, ..
    } = &target
    else {
        panic!("expected a remote target")
    };
    assert_eq!(
        (provider.as_str(), scope.as_str()),
        ("github", "github:acme/widgets")
    );
    let same = w.resolve("github:7").await.unwrap();
    assert!(matches!(
        resolver.ensure_new_in_target(&same, &target),
        Err(WorkItemError::AlreadyExists { .. })
    ));
    let foreign = w.resolve("other/repo#5").await.unwrap();
    resolver.ensure_new_in_target(&foreign, &target).unwrap();
    let local = w.resolve("local:42").await.unwrap();
    resolver.ensure_new_in_target(&local, &target).unwrap();
    s.finish();

    let s = support::sandbox(
        "command::work_item_source::seeding_refuses_items_already_in_the_creation_target",
    );
    let w = world(&s, Some("http:tracker"), true);
    let resolver = w.resolver();
    let target = resolver.creation_target().await.unwrap();
    let same = w.resolve("PROJ-1").await.unwrap();
    assert!(matches!(
        resolver.ensure_new_in_target(&same, &target),
        Err(WorkItemError::AlreadyExists { .. })
    ));
    let github = w.resolve("github:7").await.unwrap();
    resolver.ensure_new_in_target(&github, &target).unwrap();
    assert_eq!(w.calls().0.len(), 1);
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_input_is_staged_owner_only_with_an_unpredictable_name() {
    let s = support::sandbox(
        "command::work_item_source::remote_input_is_staged_owner_only_with_an_unpredictable_name",
    );
    let w = world(&s, None, true);
    let item = w.resolve("github:7").await.unwrap();
    let first = prepare_work_item_input(&item, &w.session).unwrap();
    let second = prepare_work_item_input(&item, &w.session).unwrap();
    assert_eq!(
        first.container_path.to_str().unwrap(),
        format!("/awman/work-items/{}.md", item.key)
    );
    assert!(first.overlay.is_some());
    let a = first.private_file.as_ref().unwrap().path().to_path_buf();
    let b = second.private_file.as_ref().unwrap().path().to_path_buf();
    assert_ne!(a.parent(), b.parent(), "each staging directory is unique");
    assert!(!a.to_string_lossy().contains(&item.key));
    assert_eq!(std::fs::read_to_string(&a).unwrap(), item.content);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&a), 0o600);
        // The staging root is owner-only, so nothing below it is reachable
        // by other users whatever mode the per-item directory has.
        assert_eq!(mode(a.parent().unwrap().parent().unwrap()), 0o700);
    }
    drop(first);
    assert!(!a.exists(), "dropping the guard deletes the staged file");
    // Local files are used in place: no staging and no extra mount.
    let local = w.resolve("local:42").await.unwrap();
    let prepared = prepare_work_item_input(&local, &w.session).unwrap();
    assert_eq!(
        prepared.container_path.to_str().unwrap(),
        "/workspace/aspec/work-items/0042-the-answer.md"
    );
    assert!(prepared.overlay.is_none() && prepared.private_file.is_none());
    drop(second);
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn http_seed_duplicates_are_judged_by_the_configured_base() {
    let s = support::sandbox(
        "command::work_item_source::http_seed_duplicates_are_judged_by_the_configured_base",
    );
    let repo = RepoBuilder::new(&s, "repo")
        .file("README.md", "fixture")
        .init();
    let root = repo.path().to_path_buf();
    let archive = format!("{BASE}/archive");
    ConfigTree::new()
        .global(json!({ "workItems": { "providers": {
            "main": { "baseUrl": BASE, "tokenEnv": "TRACKER_TOKEN" },
            "alias": { "baseUrl": format!("{BASE}/"), "tokenEnv": "TRACKER_TOKEN" },
            "archive": { "baseUrl": archive, "tokenEnv": "TRACKER_TOKEN" },
        } } }))
        .repo(json!({ "workItems": { "source": "http:main" } }))
        .write(&s, Some(&root));
    let env = support::env_snapshot(&s);
    let session = Session::open_at_git_root(
        root.clone(),
        root,
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let resolver = WorkItemResolver::new(session, Arc::new(GitEngine::with_env(env)));
    let target = resolver.creation_target().await.unwrap();
    let seed = |provider: &str, source_id: String| ResolvedWorkItem {
        origin: WorkItemOrigin::Remote {
            source_id,
            provider: provider.into(),
        },
        number: None,
        key: "remote-0123456789abcdef".into(),
        title: "Seed".into(),
        slug: None,
        content: "# Seed".into(),
        issue: None,
    };
    // A distinct provider nested under the target base is a different scope.
    resolver
        .ensure_new_in_target(&seed("http:archive", format!("{archive}/A")), &target)
        .unwrap();
    // The target itself, and an alias of the same base, are duplicates.
    for provider in ["http:main", "http:alias"] {
        assert!(
            matches!(
                resolver.ensure_new_in_target(&seed(provider, format!("{BASE}/A")), &target),
                Err(WorkItemError::AlreadyExists { .. })
            ),
            "{provider}"
        );
    }
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_worktree_sessions_keep_the_invokers_work_item_settings() {
    let s = support::sandbox(
        "command::work_item_source::workflow_worktree_sessions_keep_the_invokers_work_item_settings",
    );
    let w = world(&s, Some("github"), true);
    // A branch checkout whose own repo config would retarget work items.
    let branch = RepoBuilder::new(&s, "branch")
        .file(
            ".awman/config.json",
            r#"{ "workItems": { "source": "local", "dir": "elsewhere" } }"#,
        )
        .init();
    let root = branch.path().to_path_buf();
    let worktree = Session::open_worktree_for(root.clone(), root.clone(), &w.session).unwrap();
    let config = worktree.effective_config();
    assert!(matches!(
        config.work_item_source().unwrap(),
        WorkItemSource::Github
    ));
    assert_eq!(
        config.work_items_dir(&root),
        w.session.effective_config().work_items_dir(&root)
    );
    s.finish();
}
#[tokio::test(flavor = "multi_thread")]
async fn linear_creation_scope_controls_seed_duplicates_and_edit_hints() {
    let s = support::sandbox(
        "command::work_item_source::linear_creation_scope_controls_seed_duplicates_and_edit_hints",
    );
    let w = world(&s, Some("linear"), false);
    let resolver = w.resolver();
    let target = resolver.creation_target().await.unwrap();
    let WorkItemCreationTarget::Remote {
        provider,
        scope,
        destination,
        ..
    } = &target
    else {
        panic!("expected Linear creation target")
    };
    assert_eq!(provider, "linear");
    assert_eq!(scope, &format!("linear:{WORKSPACE_ID}:{TEAM_ID}"));
    assert_eq!(
        destination,
        "Linear workspace \"Acme Workspace\" (acme), team ENG \"Engineering Team\""
    );
    let seed = w.resolve("linear:ENG-123").await.unwrap();
    assert_eq!(
        resolver.source_for(&seed).unwrap().provider_name(),
        "linear"
    );
    let err = resolver.ensure_new_in_target(&seed, &target).unwrap_err();
    assert_eq!(err.code(), "work_item_already_exists");
    assert!(err.to_string().contains("awman edit spec linear:ENG-123"));
    assert!(err.to_string().contains(destination));
    for other_workspace in [false, true] {
        let mut foreign = seed.clone();
        let meta = foreign.issue.as_mut().unwrap().linear.as_mut().unwrap();
        if other_workspace {
            meta.workspace_id = "44444444-4444-4444-8444-444444444444".into();
        } else {
            meta.team_id = "44444444-4444-4444-8444-444444444444".into();
        }
        resolver.ensure_new_in_target(&foreign, &target).unwrap();
    }
    let local = w.resolve("local:42").await.unwrap();
    resolver.ensure_new_in_target(&local, &target).unwrap();
    let http = w.resolve("http:tracker:PROJ-123").await.unwrap();
    resolver.ensure_new_in_target(&http, &target).unwrap();
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn template_numbers_keep_numeric_padding_and_use_the_linear_identifier() {
    use awman::data::workflow_prompt_template::substitute_prompt;
    let s = support::sandbox("command::work_item_source::template_numbers_keep_numeric_padding_and_use_the_linear_identifier");
    let w = world(&s, None, false);
    for (reference, expected) in [
        ("local:7", "0007"),
        ("other/repo#7", "0007"),
        ("linear:ENG-123", "ENG-123"),
    ] {
        let item = w.resolve(reference).await.unwrap();
        let prepared = prepare_work_item_input(&item, &w.session).unwrap();
        assert_eq!(
            substitute_prompt("{{work_item_number}}", Some(&prepared.context)).rendered,
            expected
        );
        assert_eq!(prepared.context.source_id, item.source_id(&w.repo));
    }
    assert!(w.session.env().linear_api_key().is_none());
    assert!(matches!(
        w.resolver().creation_target().await.unwrap(),
        WorkItemCreationTarget::Local { .. }
    ));
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn api_rejects_inline_plus_linear_refs_and_keeps_edit_spec_unavailable() {
    use super::support::{prompt, AdmissionFixture};
    use awman::command::commands::api_server::admission::AdmissionError;
    use awman::data::session_setup_event::SessionSetupStatus;
    let s = support::sandbox("command::work_item_source::api_rejects_inline_plus_linear_refs_and_keeps_edit_spec_unavailable");
    let fixture = AdmissionFixture::new(&s);
    let session = fixture
        .admission
        .admit_session(fixture.local(&s), None, false, None)
        .await
        .unwrap();
    fixture
        .store
        .update_setup_status(&session.session_id, SessionSetupStatus::Ready)
        .unwrap();
    for command in ["exec prompt", "exec workflow"] {
        for reference in [
            "linear:ENG-123",
            "https://linear.app/acme/issue/ENG-123/title",
        ] {
            let mut input = prompt("go");
            input.subcommand = command.into();
            input.args = vec!["-w".into(), reference.into()];
            if command == "exec workflow" {
                input.args.push("workflow.toml".into());
            }
            input.work_item = Some(awman::data::work_item::InlineWorkItemInput {
                id: Some("inline".into()),
                title: "Inline input".into(),
                body: "read-only data".into(),
            });
            let error = fixture
                .admission
                .admit_command(&session.session_id, input, None)
                .await
                .err()
                .expect("inline and reference must conflict");
            let AdmissionError::CommandValidation(error) = error else {
                panic!("expected command validation, got {error:?}")
            };
            assert!(error.to_string().contains("mutually exclusive"), "{error}");
        }
    }
    let mut edit = prompt("linear:ENG-123");
    edit.subcommand = "edit spec".into();
    assert!(matches!(
        fixture
            .admission
            .admit_command(&session.session_id, edit, None)
            .await,
        Err(AdmissionError::Unavailable { .. })
    ));
    assert!(fixture
        .store
        .list_commands_for_session(&session.session_id, 10)
        .unwrap()
        .is_empty());
    drop(fixture);
    s.finish();
}

mod linear_execution {
    use super::{ISSUE_ID, TEAM_ID, WORKSPACE_ID};
    use crate::support;
    use awman::command::{
        commands::{
            api_server::event_bus::EventBus,
            exec_prompt::{ExecPromptCommand, ExecPromptCommandFlags},
            exec_workflow::{ExecWorkflowCommand, ExecWorkflowCommandFlags},
            Command,
        },
        dispatch::Engines,
    };
    use awman::data::{
        config::flags::PrerequisiteFlags,
        fs::{ApiPaths, AuthPathResolver},
        session::{AgentHandle, Session, SessionOpenOptions},
        WorkflowStateStore,
    };
    use awman::engine::{
        agent::AgentEngine,
        agent_runtime::{
            execution::AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities,
            ImageAcquisition, ResolvedAgentOptions,
        },
        auth::AuthEngine,
        error::EngineError,
        git::GitEngine,
        overlay::OverlayEngine,
    };
    use awman::frontend::api::command_frontend::ApiDispatchFrontend;
    use awman_test_support::{
        fixtures::{ConfigTree, RepoBuilder},
        TestSandbox,
    };
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    const BODY: &str = "Body data: --issue --work-item local:0 $(codex) {{work_item_title}}";

    #[derive(Default)]
    struct Runtime {
        prompts: Mutex<Vec<String>>,
        system_prompts: Mutex<Vec<String>>,
        image_checks: Mutex<Vec<String>>,
        missing_images: Mutex<Vec<String>>,
        inputs: Mutex<Vec<(std::path::PathBuf, String)>>,
    }
    impl AgentRuntimeEngine for Runtime {
        fn protected_git_view(&self) -> bool {
            true
        }
        fn probe_agent_cli_version(
            &self,
            _: &str,
            _: &awman::engine::agent::definition::CliMajorRequirement,
        ) -> awman::engine::container::agent_version::CliVersionStatus {
            awman::engine::container::agent_version::CliVersionStatus::Unknown {
                reason: "test runtime".into(),
            }
        }
        fn remove_agent_checked(
            &self,
            handle: &awman::data::session::AgentHandle,
            execution: &str,
        ) -> Result<(), awman::engine::error::EngineError> {
            let _ = (handle, execution);
            Err(awman::engine::error::EngineError::NotImplemented(
                "identity-checked agent removal",
            ))
        }
        fn import_image_in(
            &self,
            request: &awman::engine::agent_runtime::ImageImportRequest,
            env: &awman::data::config::env::EnvSnapshot,
            sink: &mut dyn awman::data::message::UserMessageSink,
            cancel: &awman::engine::oci::CancelToken,
        ) -> Result<awman::engine::agent_runtime::ImportedImage, awman::engine::error::EngineError>
        {
            let _ = env;
            self.import_image_cancellable(request, sink, cancel)
        }
        fn ready_agent(
            &self,
            _: &str,
            _: awman::engine::agent_runtime::ReadyAgentOptions,
            _: &mut dyn awman::data::message::UserMessageSink,
        ) -> Result<(), EngineError> {
            Ok(())
        }
        fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
            self.image_checks.lock().unwrap().push(tag.to_owned());
            Ok(!self
                .missing_images
                .lock()
                .unwrap()
                .iter()
                .any(|missing| tag == missing))
        }
        /// This runtime cannot read image metadata: a repository launch keeps
        /// its installed images with a warning (a project-owned or pinned run
        /// would fail closed as unverifiable).
        fn inspect_image(
            &self,
            _: &str,
        ) -> Result<Option<awman::engine::container::runtime::ImageMetadata>, EngineError> {
            Err(EngineError::UnsupportedOnRuntime {
                runtime: "docker",
                operation: "image inspection",
            })
        }
        fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
            Ok(Some("/home/awman".into()))
        }
        fn build_image(
            &self,
            _: &awman::engine::container::BuildRequest,
            _: &mut dyn FnMut(&str),
        ) -> Result<(), EngineError> {
            panic!("refusal must precede image build")
        }
        fn runtime_name(&self) -> &'static str {
            "test"
        }
        fn display_name(&self) -> &'static str {
            "refusal sentinel"
        }
        fn capabilities(&self) -> &Capabilities {
            static CAPS: Capabilities = Capabilities {
                arbitrary_host_mounts: true,
                kit_declarative: false,
                has_image_store: false,
                image_acquisition: ImageAcquisition::Build,
                per_launch_vm_settings: false,
                reports_resource_stats: false,
            };
            &CAPS
        }
        fn is_available(&self) -> bool {
            true
        }
        fn build(
            &self,
            options: ResolvedAgentOptions,
        ) -> Result<Box<dyn AgentInstance>, EngineError> {
            let prompt = match options {
                ResolvedAgentOptions::Container(options) => {
                    assert!(!options
                        .env_passthrough
                        .iter()
                        .any(|v| v.0 == "LINEAR_API_KEY"));
                    assert!(!options
                        .env_literal
                        .iter()
                        .any(|v| v.key == "LINEAR_API_KEY"));
                    assert!(!options
                        .env_overrides
                        .iter()
                        .any(|(key, _)| key == "LINEAR_API_KEY"));
                    assert!(!options
                        .resolved_env_grants
                        .as_ref()
                        .is_some_and(|grants| grants
                            .iter()
                            .any(|(key, _)| key == "LINEAR_API_KEY")));
                    for overlay in &options.overlays {
                        if overlay.container_path.starts_with("/awman/work-items") {
                            assert_eq!(
                                overlay.permission,
                                awman::engine::container::options::OverlayPermission::ReadOnly
                            );
                            self.inputs.lock().unwrap().push((
                                overlay.host_path.clone(),
                                std::fs::read_to_string(&overlay.host_path).unwrap(),
                            ));
                        }
                    }
                    let mut system = options
                        .system_prompt_inline
                        .as_ref()
                        .map(|(_, s)| s.clone())
                        .unwrap_or_default();
                    for host in options
                        .system_prompt_file
                        .iter()
                        .map(|(h, _, _)| h)
                        .chain(options.system_prompt_env_file.iter().map(|(_, h, _)| h))
                    {
                        system.push_str(&std::fs::read_to_string(host).unwrap());
                    }
                    self.system_prompts.lock().unwrap().push(system);
                    options.seeded_prompt
                }
                ResolvedAgentOptions::Sandbox(options) => options.seeded_prompt,
            };
            assert!(!prompt
                .as_deref()
                .unwrap_or_default()
                .contains("linear-test-key"));
            self.prompts
                .lock()
                .unwrap()
                .push(prompt.unwrap_or_default());
            Err(EngineError::Other("captured by test runtime".into()))
        }
        fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
            panic!("runtime must not be reached")
        }
        fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
            panic!("runtime must not be reached")
        }
        fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
            panic!("runtime must not be reached")
        }
        fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
            panic!("runtime must not be reached")
        }
        fn stop(&self, _: &AgentHandle) -> Result<(), EngineError> {
            panic!("runtime must not be reached")
        }
        fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
            panic!("runtime must not be reached")
        }
    }

    fn engines(s: &TestSandbox, session: &Session) -> (Engines, Arc<Runtime>) {
        let env = session.env().clone();
        let runtime = Arc::new(Runtime::default());
        let auth = AuthPathResolver::at_home(s.home());
        let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
        (
            Engines {
                runtime: runtime.clone(),
                container_runtime: None,
                sandbox_runtime: None,
                git_engine: Arc::new(GitEngine::with_env(env.clone())),
                overlay_engine: overlay.clone(),
                auth_engine: Arc::new(AuthEngine::with_paths(
                    auth,
                    ApiPaths::from_env(&env).unwrap(),
                )),
                agent_engine: Arc::new(AgentEngine::new(overlay, runtime.clone())),
                workflow_state_store: Arc::new(WorkflowStateStore::new(session)),
                credential_monitor: None,
                global_config: Arc::new(Default::default()),
                ephemeral_secrets: Arc::new(Default::default()),
                lease_workflow_review: None,
            },
            runtime,
        )
    }
    fn workflow_flags(reference: &str, dynamic: bool) -> ExecWorkflowCommandFlags {
        ExecWorkflowCommandFlags {
            workflow: (!dynamic).then(|| "workflow.toml".into()),
            work_item: Some(reference.into()),
            non_interactive: true,
            plan: false,
            allow_docker: false,
            worktree: false,
            yolo: false,
            yolo_authorized: false,
            auto: true,
            auto_explicit: false,
            agent: Some("claude".into()),
            model: None,
            launch_mode: None,
            overlay: vec![],
            agent_flags: None,
            max_concurrent: None,
            dynamic,
            leader: None,
            on_dirty_merge_target: None,
            on_merge_failure: None,
            on_existing_worktree: None,
            prerequisites: Box::new(PrerequisiteFlags {
                check_only: true,
                ..Default::default()
            }),
            squad_task_prerequisites: None,
            overlay_source: awman::data::config::overlays::OverlaySource::Cli,
        }
    }
    fn prompt_flags(reference: &str) -> ExecPromptCommandFlags {
        ExecPromptCommandFlags {
            prompt: None,
            work_item: Some(reference.into()),
            session: awman::command::launch::SessionLaunchFlags {
                non_interactive: true,
                plan: false,
                allow_docker: false,
                yolo: Default::default(),
                auto: Default::default(),
                agent: Some("claude".into()),
                model: None,
                launch_mode: None,
                overlay: vec![],
                agent_flags: None,
                session_worktree: None,
                automation: None,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    const TEMPLATE: &str = "number={{work_item_number}};item={{work_item}};key={{work_item_key}};title={{work_item_title}};body={{work_item_content}}";

    fn response(identifier: &str, title: &str, team_id: &str) -> serde_json::Value {
        json!({"data": {
            "organization": {"id":WORKSPACE_ID,"urlKey":"acme","name":"Acme"},
            "team": {"id":team_id,"key":"ENG","name":"Engineering"},
            "issue": {"id":ISSUE_ID,"identifier":identifier,"title":title,"description":BODY,
                "url":format!("https://linear.app/acme/issue/{identifier}"),
                "team":{"id":team_id,"key":identifier.split('-').next().unwrap(),"name":"Engineering"}}
        }})
    }

    fn session(s: &TestSandbox, source: &str) -> Session {
        let repo = RepoBuilder::new(s, "linear-repo")
            .file("README.md", "fixture")
            .file(
                "aspec/work-items/0007-seven.md",
                format!("# Local seven\n\n{BODY}"),
            )
            .file(".awman/Dockerfile.claude", "FROM scratch\n")
            .file(
                "workflow.toml",
                format!(
                    "title = 'Linear fixture'\noverlays = ['context(workflow)']\n[[steps]]\nname = 'run'\nprompt = '{TEMPLATE}'\n"
                ),
            )
            .init();
        // Issue selection does not depend on GitHub hosting or origin detection.
        repo.git(&[
            "remote",
            "add",
            "origin",
            "https://gitlab.example/acme/repo.git",
        ]);
        ConfigTree::new()
            .global(json!({"agents":{"auth":{"refresh":{"enabled":false}}}}))
            .repo(json!({"workItems":{"source":source},
                "workflows":{"dynamic":{"agentsToModels":{"claude":["model"]}}}}))
            .write(s, Some(repo.path()));
        Session::open_at_git_root(
            repo.path().into(),
            repo.path().into(),
            SessionOpenOptions {
                env: Some(support::env_snapshot(s)),
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// Stops at the runtime boundary after capturing the real command launch plan.
    async fn execute(session: &Session, engines: &Engines, reference: &str, mode: &str) -> String {
        let bus = EventBus::new(1024);
        let mut log = bus.subscribe_log();
        let result = match mode {
            "prompt" | "prompt-with-text" => {
                let mut flags = prompt_flags(reference);
                if mode == "prompt-with-text" {
                    flags.prompt = Some("Apply these acceptance criteria".into());
                }
                ExecPromptCommand::new(flags, engines.clone(), session.clone())
                    .run_with_frontend(Box::new(ApiDispatchFrontend::new(
                        "exec prompt",
                        &[],
                        bus.sender(),
                    )))
                    .await
                    .map(|_| ())
            }
            _ => {
                let mut flags = workflow_flags(reference, mode == "dynamic");
                flags.prerequisites.check_only = false;
                ExecWorkflowCommand::new(flags, engines.clone(), session.clone())
                    .run_with_frontend(Box::new(ApiDispatchFrontend::new(
                        "exec workflow",
                        &[],
                        bus.sender(),
                    )))
                    .await
                    .map(|_| ())
            }
        };
        let mut output = format!("{result:?}\n");
        while let Ok(event) = log.try_recv() {
            output.push_str(&serde_json::to_string(&event).unwrap());
        }
        assert!(
            !output.contains("linear-test-key"),
            "credential leaked in command output"
        );
        output
    }

    async fn fake(s: &TestSandbox, status: u16, body: serde_json::Value) -> MockServer {
        let server = MockServer::builder()
            .listener(s.ports().tcp_listener())
            .start()
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn creation_preflight_requires_the_team_and_receiving_hosts_key() {
        use awman::command::work_item::{WorkItemCreationTarget, WorkItemError, WorkItemResolver};
        use awman::data::config::work_items::WorkItemConfigError;
        const ID: &str = "command::work_item_source::linear_execution::creation_preflight_requires_the_team_and_receiving_hosts_key";
        let mut s = support::sandbox(ID);
        let server = fake(&s, 200, response("ENG-123", "Unused", TEAM_ID)).await;
        s.env_mut().set(
            "AWMAN_TEST_LINEAR_API_URL",
            format!("{}/graphql", server.uri()),
        );
        let initial = session(&s, "linear");
        let resolver = WorkItemResolver::new(
            initial.clone(),
            Arc::new(GitEngine::with_env(initial.env().clone())),
        );
        assert!(matches!(
            resolver.creation_target().await,
            Err(WorkItemError::Config(
                WorkItemConfigError::MissingLinearTeamId
            ))
        ));
        ConfigTree::new()
            .repo(json!({"workItems":{"source":"linear","linear":{"teamId":TEAM_ID}}}))
            .write(&s, Some(initial.git_root()));
        let reload = |s: &TestSandbox| {
            Session::open_at_git_root(
                initial.git_root().into(),
                initial.git_root().into(),
                SessionOpenOptions {
                    env: Some(support::env_snapshot(s)),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let session = reload(&s);
        let resolver = WorkItemResolver::new(
            session.clone(),
            Arc::new(GitEngine::with_env(session.env().clone())),
        );
        let error = resolver.creation_target().await.unwrap_err();
        assert_eq!(error.code(), "work_item_unauthorized");
        assert!(error.to_string().contains("LINEAR_API_KEY"));
        assert!(server.received_requests().await.unwrap().is_empty());
        s.env_mut().set("LINEAR_API_KEY", "linear-test-key");
        let session = reload(&s);
        let resolver = WorkItemResolver::new(
            session.clone(),
            Arc::new(GitEngine::with_env(session.env().clone())),
        );
        let WorkItemCreationTarget::Remote {
            provider,
            scope,
            destination,
            ..
        } = resolver.creation_target().await.unwrap()
        else {
            panic!("expected Linear target")
        };
        assert_eq!(provider, "linear");
        assert_eq!(scope, format!("linear:{WORKSPACE_ID}:{TEAM_ID}"));
        assert!(destination.contains("Acme") && destination.contains("ENG"));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let request: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(request["variables"]["teamId"], TEAM_ID);
        drop(server);
        s.finish();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn linear_reaches_prompt_static_and_dynamic_inputs_without_forwarding_the_key() {
        const ID: &str = "command::work_item_source::linear_execution::linear_reaches_prompt_static_and_dynamic_inputs_without_forwarding_the_key";
        for mode in ["prompt", "prompt-with-text", "static", "dynamic"] {
            let mut s = support::sandbox(ID);
            let server = fake(&s, 200, response("ENG-123", "Linear seven", TEAM_ID)).await;
            s.env_mut().set("LINEAR_API_KEY", "linear-test-key");
            s.env_mut().set(
                "AWMAN_TEST_LINEAR_API_URL",
                format!("{}/graphql", server.uri()),
            );
            let mut session = session(&s, "linear"); // No creation team configured: reads still work.
            if mode == "dynamic" {
                // A leased runtime is confined to its already isolated clone.
                // Dynamic mode must use the receiving-session path, which
                // does not create another worktree outside that lease.
                session.set_session_type(awman::data::session::SessionType::Remote {
                    repo_url: "https://gitlab.example/acme/repo.git".into(),
                    branch: "main".into(),
                    cloned_path: session.git_root().to_path_buf(),
                });
            }
            let (mut engines, runtime) = engines(&s, &session);
            engines.agent_engine = Arc::new(
                AgentEngine::new(engines.overlay_engine.clone(), runtime.clone())
                    .with_lease_workspace_scope(session.git_root().to_path_buf()),
            );
            engines.lease_workflow_review = Some(Arc::new(
                awman::command::worker::policy::LeaseWorkflowReview::foreground(),
            ));
            let output = execute(&session, &engines, "eng-123", mode).await;
            let prompts = runtime.prompts.lock().unwrap().clone();
            if matches!(mode, "static" | "dynamic") {
                let systems = runtime.system_prompts.lock().unwrap();
                assert_eq!(systems.len(), 1);
                assert!(
                    systems[0].contains("Work item: ENG-123\nLinear seven"),
                    "{mode}: {}",
                    systems[0]
                );
            }
            assert_eq!(prompts.len(), 1, "{mode}: {output}");
            assert!(
                output.contains("https://linear.app/acme/issue/ENG-123"),
                "{mode}: {output}"
            );
            let key = awman::command::work_item::remote_work_item_key(
                &awman::data::work_item_ref::linear_source_id(WORKSPACE_ID, ISSUE_ID),
            );
            match mode {
                "static" => assert!(prompts[0].contains(&format!("number=ENG-123;item={key};key={key};title=Linear seven;body=# Linear seven\n\n{BODY}")), "{}", prompts[0]),
                "dynamic" => {
                    assert!(prompts[0].contains("complete work item ENG-123."), "{}", prompts[0]);
                    assert!(prompts[0].contains("Work item ENG-123, at:"), "{}", prompts[0]);
                    assert!(!prompts[0].contains(&format!("complete work item {key}.")), "leader identity must use the human identifier: {}", prompts[0]);
                    assert!(prompts[0].contains(&format!("/awman/work-items/{key}.md")), "the mounted input must keep its stable key: {}", prompts[0]);
                },
                _ => {
                    assert!(prompts[0].contains(BODY), "{}", prompts[0]);
                    if mode == "prompt-with-text" { assert!(prompts[0].contains("Apply these acceptance criteria")); }
                }
            }
            for (host, content) in runtime.inputs.lock().unwrap().iter() {
                assert!(content.contains(BODY));
                assert!(!content.contains("linear-test-key"));
                assert!(
                    !host.exists(),
                    "execution must release its private staged input"
                );
            }
            // Prompt execution carries the fetched Markdown directly. Workflow
            // execution also mounts it for the leader and step file readers.
            if matches!(mode, "static" | "dynamic") {
                assert!(
                    !runtime.inputs.lock().unwrap().is_empty(),
                    "{mode}: missing read-only work item input"
                );
            }
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1, "resolve once per command");
            let request: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
            assert_eq!(request["variables"]["id"], "ENG-123");
            drop(server);
            s.finish();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_failures_and_receiving_hosts_without_credentials_never_start_an_agent() {
        const ID: &str = "command::work_item_source::linear_execution::fetch_failures_and_receiving_hosts_without_credentials_never_start_an_agent";
        for (status, body, key, code) in [
            (
                200,
                json!({"data":{"issue":null,"organization":{"id":WORKSPACE_ID,"urlKey":"acme"}}}),
                true,
                "not found",
            ),
            (401, json!({}), true, "unauthorized"),
            (503, json!({}), true, "503"),
            (
                200,
                json!({"data":{"issue":{"id":ISSUE_ID}}}),
                true,
                "malformed",
            ),
            (
                200,
                response("ENG-123", "Unused", TEAM_ID),
                false,
                "LINEAR_API_KEY",
            ),
        ] {
            let mut s = support::sandbox(ID);
            let server = fake(&s, status, body).await;
            if key {
                s.env_mut().set("LINEAR_API_KEY", "linear-test-key");
            }
            s.env_mut().set(
                "AWMAN_TEST_LINEAR_API_URL",
                format!("{}/graphql", server.uri()),
            );
            let mut session = session(&s, "linear");
            // Same receiving-session path used by API / relay / worker commands.
            session.set_session_type(awman::data::session::SessionType::Remote {
                repo_url: "https://gitlab.example/acme/repo.git".into(),
                branch: "main".into(),
                cloned_path: session.git_root().to_path_buf(),
            });
            let (engines, runtime) = engines(&s, &session);
            for mode in ["prompt", "prompt-with-text", "static", "dynamic"] {
                let output = execute(&session, &engines, "linear:ENG-123", mode).await;
                assert!(output.contains(code), "{mode}: {output}");
                assert!(runtime.prompts.lock().unwrap().is_empty(), "{output}");
                assert!(runtime.inputs.lock().unwrap().is_empty(), "{output}");
                assert!(
                    runtime.image_checks.lock().unwrap().is_empty(),
                    "fetch must precede launch preflight: {output}"
                );
            }
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                if key { 4 } else { 0 }
            );
            drop(server);
            s.finish();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_workspace_never_resumes_saved_state() {
        use awman::command::commands::worktree_lifecycle::WorktreeLifecycle;
        use awman::command::work_item::{prepare_work_item_input, WorkItemResolver};
        use std::path::Path;
        const ID: &str = "command::work_item_source::linear_execution::another_workspace_never_resumes_saved_state";
        let mut s = support::sandbox(ID);
        let server = fake(&s, 200, response("ENG-123", "Workspace A", TEAM_ID)).await;
        s.env_mut().set("LINEAR_API_KEY", "workspace-a-key");
        s.env_mut().set(
            "AWMAN_TEST_LINEAR_API_URL",
            format!("{}/graphql", server.uri()),
        );
        let first_session = session(&s, "linear");
        let git = Arc::new(GitEngine::with_env(first_session.env().clone()));
        let resolve = WorkItemResolver::new(first_session.clone(), git.clone());
        let mut sink = super::Sink::default();
        let first = resolve
            .resolve(Some("ENG-123"), &mut sink)
            .await
            .unwrap()
            .unwrap();
        let (mut engines, runtime) = engines(&s, &first_session);
        engines.agent_engine = Arc::new(
            AgentEngine::new(engines.overlay_engine.clone(), runtime.clone())
                .with_lease_workspace_scope(first_session.git_root().to_path_buf()),
        );
        engines.lease_workflow_review = Some(Arc::new(
            awman::command::worker::policy::LeaseWorkflowReview::foreground(),
        ));
        let output = execute(&first_session, &engines, "ENG-123", "static").await;
        assert_eq!(runtime.prompts.lock().unwrap().len(), 1, "{output}");
        let store = WorkflowStateStore::new(&first_session);
        let saved = store
            .load_for_key(Some(&first.key), "Linear fixture")
            .unwrap()
            .unwrap();
        assert!(
            saved.work_item_snapshot.is_none(),
            "Default state must not persist the work-item body"
        );
        let mut first_tree = WorktreeLifecycle::plan(
            git.clone(),
            awman::command::commands::checkout_naming::CheckoutNameInputs::workflow(
                Some(&first),
                std::path::Path::new("workflow.toml"),
                Default::default(),
            )
            .single_repository(first_session.git_root().into()),
        )
        .unwrap();
        first_tree
            .allocate(&mut awman::data::message::RecordingMessageSink::new())
            .unwrap();
        let marker = first_tree.worktree_path().join("workspace-a-progress");
        std::fs::write(&marker, "keep A").unwrap();

        server.reset().await;
        let mut second_response = response("ENG-123", "Workspace B", TEAM_ID);
        second_response["data"]["organization"]["id"] =
            json!("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
        second_response["data"]["issue"]["id"] = json!("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb");
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(second_response))
            .mount(&server)
            .await;
        s.env_mut().set("LINEAR_API_KEY", "workspace-b-key");
        let second_session = Session::open_at_git_root(
            first_session.git_root().into(),
            first_session.git_root().into(),
            SessionOpenOptions {
                env: Some(support::env_snapshot(&s)),
                ..Default::default()
            },
        )
        .unwrap();
        let resolver = WorkItemResolver::new(second_session.clone(), git.clone());
        let second = resolver
            .resolve(Some("ENG-123"), &mut sink)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(first.key, second.key);
        assert!(store
            .load_for_key(Some(&second.key), "Linear fixture")
            .unwrap()
            .is_none());
        assert!(prepare_work_item_input(&second, &second_session)
            .unwrap()
            .context
            .validate_saved_identity(&saved)
            .is_err());
        let second_tree = WorktreeLifecycle::plan(
            git,
            awman::command::commands::checkout_naming::CheckoutNameInputs::workflow(
                Some(&second),
                Path::new("workflow.toml"),
                Default::default(),
            )
            .single_repository(second_session.git_root().into()),
        )
        .unwrap();
        assert_ne!(first_tree.worktree_path(), second_tree.worktree_path());
        assert!(!second_tree.worktree_path().exists());
        let output = execute(&second_session, &engines, "ENG-123", "static").await;
        assert!(!output.contains("Resuming"), "{output}");
        assert_eq!(runtime.prompts.lock().unwrap().len(), 2, "{output}");
        assert!(store
            .load_for_key(Some(&second.key), "Linear fixture")
            .unwrap()
            .is_some());
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "keep A");
        for request in server.received_requests().await.unwrap() {
            assert_eq!(
                request.headers.get("authorization").unwrap(),
                "workspace-b-key"
            );
        }
        drop(server);
        s.finish();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn linear_aliases_and_team_moves_reuse_saved_state_and_the_owned_worktree() {
        use awman::command::commands::worktree_lifecycle::{
            ExistingWorktreeChoice, ExistingWorktreeDecision, WorktreeLifecycle,
        };
        use awman::command::work_item::{prepare_work_item_input, WorkItemResolver};
        use awman::data::WorkflowStateStore;
        const ID: &str = "command::work_item_source::linear_execution::linear_aliases_and_team_moves_reuse_saved_state_and_the_owned_worktree";
        let mut s = support::sandbox(ID);
        let server = fake(&s, 200, response("ENG-123", "Old title", TEAM_ID)).await;
        s.env_mut().set("LINEAR_API_KEY", "linear-test-key");
        s.env_mut().set(
            "AWMAN_TEST_LINEAR_API_URL",
            format!("{}/graphql", server.uri()),
        );
        let session = session(&s, "linear");
        let git = Arc::new(GitEngine::with_env(session.env().clone()));
        let resolver = WorkItemResolver::new(session.clone(), git.clone());
        let mut sink = super::Sink::default();
        let first = resolver
            .resolve(Some("ENG-123"), &mut sink)
            .await
            .unwrap()
            .unwrap();
        let prepared = prepare_work_item_input(&first, &session).unwrap();
        let store = WorkflowStateStore::new(&session);
        let (mut engines, runtime) = engines(&s, &session);
        engines.agent_engine = Arc::new(
            AgentEngine::new(engines.overlay_engine.clone(), runtime.clone())
                .with_lease_workspace_scope(session.git_root().to_path_buf()),
        );
        engines.lease_workflow_review = Some(Arc::new(
            awman::command::worker::policy::LeaseWorkflowReview::foreground(),
        ));
        let output = execute(&session, &engines, "ENG-123", "static").await;
        assert_eq!(runtime.prompts.lock().unwrap().len(), 1, "{output}");
        let state = store
            .load_for_key(Some(&first.key), "Linear fixture")
            .unwrap()
            .expect("command saved workflow state");
        let saved_path = store
            .state_path_for_key(Some(&first.key), "Linear fixture")
            .unwrap();
        let mut lifecycle = WorktreeLifecycle::plan(
            git.clone(),
            awman::command::commands::checkout_naming::CheckoutNameInputs::workflow(
                Some(&first),
                std::path::Path::new("workflow.toml"),
                Default::default(),
            )
            .single_repository(session.git_root().into()),
        )
        .unwrap();
        assert_eq!(lifecycle.branch(), "awman/ENG-123-old-title");
        lifecycle
            .allocate(&mut awman::data::message::RecordingMessageSink::new())
            .unwrap();
        let marker = lifecycle.worktree_path().join("owned-progress");
        std::fs::write(&marker, "retain me").unwrap();
        for reference in [
            "linear:ENG-123".to_string(),
            format!("linear:{ISSUE_ID}"),
            "https://linear.app/acme/issue/ENG-123/old-title/?x=y#ignored".into(),
            "linear:OPS-77".into(),
        ] {
            if reference == "linear:OPS-77" {
                server.reset().await;
                Mock::given(method("POST"))
                    .and(path("/graphql"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(response(
                        "OPS-77",
                        "Renamed title",
                        "44444444-4444-4444-8444-444444444444",
                    )))
                    .mount(&server)
                    .await;
            }
            let item = resolver
                .resolve(Some(&reference), &mut sink)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(item.key, first.key);
            let prepared = prepare_work_item_input(&item, &session).unwrap();
            let saved = store
                .load_for_key(Some(&item.key), "Linear fixture")
                .unwrap()
                .unwrap();
            assert!(
                saved.work_item_snapshot.is_none(),
                "Default resume must not persist the work-item body"
            );
            assert_eq!(
                store
                    .state_path_for_key(Some(&item.key), "Linear fixture")
                    .unwrap(),
                saved_path
            );
            prepared.context.validate_saved_identity(&saved).unwrap();
            let mut resumed = WorktreeLifecycle::plan(
                git.clone(),
                awman::command::commands::checkout_naming::CheckoutNameInputs::workflow(
                    Some(&item),
                    std::path::Path::new("workflow.toml"),
                    Default::default(),
                )
                .single_repository(session.git_root().into()),
            )
            .unwrap();
            assert_eq!(resumed.branch(), lifecycle.branch());
            assert_eq!(resumed.worktree_path(), lifecycle.worktree_path());
            let bus = EventBus::new(128);
            let mut frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
            resumed
                .prepare_with_existing(
                    &mut frontend,
                    ExistingWorktreeChoice::Explicit(ExistingWorktreeDecision::Resume),
                )
                .unwrap();
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), "retain me");
            let output = execute(&session, &engines, &reference, "static").await;
            assert!(output.contains("Resuming 'Linear fixture'"), "{output}");
            let resumed = store
                .load_for_key(Some(&item.key), "Linear fixture")
                .unwrap()
                .unwrap();
            assert_eq!(
                resumed.invocation_id, state.invocation_id,
                "aliases and team moves resume the original run"
            );
        }
        drop(prepared);
        drop(server);
        s.finish();
    }
}

#[tokio::test]
async fn linear_source_labels_and_debug_redact_metadata_url_credentials_and_query() {
    let s = support::sandbox("command::work_item_source::linear_source_labels_and_debug_redact_metadata_url_credentials_and_query");
    let w = world(&s, Some("linear"), false);
    let mut item = w
        .resolver()
        .resolve(Some("linear:ENG-123"), &mut Sink::default())
        .await
        .unwrap()
        .unwrap();
    item.issue.as_mut().unwrap().linear.as_mut().unwrap().url =
        "https://user:password@linear.app/acme/issue/ENG-123?token=SECRET#fragment".into();
    for shown in [
        item.source_label(),
        item.launch_notice(),
        format!("{item:?}"),
    ] {
        for secret in ["user:", "password", "SECRET", "fragment"] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }
}
