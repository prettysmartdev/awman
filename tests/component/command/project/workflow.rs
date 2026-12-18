//! Named-project workflows (WI 0045 §12.1/§12.3): `repo` selectors, one plan
//! for every workflow container, and a delivered project prompt that agrees
//! with the actual mounts for the dynamic leader, generated steps and retries.

use super::launch_plan::{fixture, plan, Runtime};
use awman::{
    command::commands::exec_workflow::{project_guest_path, step_project_view},
    data::{
        project::ResolvedProjectWorkspace,
        session::AgentName,
        workflow_cleanup::WorkflowCleanup,
        workflow_definition::{Workflow, WorkflowFormat},
        workspace::WorkspaceAccess,
    },
    engine::{
        agent::{AgentEngine, AgentRunOptions},
        container::options::ResolvedContainerOptions,
        container::OverlayPermission,
        overlay::OverlayEngine,
    },
};
use std::{path::Path, sync::Arc};

mod integration;
mod mount_subsets;

const SELECTORS: &str = r#"
[[setup]]
type = "run_shell"
command = "npm ci"
repo = "web"

[[step]]
name = "api"
prompt = "change the API"

[[step]]
name = "web"
prompt = "change the client"
repo = "web"
depends_on = ["api"]

[[teardown]]
type = "commit_changes"
message = "web changes"
repo = "web"

[[teardown]]
type = "push_branch"
"#;

fn slugs() -> Vec<String> {
    vec!["api".into(), "web".into()]
}

#[test]
fn repo_selectors_follow_the_bound_slugs_and_keep_publishing_primary_only() {
    let workflow = Workflow::parse(SELECTORS, WorkflowFormat::Toml).unwrap();
    assert_eq!(workflow.steps[1].repo.as_deref(), Some("web"));
    assert_eq!(workflow.setup[0].repo.as_deref(), Some("web"));
    assert_eq!(workflow.teardown[0].repo.as_deref(), Some("web"));
    assert_eq!(workflow.teardown[1].repo, None);
    // Named project: known slugs; local commit in a secondary, primary push.
    workflow
        .validate_repo_selectors(Some(&slugs()), Some("api"))
        .unwrap();
    // Default session: there are no bindings to select.
    let error = workflow.validate_repo_selectors(None, None).unwrap_err();
    assert!(error.to_string().contains("only valid in a named project"));
    // Unknown slug.
    let unknown = Workflow::parse(
        &SELECTORS.replace("repo = \"web\"\ndepends_on", "repo = \"cli\"\ndepends_on"),
        WorkflowFormat::Toml,
    )
    .unwrap();
    let error = unknown
        .validate_repo_selectors(Some(&slugs()), Some("api"))
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("unknown project repository `cli`"));
    // Fetch/CI remain primary-only. Explicit push/PR need separate admission.
    for secondary_publish in [
        "[[teardown]]\ntype = \"poll_ci\"\nrepo = \"web\"\n",
        "[[setup]]\ntype = \"pull_branch\"\nrepo = \"web\"\n",
    ] {
        let wf = Workflow::parse(
            &format!("{SELECTORS}\n{secondary_publish}"),
            WorkflowFormat::Toml,
        )
        .unwrap();
        let error = wf
            .validate_repo_selectors(Some(&slugs()), Some("api"))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cover only the primary repository"),
            "{error}"
        );
    }
    // Selector-free workflows serialize exactly as before (state hashes).
    let plain = Workflow::parse(
        "[[step]]\nname = \"a\"\nprompt = \"p\"\n",
        WorkflowFormat::Toml,
    )
    .unwrap();
    assert!(!serde_json::to_string(&plain).unwrap().contains("repo"));
}

fn options(
    f: &super::launch_plan::Fixture,
    plan: Option<Arc<ResolvedProjectWorkspace>>,
    cwd: Option<std::path::PathBuf>,
) -> ResolvedContainerOptions {
    // A read-only plan launches through the read-only engine, as the step
    // factory does via `workspace_access::agent_engine_for`.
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
                ..Default::default()
            },
        )
        .unwrap();
    ResolvedContainerOptions::resolve_in(built, &f.env).unwrap()
}

#[test]
fn dynamic_leader_generated_steps_and_retries_get_prompts_matching_their_mounts() {
    let s = crate::support::sandbox(
        "command::project::workflow::dynamic_leader_generated_steps_and_retries_get_prompts_matching_their_mounts",
    );
    let f = fixture(&s, true, false);
    let p = plan(&f, WorkspaceAccess::ReadWrite);

    // Leader: no selector → the invocation primary.
    let (leader_plan, leader_cwd) =
        step_project_view(Some(&p), None, None, WorkspaceAccess::ReadWrite).unwrap();
    assert!(leader_cwd.is_none());
    let leader = options(&f, leader_plan, leader_cwd);
    // Generated step selecting the secondary, then its retry.
    let (step_plan, step_cwd) =
        step_project_view(Some(&p), Some("web"), None, WorkspaceAccess::ReadWrite).unwrap();
    let step = options(&f, step_plan.clone(), step_cwd.clone());
    let retry = options(&f, step_plan, step_cwd);

    for (resolved, cwd) in [
        (&leader, "/workspace/repos/api"),
        (&step, "/workspace/repos/web"),
        (&retry, "/workspace/repos/web"),
    ] {
        let (_, prompt) = resolved.system_prompt_inline.as_ref().unwrap();
        assert!(prompt.contains("WORKFLOW SENTINEL"), "{prompt}");
        assert_eq!(resolved.working_dir.as_deref(), Some(Path::new(cwd)));
        assert!(prompt.contains(&format!("\"cwd\":\"{cwd}\"")), "{prompt}");
        // Every repository stays mounted, at the path the prompt names.
        for repo in p.repos() {
            assert!(prompt.contains(repo.guest_path.to_str().unwrap()));
            assert!(resolved
                .overlays
                .iter()
                .any(|o| o.host_path == repo.host_path
                    && o.container_path == repo.guest_path
                    && o.permission == OverlayPermission::ReadWrite));
        }
        // Project-owned setup is mounted and described in every phase.
        let setup = p.setup_mount().unwrap();
        assert!(resolved
            .overlays
            .iter()
            .any(|o| o.host_path == setup.host_path && o.container_path == setup.guest_path));
        assert!(prompt.contains("/awman/project/Dockerfile.dev"));
        assert!(prompt.contains("\"primary\":\"api\""));
        assert!(!prompt.contains(s.root().to_str().unwrap()));
    }
    // The retry is the same launch, not a re-resolution. Agent session
    // storage is private to each launch, so only the plan's mounts compare.
    let planned = |launch: &ResolvedContainerOptions| {
        launch
            .overlays
            .iter()
            .filter(|o| {
                o.container_path.starts_with("/workspace")
                    || o.container_path == Path::new("/awman/project")
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        planned(&step).len(),
        3 + step
            .git_plans()
            .iter()
            .map(|plan| plan.mounts().len())
            .sum::<usize>()
    );
    assert_eq!(planned(&step), planned(&retry));
    assert_eq!(
        step.system_prompt_inline.as_ref().map(|(_, p)| p),
        retry.system_prompt_inline.as_ref().map(|(_, p)| p)
    );

    // A read-only step narrows every mount; the map itself is unchanged.
    let (ro_plan, ro_cwd) =
        step_project_view(Some(&p), Some("web"), None, WorkspaceAccess::ReadOnly).unwrap();
    assert!(ro_plan.as_ref().unwrap().access().is_read_only());
    let read_only = options(&f, ro_plan, ro_cwd);
    for repo in p.repos() {
        assert!(read_only
            .overlays
            .iter()
            .any(|o| o.container_path == repo.guest_path
                && o.permission == OverlayPermission::ReadOnly));
    }

    // Unknown slugs and selectors in a Default session never launch.
    assert!(step_project_view(Some(&p), Some("cli"), None, WorkspaceAccess::ReadWrite).is_err());
    assert!(step_project_view(None, Some("web"), None, WorkspaceAccess::ReadWrite).is_err());
    assert!(matches!(
        step_project_view(None, None, None, WorkspaceAccess::ReadWrite),
        Ok((None, None))
    ));

    // The leader reads a local work item at its binding's slug path.
    assert_eq!(
        project_guest_path(&p, &f.pin.bindings[1].host_root.join("docs/item.md")),
        Some(Path::new("/workspace/repos/web/docs/item.md").to_path_buf())
    );
}

#[test]
fn cancelled_cleanup_records_recover_the_same_binding_map() {
    let s = crate::support::sandbox(
        "command::project::workflow::cancelled_cleanup_records_recover_the_same_binding_map",
    );
    let f = fixture(&s, false, false);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let workflow = Workflow::parse(SELECTORS, WorkflowFormat::Toml).unwrap();
    let cleanup = WorkflowCleanup {
        workflow,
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
    let recovered =
        ResolvedProjectWorkspace::from_persisted(restored.project_plan.as_deref().unwrap())
            .unwrap();
    assert_eq!(recovered.repos(), p.repos());
    assert_eq!(recovered.pin(), p.pin());
    assert_eq!(restored.workflow.teardown[0].repo.as_deref(), Some("web"));
    // Legacy (Default) records have no plan and keep their meaning.
    let mut legacy = serde_json::to_value(&cleanup).unwrap();
    legacy.as_object_mut().unwrap().remove("project_plan");
    let legacy: WorkflowCleanup = serde_json::from_value(legacy).unwrap();
    assert!(legacy.project_plan.is_none());
    // A replaced repository is not the original source.
    std::fs::rename(&f.pin.bindings[1].host_root, s.work().join("moved")).unwrap();
    std::fs::create_dir_all(&f.pin.bindings[1].host_root).unwrap();
    assert!(ResolvedProjectWorkspace::from_persisted(&p.to_persisted()).is_err());
}
