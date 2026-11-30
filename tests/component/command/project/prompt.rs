use super::launch_plan::{fixture, plan, Runtime};
use awman::{
    data::{config::LaunchMode, project::*, session::AgentName, workspace::WorkspaceAccess},
    engine::{
        agent::{
            definition::{AdditionalDirsMode, SystemPromptMode},
            first_party::first_party,
            AgentEngine, AgentRunOptions,
        },
        container::options::{project_workspace_options, ResolvedContainerOptions},
        context_prompt::{prompt_literal, with_project_section, ProjectPromptSection},
        overlay::OverlayEngine,
    },
};
use std::{path::Path, sync::Arc};
#[test]
fn delivered_prompt_and_additional_directories_match_the_complete_mount_plan() {
    let s=crate::support::sandbox("command::project::prompt::delivered_prompt_and_additional_directories_match_the_complete_mount_plan");
    let f = fixture(&s, true, true);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let engine = AgentEngine::new(
        Arc::new(OverlayEngine::new(&f.session).unwrap()),
        Arc::new(Runtime::new(true)),
    );
    let guidance = awman::data::context::project::project_context_guidance(
        awman::data::config::overlays::OverlayPermission::ReadWrite,
        true,
    );
    let custom=format!("GLOBAL SENTINEL\n---\n{guidance}\n---\nREPO SENTINEL\n---\nWORKFLOW SENTINEL\n---\nCUSTOM SENTINEL");
    let options = engine
        .build_options(
            &f.session,
            &AgentName::new("codex").unwrap(),
            &AgentRunOptions {
                workspace_plan: Some(p.clone()),
                system_prompt: Some(custom),
                ..Default::default()
            },
        )
        .unwrap();
    let resolved = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
    let (_, prompt) = resolved.system_prompt_inline.as_ref().unwrap();
    for marker in [
        "GLOBAL SENTINEL",
        "REPO SENTINEL",
        "WORKFLOW SENTINEL",
        "CUSTOM SENTINEL",
        "/awman/context/project",
    ] {
        assert!(prompt.contains(marker), "{prompt}");
    }
    for repo in p.repos() {
        assert!(prompt.contains(repo.guest_path.to_str().unwrap()));
        assert!(resolved
            .overlays
            .iter()
            .any(|o| o.host_path == repo.host_path && o.container_path == repo.guest_path));
    }
    for (path, _) in ProjectLaunchView::new(
        p.clone(),
        "codex",
        p.primary_cwd(),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap()
    .additional_dirs()
    {
        assert!(resolved
            .agent_add_dirs
            .iter()
            .any(|(flag, p)| flag == "--add-dir" && p == &path));
    }
    assert_eq!(resolved.working_dir.as_deref(), Some(p.primary_cwd()));
    assert!(prompt.contains("/awman/project/config.json"));
    assert!(prompt.contains("/awman/project/.awman/Dockerfile.codex"));
    assert!(prompt.contains("/awman/project/Dockerfile.dev"));
    assert!(prompt.contains("persist"));
    assert!(prompt.contains("do not change"));
    assert!(!prompt.contains(s.root().to_str().unwrap()));
    assert!(!prompt.contains("Payments <data>"));
    assert!(prompt.contains("\\u003cdata\\u003e"));
}
#[test]
fn secondary_cwd_and_read_only_access_have_one_consistent_view() {
    let s = crate::support::sandbox(
        "command::project::prompt::secondary_cwd_and_read_only_access_have_one_consistent_view",
    );
    let f = fixture(&s, true, false);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let view = ProjectLaunchView::new(
        p,
        "codex",
        Path::new("/workspace/repos/web"),
        WorkspaceAccess::ReadOnly,
    )
    .unwrap();
    let section = ProjectPromptSection::for_plan(&view).unwrap();
    assert!(section
        .as_str()
        .contains("\"cwd\":\"/workspace/repos/web\""));
    assert!(section.as_str().contains("\"primary\":\"api\""));
    assert!(section.as_str().contains("cannot modify"));
    let resolved =
        ResolvedContainerOptions::resolve_in(project_workspace_options(&view), &f.env).unwrap();
    assert!(resolved
        .overlays
        .iter()
        .all(|o| o.permission == awman::engine::container::OverlayPermission::ReadOnly));
    assert!(resolved.read_only_workspace);
    assert_eq!(resolved.working_dir.as_deref(), Some(view.cwd()));
    assert_eq!(
        view.plan()
            .restricted_to(WorkspaceAccess::ReadWrite)
            .access(),
        WorkspaceAccess::ReadOnly
    );
    let custom = view
        .with_agent_dockerfile(&f.pin.setup_root.path().join(".awman/Dockerfile.custom"))
        .unwrap();
    assert!(ProjectPromptSection::for_plan(&custom)
        .unwrap()
        .as_str()
        .contains("/awman/project/.awman/Dockerfile.custom"));
}
#[test]
fn prompt_and_directory_capabilities_are_validated_before_execution() {
    let s=crate::support::sandbox("command::project::prompt::prompt_and_directory_capabilities_are_validated_before_execution");
    let f = fixture(&s, true, false);
    let p = plan(&f, WorkspaceAccess::ReadWrite);
    let view = ProjectLaunchView::new(
        p.clone(),
        "codex",
        p.primary_cwd(),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let mut def = first_party("codex").unwrap();
    assert!(AgentEngine::preflight_project_definition(&view, &def, LaunchMode::Stdio).is_ok());
    assert!(AgentEngine::preflight_project_definition(&view, &def, LaunchMode::Acp).is_err());
    def.system_prompt_delivery = SystemPromptMode::EnvDir {
        var: "INSTRUCTIONS_DIR".into(),
    };
    assert!(AgentEngine::preflight_project_definition(&view, &def, LaunchMode::Acp).is_err());
    def.additional_dirs = AdditionalDirsMode::Unsupported;
    assert!(AgentEngine::preflight_project_definition(&view, &def, LaunchMode::Stdio).is_err());
    def.system_prompt_delivery = SystemPromptMode::Unsupported;
    assert!(AgentEngine::project_prompt_deliverable(&def, LaunchMode::Stdio).is_err());
}
#[test]
fn prompt_labels_and_paths_are_bounded_data_and_default_stays_accurate() {
    for value in ["line\nbreak", "escape\u{1b}", "null\0", "bidi\u{202e}"] {
        assert!(prompt_literal(value, 512).is_err());
    }
    assert_eq!(
        prompt_literal("a\"`<b>", 128).unwrap(),
        "\"a\\\"\\u0060\\u003cb\\u003e\""
    );
    assert!(prompt_literal(&"x".repeat(129), 128).is_err());
    let text = with_project_section(
        &ProjectPromptSection::for_default(WorkspaceAccess::ReadWrite),
        Some("custom".into()),
    );
    assert!(text.contains("Workspace: /workspace (read-write)"));
    assert!(text.ends_with("custom"));
}

#[test]
fn claude_trust_and_prompt_carriers_use_the_actual_plan_without_changing_host_settings() {
    let s=crate::support::sandbox("command::project::prompt::claude_trust_and_prompt_carriers_use_the_actual_plan_without_changing_host_settings");
    let f = fixture(&s, true, false);
    for access in [WorkspaceAccess::ReadWrite, WorkspaceAccess::ReadOnly] {
        let p = plan(&f, access);
        let engine = AgentEngine::new(
            Arc::new(OverlayEngine::new(&f.session).unwrap()),
            Arc::new(Runtime::new(true)),
        )
        .with_read_only_workspace(access.is_read_only());
        let options = engine
            .build_options(
                &f.session,
                &AgentName::new("claude").unwrap(),
                &AgentRunOptions {
                    workspace_plan: Some(p.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        let resolved = ResolvedContainerOptions::resolve_in(options, &f.env).unwrap();
        let trust = resolved
            .overlays
            .iter()
            .find(|m| m.container_path == Path::new("/home/awman/.claude.json"))
            .unwrap();
        assert_eq!(
            trust.permission,
            awman::engine::container::OverlayPermission::ReadWrite
        );
        assert_ne!(trust.host_path, s.home().join(".claude.json"));
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&trust.host_path).unwrap()).unwrap();
        for path in [
            "/workspace/repos/api",
            "/workspace/repos/web",
            "/awman/project",
        ] {
            assert_eq!(value["projects"][path]["hasTrustDialogAccepted"], true);
        }
        assert!(value["projects"].get("/workspace").is_none());
        let (host, guest, _) = resolved.system_prompt_file.as_ref().unwrap();
        assert!(guest.starts_with("/awman/prompt"));
        let prompt = std::fs::read_to_string(host).unwrap();
        assert!(prompt.contains("/workspace/repos/web"));
        assert!(!prompt.contains(s.root().to_str().unwrap()));
        assert_eq!(resolved.read_only_workspace, access.is_read_only());
    }
}
