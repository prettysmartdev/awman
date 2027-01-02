//! Cross-product contracts at the shared launch boundary. Runtime capabilities
//! are faked here; backend/guest suites qualify actual process and VM execution.
use super::{engines, Runtime};
use crate::command::project::journeys::World;
use awman::{
    command::project::{
        launch_plan::{resolve_launch_plan, LaunchPlanRequest},
        session::{BindingAuthorizer, ProjectSessionBinder},
    },
    data::{
        config::{runtime::RuntimeKind, LaunchMode},
        project::SetupSource,
        session::AgentName,
        workspace::WorkspaceAccess,
    },
    engine::{agent::AgentRunOptions, agent_runtime::ImageAcquisition, auth::AgentCredentials},
};
use std::sync::Arc;

fn check(id: &'static str, name: &str) {
    let world = World::new(id);
    let mut sessions = vec![world.default_session(&world.api)];
    for (label, source) in [
        ("Primary", SetupSource::PrimaryRepo),
        ("Owned", SetupSource::Project),
    ] {
        let project = world.create(label, source);
        let mut session = world.tab(project.metadata.id, None, None);
        ProjectSessionBinder::new(&world.store(), &world.git())
            .with_env(&world.env)
            .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
            .unwrap();
        sessions.push(session);
    }
    let agent = AgentName::new(name).unwrap();
    for kind in RuntimeKind::ALL {
        let mut runtime = Runtime::new();
        runtime.name = kind.engine_name();
        let builtin = *kind == RuntimeKind::BuiltinExperimental;
        runtime.caps.per_launch_vm_settings = builtin;
        runtime.caps.image_acquisition = if builtin {
            ImageAcquisition::Import
        } else {
            ImageAcquisition::Build
        };
        let runtime = Arc::new(runtime);
        for (workspace, session) in sessions.iter().enumerate() {
            let plan = resolve_launch_plan(
                session,
                runtime.as_ref(),
                &world.git(),
                LaunchPlanRequest {
                    access: WorkspaceAccess::ReadWrite,
                    agent: Some(&agent),
                    other_guest_paths: vec![],
                    checkouts: &[],
                },
            );
            let plan = plan.unwrap();
            let engines = engines(&world.s, session, runtime.clone());
            let mut base = AgentRunOptions {
                workspace_plan: plan.clone(),
                ..Default::default()
            };
            if name == "aw" {
                // Two hooks read one reviewed file: one read-only mount of it
                // inside the writable workspace, also in a project.
                let root = plan
                    .as_ref()
                    .map_or(session.git_root(), |p| &p.primary().host_path);
                std::fs::create_dir_all(root.join("tools")).unwrap();
                std::fs::write(root.join("tools/.mcp.json"), "{}").unwrap();
                let manifest =
                    include_str!("../../../../fixtures/aw/manifests/process-config/aw.toml");
                let (_, hook) = manifest.split_once("[[hook]]\nname = \"mcp\"").unwrap();
                std::fs::write(
                    root.join("aw.toml"),
                    format!("{manifest}\n[[hook]]\nname = \"mcp-again\"{hook}"),
                )
                .unwrap();
                crate::command::aw_manifest::approve(&engines.agent_engine, session, &mut base);
            }
            for mode in [LaunchMode::Stdio, LaunchMode::Acp] {
                for non_interactive in [false, true] {
                    let context = format!(
                        "{name}/{kind:?}/workspace={workspace}/{mode:?}/headless={non_interactive}"
                    );
                    let result = engines.agent_engine.resolve_agent_options(
                        session,
                        &agent,
                        &AgentRunOptions {
                            non_interactive,
                            launch_mode: mode,
                            initial_prompt: Some("Review this workspace".into()),
                            aw_manifest: base.aw_manifest.clone(),
                            workspace_plan: plan.clone(),
                            ..Default::default()
                        },
                        &AgentCredentials::default(),
                    );
                    // Explicit supported combinations, independent of the
                    // implementation's capability predicates.
                    let project_supported =
                        matches!(name, "claude" | "codex" | "copilot" | "antigravity" | "aw");
                    let acp_supported = matches!(name, "opencode" | "cline") && workspace == 0;
                    let supported = if mode == LaunchMode::Acp {
                        acp_supported
                    } else {
                        workspace == 0 || project_supported
                    };
                    if !supported {
                        assert!(result.is_err(), "unexpected admission: {context}");
                        continue;
                    }
                    let resolved = result.unwrap_or_else(|e| panic!("{context}: {e}"));
                    let options = resolved;
                    options
                        .mount_guard
                        .as_ref()
                        .expect("mount identity guard")
                        .verify()
                        .unwrap();
                    assert_eq!(options.interactive, !non_interactive, "{context}");
                    assert_eq!(options.acp, mode == LaunchMode::Acp, "{context}");
                    assert_eq!(options.builtin_launch.is_some(), builtin, "{context}");
                    assert_eq!(
                        options.project_workspace.is_some(),
                        workspace != 0,
                        "{context}"
                    );
                    assert!(options.host_env.is_some(), "{context}");
                    assert_eq!(
                        options
                            .overlays
                            .iter()
                            .filter(|o| o.container_path.ends_with("tools/.mcp.json"))
                            .map(|o| o.permission)
                            .collect::<Vec<_>>(),
                        [awman::engine::container::options::OverlayPermission::ReadOnly]
                            [..usize::from(name == "aw")],
                        "{context}"
                    );
                    for overlay in &options.overlays {
                        assert!(
                            overlay.host_path.exists(),
                            "missing launch input: {context}"
                        );
                    }
                    if workspace != 0 {
                        for guest in ["/workspace/repos/api", "/workspace/repos/web"] {
                            assert!(
                                options
                                    .overlays
                                    .iter()
                                    .any(|o| o.container_path == std::path::Path::new(guest)),
                                "{context}: missing {guest}"
                            );
                        }
                    }
                }
            }
        }
    }
}

macro_rules! agent_case {
    ($test:ident, $name:literal) => {
        #[test]
        fn $test() {
            check(
                concat!("command::project::chat_exec::matrix::", stringify!($test)),
                $name,
            );
        }
    };
}
agent_case!(aw_launch_matrix, "aw");
agent_case!(claude_launch_matrix, "claude");
agent_case!(codex_launch_matrix, "codex");
agent_case!(opencode_launch_matrix, "opencode");
agent_case!(opencode_v2_launch_matrix, "opencode-v2");
agent_case!(cursor_launch_matrix, "cursor");
agent_case!(copilot_launch_matrix, "copilot");
agent_case!(cline_launch_matrix, "cline");
agent_case!(antigravity_launch_matrix, "antigravity");
