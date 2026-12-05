//! Per-entry repository mounts (`repos`, WI 0119): one validated view per
//! workflow entry decides mounts, Git metadata, access, prompt, repository
//! contexts and working directory. Three bindings: `api` (primary), `web`,
//! `docs`.
//!
//! Sandboxes are named `command::project::workflow::mount_subsets::<test>`.
use super::super::chat_exec;
use super::super::launch_plan::{fixture_with, plan, Fixture, Runtime};
use awman::{
    command::{
        commands::{
            api_server::event_bus::EventBus,
            exec_workflow::{
                step_project_launch, step_project_view, ExecWorkflowCommand,
                ExecWorkflowCommandFlags,
            },
            launch_policy::LaunchPolicy,
            Command,
        },
        error::CommandError,
        project::launch_plan::{resolve_launch_plan, LaunchPlanRequest},
    },
    data::{
        config::{
            flags::PrerequisiteFlags,
            overlays::{ContextOverlaySpec, ContextScope, DirectorySpec, OverlayPermission},
            ConfigOverrides,
        },
        message::{UserMessage, UserMessageSink},
        project::{ProjectLaunchView, RepoCheckout, ResolvedProjectWorkspace},
        session::AgentName,
        worker::lease_images::LeaseImageBinding,
        workflow_cleanup::WorkflowCleanup,
        workflow_definition::{Workflow, WorkflowFormat},
        workspace::WorkspaceAccess,
    },
    engine::{
        agent::{AgentEngine, AgentRunOptions},
        container::options::{ContainerOption, ResolvedContainerOptions},
        git::GitEngine,
        overlay::OverlayEngine,
    },
    frontend::api::command_frontend::ApiDispatchFrontend,
};
use awman_test_support::TestSandbox;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

fn sandbox(name: &str) -> TestSandbox {
    // Sandbox names are `'static`; a handful of leaked test names is fine.
    crate::support::sandbox(Box::leak(
        format!("command::project::workflow::mount_subsets::{name}").into_boxed_str(),
    ))
}

fn three(s: &TestSandbox) -> Fixture {
    fixture_with(s, true, false, &["docs"])
}

/// The invocation plan with `docs` substituted by a linked worktree, as a
/// `--worktree` run has it: its Git common directory is then a separate
/// mount that an omitting view must drop too.
fn docs_worktree_plan(
    s: &TestSandbox,
    f: &Fixture,
) -> Result<Arc<ResolvedProjectWorkspace>, CommandError> {
    let docs = f.pin.bindings[2].clone();
    // In its own parent, so that parent contains no other repository.
    let path = s.work().join("docs-only").join("docs-run");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    f.git
        .create_worktree_logged(&docs.host_root, &path, "run-docs", &mut Sink)
        .unwrap();
    let run_checkout = path.canonicalize().unwrap();
    let checkout = RepoCheckout {
        binding: docs.id,
        original_root: docs.host_root.clone(),
        git_common_dir: f
            .git
            .validate_worktree_owner(&docs.host_root, &run_checkout)
            .unwrap(),
        run_checkout,
        branch: "run-docs".into(),
        base: None,
        created_by_run: true,
    };
    resolve_launch_plan(
        &f.session,
        &Runtime::new(true),
        &f.git,
        LaunchPlanRequest {
            access: WorkspaceAccess::ReadWrite,
            agent: Some(&AgentName::new("codex").unwrap()),
            other_guest_paths: vec![],
            checkouts: &[checkout],
        },
    )
    .map(|plan| plan.expect("named project"))
}

fn slugs() -> Vec<String> {
    vec!["api".into(), "web".into(), "docs".into()]
}

fn list(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn view(
    p: &Arc<ResolvedProjectWorkspace>,
    repo: Option<&str>,
    repos: Option<&[&str]>,
    access: WorkspaceAccess,
) -> (Option<Arc<ResolvedProjectWorkspace>>, Option<PathBuf>) {
    let repos = repos.map(list);
    step_project_view(Some(p), repo, repos.as_deref(), access).unwrap()
}

/// The agent container options the production engine builds for a view.
fn launch(
    f: &Fixture,
    plan: Option<Arc<ResolvedProjectWorkspace>>,
    cwd: Option<PathBuf>,
    directories: Vec<DirectorySpec>,
) -> Result<ResolvedContainerOptions, String> {
    let engine = AgentEngine::new(
        Arc::new(OverlayEngine::new(&f.session).unwrap()),
        Arc::new(Runtime::new(true)),
    )
    .with_read_only_workspace(plan.as_ref().is_some_and(|p| p.access().is_read_only()));
    let built = engine
        .build_options(
            &f.session,
            &AgentName::new("codex").unwrap(),
            &AgentRunOptions {
                workspace_plan: plan,
                working_dir_override: cwd,
                system_prompt: Some("WORKFLOW SENTINEL".into()),
                directory_overlays: directories,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
    ResolvedContainerOptions::resolve_in(built, &f.env).map_err(|e| e.to_string())
}

fn prompt(options: &ResolvedContainerOptions) -> &str {
    &options.system_prompt_inline.as_ref().unwrap().1
}

/// Every host path a launch mounts, for "is the omitted checkout reachable".
fn hosts(options: &ResolvedContainerOptions) -> Vec<PathBuf> {
    options
        .overlays
        .iter()
        .map(|o| o.host_path.clone())
        .collect()
}

fn label<'a>(options: &'a [ContainerOption], key: &str) -> Option<&'a str> {
    options.iter().find_map(|o| match o {
        ContainerOption::Label { key: k, value } if k == key => Some(value.as_str()),
        _ => None,
    })
}

const SCOPED: &str = r#"
[[setup]]
type = "run_shell"
command = "npm ci"
repo = "web"
repos = ["web"]

[[step]]
name = "api"
prompt = "change the API"
repos = ["api", "docs"]

[[step]]
name = "web"
prompt = "change the client"
repo = "web"
repos = ["web", "api"]
depends_on = ["api"]

[[teardown]]
type = "commit_changes"
message = "docs"
repo = "docs"
repos = ["docs"]
"#;

const SCOPED_YAML: &str = r#"
setup:
  - type: run_shell
    command: npm ci
    repo: web
    repos: [web]
steps:
  - name: api
    prompt: change the API
    repos: [api, docs]
  - name: web
    prompt: change the client
    repo: web
    repos: [web, api]
    depends_on: [api]
teardown:
  - type: commit_changes
    message: docs
    repo: docs
    repos: [docs]
"#;

#[test]
fn toml_and_yaml_parse_repos_on_step_setup_and_teardown() {
    for (content, format) in [
        (SCOPED, WorkflowFormat::Toml),
        (SCOPED_YAML, WorkflowFormat::Yaml),
    ] {
        let wf = Workflow::parse(content, format).unwrap();
        assert_eq!(wf.setup[0].repos, Some(list(&["web"])));
        assert_eq!(wf.steps[0].repos, Some(list(&["api", "docs"])));
        assert_eq!(wf.steps[1].repos, Some(list(&["web", "api"])));
        assert_eq!(wf.teardown[0].repos, Some(list(&["docs"])));
        wf.validate_repo_selectors(Some(&slugs()), Some("api"))
            .unwrap();
        let scopes = wf.repo_scopes();
        assert_eq!(
            scopes
                .iter()
                .map(|s| s.location.as_str())
                .collect::<Vec<_>>(),
            [
                "step 'api'",
                "step 'web'",
                "setup step 0",
                "teardown step 0"
            ]
        );
    }
    // A misspelt key is refused by the strict step parser, never ignored.
    let typo = SCOPED.replace("repos = [\"api\", \"docs\"]", "repo_set = [\"api\"]");
    assert!(Workflow::parse(&typo, WorkflowFormat::Toml).is_err());
    // A non-list value is refused rather than read as "all".
    let scalar = SCOPED.replace("repos = [\"api\", \"docs\"]", "repos = \"api\"");
    assert!(Workflow::parse(&scalar, WorkflowFormat::Toml).is_err());
}

#[test]
fn omitted_repos_field_mounts_everything_and_keeps_the_state_hash() {
    let s = sandbox("omitted_repos_field_mounts_everything_and_keeps_the_state_hash");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    // No `repos` (and no `repo`): the invocation plan itself, shared.
    let (full, cwd) = view(&p, None, None, WorkspaceAccess::ReadWrite);
    assert!(Arc::ptr_eq(full.as_ref().unwrap(), &p));
    assert!(cwd.is_none());
    assert!(p.omitted().is_empty());
    assert_eq!(p.mount_set_digest(), p.binding_set_digest());
    // `repo` alone selects only the cwd; every repository stays mounted.
    let (web, cwd) = view(&p, Some("web"), None, WorkspaceAccess::ReadWrite);
    assert_eq!(web.as_ref().unwrap().repos(), p.repos());
    assert_eq!(cwd.as_deref(), Some(Path::new("/workspace/repos/web")));
    // The legacy entry point is the same selection without `repos`.
    assert_eq!(
        step_project_launch(Some(&p), Some("web"), WorkspaceAccess::ReadWrite).unwrap(),
        (web, cwd)
    );
    let options = launch(&f, Some(p.clone()), None, vec![]).unwrap();
    for repo in p.repos() {
        assert!(hosts(&options).contains(&repo.host_path));
    }
    // Selector-free workflows serialise without the field: unchanged hashes.
    let plain = Workflow::parse(
        "[[step]]\nname = \"a\"\nprompt = \"p\"\n[[setup]]\ntype = \"run_shell\"\ncommand = \"x\"\n",
        WorkflowFormat::Toml,
    )
    .unwrap();
    let json = serde_json::to_string(&plain).unwrap();
    assert!(!json.contains("repos"), "{json}");
    s.finish();
}

#[test]
fn empty_duplicate_unknown_and_cwd_excluding_selections_are_refused() {
    let err = |entry: &str| {
        let content = format!("[[step]]\nname = \"s\"\nprompt = \"p\"\n{entry}\n");
        Workflow::parse(&content, WorkflowFormat::Toml)
            .unwrap()
            .validate_repo_selectors(Some(&slugs()), Some("api"))
            .unwrap_err()
            .to_string()
    };
    let cases = [
        (
            "repos = []",
            "step 's': `repos` must name at least one project repository; omit it to mount all",
        ),
        (
            "repos = [\"api\", \"API\"]",
            "step 's': `repos` lists repository `API` more than once",
        ),
        (
            "repos = [\"api\", \"cli\"]",
            "step 's': unknown project repository `cli` in `repos` (bound: api, web, docs)",
        ),
        (
            "repo = \"cli\"\nrepos = [\"api\"]",
            "step 's': unknown project repository `cli` (bound: api, web, docs)",
        ),
        (
            "repo = \"docs\"\nrepos = [\"api\", \"web\"]",
            "step 's': `repo = \"docs\"` is not in `repos` (api, web); the working-directory repository must be mounted",
        ),
        (
            "repos = [\"web\", \"docs\"]",
            "step 's': `repos` (web, docs) omits the primary repository `api`, which is the working directory when `repo` is absent; add `repo` or include it",
        ),
    ];
    for (entry, expected) in cases {
        assert!(err(entry).ends_with(expected), "{entry}: {}", err(entry));
    }
    // The same rules name setup and teardown entries.
    let setup = Workflow::parse(
        "[[step]]\nname = \"s\"\nprompt = \"p\"\n[[setup]]\ntype = \"run_shell\"\ncommand = \"x\"\nrepos = []\n[[teardown]]\ntype = \"run_shell\"\ncommand = \"x\"\nrepos = [\"zzz\"]\n",
        WorkflowFormat::Toml,
    )
    .unwrap();
    let message = setup
        .validate_repo_selectors(Some(&slugs()), Some("api"))
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("setup step 0: `repos` must name"),
        "{message}"
    );
    // Outside a named project the field is an error, like `repo`.
    let default = Workflow::parse(
        "[[step]]\nname = \"s\"\nprompt = \"p\"\nrepos = [\"api\"]\n",
        WorkflowFormat::Toml,
    )
    .unwrap();
    assert!(default
        .validate_repo_selectors(None, None)
        .unwrap_err()
        .to_string()
        .contains("step 's': `repos` is only valid in a named project; this session has no bound repositories"));

    // Defence in depth: the data layer never builds an invalid view either.
    let s = sandbox("empty_duplicate_unknown_and_cwd_excluding_selections_are_refused");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let rw = WorkspaceAccess::ReadWrite;
    for (repo, repos) in [
        (None, vec![]),
        (None, vec!["api", "api"]),
        (None, vec!["api", "cli"]),
        (Some("docs"), vec!["api"]),
        (None, vec!["web"]),
        (Some("cli"), vec!["api"]),
    ] {
        let repos = list(&repos);
        assert!(
            step_project_view(Some(&p), repo, Some(&repos), rw).is_err(),
            "{repo:?} {repos:?}"
        );
    }
    assert!(step_project_view(None, None, Some(&list(&["api"])), rw)
        .unwrap_err()
        .to_string()
        .contains("not in a named project"));
    // A view cannot be narrowed again into something wider or different.
    let (narrow, _) = p.step_view(None, Some(&list(&["api"])), rw).unwrap();
    assert!(narrow.step_view(None, Some(&list(&["api"])), rw).is_err());
    s.finish();
}

#[test]
fn subset_step_mounts_only_selected_repos_and_their_git_dirs() {
    let s = sandbox("subset_step_mounts_only_selected_repos_and_their_git_dirs");
    let f = three(&s);
    let p = docs_worktree_plan(&s, &f);
    if cfg!(windows) {
        let error = p.unwrap_err();
        assert_eq!(error.code(), "project_workspace_invalid");
        assert!(error.to_string().contains("unsupported on Windows"));
        s.finish();
        return;
    }
    let p = p.unwrap();
    let docs = p.repo_by_slug("docs").unwrap().clone();
    let api = p.repo_by_slug("api").unwrap().clone();
    assert!(
        !docs.git_dirs.is_empty(),
        "the docs worktree mounts Git metadata"
    );
    assert_ne!(docs.host_path, docs.original_root);

    // Primary kept, `docs` omitted.
    let (narrow, cwd) = view(&p, None, Some(&["api", "web"]), WorkspaceAccess::ReadWrite);
    let narrow = narrow.unwrap();
    assert_eq!(
        narrow
            .repos()
            .iter()
            .map(|r| r.slug.as_str())
            .collect::<Vec<_>>(),
        ["api", "web"]
    );
    assert_eq!(narrow.omitted().len(), 1);
    assert_eq!(narrow.omitted()[0].slug.as_str(), "docs");
    assert!(cwd.is_none());
    assert_ne!(narrow.mount_set_digest(), p.mount_set_digest());
    // Pin and binding digest are unchanged: the run is still the same run.
    assert_eq!(narrow.pin(), p.pin());
    assert_eq!(narrow.binding_set_digest(), p.binding_set_digest());
    let options = launch(&f, Some(narrow.clone()), None, vec![]).unwrap();
    assert_eq!(
        options.working_dir.as_deref(),
        Some(Path::new("/workspace/repos/api"))
    );
    for guest in options.overlays.iter().map(|o| &o.container_path) {
        assert!(!guest.starts_with("/workspace/repos/docs"), "{guest:?}");
    }
    for host in hosts(&options) {
        for omitted in [&docs.host_path, &docs.original_root]
            .into_iter()
            .chain(&docs.git_dirs)
        {
            assert!(
                !host.starts_with(omitted) && !omitted.starts_with(&host),
                "{} reaches {}",
                host.display(),
                omitted.display()
            );
        }
    }
    for g in &api.git_dirs {
        assert!(hosts(&options).contains(g), "selected Git metadata stays");
    }
    // Primary omitted: the cwd repository's root is the working directory.
    let (web, cwd) = view(&p, Some("web"), Some(&["web"]), WorkspaceAccess::ReadWrite);
    let web = web.unwrap();
    assert!(web.mounted_primary().is_none());
    assert_eq!(web.primary_slug().as_str(), "api");
    assert_eq!(web.primary_cwd(), Path::new("/workspace/repos/web"));
    let options = launch(&f, Some(web.clone()), cwd, vec![]).unwrap();
    assert_eq!(
        options.working_dir.as_deref(),
        Some(Path::new("/workspace/repos/web"))
    );
    assert!(!options
        .overlays
        .iter()
        .any(|o| o.container_path.starts_with("/workspace/repos/api")
            || o.container_path.starts_with("/workspace/repos/docs")));
    // The container names its mounted set.
    let view = ProjectLaunchView::new(
        web.clone(),
        "codex",
        Path::new("/workspace/repos/web"),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let built = awman::engine::container::options::project_workspace_options(&view);
    assert_eq!(
        label(&built, "awman.project.mounts"),
        Some(web.mount_set_digest().as_str())
    );
    let full = ProjectLaunchView::new(
        p.clone(),
        "codex",
        p.primary_cwd(),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    assert_eq!(
        label(
            &awman::engine::container::options::project_workspace_options(&full),
            "awman.project.mounts"
        ),
        None,
        "a full plan keeps its existing labels"
    );
    s.finish();
}

#[test]
fn read_only_step_narrows_every_mounted_repo() {
    let s = sandbox("read_only_step_narrows_every_mounted_repo");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let (ro, cwd) = view(
        &p,
        Some("web"),
        Some(&["web", "docs"]),
        WorkspaceAccess::ReadOnly,
    );
    let ro = ro.unwrap();
    assert!(ro.access().is_read_only());
    assert!(ro.repos().iter().all(|r| r.access.is_read_only()));
    assert!(ro.setup_mount().unwrap().access.is_read_only());
    let options = launch(&f, Some(ro.clone()), cwd, vec![]).unwrap();
    for repo in ro.repos() {
        for host in std::iter::once(&repo.host_path).chain(&repo.git_dirs) {
            assert!(options
                .overlays
                .iter()
                .any(|o| &o.host_path == host && o.permission == OverlayPermission::ReadOnly));
        }
    }
    assert!(options.read_only_workspace);
    let api = &p.repo_by_slug("api").unwrap().host_path;
    assert!(!hosts(&options).contains(api));
    // The invocation plan is untouched by a step's narrowing.
    assert!(!p.access().is_read_only());
    assert!(p.omitted().is_empty());
    s.finish();
}

#[test]
fn prompt_lists_exactly_the_mounted_repositories() {
    let s = sandbox("prompt_lists_exactly_the_mounted_repositories");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    // Full set: unchanged wording, every repository, named primary.
    let full = launch(&f, Some(p.clone()), None, vec![]).unwrap();
    let text = prompt(&full);
    for slug in ["api", "web", "docs"] {
        assert!(text.contains(&format!("\"slug\":\"{slug}\"")), "{text}");
    }
    assert!(text.contains("\"primary\":\"api\""));
    assert!(!text.contains("This step mounts"));
    // Subset with the primary: `docs` disappears from the prompt.
    let (narrow, cwd) = view(&p, None, Some(&["api", "web"]), WorkspaceAccess::ReadWrite);
    let options = launch(&f, narrow, cwd, vec![]).unwrap();
    let text = prompt(&options);
    assert!(!text.contains("docs"), "{text}");
    assert!(text.contains("\"primary\":\"api\""));
    assert!(text.contains("This step mounts 2 of 3 project repositories"));
    // Primary omitted: it is named nowhere and `primary` is null.
    let (web, cwd) = view(&p, Some("web"), Some(&["web"]), WorkspaceAccess::ReadWrite);
    let options = launch(&f, web, cwd, vec![]).unwrap();
    let text = prompt(&options);
    assert!(text.contains("\"primary\":null"), "{text}");
    assert!(text.contains("\"cwd\":\"/workspace/repos/web\""));
    assert!(!text.contains("/workspace/repos/api"), "{text}");
    assert!(!text.contains("/workspace/repos/docs"), "{text}");
    assert!(text.contains("This step mounts 1 of 3 project repositories"));
    assert!(text.contains("WORKFLOW SENTINEL"));
    s.finish();
}

#[derive(Default)]
struct Sink;
impl UserMessageSink for Sink {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl awman::engine::git::GitFrontend for Sink {}

#[test]
fn repo_contexts_follow_the_view() {
    let s = sandbox("repo_contexts_follow_the_view");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let git = GitEngine::with_env(f.env.clone());
    let specs = [ContextOverlaySpec {
        key: None,
        scope: ContextScope::Repo,
        permission: OverlayPermission::ReadWrite,
    }];
    let guests = |plan: &ResolvedProjectWorkspace| {
        let (overlays, _) = LaunchPolicy::for_session(&f.session)
            .with_git(&git)
            .with_workspace_access(plan.access())
            .with_mounted_bindings(plan.repos().iter().map(|r| r.binding).collect())
            .resolve_context_overlays(
                &specs,
                &AgentName::new("codex").unwrap(),
                None,
                None,
                &mut Sink,
            )
            .unwrap();
        let mut guests: Vec<_> = overlays
            .into_iter()
            .map(|o| o.container_path.display().to_string())
            .collect();
        guests.sort();
        guests
    };
    assert_eq!(
        guests(&p),
        [
            "/awman/context/repo",
            "/awman/context/repos/docs",
            "/awman/context/repos/web"
        ]
    );
    let (narrow, _) = view(&p, None, Some(&["api", "web"]), WorkspaceAccess::ReadWrite);
    assert_eq!(
        guests(&narrow.unwrap()),
        ["/awman/context/repo", "/awman/context/repos/web"]
    );
    let (web, _) = view(&p, Some("web"), Some(&["web"]), WorkspaceAccess::ReadWrite);
    assert_eq!(guests(&web.unwrap()), ["/awman/context/repos/web"]);
    s.finish();
}

fn dir(host: &Path, container: &str) -> DirectorySpec {
    DirectorySpec {
        host: host.to_string_lossy().into_owned(),
        container: container.into(),
        permission: OverlayPermission::ReadOnly,
    }
}

#[test]
fn overlay_alias_into_an_omitted_checkout_is_refused() {
    let s = sandbox("overlay_alias_into_an_omitted_checkout_is_refused");
    let f = three(&s);
    let p = docs_worktree_plan(&s, &f);
    if cfg!(windows) {
        let error = p.unwrap_err();
        assert_eq!(error.code(), "project_workspace_invalid");
        assert!(error.to_string().contains("unsupported on Windows"));
        s.finish();
        return;
    }
    let p = p.unwrap();
    let docs = p.repo_by_slug("docs").unwrap().clone();
    let (narrow, _) = view(&p, None, Some(&["api", "web"]), WorkspaceAccess::ReadWrite);
    let child = docs.host_path.join("sub");
    std::fs::create_dir_all(&child).unwrap();
    // Run checkout, a child of it, its Git common directory, the original
    // source root and a parent that contains it.
    for host in [
        docs.host_path.clone(),
        child,
        docs.git_dirs[0].clone(),
        docs.original_root.clone(),
        docs.host_path.parent().unwrap().to_path_buf(),
    ] {
        let error = launch(&f, narrow.clone(), None, vec![dir(&host, "/mnt/alias")]).unwrap_err();
        assert!(
            error.contains("exposes project repository 'docs'"),
            "{}: {error}",
            host.display()
        );
    }
    // A parent shared with mounted repositories is refused too (here the
    // existing writable-alias rule fires first).
    assert!(launch(&f, narrow.clone(), None, vec![dir(&s.work(), "/mnt/alias")]).is_err());
    // An unrelated directory is still an ordinary overlay for the same view.
    let elsewhere = s.work().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    launch(&f, narrow, None, vec![dir(&elsewhere, "/mnt/alias")]).unwrap();
    s.finish();
}

#[test]
fn every_binding_is_still_authorized_when_omitted() {
    let s = sandbox("every_binding_is_still_authorized_when_omitted");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let (narrow, _) = view(&p, None, Some(&["api", "web"]), WorkspaceAccess::ReadWrite);
    let narrow = narrow.unwrap();
    assert!(launch(&f, Some(narrow.clone()), None, vec![]).is_ok());
    // Replace the omitted repository on disk: the narrowed launch is refused.
    let docs = &f.pin.bindings[2].host_root;
    std::fs::rename(docs, s.work().join("docs-moved")).unwrap();
    std::fs::create_dir_all(docs).unwrap();
    let error = launch(&f, Some(narrow.clone()), None, vec![]).unwrap_err();
    assert!(!error.is_empty());
    let guard = narrow.mount_guard();
    assert!(guard.verify().is_err() || narrow.verify_sources().is_err());
    s.finish();
}

#[test]
fn phase_container_and_agent_step_use_the_same_view() {
    // `PhaseProject::view` and the agent factory both call `step_view` with
    // the entry's `repo`/`repos`; the agent wrapper adds nothing to it.
    let s = sandbox("phase_container_and_agent_step_use_the_same_view");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let repos = list(&["web", "docs"]);
    for access in [WorkspaceAccess::ReadWrite, WorkspaceAccess::ReadOnly] {
        let (agent, agent_cwd) =
            step_project_view(Some(&p), Some("docs"), Some(&repos), access).unwrap();
        let (phase, phase_cwd) = p.step_view(Some("docs"), Some(&repos), access).unwrap();
        let agent: Arc<ResolvedProjectWorkspace> = agent.unwrap();
        assert_eq!(*agent, phase);
        assert_eq!(agent_cwd, phase_cwd);
        assert_eq!(
            phase_cwd.as_deref(),
            Some(Path::new("/workspace/repos/docs"))
        );
    }
    s.finish();
}

#[test]
fn retry_resume_and_cleanup_use_the_persisted_selection() {
    let s = sandbox("retry_resume_and_cleanup_use_the_persisted_selection");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let workflow = Workflow::parse(SCOPED, WorkflowFormat::Toml).unwrap();
    // The selection is part of the hashed definition: a changed set is a
    // different workflow for resume.
    let mut changed = workflow.clone();
    changed.steps[0].repos = Some(list(&["api"]));
    assert_ne!(
        serde_json::to_string(&workflow).unwrap(),
        serde_json::to_string(&changed).unwrap()
    );
    // Cancellation cleanup keeps each entry's scope with the full plan.
    let cleanup = WorkflowCleanup {
        workflow: workflow.clone(),
        work_item: None,
        work_item_context: None,
        workdir: f.pin.primary_binding().host_root.clone(),
        mount_path: f.pin.primary_binding().host_root.clone(),
        state_root: None,
        image: "image".into(),
        cli_overlays: vec![],
        worktree_git_mount: None,
        project_plan: Some(p.to_persisted()),
    };
    let restored: WorkflowCleanup =
        serde_json::from_str(&serde_json::to_string(&cleanup).unwrap()).unwrap();
    assert_eq!(restored.workflow, workflow);
    let recovered =
        ResolvedProjectWorkspace::from_persisted(restored.project_plan.as_deref().unwrap())
            .unwrap();
    assert!(
        recovered.omitted().is_empty(),
        "the persisted plan is the full one"
    );
    // A retry rebuilds the same view from the same entry.
    let entry = &restored.workflow.teardown[0];
    let first = recovered
        .step_view(
            entry.repo.as_deref(),
            entry.repos.as_deref(),
            WorkspaceAccess::ReadWrite,
        )
        .unwrap();
    let retry = recovered
        .step_view(
            entry.repo.as_deref(),
            entry.repos.as_deref(),
            WorkspaceAccess::ReadWrite,
        )
        .unwrap();
    assert_eq!(first, retry);
    assert_eq!(
        first
            .0
            .repos()
            .iter()
            .map(|r| r.slug.as_str())
            .collect::<Vec<_>>(),
        ["docs"]
    );
    s.finish();
}

#[test]
fn dynamic_leader_has_the_full_set_and_generated_subsets_are_validated() {
    let s = sandbox("dynamic_leader_has_the_full_set_and_generated_subsets_are_validated");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    // The leader launches without an entry scope: every repository.
    let (leader, cwd) = step_project_launch(Some(&p), None, WorkspaceAccess::ReadWrite).unwrap();
    assert_eq!(leader.unwrap().repos(), p.repos());
    assert!(cwd.is_none());
    // A generated workflow is checked by the same validator.
    let generated = Workflow::parse(
        "[[step]]\nname = \"g\"\nprompt = \"p\"\nrepo = \"web\"\nrepos = [\"docs\"]\n",
        WorkflowFormat::Toml,
    )
    .unwrap();
    assert!(generated
        .validate_repo_selectors(Some(&slugs()), Some("api"))
        .unwrap_err()
        .to_string()
        .contains("the working-directory repository must be mounted"));
    s.finish();
}

#[test]
fn secondary_push_without_publication_block_is_refused_at_validation() {
    let base = "[[step]]\nname = \"s\"\nprompt = \"p\"\n";
    for (action, step) in [
        ("push_branch", "type = \"push_branch\""),
        ("create_pull_request", "type = \"create_pull_request\""),
    ] {
        let wf = Workflow::parse(
            &format!("{base}[[teardown]]\n{step}\nrepo = \"web\"\n"),
            WorkflowFormat::Toml,
        )
        .unwrap();
        let message = wf
            .validate_repo_selectors(Some(&slugs()), Some("api"))
            .unwrap_err()
            .to_string();
        assert!(
            message.contains(&format!(
                "teardown step 0: {action} for secondary repository `web` needs a [teardown.publication] block; `repo` alone never publishes"
            )),
            "{message}"
        );
        // The primary (named or implied) keeps ordinary workflow grants.
        for primary in ["repo = \"api\"\n", ""] {
            Workflow::parse(
                &format!("{base}[[teardown]]\n{step}\n{primary}"),
                WorkflowFormat::Toml,
            )
            .unwrap()
            .validate_repo_selectors(Some(&slugs()), Some("api"))
            .unwrap();
        }
    }
    // A publication block on the primary, or with a token name that is not a
    // publication token, is refused at validation (before any worktree).
    let publication = |repo: &str, token: &str| {
        Workflow::parse(
            &format!("{base}[[teardown]]\ntype = \"push_branch\"\nrepo = \"{repo}\"\n[teardown.publication]\nremote = \"https://example.test/team/x.git\"\ntoken_env = \"{token}\"\n"),
            WorkflowFormat::Toml,
        )
        .unwrap()
        .validate_repo_selectors(Some(&slugs()), Some("api"))
    };
    let message = publication("api", "API_PUBLISH_TOKEN")
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("must select a secondary repository"),
        "{message}"
    );
    let message = publication("web", "WEB_TOKEN").unwrap_err().to_string();
    assert!(
        message.contains("token_env must be named *_PUBLISH_TOKEN"),
        "{message}"
    );
    publication("web", "WEB_PUBLISH_TOKEN").unwrap();
}

// ─── Through the production command ─────────────────────────────────────────

fn project(s: &TestSandbox) -> Fixture {
    let mut f = three(s);
    f.session
        .add_overrides(ConfigOverrides::new(vec![(
            "agents.auth.refresh.enabled".into(),
            serde_json::json!(false),
        )]))
        .unwrap();
    f.session.set_lease_images(LeaseImageBinding {
        project: format!("sha256:{}", "b".repeat(64)),
        agents: [("codex".into(), format!("sha256:{}", "a".repeat(64)))].into(),
    });
    f
}

pub(super) fn flags(workflow: &Path, worktree: bool) -> ExecWorkflowCommandFlags {
    ExecWorkflowCommandFlags {
        workflow: Some(workflow.to_path_buf()),
        work_item: None,
        non_interactive: true,
        plan: false,
        allow_docker: false,
        worktree,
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
        prerequisites: Box::new(PrerequisiteFlags::default()),
        squad_task_prerequisites: None,
    }
}

async fn run(
    s: &TestSandbox,
    f: &Fixture,
    content: &str,
    worktree: bool,
) -> (
    Result<Option<i32>, CommandError>,
    String,
    Arc<chat_exec::Runtime>,
) {
    let path = s.work().join("scoped.toml");
    std::fs::write(&path, content).unwrap();
    let runtime = Arc::new(chat_exec::Runtime::new());
    let engines = chat_exec::engines(s, &f.session, runtime.clone());
    let bus = EventBus::new(4096);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let result = ExecWorkflowCommand::new(flags(&path, worktree), engines, f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await
        .map(|outcome| outcome.exit_code);
    let mut output = String::new();
    while let Ok(event) = log.try_recv() {
        output.push_str(&serde_json::to_string(&event).unwrap());
        output.push('\n');
    }
    (result, output, runtime)
}

#[tokio::test(flavor = "multi_thread")]
async fn selection_errors_surface_before_prerequisites_or_worktrees() {
    let s = sandbox("selection_errors_surface_before_prerequisites_or_worktrees");
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let docs = f.pin.bindings[2].host_root.clone();
    for (content, expected) in [
        (
            "[[step]]\nname = \"s\"\nprompt = \"p\"\nrepos = [\"web\"]\n",
            "omits the primary repository `api`",
        ),
        (
            "[[step]]\nname = \"s\"\nprompt = \"p\"\nrepos = [\"api\", \"nope\"]\n",
            "unknown project repository `nope` in `repos`",
        ),
        (
            &format!(
                "[[step]]\nname = \"s\"\nprompt = \"p\"\nrepos = [\"api\"]\noverlays = [{}]\n",
                serde_json::to_string(&format!("dir({}:/mnt/docs:ro)", docs.display())).unwrap()
            ),
            "exposes project repository `docs`, which this entry does not mount",
        ),
    ] {
        let (result, output, runtime) = run(&s, &f, content, true).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}\n{output}");
        assert!(runtime.launches.lock().unwrap().is_empty());
        for binding in &f.pin.bindings {
            assert_eq!(
                git.list_worktrees(&binding.host_root).unwrap().len(),
                1,
                "no worktree was allocated for {}",
                binding.slug
            );
        }
    }
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_narrowed_step_launches_with_exactly_its_view() {
    let s = sandbox("a_narrowed_step_launches_with_exactly_its_view");
    let f = project(&s);
    let (_, output, runtime) = run(
        &s,
        &f,
        "[[step]]\nname = \"s\"\nprompt = \"p\"\nrepo = \"web\"\nrepos = [\"web\"]\noverlays = [\"context(repo)\"]\n",
        false,
    )
    .await;
    let launches = runtime.launches.lock().unwrap();
    let launch = launches.first().unwrap_or_else(|| panic!("{output}"));
    assert_eq!(
        launch.working_dir.as_deref(),
        Some(Path::new("/workspace/repos/web"))
    );
    let guests: Vec<_> = launch
        .overlays
        .iter()
        .map(|o| o.container_path.display().to_string())
        .collect();
    assert!(
        guests.iter().any(|g| g == "/workspace/repos/web"),
        "{guests:?}"
    );
    for absent in [
        "/workspace/repos/api",
        "/workspace/repos/docs",
        "/awman/context/repo",
        "/awman/context/repos/docs",
    ] {
        assert!(
            !guests
                .iter()
                .any(|g| g == absent || g.starts_with(&format!("{absent}/"))),
            "{absent} in {guests:?}"
        );
    }
    for omitted in [&f.pin.bindings[0].host_root, &f.pin.bindings[2].host_root] {
        assert!(!launch
            .overlays
            .iter()
            .any(|o| o.host_path.starts_with(omitted)));
    }
    let (_, prompt) = launch.system_prompt_inline.as_ref().unwrap();
    assert!(prompt.contains("This step mounts 1 of 3 project repositories"));
    drop(launches);
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn default_session_workflow_is_unchanged() {
    // A selector-free workflow in a named project still mounts every
    // repository at the primary working directory (the existing contract).
    let s = sandbox("default_session_workflow_is_unchanged");
    let f = project(&s);
    let (_, output, runtime) = run(&s, &f, "[[step]]\nname = \"s\"\nprompt = \"p\"\n", false).await;
    let launches = runtime.launches.lock().unwrap();
    let launch = launches.first().unwrap_or_else(|| panic!("{output}"));
    assert_eq!(
        launch.working_dir.as_deref(),
        Some(Path::new("/workspace/repos/api"))
    );
    for slug in ["api", "web", "docs"] {
        assert!(launch
            .overlays
            .iter()
            .any(|o| o.container_path == Path::new(&format!("/workspace/repos/{slug}"))));
    }
    drop(launches);
    s.finish();
}

#[test]
fn omitted_repository_context_cannot_be_aliased_through_dir() {
    let s = sandbox("omitted_repository_context_cannot_be_aliased_through_dir");
    let f = three(&s);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let resolver = awman::data::fs::context_dirs::ContextDirResolver::from_env(&f.env).unwrap();
    let docs_store = resolver.repo_dir(None, &f.pin.bindings[2].host_root);
    std::fs::create_dir_all(docs_store.join("notes")).unwrap();
    std::fs::write(docs_store.join("notes/secret.md"), "docs knowledge").unwrap();
    let repo_root = resolver.awman_home().join("context").join("repo");
    for access in [WorkspaceAccess::ReadWrite, WorkspaceAccess::ReadOnly] {
        let (narrow, _) = view(&p, None, Some(&["api", "web"]), access);
        // The store itself, a child of it and the parent of every store.
        for host in [
            docs_store.clone(),
            docs_store.join("notes"),
            repo_root.clone(),
        ] {
            for permission in [OverlayPermission::ReadOnly, OverlayPermission::ReadWrite] {
                let alias = DirectorySpec {
                    host: host.to_string_lossy().into_owned(),
                    container: "/leaked-context".into(),
                    permission,
                };
                let error = launch(&f, narrow.clone(), None, vec![alias]).unwrap_err();
                assert!(
                    error.contains("reaches repository context"),
                    "{}: {error}",
                    host.display()
                );
            }
        }
    }
    s.finish();
}

async fn run_with_cli_overlay(
    s: &TestSandbox,
    f: &Fixture,
    content: &str,
    overlay: Vec<String>,
) -> (Result<Option<i32>, CommandError>, Arc<chat_exec::Runtime>) {
    let path = s.work().join("scoped.toml");
    std::fs::write(&path, content).unwrap();
    let runtime = Arc::new(chat_exec::Runtime::new());
    let engines = chat_exec::engines(s, &f.session, runtime.clone());
    let bus = EventBus::new(4096);
    let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let mut flags = flags(&path, true);
    flags.overlay = overlay;
    flags.prerequisites.check_only = true;
    let result = ExecWorkflowCommand::new(flags, engines, f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await
        .map(|outcome| outcome.exit_code);
    (result, runtime)
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_and_relative_overlays_into_an_omitted_repository_are_refused_before_prerequisites() {
    let s = sandbox(
        "cli_and_relative_overlays_into_an_omitted_repository_are_refused_before_prerequisites",
    );
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    let docs = f.pin.bindings[2].host_root.clone();
    let step = "[[step]]\nname = \"restricted\"\nprompt = \"p\"\nrepos = [\"api\", \"web\"]\n";
    let cases = [
        // An absolute alias supplied on the command line.
        (
            step.to_string(),
            vec![format!("dir({}:/leak:ro)", docs.display())],
        ),
        // The parent of the omitted checkout, on the command line.
        (
            step.to_string(),
            vec![format!(
                "dir({}:/leak:ro)",
                docs.parent().unwrap().display()
            )],
        ),
        // A relative entry alias: resolved against the session cwd (api), not
        // the test process cwd.
        (
            format!("{step}overlays = [\"dir(../docs:/leak:ro)\"]\n"),
            vec![],
        ),
    ];
    for (content, overlay) in cases {
        let (result, runtime) = run_with_cli_overlay(&s, &f, &content, overlay.clone()).await;
        let error = result
            .expect_err("refused before prerequisites")
            .to_string();
        assert!(
            error.contains("exposes project repository `docs`, which this entry does not mount"),
            "{overlay:?}: {error}"
        );
        assert!(runtime.launches.lock().unwrap().is_empty());
        for binding in &f.pin.bindings {
            assert_eq!(git.list_worktrees(&binding.host_root).unwrap().len(), 1);
        }
    }
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_step_cannot_omit_a_repository_whose_context_store_it_still_mounts() {
    let s = sandbox("a_step_cannot_omit_a_repository_whose_context_store_it_still_mounts");
    let f = project(&s);
    let git = GitEngine::with_env(f.env.clone());
    // api and docs have the same origin, so they share one context store.
    for slug in ["api", "docs"] {
        let root = &f
            .pin
            .bindings
            .iter()
            .find(|b| b.slug.as_str() == slug)
            .unwrap()
            .host_root;
        s.command("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/acme/shared.git",
            ])
            .current_dir(root)
            .run()
            .assert_success();
    }
    let step = "[[step]]\nname = \"s\"\nprompt = \"p\"\noverlays = [\"context(repo)\"]\n";
    let (result, runtime) = run_with_cli_overlay(
        &s,
        &f,
        &format!("{step}repos = [\"api\", \"web\"]\n"),
        vec![],
    )
    .await;
    let error = result.expect_err("refused at admission").to_string();
    assert!(
        error.contains("`api` and `docs` share one repository context store"),
        "{error}"
    );
    assert!(runtime.launches.lock().unwrap().is_empty());
    for binding in &f.pin.bindings {
        assert_eq!(git.list_worktrees(&binding.host_root).unwrap().len(), 1);
    }
    // Mounting both, or not requesting context(repo), is admitted.
    for content in [
        format!("{step}repos = [\"api\", \"docs\"]\n"),
        "[[step]]\nname = \"s\"\nprompt = \"p\"\nrepos = [\"api\", \"web\"]\n".to_string(),
    ] {
        let (result, _) = run_with_cli_overlay(&s, &f, &content, vec![]).await;
        if let Err(e) = result {
            assert!(
                !e.to_string().contains("share one repository context store"),
                "{e}"
            );
        }
    }
    s.finish();
}
