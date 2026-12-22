use super::super::super::launch_plan::{fixture, fixture_settings, Fixture};
use super::*;
use awman::command::commands::workflow_prerequisites::WorkflowPrerequisiteFrontend;
use awman::command::error::CommandError;
use awman::command::work_item::{
    prepare_frozen_work_item_input, review_discovered_work_item, WorkItemCandidate,
    WorkItemDiscovery, WorkItemError,
};
use awman::data::issue::{Issue, IssueSourceError};
use awman::data::prompt::Prompt;
use awman::engine::issue::{IssueSource, IssueSourceRouter};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

fn write(root: &Path, path: &str, body: &str) -> PathBuf {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
    path
}
fn local(root: &Path, name: &str) -> PathBuf {
    write(
        root,
        &format!("aspec/work-items/0042-{name}.md"),
        &format!("# {name}\n\nDO NOT DISPLAY THIS BODY"),
    )
}
fn root(f: &Fixture, slug: &str) -> PathBuf {
    f.pin
        .bindings
        .iter()
        .find(|b| b.slug.as_str() == slug)
        .unwrap()
        .host_root
        .clone()
}
fn config(root: &Path, source: &str) {
    write(
        root,
        ".awman/config.json",
        &json!({"workItems":{"source":source}}).to_string(),
    );
}
fn resolver(f: &Fixture) -> WorkItemResolver {
    WorkItemResolver::new(
        f.session.clone(),
        Arc::new(GitEngine::with_env(f.env.clone())),
    )
}
async fn candidates(f: &Fixture, reference: &str) -> Vec<WorkItemCandidate> {
    match resolver(f)
        .discover(Some(reference), &mut Sink)
        .await
        .unwrap()
    {
        WorkItemDiscovery::Unique(c) => vec![*c],
        WorkItemDiscovery::Ambiguous { candidates, .. } => candidates,
        WorkItemDiscovery::None => panic!("expected input"),
    }
}

pub(super) fn set_project_dir(f: &mut Fixture, directory: serde_json::Value) {
    let store = ProjectStore::from_env(&f.env).unwrap();
    let record = store.find(f.pin.project_id).unwrap();
    let record = store
        .update_settings(record.metadata.id, &record.revision, &mut |doc| {
            doc["workItems"]["dir"] = directory.clone();
            Ok(())
        })
        .unwrap();
    f.pin.config_revision = record.revision.clone();
    f.session.pin_project(f.pin.clone(), &record).unwrap();
}

#[tokio::test]
async fn local_directory_inherits_primary_and_project_overrides_in_both_setup_modes() {
    use awman::data::config::Layer;
    for owned in [false, true] {
        let s = support::sandbox("command::project::setup::work_items::discovery::local_directory_inherits_primary_and_project_overrides_in_both_setup_modes");
        let mut f = fixture(&s, owned, true);
        let primary = root(&f, "api");
        let default = local(&primary, "default");
        if owned {
            local(f.pin.setup_root.path(), "not-the-default");
        }
        write(&primary, "requests/0042-primary.md", "# Primary setting");
        write(&primary, "chosen/0042-project.md", "# Project setting");
        for (repo_dir, project_dir, title, layer) in [
            (None, json!(null), "default", Layer::Default),
            (
                Some("requests"),
                json!(null),
                "Primary setting",
                Layer::Repo,
            ),
            (
                Some("requests"),
                json!("chosen"),
                "Project setting",
                Layer::Project,
            ),
            (
                Some("requests"),
                json!(primary.join("chosen")),
                "Project setting",
                Layer::Project,
            ),
            (Some("requests"), json!(""), "Primary setting", Layer::Repo),
        ] {
            write(
                &primary,
                ".awman/config.json",
                &json!({"workItems":{"dir":repo_dir}}).to_string(),
            );
            set_project_dir(&mut f, project_dir);
            assert_eq!(
                f.session.effective_config().source_of("workItems.dir"),
                layer
            );
            let r = resolver(&f);
            for reference in ["42", "local:42"] {
                let item = r
                    .resolve(Some(reference), &mut Sink)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(item.title, title);
                // Explicitly selecting the effective source uses the same
                // directory as unqualified workflow discovery.
                let scope = if owned { "project" } else { "repo:api" };
                let found = candidates(&f, &format!("{scope}:{reference}")).await;
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].item.title, title);
            }
            let found = candidates(&f, "42").await;
            assert_eq!(
                found.len(),
                1,
                "selected primary directory must not be duplicated"
            );
            assert_eq!(found[0].item.title, title);
            let scoped = candidates(&f, "repo:api:42").await;
            assert_eq!(found[0].item.key, scoped[0].item.key);
            assert_eq!(found[0].source_id, scoped[0].source_id);
            let awman::command::work_item::WorkItemOrigin::Local { path } = &found[0].item.origin
            else {
                panic!("expected local item");
            };
            let by_path = candidates(&f, &format!("repo:api:{}", path.display())).await;
            assert_eq!(found[0].item.key, by_path[0].item.key);
            assert_eq!(found[0].source_id, by_path[0].source_id);
        }
        assert!(resolver(&f)
            .resolve(Some(default.to_str().unwrap()), &mut Sink)
            .await
            .is_ok());
        let outside = s.work().join("unbound-items");
        write(&outside, "0042-escape.md", "# Must not read");
        for directory in [json!(outside), json!("../unbound-items")] {
            set_project_dir(&mut f, directory);
            assert!(resolver(&f).resolve(Some("42"), &mut Sink).await.is_err());
            assert!(resolver(&f).discover(Some("42"), &mut Sink).await.is_err());
        }
    }
}

#[tokio::test]
async fn equal_numbers_and_source_kind_prefixes_are_disambiguated_for_both_setup_sources() {
    for owned in [false, true] {
        let s = support::sandbox("command::project::setup::work_items::discovery::equal_numbers_and_source_kind_prefixes_are_disambiguated_for_both_setup_sources");
        let mut f = fixture(&s, owned, false);
        if owned {
            let directory = f.pin.setup_root.path().join("aspec/work-items");
            set_project_dir(&mut f, json!(directory));
        }
        local(&root(&f, "api"), "api");
        local(&root(&f, "web"), "web");
        if owned {
            local(f.pin.setup_root.path(), "project");
        }
        for reference in ["42", "local:42"] {
            let found = candidates(&f, reference).await;
            assert_eq!(found.len(), if owned { 3 } else { 2 });
            assert_eq!(
                found[0].labels,
                if owned { vec!["project"] } else { vec!["api"] }
            );
            let keys: std::collections::HashSet<_> =
                found.iter().map(|c| c.item.key.clone()).collect();
            assert_eq!(keys.len(), found.len());
            let web = found.last().unwrap();
            assert_eq!(web.labels, ["web"]);
            assert_eq!(web.source_id, "local:@web/aspec/work-items/0042-web.md");
            assert_eq!(web.select_ref, "repo:web:local:42");
            assert!(web.item.key.starts_with("local-"));
            assert!(!web.row(0).to_string().contains("DO NOT DISPLAY"));
        }
    }
}

#[tokio::test]
async fn sole_secondary_match_is_frozen_staged_and_resume_identity_is_distinct() {
    let s = support::sandbox("command::project::setup::work_items::discovery::sole_secondary_match_is_frozen_staged_and_resume_identity_is_distinct");
    let f = fixture(&s, false, false);
    let path = local(&root(&f, "web"), "web");
    let selected = candidates(&f, "42").await.remove(0).freeze(1);
    assert!(selected
        .origin_note
        .contains("[web] aspec/work-items/0042-web.md"));
    std::fs::write(&path, "# Changed after selection").unwrap();
    let input = prepare_frozen_work_item_input(&selected, &f.session).unwrap();
    assert_eq!(
        input.container_path,
        PathBuf::from(format!("/awman/work-items/{}.md", selected.item.key))
    );
    assert!(input.overlay.is_some());
    assert_eq!(
        std::fs::read_to_string(input.private_file.as_ref().unwrap().path()).unwrap(),
        selected.item.content
    );
    assert_eq!(input.context.source_id, selected.source_id);
    let mut saved =
        awman::data::workflow_state::WorkflowState::new("test".into(), &[], String::new(), None);
    saved.work_item_key = Some(input.context.key.clone());
    saved.work_item_source_id = Some(input.context.source_id.clone());
    saved.work_item_content_hash = Some(input.context.content_hash.clone());
    input.context.validate_saved_identity(&saved).unwrap();
    let current = candidates(&f, &selected.select_ref)
        .await
        .remove(0)
        .freeze(1);
    let current = prepare_frozen_work_item_input(&current, &f.session).unwrap();
    current.context.validate_saved_identity(&saved).unwrap();
    assert_ne!(
        current.context.content_hash,
        saved.work_item_content_hash.clone().unwrap()
    );
    local(&root(&f, "api"), "api");
    let other = candidates(&f, "repo:api:42").await.remove(0).freeze(1);
    let other = prepare_frozen_work_item_input(&other, &f.session).unwrap();
    assert!(other.context.validate_saved_identity(&saved).is_err());
}

#[tokio::test]
async fn several_files_in_one_source_have_exact_selecting_paths() {
    let s=support::sandbox("command::project::setup::work_items::discovery::several_files_in_one_source_have_exact_selecting_paths");
    let f = fixture(&s, false, false);
    local(&root(&f, "web"), "one");
    local(&root(&f, "web"), "two");
    let found = candidates(&f, "42").await;
    assert_eq!(found.len(), 2);
    assert_ne!(found[0].item.key, found[1].item.key);
    for c in found {
        let again = candidates(&f, &c.select_ref).await;
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].item.key, c.item.key);
    }
}

#[tokio::test]
async fn zero_candidates_and_unknown_scopes_are_explicit() {
    let s=support::sandbox("command::project::setup::work_items::discovery::zero_candidates_and_unknown_scopes_are_explicit");
    let f = fixture(&s, false, false);
    let error = resolver(&f)
        .resolve(Some("42"), &mut Sink)
        .await
        .unwrap_err();
    assert_eq!(error.exit_code(), 4);
    assert_eq!(error.code(), "work_item_not_found");
    assert!(error.to_string().contains("api (local): not found"));
    assert!(error.to_string().contains("web (local): not found"));
    let error = resolver(&f)
        .resolve(Some("repo:gone:42"), &mut Sink)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "work_item_scope_unknown_repo");
    assert!(error.to_string().contains("api, web"));
    assert_eq!(
        resolver(&f)
            .resolve(Some("project:42"), &mut Sink)
            .await
            .unwrap_err()
            .code(),
        "work_item_not_found"
    );
    assert_eq!(
        resolver(&f)
            .resolve(Some("repo:web:42"), &mut Sink)
            .await
            .unwrap_err()
            .code(),
        "work_item_not_found"
    );
}

#[derive(Default)]
struct Review {
    answer: Option<usize>,
    asked: usize,
    messages: Vec<String>,
}
impl UserMessageSink for Review {
    fn write_message(&mut self, m: UserMessage) {
        self.messages.push(m.text)
    }
    fn replay_queued(&mut self) {}
}
impl WorkflowPrerequisiteFrontend for Review {
    fn can_ask_prerequisites(&self) -> bool {
        self.answer.is_some()
    }
    fn ask_prerequisite_work_item(&mut self, p: &Prompt<usize>) -> Result<usize, CommandError> {
        self.asked += 1;
        assert!(p.default_on_dismiss.is_none());
        assert!(!p.choices.is_empty());
        Ok(self.answer.unwrap())
    }
}
#[tokio::test]
async fn prerequisite_review_selects_snapshot_and_headless_or_check_only_refuses() {
    let s=support::sandbox("command::project::setup::work_items::discovery::prerequisite_review_selects_snapshot_and_headless_or_check_only_refuses");
    let f = fixture(&s, false, false);
    local(&root(&f, "api"), "api");
    local(&root(&f, "web"), "web");
    for (answer, check_only) in [(None, false), (Some(1), true), (Some(1), false)] {
        let mut front = Review {
            answer,
            ..Default::default()
        };
        let discovery = resolver(&f).discover(Some("42"), &mut front).await.unwrap();
        let result = review_discovered_work_item(discovery, "test", check_only, true, &mut front);
        if answer.is_some() && !check_only {
            let frozen = result.unwrap().unwrap();
            assert_eq!(frozen.item.title, "web");
            assert_eq!(frozen.chosen_from, 2);
            assert_eq!(front.asked, 1);
        } else {
            let CommandError::WorkItem(e) = result.unwrap_err() else {
                panic!("work item error")
            };
            assert_eq!(e.code(), "work_item_ambiguous");
            assert_eq!(front.asked, 0);
        }
    }
}

struct Spy {
    calls: AtomicUsize,
    fail: bool,
}
impl IssueSource for Spy {
    fn provider_name(&self) -> &str {
        "github"
    }
    fn provider_prefix(&self) -> &str {
        ""
    }
    fn issue_identifier(&self, i: &Issue) -> String {
        i.id.clone()
    }
    fn fetch_issue(&self, input: &str, _: &Path) -> Result<Issue, IssueSourceError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(IssueSourceError::ProviderError {
                provider: "github".into(),
                detail: "BODY https://u:password@tracker/x?token=SECRET".into(),
            });
        }
        let (repo, n) = input.split_once('#').unwrap_or(("acme/api", input));
        Ok(Issue {
            source_id: format!("https://github.com/{repo}/issues/{n}"),
            id: n.into(),
            number: n.parse().ok(),
            title: "Remote title".into(),
            body: "DO NOT DISPLAY REMOTE BODY".into(),
            provider: "github".into(),
            linear: None,
        })
    }
}
fn remote_resolver(f: &Fixture, fail: bool) -> (WorkItemResolver, Arc<Spy>) {
    let spy = Arc::new(Spy {
        calls: AtomicUsize::new(0),
        fail,
    });
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let router = IssueSourceRouter::with_sources(
        git.clone(),
        &f.env,
        &Default::default(),
        spy.clone(),
        Default::default(),
    )
    .unwrap();
    (
        WorkItemResolver::with_router(f.session.clone(), git, Arc::new(router)),
        spy,
    )
}
fn origin(s: &TestSandbox, f: &Fixture, slug: &str, repo: &str) {
    s.command("git")
        .args([
            "-C",
            root(f, slug).to_str().unwrap(),
            "remote",
            "add",
            "origin",
            &format!("https://github.com/{repo}.git"),
        ])
        .run();
}
#[tokio::test]
async fn mixed_local_remote_lookup_and_provider_failures_never_select_partial_results() {
    let s=support::sandbox("command::project::setup::work_items::discovery::mixed_local_remote_lookup_and_provider_failures_never_select_partial_results");
    let f = fixture(&s, false, false);
    local(&root(&f, "api"), "api");
    config(&root(&f, "web"), "github");
    origin(&s, &f, "web", "acme/web");
    let (resolver, spy) = remote_resolver(&f, false);
    let WorkItemDiscovery::Ambiguous { candidates, .. } =
        resolver.discover(Some("42"), &mut Sink).await.unwrap()
    else {
        panic!("ambiguity")
    };
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[1].kind, "github");
    assert_eq!(spy.calls.load(Ordering::SeqCst), 1);
    let (resolver, _) = remote_resolver(&f, true);
    let e = resolver.resolve(Some("42"), &mut Sink).await.unwrap_err();
    assert_eq!(e.exit_code(), 1);
    assert_eq!(e.code(), "work_item_lookup_failed");
    assert!(e.to_string().contains("matches in api were not used"));
    for secret in ["password", "SECRET", "BODY"] {
        assert!(!e.to_string().contains(secret));
    }
    // Scoping avoids the failed sibling entirely.
    assert!(matches!(
        resolver
            .discover(Some("repo:api:42"), &mut Sink)
            .await
            .unwrap(),
        WorkItemDiscovery::Unique(_)
    ));
}
#[tokio::test]
async fn github_kind_prefixes_lookup_every_origin_and_explicit_repository_fetches_once() {
    let s=support::sandbox("command::project::setup::work_items::discovery::github_kind_prefixes_lookup_every_origin_and_explicit_repository_fetches_once");
    let f = fixture(&s, false, false);
    origin(&s, &f, "api", "acme/api");
    origin(&s, &f, "web", "acme/web");
    for reference in ["#42", "github:42"] {
        let (resolver, spy) = remote_resolver(&f, false);
        let WorkItemDiscovery::Ambiguous { candidates, .. } =
            resolver.discover(Some(reference), &mut Sink).await.unwrap()
        else {
            panic!("ambiguity")
        };
        assert_eq!(candidates.len(), 2);
        assert_eq!(spy.calls.load(Ordering::SeqCst), 2);
    }
    for reference in ["acme/web#42", "https://github.com/acme/web/issues/42"] {
        let (resolver, spy) = remote_resolver(&f, false);
        let WorkItemDiscovery::Unique(c) =
            resolver.discover(Some(reference), &mut Sink).await.unwrap()
        else {
            panic!("unique")
        };
        assert_eq!(c.labels, ["web"]);
        assert_eq!(spy.calls.load(Ordering::SeqCst), 1);
    }
}
#[tokio::test]
async fn canonical_remote_deduplication_preserves_every_source_label() {
    let s=support::sandbox("command::project::setup::work_items::discovery::canonical_remote_deduplication_preserves_every_source_label");
    let f = fixture(&s, true, false);
    origin(&s, &f, "api", "Acme/Same");
    origin(&s, &f, "web", "acme/same");
    let (resolver, spy) = remote_resolver(&f, false);
    let WorkItemDiscovery::Unique(c) = resolver.discover(Some("#42"), &mut Sink).await.unwrap()
    else {
        panic!("one canonical issue")
    };
    assert_eq!(c.labels, ["project", "api", "web"]);
    assert_eq!(spy.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn local_kind_override_invalid_configs_and_escaped_directories() {
    let s=support::sandbox("command::project::setup::work_items::discovery::local_kind_override_invalid_configs_and_escaped_directories");
    let f = fixture(&s, false, false);
    config(&root(&f, "web"), "github");
    local(&root(&f, "web"), "web");
    assert_eq!(candidates(&f, "local:42").await.len(), 1);
    config(&root(&f, "web"), "invalid-secret");
    let e = resolver(&f)
        .resolve(Some("42"), &mut Sink)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "work_item_lookup_failed");
    assert!(!e.to_string().contains("invalid-secret"));
    write(
        &root(&f, "web"),
        ".awman/config.json",
        r#"{"workItems":{"dir":"../missing","source":"local"}}"#,
    );
    assert_eq!(
        resolver(&f)
            .resolve(Some("42"), &mut Sink)
            .await
            .unwrap_err()
            .code(),
        "work_item_lookup_failed"
    );
    // GitHub-kind references use configured issue repositories or origins.
    let (remote, _) = remote_resolver(&f, false);
    assert_eq!(
        remote
            .resolve(Some("#42"), &mut Sink)
            .await
            .unwrap_err()
            .code(),
        "work_item_no_remote"
    );
}

#[tokio::test]
async fn noninteractive_static_and_dynamic_ambiguity_fail_before_any_allocation() {
    use awman::command::commands::{
        exec_workflow::{ExecWorkflowCommand, ExecWorkflowCommandFlags},
        Command,
    };
    for owned in [false, true] {
        for dynamic in [false, true] {
            let s=support::sandbox("command::project::setup::work_items::discovery::noninteractive_static_and_dynamic_ambiguity_fail_before_any_allocation");
            let mut f = fixture(&s, owned, false);
            local(&root(&f, "api"), "api");
            local(&root(&f, "web"), "web");
            let (engines, rt) = project_engines(&s, &mut f);
            let flags = ExecWorkflowCommandFlags {
                workflow: if dynamic {
                    None
                } else {
                    Some(s.work().join("not-even-loaded.toml"))
                },
                work_item: Some("42".into()),
                non_interactive: true,
                plan: false,
                allow_docker: false,
                worktree: true,
                yolo: false,
                yolo_authorized: false,
                auto: false,
                auto_explicit: false,
                agent: Some("codex".into()),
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
                prerequisites: Box::default(),
                stored_prerequisite_policy: None,
                overlay_source: awman::data::config::overlays::OverlaySource::Cli,
            };
            let bus = EventBus::new(64);
            let front = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
            let error = ExecWorkflowCommand::new(flags, engines, f.session.clone())
                .run_with_frontend(Box::new(front))
                .await
                .unwrap_err();
            let CommandError::WorkItem(error) = error else {
                panic!("expected work-item error: {error}")
            };
            assert_eq!(error.code(), "work_item_ambiguous");
            assert!(error
                .to_string()
                .contains(if owned { "[project, api]" } else { "[api]" }));
            assert!(error.to_string().contains("[web]"));
            assert!(rt.builds.lock().unwrap().is_empty());
            assert!(rt.launches.lock().unwrap().is_empty());
            assert_eq!(rt.image_probes.load(Ordering::SeqCst), 0);
            for b in &f.pin.bindings {
                assert!(!b.host_root.join(".git/worktrees").exists());
            }
            assert!(!s.awman_home().join("tmp/work-items").exists());
        }
    }
}

#[tokio::test]
async fn default_hash_reference_keeps_primary_origin_and_scopes_are_refused() {
    let s=support::sandbox("command::project::setup::work_items::discovery::default_hash_reference_keeps_primary_origin_and_scopes_are_refused");
    let f = fixture(&s, false, false);
    origin(&s, &f, "api", "acme/api");
    origin(&s, &f, "web", "acme/web");
    let mut session = Session::open_at_git_root(
        root(&f, "api"),
        root(&f, "api"),
        SessionOpenOptions {
            env: Some(f.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    session.reload_config().unwrap();
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let spy = Arc::new(Spy {
        calls: AtomicUsize::new(0),
        fail: false,
    });
    let router = IssueSourceRouter::with_sources(
        git.clone(),
        &f.env,
        &Default::default(),
        spy.clone(),
        Default::default(),
    )
    .unwrap();
    let resolver = WorkItemResolver::with_router(session, git, Arc::new(router));
    let WorkItemDiscovery::Unique(c) = resolver.discover(Some("#42"), &mut Sink).await.unwrap()
    else {
        panic!("primary issue")
    };
    assert_eq!(c.source_id, "https://github.com/acme/api/issues/42");
    assert!(c.labels.is_empty());
    assert_eq!(spy.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        resolver
            .resolve(Some("repo:web:42"), &mut Sink)
            .await
            .unwrap_err()
            .code(),
        "work_item_scope_unsupported"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn local_paths_are_confined_and_symlink_files_and_directories_are_refused() {
    use std::os::unix::fs::symlink;
    let s=support::sandbox("command::project::setup::work_items::discovery::local_paths_are_confined_and_symlink_files_and_directories_are_refused");
    let f = fixture(&s, true, false);
    let web = root(&f, "web");
    let path = local(&web, "web");
    let found = candidates(&f, path.to_str().unwrap()).await;
    assert_eq!(found[0].labels, ["web"]);
    let outside = write(&s.work(), "outside.md", "# PRIVATE OUTSIDE BODY");
    let e = resolver(&f)
        .resolve(Some(outside.to_str().unwrap()), &mut Sink)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "work_item_outside_checkout");
    assert!(!e.to_string().contains("PRIVATE"));
    let link = web.join("aspec/work-items/0042-link.md");
    symlink(&path, &link).unwrap();
    assert_eq!(
        resolver(&f)
            .resolve(Some("local:42"), &mut Sink)
            .await
            .unwrap_err()
            .code(),
        "work_item_lookup_failed"
    );
    std::fs::remove_file(&link).unwrap();
    std::fs::rename(web.join("aspec/work-items"), web.join("items")).unwrap();
    symlink(web.join("items"), web.join("aspec/work-items")).unwrap();
    assert_eq!(
        resolver(&f)
            .resolve(Some("local:42"), &mut Sink)
            .await
            .unwrap_err()
            .code(),
        "work_item_lookup_failed"
    );
    let file = web.join("items/0042-web.md");
    std::fs::remove_file(&file).unwrap();
    symlink(&outside, &file).unwrap();
    assert!(resolver(&f)
        .discover(Some(file.to_str().unwrap()), &mut Sink)
        .await
        .is_err());
}

#[test]
fn scoped_grammar_refuses_empty_nested_and_unsupported_scopes() {
    use awman::data::work_item_ref::{ScopedWorkItemRef, WorkItemRef};
    for reference in [
        "repo::42",
        "repo:web:",
        "project:",
        "repo:web:project:42",
        "project:repo:web:42",
        "Project:REPO:web:42",
        "REPO:web:Project:42",
    ] {
        assert!(ScopedWorkItemRef::parse(reference).is_err(), "{reference}");
    }
    for reference in ["repo:web:42", "project:42", "Repo:web:42", "PROJECT:42"] {
        assert!(WorkItemRef::parse(reference).is_err());
        assert!(ScopedWorkItemRef::parse(reference).is_ok());
    }
}

struct HttpSpy;
impl IssueSource for HttpSpy {
    fn provider_name(&self) -> &str {
        "http:tracker"
    }
    fn provider_prefix(&self) -> &str {
        ""
    }
    fn issue_identifier(&self, i: &Issue) -> String {
        i.id.clone()
    }
    fn fetch_issue(&self, input: &str, _: &Path) -> Result<Issue, IssueSourceError> {
        Ok(Issue {
            source_id: input.into(),
            id: "42".into(),
            number: None,
            title: "Tracker [HTTPS://u:password@tracker.example/x?token=SECRET]".into(),
            body: "DO NOT DISPLAY HTTP BODY".into(),
            provider: "http:tracker".into(),
            linear: None,
        })
    }
}

#[tokio::test]
async fn tied_http_providers_are_chosen_before_fetch_and_scopes_select_their_provider() {
    use awman::data::config::work_items::WorkItemProviderConfig;
    let s = support::sandbox("command::project::setup::work_items::discovery::tied_http_providers_are_chosen_before_fetch_and_scopes_select_their_provider");
    let mut f = fixture(&s, false, false);
    let definition = json!({"baseUrl":"https://tracker.example/items","tokenEnv":"TRACKER_TOKEN"});
    ConfigTree::new()
        .global(json!({"workItems":{"providers":{"other":definition,"tracker":definition}}}))
        .write(&s, None);
    f.session.reload_config().unwrap();
    config(&root(&f, "web"), "http:tracker");
    let provider: WorkItemProviderConfig = serde_json::from_value(definition).unwrap();
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let router = IssueSourceRouter::with_sources(
        git.clone(),
        &f.env,
        &[
            ("other".into(), provider.clone()),
            ("tracker".into(), provider),
        ]
        .into(),
        Arc::new(Spy {
            calls: AtomicUsize::new(0),
            fail: false,
        }),
        [
            ("other".into(), Arc::new(HttpSpy) as Arc<dyn IssueSource>),
            ("tracker".into(), Arc::new(HttpSpy) as Arc<dyn IssueSource>),
        ]
        .into(),
    )
    .unwrap();
    let r = WorkItemResolver::with_router(f.session.clone(), git, Arc::new(router));
    for check in [true, false] {
        let mut front = Review {
            answer: Some(1),
            ..Default::default()
        };
        let result = r
            .discover_for_workflow(Some("https://tracker.example/items/42"), check, &mut front)
            .await;
        if check {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("ambiguous work item providers"));
            assert_eq!(front.asked, 0);
            assert!(front
                .messages
                .join("\n")
                .contains("http:tracker:https://tracker.example/items/42"));
        } else {
            let WorkItemDiscovery::Unique(c) = result.unwrap() else {
                panic!("selected provider");
            };
            assert_eq!(c.kind, "http:tracker");
            assert_eq!(front.asked, 1);
        }
    }
    let WorkItemDiscovery::Unique(c) = r
        .discover(Some("repo:web:https://tracker.example/items/42"), &mut Sink)
        .await
        .unwrap()
    else {
        panic!("scope selects provider");
    };
    assert_eq!(c.labels, ["web"]);
    assert!(r
        .discover(Some("http:tracker:https://outside.example/42"), &mut Sink)
        .await
        .is_err());
    let mut front = Review {
        answer: Some(1),
        ..Default::default()
    };
    let error = r
        .discover_for_workflow(
            Some("repo:api:https://tracker.example/items/42"),
            false,
            &mut front,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CommandError::WorkItem(WorkItemError::ScopeMismatch { .. })
    ));
    assert_eq!(
        front.asked, 0,
        "provider review cannot discard an incompatible repository scope"
    );
}

#[tokio::test]
async fn scoped_linear_references_follow_the_configured_source() {
    struct Linear;
    impl IssueSource for Linear {
        fn provider_name(&self) -> &str {
            "linear"
        }
        fn provider_prefix(&self) -> &str {
            ""
        }
        fn issue_identifier(&self, i: &Issue) -> String {
            i.id.clone()
        }
        fn fetch_issue(&self, _: &str, _: &Path) -> Result<Issue, IssueSourceError> {
            let workspace = "1a2b3c4d-0000-4000-8000-abcdefabcdef";
            let id = "9cfb482a-81e3-4154-b5b9-2c805e70a02d";
            Ok(Issue {
                source_id: awman::data::work_item_ref::linear_source_id(workspace, id),
                id: id.into(),
                number: None,
                title: "Linear item".into(),
                body: "body".into(),
                provider: "linear".into(),
                linear: Some(Box::new(awman::data::issue::LinearIssueMeta {
                    issue_id: id.into(),
                    identifier: "ENG-42".into(),
                    workspace_id: workspace.into(),
                    workspace_slug: "acme".into(),
                    team_id: "5e1f0000-0000-4000-8000-000000000001".into(),
                    team_key: "ENG".into(),
                    url: "https://linear.app/acme/issue/ENG-42".into(),
                })),
            })
        }
    }
    let s = support::sandbox("command::project::setup::work_items::discovery::scoped_linear_references_follow_the_configured_source");
    let f = fixture(&s, true, false);
    config(&root(&f, "web"), "linear");
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let router = IssueSourceRouter::with_sources(
        git.clone(),
        &f.env,
        &Default::default(),
        Arc::new(Spy {
            calls: AtomicUsize::new(0),
            fail: false,
        }),
        Default::default(),
    )
    .unwrap()
    .with_linear_source(Arc::new(Linear), None);
    let r = WorkItemResolver::with_router(f.session.clone(), git, Arc::new(router));
    for reference in [
        "repo:web:linear:ENG-42",
        "repo:web:https://linear.app/acme/issue/ENG-42",
        "repo:web:ENG-42",
    ] {
        let item = r
            .resolve(Some(reference), &mut Sink)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.title, "Linear item");
    }
    assert_eq!(
        r.resolve(Some("repo:api:linear:ENG-42"), &mut Sink)
            .await
            .unwrap_err()
            .code(),
        "work_item_scope_mismatch"
    );
}

#[test]
fn workflow_file_collisions_use_prerequisite_review_and_exact_paths_bypass_it() {
    use awman::command::commands::workflow_prerequisites::resolve_workflow_file;
    let s = support::sandbox("command::project::setup::work_items::discovery::workflow_file_collisions_use_prerequisite_review_and_exact_paths_bypass_it");
    let f = fixture(&s, true, false);
    let cwd = write(f.session.working_dir(), "release.toml", "cwd");
    let setup = write(
        f.pin.setup_root.path(),
        ".awman/workflows/release.toml",
        "setup",
    );
    let mut front = Review {
        answer: Some(1),
        ..Default::default()
    };
    assert!(matches!(
        resolve_workflow_file(&f.session, Path::new("release.toml"), true, &mut front),
        Err(CommandError::AmbiguousWorkflowFile { .. })
    ));
    assert_eq!(front.asked, 0);
    assert_eq!(
        resolve_workflow_file(&f.session, Path::new("release.toml"), false, &mut front).unwrap(),
        setup.canonicalize().unwrap()
    );
    assert_eq!(front.asked, 1);
    assert_eq!(
        resolve_workflow_file(&f.session, Path::new("./release.toml"), false, &mut front).unwrap(),
        cwd.canonicalize().unwrap()
    );
    assert_eq!(front.asked, 1);
}
#[tokio::test]
async fn configured_http_and_explicit_urls_use_trusted_provider_without_leaking_secrets() {
    use awman::data::config::work_items::WorkItemProviderConfig;
    let s=support::sandbox("command::project::setup::work_items::discovery::configured_http_and_explicit_urls_use_trusted_provider_without_leaking_secrets");
    let mut f = fixture(&s, false, false);
    ConfigTree::new().global(json!({"workItems":{"providers":{"tracker":{"baseUrl":"https://tracker.example/items","tokenEnv":"TRACKER_TOKEN"}}}})).write(&s, None);
    f.session.reload_config().unwrap();
    config(&root(&f, "web"), "http:tracker");
    local(&root(&f, "api"), "api");
    let providers = [(
        "tracker".into(),
        WorkItemProviderConfig {
            base_url: "https://tracker.example/items".into(),
            token_env: "TRACKER_TOKEN".into(),
        },
    )]
    .into();
    let github = Arc::new(Spy {
        calls: AtomicUsize::new(0),
        fail: false,
    });
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let http: Arc<dyn IssueSource> = Arc::new(HttpSpy);
    let router = IssueSourceRouter::with_sources(
        git.clone(),
        &f.env,
        &providers,
        github,
        [("tracker".into(), http)].into(),
    )
    .unwrap();
    let resolver = WorkItemResolver::with_router(f.session.clone(), git, Arc::new(router));
    let WorkItemDiscovery::Ambiguous { candidates, .. } =
        resolver.discover(Some("42"), &mut Sink).await.unwrap()
    else {
        panic!("local and http")
    };
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[1].labels, ["web"]);
    assert_eq!(candidates[1].kind, "http:tracker");
    for reference in [
        "http:tracker:42",
        "repo:web:http:tracker:42",
        "repo:web:https://tracker.example/items/42",
        "http:tracker:https://tracker.example/items/42",
        "https://tracker.example/items/42?token=SECRET#fragment",
    ] {
        let WorkItemDiscovery::Unique(c) =
            resolver.discover(Some(reference), &mut Sink).await.unwrap()
        else {
            panic!("explicit http")
        };
        let frozen = c.freeze(1);
        let debug = format!("{frozen:?}");
        let input = prepare_frozen_work_item_input(&frozen, &f.session).unwrap();
        for shown in [
            frozen.origin_note,
            frozen.select_ref,
            debug,
            input.context.source_id,
        ] {
            for secret in ["password", "SECRET", "HTTP BODY"] {
                assert!(!shown.contains(secret), "{shown}");
            }
        }
    }
    let e = resolver
        .discover(
            Some("https://user:password@tracker.example/items/42?token=SECRET"),
            &mut Sink,
        )
        .await
        .unwrap_err();
    for secret in ["user:", "password", "SECRET"] {
        assert!(!e.to_string().contains(secret));
    }
}

#[tokio::test]
async fn incomplete_lookup_can_be_reviewed_but_never_implicitly_selected() {
    let s = support::sandbox("command::project::setup::work_items::discovery::incomplete_lookup_can_be_reviewed_but_never_implicitly_selected");
    let f = fixture(&s, true, false);
    local(&root(&f, "api"), "verified");
    config(&root(&f, "web"), "github");
    origin(&s, &f, "web", "acme/web");
    let (r, _) = remote_resolver(&f, true);
    for check in [true, false] {
        let mut front = Review {
            answer: Some(0),
            ..Default::default()
        };
        let discovery = r.discover(Some("42"), &mut Sink).await.unwrap();
        let WorkItemDiscovery::Ambiguous { unavailable, .. } = &discovery else {
            panic!("must review incomplete lookup");
        };
        assert_eq!(unavailable[0].0, "web");
        let chosen = review_discovered_work_item(discovery, "shop", check, true, &mut front);
        if check {
            assert!(chosen.unwrap_err().to_string().contains("web"));
            assert_eq!(front.asked, 0);
        } else {
            assert_eq!(chosen.unwrap().unwrap().item.title, "verified");
            assert_eq!(front.asked, 1);
        }
    }
}

#[tokio::test]
async fn repository_path_scope_stays_bound_when_project_directory_is_elsewhere() {
    let s = support::sandbox("command::project::setup::work_items::discovery::repository_path_scope_stays_bound_when_project_directory_is_elsewhere");
    let mut f = fixture(&s, false, false);
    let project_dir = awman::data::project::ProjectStore::from_env(&f.env)
        .unwrap()
        .find(f.pin.project_id)
        .unwrap()
        .config_path
        .parent()
        .unwrap()
        .to_path_buf();
    local(&root(&f, "api"), "primary");
    local(&project_dir, "project");
    set_project_dir(&mut f, json!(project_dir.join("aspec/work-items")));
    assert_eq!(
        candidates(&f, "repo:api:./aspec/work-items/0042-primary.md").await[0]
            .item
            .title,
        "primary"
    );
    assert_eq!(candidates(&f, "project:42").await[0].item.title, "project");
    assert_eq!(candidates(&f, "42").await.len(), 2);
}

#[test]
fn prerequisite_choices_page_without_losing_candidates() {
    use awman::command::commands::workflow_prerequisites::select_prerequisite;
    struct Pages {
        asked: usize,
    }
    impl UserMessageSink for Pages {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    impl WorkflowPrerequisiteFrontend for Pages {
        fn can_ask_prerequisites(&self) -> bool {
            true
        }
        fn ask_prerequisite_work_item(&mut self, p: &Prompt<usize>) -> Result<usize, CommandError> {
            self.asked += 1;
            let key = if self.asked == 1 { 'n' } else { '3' };
            Ok(p.choices.iter().find(|c| c.key == key).unwrap().value)
        }
    }
    let labels = (0..12).map(|i| format!("item {i}")).collect::<Vec<_>>();
    let mut frontend = Pages { asked: 0 };
    assert_eq!(
        select_prerequisite("Choose item", "", &labels, &mut frontend).unwrap(),
        9
    );
    assert_eq!(frontend.asked, 2);
}

#[tokio::test]
async fn inline_api_and_legacy_lease_inputs_bypass_project_lookup() {
    use awman::data::work_item::StagedInlineWorkItem;
    let s=support::sandbox("command::project::setup::work_items::discovery::inline_api_and_legacy_lease_inputs_bypass_project_lookup");
    let mut f = fixture(&s, true, false);
    local(&root(&f, "api"), "api");
    local(&root(&f, "web"), "web");
    config(&root(&f, "web"), "invalid-source");
    let body = write(&s.work(), "staged/body.md", "Supplied request body");
    let inline = StagedInlineWorkItem {
        source_id: "inline:request:one".into(),
        title: "API item".into(),
        body_path: body.clone(),
    };
    let inline_resolver = resolver(&f).with_inline(inline);
    let WorkItemDiscovery::Unique(c) = inline_resolver.discover(None, &mut Sink).await.unwrap()
    else {
        panic!("inline")
    };
    assert!(c.item.is_inline());
    assert_eq!(c.item.title, "API item");
    assert!(c.labels.is_empty());
    let frozen = c.freeze(1);
    let input = prepare_frozen_work_item_input(&frozen, &f.session).unwrap();
    assert!(input.overlay.is_some());
    assert_eq!(
        inline_resolver
            .resolve(Some("42"), &mut Sink)
            .await
            .unwrap_err()
            .code(),
        "inline_work_item_conflict"
    );
    f.session.set_inline_work_item(body);
    let WorkItemDiscovery::Unique(c) = resolver(&f).discover(Some("42"), &mut Sink).await.unwrap()
    else {
        panic!("legacy inline")
    };
    assert_eq!(c.item.content, "Supplied request body");
}

#[tokio::test]
async fn sibling_sources_use_only_their_work_item_keys_over_global_defaults() {
    use awman::data::config::{work_items::WorkItemSource, ConfigOverrides};
    let s=support::sandbox("command::project::setup::work_items::discovery::sibling_sources_use_only_their_work_item_keys_over_global_defaults");
    let mut f = fixture(&s, false, false);
    ConfigTree::new()
        .global(json!({"workItems":{"source":"local","dir":"global-items"}}))
        .write(&s, None);
    f.session.reload_config().unwrap();
    f.session
        .add_overrides(ConfigOverrides::new(vec![
            ("workItems.source".into(), json!("github")),
            ("workItems.dir".into(), json!("effective-items")),
        ]))
        .unwrap();
    write(
        &root(&f, "web"),
        ".awman/config.json",
        r#"{"agents":{"default":"claude"},"workItems":{"dir":"sibling-items"}}"#,
    );
    let before = f.session.effective_config().config().clone();
    let sources = resolver(&f).sources().unwrap();
    assert_eq!(sources[0].kind, Ok(WorkItemSource::Github));
    assert_eq!(sources[1].kind, Ok(WorkItemSource::Local));
    assert_eq!(sources[1].local_dir, root(&f, "web").join("sibling-items"));
    assert_eq!(f.session.effective_config().config(), &before);
}

struct Missing;
impl IssueSource for Missing {
    fn provider_name(&self) -> &str {
        "github"
    }
    fn provider_prefix(&self) -> &str {
        ""
    }
    fn issue_identifier(&self, i: &Issue) -> String {
        i.id.clone()
    }
    fn fetch_issue(&self, input: &str, _: &Path) -> Result<Issue, IssueSourceError> {
        Err(IssueSourceError::NotFound {
            provider: "github".into(),
            source_id: input.into(),
        })
    }
}
#[tokio::test]
async fn provider_not_found_never_makes_another_source_a_silent_unique_match() {
    let s=support::sandbox("command::project::setup::work_items::discovery::provider_not_found_never_makes_another_source_a_silent_unique_match");
    let f = fixture(&s, false, false);
    config(&root(&f, "web"), "github");
    origin(&s, &f, "web", "acme/web");
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let router = IssueSourceRouter::with_sources(
        git.clone(),
        &f.env,
        &Default::default(),
        Arc::new(Missing),
        Default::default(),
    )
    .unwrap();
    let resolver = WorkItemResolver::with_router(f.session.clone(), git, Arc::new(router));
    // With no other match, "not found" is an ordinary miss.
    let e = resolver.resolve(Some("42"), &mut Sink).await.unwrap_err();
    assert_eq!(e.code(), "work_item_not_found");
    // A provider 404 also means "no access", so it cannot confirm that
    // api's local 0042 is the only candidate.
    local(&root(&f, "api"), "api");
    let e = resolver.resolve(Some("42"), &mut Sink).await.unwrap_err();
    assert_eq!(e.code(), "work_item_lookup_failed");
    assert_eq!(e.exit_code(), 1);
    assert!(
        e.to_string().contains("matches in api were not used"),
        "{e}"
    );
    assert!(
        e.to_string().contains("web: provider reported not found"),
        "{e}"
    );
    let WorkItemDiscovery::Unique(c) = resolver
        .discover(Some("repo:api:42"), &mut Sink)
        .await
        .unwrap()
    else {
        panic!("scoped local match")
    };
    assert_eq!(c.labels, ["api"]);
    assert_eq!(
        resolver
            .resolve(Some("acme/web#42"), &mut Sink)
            .await
            .unwrap_err()
            .exit_code(),
        4
    );
}

#[tokio::test]
async fn check_prerequisites_reports_the_selected_source_without_allocating_a_worktree() {
    use awman::command::commands::{
        exec_workflow::{ExecWorkflowCommand, ExecWorkflowCommandFlags},
        Command,
    };
    use awman::data::config::flags::PrerequisiteFlags;
    for owned in [false, true] {
        let s=support::sandbox("command::project::setup::work_items::discovery::check_prerequisites_reports_the_selected_source_without_allocating_a_worktree");
        let mut f = fixture(&s, owned, false);
        local(&root(&f, "web"), "web");
        let path = write(
            &s.work(),
            "wf.toml",
            "[[step]]\nname = 'one'\nprompt = '{{work_item_content}}'\n",
        );
        let (engines, rt) = project_engines(&s, &mut f);
        let flags = ExecWorkflowCommandFlags {
            workflow: Some(path),
            work_item: Some("42".into()),
            non_interactive: true,
            plan: false,
            allow_docker: false,
            worktree: true,
            yolo: false,
            yolo_authorized: false,
            auto: false,
            auto_explicit: false,
            agent: Some("codex".into()),
            model: None,
            launch_mode: None,
            overlay: vec![],
            agent_flags: None,
            max_concurrent: None,
            dynamic: false,
            leader: None,
            on_dirty_merge_target: None,
            on_merge_failure: None,
            on_existing_worktree: None,
            prerequisites: Box::new(PrerequisiteFlags {
                check_only: true,
                ..Default::default()
            }),
            stored_prerequisite_policy: None,
            overlay_source: awman::data::config::overlays::OverlaySource::Cli,
        };
        let bus = EventBus::new(128);
        let result = ExecWorkflowCommand::new(flags, engines, f.session.clone())
            .run_with_frontend(Box::new(ApiDispatchFrontend::new(
                "exec workflow",
                &[],
                bus.sender(),
            )))
            .await
            .unwrap();
        assert!(result
            .prerequisites
            .unwrap()
            .notes
            .iter()
            .any(|line| line.contains("Work item: [web] aspec/work-items/0042-web.md")));
        assert!(!result.worktree_used);
        assert!(rt.builds.lock().unwrap().is_empty());
        assert!(rt.launches.lock().unwrap().is_empty());
        assert!(!s.awman_home().join("tmp/work-items").exists());
        for b in &f.pin.bindings {
            let registry = b.host_root.join(".git/worktrees");
            assert!(!registry.exists() || std::fs::read_dir(registry).unwrap().next().is_none());
        }
    }
}

#[tokio::test]
async fn effective_source_files_sharing_a_number_get_distinct_keys_and_worktree_names() {
    for owned in [false, true] {
        let s = support::sandbox("command::project::setup::work_items::discovery::effective_source_files_sharing_a_number_get_distinct_keys_and_worktree_names");
        let mut f = fixture(&s, owned, false);
        if owned {
            let directory = f.pin.setup_root.path().join("aspec/work-items");
            set_project_dir(&mut f, json!(directory));
        }
        let effective = if owned {
            f.pin.setup_root.path().to_path_buf()
        } else {
            root(&f, "api")
        };
        local(&effective, "a");
        let single = candidates(&f, "42").await;
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].item.key, "0042");
        // The one numbered file keeps its numeric identity when named by path.
        let scope = if owned { "project:" } else { "repo:api:" };
        let by_path = candidates(&f, &format!("{scope}./aspec/work-items/0042-a.md")).await;
        assert_eq!(by_path[0].item.key, "0042");
        local(&effective, "b");
        let found = candidates(&f, "42").await;
        assert_eq!(found.len(), 2);
        assert_ne!(found[0].item.key, found[1].item.key);
        for c in &found {
            assert!(c.item.key.starts_with("local-"), "{}", c.item.key);
        }
        let names: Vec<_> = found
            .iter()
            .map(|c| {
                awman::command::commands::checkout_naming::CheckoutNameInputs::workflow(
                    Some(&c.item),
                    Path::new("wf.toml"),
                    Default::default(),
                )
                .owner
            })
            .collect();
        assert_ne!(names[0], names[1]);
        for c in &found {
            let again = candidates(&f, &c.select_ref).await;
            assert_eq!(again.len(), 1);
            assert_eq!(again[0].item.key, c.item.key);
        }
    }
}

#[tokio::test]
async fn unreadable_origin_is_a_failed_lookup_not_absence() {
    let s = support::sandbox("command::project::setup::work_items::discovery::unreadable_origin_is_a_failed_lookup_not_absence");
    let f = fixture(&s, false, false);
    config(&root(&f, "api"), "github");
    origin(&s, &f, "api", "acme/api");
    config(&root(&f, "web"), "github");
    origin(&s, &f, "web", "acme/web");
    // A corrupt Git config makes `git config --get` fail (exit 128), which is
    // not the same as having no origin.
    let git_config = root(&f, "web").join(".git/config");
    let original = std::fs::read_to_string(&git_config).unwrap();
    let mut text = original.clone();
    text.push_str("\n[[[ not a config line\n");
    std::fs::write(&git_config, text).unwrap();
    let (resolver, _) = remote_resolver(&f, false);
    let e = resolver.resolve(Some("#42"), &mut Sink).await.unwrap_err();
    assert_eq!(e.code(), "work_item_lookup_failed");
    assert_eq!(e.exit_code(), 1);
    assert!(
        e.to_string().contains("web: cannot read origin remote"),
        "{e}"
    );
    // An origin on another host is genuinely not applicable.
    std::fs::write(&git_config, original).unwrap();
    s.command("git")
        .args([
            "-C",
            root(&f, "web").to_str().unwrap(),
            "remote",
            "set-url",
            "origin",
            "git@github-work:acme/web.git",
        ])
        .run();
    let (resolver, _) = remote_resolver(&f, false);
    let WorkItemDiscovery::Unique(c) = resolver.discover(Some("#42"), &mut Sink).await.unwrap()
    else {
        panic!("only api has a GitHub origin")
    };
    assert_eq!(c.labels, ["api"]);
}

#[tokio::test]
async fn mixed_case_scopes_and_non_numeric_bare_values_never_select_another_number() {
    let s = support::sandbox("command::project::setup::work_items::discovery::mixed_case_scopes_and_non_numeric_bare_values_never_select_another_number");
    let f = fixture(&s, false, false);
    local(&root(&f, "api"), "api");
    let WorkItemDiscovery::Unique(c) = resolver(&f)
        .discover(Some("Repo:api:42"), &mut Sink)
        .await
        .unwrap()
    else {
        panic!("scoped")
    };
    assert_eq!(c.labels, ["api"]);
    // `Repo:web:` is a scope, so web is consulted and api's 0042 is not used.
    let e = resolver(&f)
        .resolve(Some("Repo:web:42"), &mut Sink)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "work_item_not_found");
    assert!(!e.to_string().contains("api ("), "{e}");
    for reference in ["web-42", "web42"] {
        let e = resolver(&f)
            .resolve(Some(reference), &mut Sink)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 4, "{reference}: {e}");
        assert!(e.to_string().contains("local source needs a number"), "{e}");
    }
}

#[tokio::test]
async fn scoped_exact_remote_references_must_belong_to_the_scope() {
    let s = support::sandbox("command::project::setup::work_items::discovery::scoped_exact_remote_references_must_belong_to_the_scope");
    let f = fixture(&s, false, false);
    origin(&s, &f, "api", "acme/api");
    origin(&s, &f, "web", "acme/web");
    let (resolver, spy) = remote_resolver(&f, false);
    let e = resolver
        .resolve(Some("repo:api:acme/web#42"), &mut Sink)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "work_item_scope_mismatch");
    assert_eq!(e.exit_code(), 2);
    assert_eq!(spy.calls.load(Ordering::SeqCst), 0);
    let WorkItemDiscovery::Unique(c) = resolver
        .discover(Some("repo:web:acme/web#42"), &mut Sink)
        .await
        .unwrap()
    else {
        panic!("matching scope")
    };
    assert_eq!(c.labels, ["web"]);
}

#[tokio::test]
async fn lookup_failure_hints_are_valid_references() {
    let s = support::sandbox(
        "command::project::setup::work_items::discovery::lookup_failure_hints_are_valid_references",
    );
    let f = fixture(&s, false, false);
    config(&root(&f, "web"), "github");
    origin(&s, &f, "web", "acme/web");
    let (resolver, _) = remote_resolver(&f, true);
    let e = resolver.resolve(Some("42"), &mut Sink).await.unwrap_err();
    let text = e.to_string();
    assert!(
        text.contains("use repo:<slug>:42 to consult one source"),
        "{text}"
    );
    assert!(!text.contains("project:"), "{text}");
    let e = resolver
        .resolve(Some("repo:web:42"), &mut Sink)
        .await
        .unwrap_err();
    let text = e.to_string();
    assert_eq!(e.code(), "work_item_lookup_failed");
    assert!(!text.contains("repo:web:42 or"), "{text}");
    assert!(!text.contains(":repo:"), "{text}");
}

fn remote_id(c: &WorkItemCandidate) -> String {
    match &c.item.origin {
        awman::command::work_item::WorkItemOrigin::Remote { source_id, .. } => source_id.clone(),
        other => panic!("remote item expected: {other:?}"),
    }
}

#[tokio::test]
async fn project_github_repository_is_the_project_sources_default_issues_origin() {
    let s = support::sandbox("command::project::setup::work_items::discovery::project_github_repository_is_the_project_sources_default_issues_origin");
    let f = fixture_settings(
        &s,
        true,
        false,
        &[],
        Some(json!({"source": "github", "github": {"repository": "acme/tracker"}})),
    );
    origin(&s, &f, "api", "acme/api");
    origin(&s, &f, "web", "acme/web");
    let (resolver, _) = remote_resolver(&f, false);
    // Repository-less forms in the project source use the configured repository.
    for reference in ["project:#42", "project:42", "project:github:42"] {
        let WorkItemDiscovery::Unique(c) =
            resolver.discover(Some(reference), &mut Sink).await.unwrap()
        else {
            panic!("{reference}: one project candidate")
        };
        assert_eq!(c.labels, ["project"], "{reference}");
        assert!(
            remote_id(&c).contains("acme/tracker/issues/42"),
            "{reference}"
        );
    }
    // The effective primary alias shares its configured issues repository.
    let WorkItemDiscovery::Ambiguous { candidates, .. } =
        resolver.discover(Some("#42"), &mut Sink).await.unwrap()
    else {
        panic!("tracker and sibling sources")
    };
    let mut ids: Vec<_> = candidates.iter().map(remote_id).collect();
    ids.sort();
    assert!(
        ids.len() == 2 && ids[0].contains("acme/tracker/") && ids[1].contains("acme/web/"),
        "{ids:?}"
    );
    // Exact references resolve as given; the configured repository is labelled project.
    let WorkItemDiscovery::Unique(c) = resolver
        .discover(Some("acme/tracker#7"), &mut Sink)
        .await
        .unwrap()
    else {
        panic!("exact")
    };
    assert_eq!(c.labels, ["project", "api"]);
    // `new spec` creates issues in the configured repository too.
    match resolver.creation_target().await.unwrap() {
        awman::command::work_item::WorkItemCreationTarget::Remote { scope, .. } => {
            assert_eq!(scope, "github:acme/tracker")
        }
        _ => panic!("GitHub creation target"),
    }
}

#[tokio::test]
async fn without_a_project_github_repository_the_project_source_uses_the_primary_origin() {
    let s = support::sandbox("command::project::setup::work_items::discovery::without_a_project_github_repository_the_project_source_uses_the_primary_origin");
    let f = fixture_settings(&s, true, false, &[], Some(json!({"source": "github"})));
    origin(&s, &f, "api", "acme/api");
    let (resolver, _) = remote_resolver(&f, false);
    let WorkItemDiscovery::Unique(c) = resolver
        .discover(Some("project:#42"), &mut Sink)
        .await
        .unwrap()
    else {
        panic!("project candidate")
    };
    assert!(remote_id(&c).contains("acme/api/issues/42"));
}

#[test]
fn work_item_settings_are_allowed_in_all_layers_and_validate_repository_names() {
    use awman::data::config::{ConfigFile, FileKind};
    use awman::data::project::ProjectStore;
    let s = support::sandbox("command::project::setup::work_items::discovery::work_item_settings_are_allowed_in_all_layers_and_validate_repository_names");
    // All ordinary layers accept the same work-item settings in either setup mode.
    let f = fixture(&s, false, false);
    let store = ProjectStore::from_env(&f.env).unwrap();
    store
        .update_settings(f.pin.project_id, &f.pin.config_revision, &mut |doc| {
            doc["workItems"] = json!({"github": {"repository": "acme/tracker"}});
            Ok(())
        })
        .unwrap();
    let repo = json!({"workItems": {"github": {"repository": "acme/tracker"}}});
    for kind in [FileKind::Repo, FileKind::Global] {
        ConfigFile::from_value(repo.clone(), kind).unwrap();
    }
    for bad in ["acme", "acme/tracker/x", "acme/tracker#1", " acme/tracker"] {
        assert!(
            awman::data::config::work_items::parse_github_repository_setting(bad).is_err(),
            "{bad}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ambiguous_item_is_resolved_after_summary_before_credential_questions() {
    use awman::command::{
        commands::{
            exec_workflow::{ExecWorkflowCommand, ExecWorkflowCommandFlags},
            Command,
        },
        dispatch::{catalogue::CommandCatalogue, parsed_input},
        instance::{
            feeds::TabCommandFeeds,
            frontend::{DialogChannels, InstanceCommandFrontend},
        },
    };
    use awman::data::{
        dialog::{DialogRequest, DialogResponse, ReviewBody},
        workflow_prerequisites::{PrerequisiteStatus, WorkflowPrerequisite},
    };
    use awman::engine::agent_runtime::frontend::AgentIo;
    for dynamic in [false, true] {
        for cancel_summary in [false, true] {
            let s = support::sandbox("command::project::setup::work_items::discovery::ambiguous_item_is_resolved_after_summary_before_credential_questions");
            let mut f = fixture(&s, true, false);
            local(&root(&f, "api"), "api");
            local(&root(&f, "web"), "web");
            write(
                f.pin.setup_root.path(),
                ".awman/Dockerfile.codex",
                "FROM scratch\n",
            );
            let workflow = write(f.pin.setup_root.path(), ".awman/workflows/test.toml", "[[step]]\nname = 'work'\nprompt = 'work'\n[[teardown]]\ntype = 'commit_changes'\nmessage = 'test'\n");
            let (engines, rt) = project_engines(&s, &mut f);
            let flags = ExecWorkflowCommandFlags {
                workflow: (!dynamic).then_some(workflow),
                work_item: Some("42".into()),
                non_interactive: false,
                plan: false,
                allow_docker: false,
                worktree: false,
                yolo: false,
                yolo_authorized: false,
                auto: false,
                auto_explicit: false,
                agent: Some("codex".into()),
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
                prerequisites: Box::default(),
                stored_prerequisite_policy: None,
                overlay_source: awman::data::config::overlays::OverlaySource::Cli,
            };
            let (requests, requests_rx) = std::sync::mpsc::channel();
            let (responses, responses_rx) = std::sync::mpsc::channel();
            let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
            let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
            let feeds = TabCommandFeeds::new();
            let cancel = feeds.command_cancel.clone();
            let frontend = InstanceCommandFrontend::new(
                parsed_input::parse(
                    "exec workflow --dynamic --work-item 42",
                    CommandCatalogue::get(),
                )
                .unwrap(),
                DialogChannels::new(requests, responses_rx),
                AgentIo {
                    stdout: stdout.clone(),
                    stderr: stdout,
                    stdin_tx,
                    stdin_rx,
                    resize: None,
                    initial_size: None,
                },
                feeds,
            );
            let responder = std::thread::spawn(move || {
                let next = || {
                    let request = requests_rx
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .expect("prerequisite dialog");
                    let DialogRequest::Review(review) = request else {
                        panic!("unexpected dialog: {request:?}");
                    };
                    review
                };
                let summary = next();
                let ReviewBody::Prerequisites(report) = summary.body else {
                    panic!("summary must precede selection: {summary:?}");
                };
                assert_eq!(
                    report
                        .find(&WorkflowPrerequisite::WorkItemSelection)
                        .unwrap()
                        .status,
                    PrerequisiteStatus::Missing
                );
                assert!(report.find(&WorkflowPrerequisite::GitIdentity).is_some());
                responses
                    .send(if cancel_summary {
                        DialogResponse::Interrupted
                    } else {
                        DialogResponse::Char('\n')
                    })
                    .unwrap();
                if cancel_summary {
                    return;
                }
                let choice = next();
                assert!(choice.title.contains("Choose the work item"), "{choice:?}");
                responses.send(DialogResponse::Char('2')).unwrap();
                let mut identity = next();
                // A run that creates worktrees (a dynamic run implies them)
                // shows the review again once the item fixes the names, still
                // before any credential question (WI 0172).
                if let ReviewBody::Prerequisites(report) = &identity.body {
                    let naming = report.naming.as_ref().expect("names after the choice");
                    assert_eq!(naming.rows.len(), 2, "{naming:?}");
                    assert!(identity.keys.iter().any(|(k, _)| *k == 'n'));
                    responses.send(DialogResponse::Char('\n')).unwrap();
                    identity = next();
                }
                assert!(
                    identity.title.to_ascii_lowercase().contains("identity"),
                    "{identity:?}"
                );
                cancel.cancel();
            });
            let result = ExecWorkflowCommand::new(flags, engines, f.session.clone())
                .run_with_frontend(Box::new(frontend))
                .await;
            responder.join().unwrap();
            assert!(matches!(result, Err(CommandError::Aborted)), "{result:?}");
            assert!(rt.builds.lock().unwrap().is_empty());
            assert!(rt.launches.lock().unwrap().is_empty());
            for binding in &f.pin.bindings {
                let registry = binding.host_root.join(".git/worktrees");
                assert!(
                    !registry.exists() || std::fs::read_dir(registry).unwrap().next().is_none()
                );
            }
        }
    }
}
