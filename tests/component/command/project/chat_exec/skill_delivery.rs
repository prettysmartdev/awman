//! #141 through the production chat/exec launch path; runtime creation is recorded.
use super::*;
use crate::command::project::journeys::World;
use awman::{
    command::dispatch::catalogue::SessionWorktreeTarget,
    data::{fs::SkillDirs, message::RecordingMessageSink, project::SetupSource},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

fn put(root: &Path, name: &str, body: &str) {
    std::fs::create_dir_all(root.join(name)).unwrap();
    std::fs::write(root.join(name).join("SKILL.md"), body).unwrap();
    std::fs::write(
        root.join(name).join("helper.txt"),
        format!("helper: {body}"),
    )
    .unwrap();
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(
                    path.strip_prefix(root).unwrap().into(),
                    std::fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[tokio::test]
async fn a_project_enabled_custom_agent_without_discovery_knowledge_refuses_before_preparation() {
    use crate::command::project::journeys::shared;
    use awman::engine::agent::registry::AgentRegistry;
    let w = World::new("command::project::chat_exec::skill_delivery::a_project_enabled_custom_agent_without_discovery_knowledge_refuses_before_preparation");
    for source in [SetupSource::PrimaryRepo, SetupSource::Project] {
        let project = w.create(
            if source == SetupSource::Project {
                "Custom owned"
            } else {
                "Custom primary"
            },
            source,
        );
        let root = if source == SetupSource::Project {
            &project.dir
        } else {
            &w.api
        };
        let definition = root.join(".awman/agents/pi.toml");
        std::fs::create_dir_all(definition.parent().unwrap()).unwrap();
        std::fs::write(&definition, "schema = 1\ndisplay_name = 'Pi'\n[run]\ncommand = ['pi']\nnon_interactive = '--print'\n[image]\ninstall = ['true']\n").unwrap();
        let agent = AgentName::new("pi").unwrap();
        let untrusted = AgentRegistry::load_untrusted(&w.env, &agent, Some(root)).unwrap();
        AgentRegistry::record_approval(&w.env, untrusted.definition(), Some(root)).unwrap();
        put(
            &w.web.join(".agents/skills"),
            "unselected",
            "secondary repository",
        );
        for overlay in [None, Some("skill(*)"), Some("skill(guide)")] {
            let session = shared(w.tab(project.metadata.id, None, None));
            let mut args = vec!["--agent", "pi", "--headless"];
            if let Some(overlay) = overlay {
                args.extend(["--overlay", overlay]);
            }
            let mark = w.docker.calls().len();
            let result = w.run(&session, "chat", &args).await;
            let error = result.result.unwrap_err().to_string();
            assert!(
                error.contains("skill_delivery_unsupported") && error.contains("cannot isolate"),
                "{source:?}/{overlay:?}: {error}"
            );
            assert!(w.docker.calls().iter().skip(mark).all(|call| call
                .argv
                .first()
                .is_none_or(|verb| !["build", "run", "exec", "image"].contains(&verb.as_str()))));
        }
    }
}

/// A launch target: the tab's primary repository slug and subdirectory.
type Target = (Option<&'static str>, Option<&'static str>);
const PRIMARY: Target = (None, None);
const WEB: Target = (Some("web"), None);
const WEB_NESTED: Target = (Some("web"), Some("src/nested"));

/// The matrix is split so its cells run in parallel: one test per command in
/// the original checkouts, and per command and target in a session worktree
/// (each worktree launch creates real checkouts). Every overlay runs in each.
mod primary_secondary_worktree_and_nested_skills_keep_the_selected_source {
    use super::*;
    const SOURCE: SetupSource = SetupSource::PrimaryRepo;

    #[tokio::test]
    async fn chat_in_the_checkout() {
        let id = "command::project::chat_exec::skill_delivery::primary_secondary_worktree_and_nested_skills_keep_the_selected_source::chat_in_the_checkout";
        check_source(SOURCE, false, false, &[PRIMARY, WEB, WEB_NESTED], id).await;
    }

    #[tokio::test]
    async fn exec_in_the_checkout() {
        let id = "command::project::chat_exec::skill_delivery::primary_secondary_worktree_and_nested_skills_keep_the_selected_source::exec_in_the_checkout";
        check_source(SOURCE, false, true, &[PRIMARY, WEB, WEB_NESTED], id).await;
    }

    mod chat_in_a_session_worktree {
        use super::*;
        #[tokio::test]
        async fn primary() {
            let id = "command::project::chat_exec::skill_delivery::primary_secondary_worktree_and_nested_skills_keep_the_selected_source::chat_in_a_session_worktree::primary";
            check_source(SOURCE, true, false, &[PRIMARY], id).await;
        }

        #[tokio::test]
        async fn web() {
            let id = "command::project::chat_exec::skill_delivery::primary_secondary_worktree_and_nested_skills_keep_the_selected_source::chat_in_a_session_worktree::web";
            check_source(SOURCE, true, false, &[WEB], id).await;
        }

        #[tokio::test]
        async fn web_nested() {
            let id = "command::project::chat_exec::skill_delivery::primary_secondary_worktree_and_nested_skills_keep_the_selected_source::chat_in_a_session_worktree::web_nested";
            check_source(SOURCE, true, false, &[WEB_NESTED], id).await;
        }
    }

    mod exec_in_a_session_worktree {
        use super::*;
        #[tokio::test]
        async fn primary() {
            let id = "command::project::chat_exec::skill_delivery::primary_secondary_worktree_and_nested_skills_keep_the_selected_source::exec_in_a_session_worktree::primary";
            check_source(SOURCE, true, true, &[PRIMARY], id).await;
        }

        #[tokio::test]
        async fn web() {
            let id = "command::project::chat_exec::skill_delivery::primary_secondary_worktree_and_nested_skills_keep_the_selected_source::exec_in_a_session_worktree::web";
            check_source(SOURCE, true, true, &[WEB], id).await;
        }

        #[tokio::test]
        async fn web_nested() {
            let id = "command::project::chat_exec::skill_delivery::primary_secondary_worktree_and_nested_skills_keep_the_selected_source::exec_in_a_session_worktree::web_nested";
            check_source(SOURCE, true, true, &[WEB_NESTED], id).await;
        }
    }
}

mod project_owned_setup_keeps_the_selected_source_across_checkouts_and_overlays {
    use super::*;
    const SOURCE: SetupSource = SetupSource::Project;

    #[tokio::test]
    async fn chat_in_the_checkout() {
        let id = "command::project::chat_exec::skill_delivery::project_owned_setup_keeps_the_selected_source_across_checkouts_and_overlays::chat_in_the_checkout";
        check_source(SOURCE, false, false, &[PRIMARY, WEB, WEB_NESTED], id).await;
    }

    #[tokio::test]
    async fn exec_in_the_checkout() {
        let id = "command::project::chat_exec::skill_delivery::project_owned_setup_keeps_the_selected_source_across_checkouts_and_overlays::exec_in_the_checkout";
        check_source(SOURCE, false, true, &[PRIMARY, WEB, WEB_NESTED], id).await;
    }

    mod chat_in_a_session_worktree {
        use super::*;
        #[tokio::test]
        async fn primary() {
            let id = "command::project::chat_exec::skill_delivery::project_owned_setup_keeps_the_selected_source_across_checkouts_and_overlays::chat_in_a_session_worktree::primary";
            check_source(SOURCE, true, false, &[PRIMARY], id).await;
        }

        #[tokio::test]
        async fn web() {
            let id = "command::project::chat_exec::skill_delivery::project_owned_setup_keeps_the_selected_source_across_checkouts_and_overlays::chat_in_a_session_worktree::web";
            check_source(SOURCE, true, false, &[WEB], id).await;
        }

        #[tokio::test]
        async fn web_nested() {
            let id = "command::project::chat_exec::skill_delivery::project_owned_setup_keeps_the_selected_source_across_checkouts_and_overlays::chat_in_a_session_worktree::web_nested";
            check_source(SOURCE, true, false, &[WEB_NESTED], id).await;
        }
    }

    mod exec_in_a_session_worktree {
        use super::*;
        #[tokio::test]
        async fn primary() {
            let id = "command::project::chat_exec::skill_delivery::project_owned_setup_keeps_the_selected_source_across_checkouts_and_overlays::exec_in_a_session_worktree::primary";
            check_source(SOURCE, true, true, &[PRIMARY], id).await;
        }

        #[tokio::test]
        async fn web() {
            let id = "command::project::chat_exec::skill_delivery::project_owned_setup_keeps_the_selected_source_across_checkouts_and_overlays::exec_in_a_session_worktree::web";
            check_source(SOURCE, true, true, &[WEB], id).await;
        }

        #[tokio::test]
        async fn web_nested() {
            let id = "command::project::chat_exec::skill_delivery::project_owned_setup_keeps_the_selected_source_across_checkouts_and_overlays::exec_in_a_session_worktree::web_nested";
            check_source(SOURCE, true, true, &[WEB_NESTED], id).await;
        }
    }
}

async fn check_source(
    source: SetupSource,
    worktree: bool,
    exec: bool,
    targets: &[Target],
    id: &'static str,
) {
    let w = World::new(id);
    let project = w.create(
        if source == SetupSource::Project {
            "Owned"
        } else {
            "Primary"
        },
        source,
    );
    let setup = if source == SetupSource::Project {
        project.dir.join(".awman/skills")
    } else {
        w.api.join(".claude/skills")
    };
    put(&setup, "guide", "selected");
    if source == SetupSource::PrimaryRepo {
        put(&w.web.join(".claude/skills"), "guide", "selected web");
    }
    let globals = SkillDirs::from_env(&w.env, None).unwrap().global_dir();
    put(&globals, "guide", "global shadow");
    std::fs::write(
        globals.join("guide/global-only.txt"),
        "must not survive whole-skill replacement",
    )
    .unwrap();
    put(&globals, "extra", "requested global");
    // Distinct files prove that worktree masks use the real mounted checkouts.
    let mut roots = vec![w.api.clone(), w.web.clone()];
    let branch = if source == SetupSource::Project {
        "owned-skills"
    } else {
        "primary-skills"
    };
    for (slug, root) in [("api", &w.api), ("web", &w.web)] {
        let checkout = w.s.work().join(format!("{branch}-{slug}"));
        w.git()
            .create_worktree_logged(
                root,
                &checkout,
                branch,
                &mut RecordingMessageSink::default(),
            )
            .unwrap();
        roots.push(checkout);
    }
    for root in &roots {
        for ancestor in ["", "src", "src/nested"] {
            put(
                &root.join(ancestor).join(".agents/skills"),
                "unselected",
                &root.to_string_lossy(),
            );
        }
    }
    for root in [&w.api, &w.web] {
        w.git()
            .commit_all_logged(
                root,
                "repository skills",
                &mut RecordingMessageSink::default(),
            )
            .unwrap();
    }
    let trees: Vec<_> = roots
        .iter()
        .flat_map(|root| {
            ["", "src", "src/nested"].map(|part| root.join(part).join(".agents/skills"))
        })
        .chain([setup.clone(), globals.to_path_buf()])
        .chain((source == SetupSource::PrimaryRepo).then(|| w.web.join(".claude/skills")))
        .collect();
    let before: Vec<_> = trees.iter().map(|p| files(p)).collect();
    for &(primary, subdir) in targets {
        for overlay in [None, Some("skill(*)"), Some("skill(guide),skill(extra)")] {
            let mut session = w.tab(project.metadata.id, primary, subdir);
            awman::command::project::session::ProjectSessionBinder::new(&w.store(), &w.git())
                .with_env(&w.env)
                .pin_for_invocation(
                    &mut session,
                    &awman::command::project::session::BindingAuthorizer::LocalOwner,
                )
                .unwrap();
            prepared(&mut session);
            let runtime = Arc::new(Runtime::new());
            let e = engines(&w.s, &session, runtime.clone());
            let mut launch_flags = flags();
            launch_flags.overlay = overlay.into_iter().map(str::to_string).collect();
            launch_flags.session_worktree =
                worktree.then(|| SessionWorktreeTarget::Branch(branch.into()));
            let result = if exec {
                ExecPromptCommand::new(
                    ExecPromptCommandFlags {
                        prompt: Some("review".into()),
                        session: launch_flags,
                        ..Default::default()
                    },
                    e,
                    session,
                )
                .run_with_frontend(Box::new(frontend("exec prompt")))
                .await
            } else {
                ChatCommand::new(launch_flags, e, session)
                    .run_with_frontend(Box::new(frontend("chat")))
                    .await
            };
            let context = format!(
                "{source:?}/{primary:?}/{subdir:?}/worktree={worktree}/{overlay:?}/exec={exec}"
            );
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains("captured project launch"),
                "{context}: {error}"
            );
            let launches = runtime.launches.lock().unwrap();
            let launch = launches.last().expect(&context);
            // The recording backend validates before capture. A
            // failed build can then clean up attempt-owned secondary
            // worktrees; inspect retained carriers and mount specs.
            let carrier = launch
                .overlays
                .iter()
                .find(|m| m.container_path == Path::new("/home/awman/.codex/skills"))
                .unwrap();
            assert_eq!(
                carrier.permission,
                awman::data::config::overlays::OverlayPermission::ReadOnly
            );
            let delivered = files(&carrier.host_path);
            let expected = if source == SetupSource::PrimaryRepo && primary == Some("web") {
                "selected web"
            } else {
                "selected"
            };
            assert_eq!(
                delivered[Path::new("guide/SKILL.md")],
                expected.as_bytes(),
                "{context}"
            );
            assert_eq!(
                delivered[Path::new("guide/helper.txt")],
                format!("helper: {expected}").as_bytes(),
                "{context}"
            );
            assert_eq!(
                delivered.len(),
                if overlay.is_some() { 4 } else { 2 },
                "{context}: {delivered:?}"
            );
            for repo in launch.project_workspace.as_ref().unwrap().plan().repos() {
                assert_eq!(repo.host_path != repo.original_root, worktree, "{context}");
                let nested = launch
                    .working_dir
                    .as_ref()
                    .unwrap()
                    .starts_with(repo.guest_path.join("src/nested"));
                for ancestor in if nested {
                    vec!["", "src", "src/nested"]
                } else {
                    vec![""]
                } {
                    let guest = repo.guest_path.join(ancestor).join(".agents/skills");
                    let mask_at = launch
                        .overlays
                        .iter()
                        .position(|m| m.container_path == guest)
                        .unwrap();
                    let root_at = launch
                        .overlays
                        .iter()
                        .position(|m| m.container_path == repo.guest_path)
                        .unwrap();
                    assert!(root_at < mask_at, "{context}: parent-first masks");
                    let mask = &launch.overlays[mask_at];
                    assert_eq!(
                        mask.permission,
                        awman::data::config::overlays::OverlayPermission::ReadOnly
                    );
                    assert!(files(&mask.host_path).is_empty(), "{context}");
                }
            }
        }
    }
    assert_eq!(trees.iter().map(|p| files(p)).collect::<Vec<_>>(), before);
}
