//! #141 and #160 through the production chat/exec launch path; runtime
//! creation is recorded. Skill collisions warn and never refuse, and no
//! repository folder is ever masked.
use super::*;
use crate::command::project::journeys::World;
use awman::{
    command::dispatch::catalogue::SessionWorktreeTarget,
    data::{
        fs::SkillDirs,
        message::RecordingMessageSink,
        project::SetupSource,
        skill_warning::{SkillOutcome, SkillResolution, SkillSourceKind, SkillWarningKind},
    },
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Written into every repository skill body; never part of a warning.
const SENTINEL: &str = "SENTINEL-BODY-0160";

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

/// The definition from issue #160, reduced to what a launch needs: a native
/// home skills directory and no `repo_skill_discovery` declaration.
const PI: &str = "schema = 1\ndisplay_name = 'Pi'\n[run]\ncommand = ['pi']\nnon_interactive = '--print'\n[settings]\nskills_dir = '.pi/agent/skills'\n[image]\ninstall = ['true']\n";

/// The minimal #160 layout selects `.agents/skills`; with no competing
/// folder, an undeclared adapter launches without a false warning.
#[tokio::test]
async fn an_undeclared_custom_agent_selects_the_only_agents_folder_without_a_false_collision() {
    use crate::command::project::journeys::shared;
    use awman::engine::agent::registry::AgentRegistry;
    let w = World::new("command::project::chat_exec::skill_delivery::an_undeclared_custom_agent_selects_the_only_agents_folder_without_a_false_collision");
    w.docker.on(&["run"]).read_stdin();
    put(&w.api.join(".agents/skills"), "guide", SENTINEL);
    let project = w.create("Only agents skills", SetupSource::PrimaryRepo);
    let path = w.api.join(".awman/agents/pi.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, PI).unwrap();
    let name = AgentName::new("pi").unwrap();
    let untrusted = AgentRegistry::load_untrusted(&w.env, &name, Some(&w.api)).unwrap();
    AgentRegistry::record_approval(&w.env, untrusted.definition(), Some(&w.api)).unwrap();
    let ran = w
        .run(
            &shared(w.tab(project.metadata.id, None, None)),
            "chat",
            &["--agent", "pi", "--headless"],
        )
        .await;
    ran.succeeded();
    let launch = ran
        .launches
        .iter()
        .find(|l| l.argv.iter().any(|a| a == "pi"))
        .unwrap();
    assert!(launch
        .mounts
        .iter()
        .any(|(guest, (_, read_only))| guest.ends_with("/.pi/agent/skills") && *read_only));
    for guest in launch
        .mounts
        .keys()
        .filter(|guest| guest.starts_with("/workspace/repos/"))
    {
        assert!(
            ["/workspace/repos/api", "/workspace/repos/web"].contains(&guest.as_str()),
            "unexpected repository overlay: {guest}"
        );
    }
    assert!(!ran.output.contains("skill collision:"), "{}", ran.output);
    assert!(!ran.output.contains(SENTINEL), "{}", ran.output);
}

/// With further discoverable folders, the same adapter launches under both
/// setup sources and every overlay variant, and names the competing paths.
#[tokio::test]
async fn a_custom_agent_without_discovery_declaration_launches_with_agents_skills_and_warns() {
    use crate::command::project::journeys::shared;
    use awman::engine::agent::registry::AgentRegistry;
    let w = World::new("command::project::chat_exec::skill_delivery::a_custom_agent_without_discovery_declaration_launches_with_agents_skills_and_warns");
    w.docker.on(&["run"]).read_stdin();
    // The reporter's layout: the primary repository's `.agents/skills`, and
    // further folders the agent discovers on its own.
    put(&w.api.join(".agents/skills"), "guide", SENTINEL);
    put(&w.api.join(".claude/skills"), "other", SENTINEL);
    put(&w.web.join(".pi/skills"), "sibling", SENTINEL);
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
            put(&project.dir.join(".awman/skills"), "guide", SENTINEL);
            project.dir.clone()
        } else {
            w.api.clone()
        };
        let definition = root.join(".awman/agents/pi.toml");
        std::fs::create_dir_all(definition.parent().unwrap()).unwrap();
        std::fs::write(&definition, PI).unwrap();
        let agent = AgentName::new("pi").unwrap();
        let untrusted = AgentRegistry::load_untrusted(&w.env, &agent, Some(&root)).unwrap();
        AgentRegistry::record_approval(&w.env, untrusted.definition(), Some(&root)).unwrap();
        for overlay in [None, Some("skill(*)"), Some("skill(guide)")] {
            let context = format!("{source:?}/{overlay:?}");
            let session = shared(w.tab(project.metadata.id, None, None));
            let mut args = vec!["--agent", "pi", "--headless"];
            if let Some(overlay) = overlay {
                args.extend(["--overlay", overlay]);
            }
            let ran = w.run(&session, "chat", &args).await;
            ran.succeeded();
            let launch = ran
                .launches
                .iter()
                .find(|launch| launch.argv.iter().any(|a| a == "pi"))
                .unwrap_or_else(|| panic!("{context}: no pi launch\n{}", ran.output));
            for guest in launch.mounts.keys() {
                if guest.starts_with("/workspace/repos/") {
                    assert!(
                        ["/workspace/repos/api", "/workspace/repos/web"].contains(&guest.as_str()),
                        "{context}: mount inside a repository: {guest}"
                    );
                }
            }
            let (_, (_, read_only)) = launch
                .mounts
                .iter()
                .find(|(guest, _)| guest.ends_with("/.pi/agent/skills"))
                .unwrap_or_else(|| panic!("{context}: no native skills mount {:?}", launch.mounts));
            assert!(*read_only, "{context}");
            let output = &ran.output;
            assert!(output.contains("skill collision:"), "{context}\n{output}");
            // The other folders the agent discovers are named with their
            // repository, and the fix names the definition setting.
            for folder in [w.api.join(".claude/skills"), w.web.join(".pi/skills")] {
                assert!(
                    output.contains(&folder.display().to_string()),
                    "{context}: {}\n{output}",
                    folder.display()
                );
            }
            assert!(
                output.contains("settings.repo_skill_discovery in the pi agent definition"),
                "{context}\n{output}"
            );
            assert!(
                output.contains("the agent's own precedence decides"),
                "{context}\n{output}"
            );
            if source == SetupSource::Project {
                // The repository's `.agents/skills/guide` shares the selected
                // skill's name; awman cannot choose for the agent.
                assert!(
                    output.contains(&w.api.join(".agents/skills").display().to_string()),
                    "{context}\n{output}"
                );
            }
            assert!(!output.contains(SENTINEL), "{context}: contents leaked");
            assert!(!output.contains("skill_delivery_unsupported"), "{context}");
        }
    }
}

/// The definition `awman new agent <name> --from pi` writes validates and
/// approves as-is, declares Pi's folders, and its first declared folder
/// (`.pi/skills`) is the primary repository's setup source. The other
/// existing candidate is named in a warning with the setting that picks
/// one, and the launch goes ahead.
#[tokio::test]
async fn the_shipped_pi_example_validates_and_selects_its_first_declared_folder() {
    use crate::command::project::journeys::shared;
    use awman::{
        command::commands::new::agent::EXAMPLE_PI, engine::agent::registry::AgentRegistry,
    };
    let w = World::new("command::project::chat_exec::skill_delivery::the_shipped_pi_example_validates_and_selects_its_first_declared_folder");
    w.docker.on(&["run"]).read_stdin();
    put(&w.api.join(".pi/skills"), "declared", SENTINEL);
    put(&w.api.join(".agents/skills"), "fallback", SENTINEL);
    let project = w.create("Pi example", SetupSource::PrimaryRepo);
    let definition = w.api.join(".awman/agents/pi.toml");
    std::fs::create_dir_all(definition.parent().unwrap()).unwrap();
    std::fs::write(&definition, EXAMPLE_PI).unwrap();
    let agent = AgentName::new("pi").unwrap();
    let untrusted = AgentRegistry::load_untrusted(&w.env, &agent, Some(&w.api)).unwrap();
    AgentRegistry::record_approval(&w.env, untrusted.definition(), Some(&w.api)).unwrap();
    let mut session = w.tab(project.metadata.id, None, None);
    awman::command::project::session::ProjectSessionBinder::new(&w.store(), &w.git())
        .with_env(&w.env)
        .pin_for_invocation(
            &mut session,
            &awman::command::project::session::BindingAuthorizer::LocalOwner,
        )
        .unwrap();
    let resolved = AgentRegistry::resolve_for_session(&session, &agent).unwrap();
    let def = resolved.definition();
    assert_eq!(
        def.repo_skill_discovery.as_deref(),
        Some(&[".pi/skills".to_string(), ".agents/skills".to_string()][..])
    );
    let discovered = awman::command::project::skills::discover(&session, &def, false, &[]).unwrap();
    assert_eq!(discovered.names(), ["declared"]);
    let warning = discovered
        .warnings
        .iter()
        .find(|w| w.kind == SkillWarningKind::SetupCandidateNotSelected)
        .unwrap_or_else(|| panic!("{:#?}", discovered.warnings));
    assert_eq!(warning.subject.path, w.api.join(".pi/skills"));
    assert_eq!(
        warning.other.as_ref().unwrap().path,
        w.api.join(".agents/skills")
    );
    assert_eq!(warning.resolution, SkillResolution::SetSetupDir);
    let ran = w
        .run(&shared(session), "chat", &["--agent", "pi", "--headless"])
        .await;
    ran.succeeded();
    assert!(ran
        .launches
        .iter()
        .any(|l| l.argv.iter().any(|a| a == "pi")));
    assert!(ran.output.contains("skills.setupDir"), "{}", ran.output);
    assert!(!ran.output.contains(SENTINEL));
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

/// One cell of the matrix. The selected source (codex's first declared
/// folder `.codex/skills` in the tab's primary repository, or the project's
/// `.awman/skills`) is delivered whole; every `.agents/skills` on the way to
/// the working directory, in every mounted checkout, stays visible and is
/// reported exactly once; nothing is mounted inside a repository; and no
/// source file is changed.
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
        w.api.join(".codex/skills")
    };
    put(&setup, "guide", "selected");
    if source == SetupSource::PrimaryRepo {
        put(&w.web.join(".codex/skills"), "guide", "selected web");
    }
    let globals = SkillDirs::from_env(&w.env, None).unwrap().global_dir();
    put(&globals, "guide", "global shadow");
    std::fs::write(
        globals.join("guide/global-only.txt"),
        "must not survive whole-skill replacement",
    )
    .unwrap();
    put(&globals, "extra", "requested global");
    // Distinct files prove that the inventory reads the real mounted checkouts.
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
        if source == SetupSource::PrimaryRepo {
            // The worktree's copy of the selected folder is the selected
            // source seen at its own path, never a collision.
            let body = if slug == "web" {
                "selected web"
            } else {
                "selected"
            };
            put(&checkout.join(".codex/skills"), "guide", body);
        }
        roots.push(checkout);
    }
    for root in &roots {
        for ancestor in ["", "src", "src/nested"] {
            put(
                &root.join(ancestor).join(".agents/skills"),
                "unselected",
                SENTINEL,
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
        .chain((source == SetupSource::PrimaryRepo).then(|| w.web.join(".codex/skills")))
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
            let bus = EventBus::new(4096);
            let mut log = bus.subscribe_log();
            let command = if exec { "exec prompt" } else { "chat" };
            let frontend = ApiDispatchFrontend::new(command, &[], bus.sender());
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
                .run_with_frontend(Box::new(frontend))
                .await
            } else {
                ChatCommand::new(launch_flags, e, session)
                    .run_with_frontend(Box::new(frontend))
                    .await
            };
            let mut output = String::new();
            while let Ok(event) = log.try_recv() {
                output.push_str(&serde_json::to_string(&event).unwrap());
                output.push('\n');
            }
            let context = format!(
                "{source:?}/{primary:?}/{subdir:?}/worktree={worktree}/{overlay:?}/exec={exec}"
            );
            // The recording runtime stops every launch at build: the launch
            // went ahead past every skill check.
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
            assert!(!delivered.contains_key(Path::new("unselected/SKILL.md")));
            let view = launch.project_workspace.as_ref().unwrap();
            let guests: Vec<_> = view
                .plan()
                .repos()
                .iter()
                .map(|r| r.guest_path.clone())
                .collect();
            for mount in &launch.overlays {
                if mount.container_path.starts_with("/workspace/repos") {
                    assert!(
                        guests.contains(&mount.container_path),
                        "{context}: mount inside a repository: {mount:?}"
                    );
                }
            }
            for repo in view.plan().repos() {
                assert_eq!(repo.host_path != repo.original_root, worktree, "{context}");
                if source == SetupSource::PrimaryRepo
                    && repo.original_root == setup_root(&w, primary)
                {
                    let own = repo.host_path.join(".codex/skills");
                    assert!(
                        !launch
                            .skill_warnings
                            .iter()
                            .any(|w| w.other.as_ref().is_some_and(|o| o.path == own)),
                        "{context}: the selected folder warned about itself: {:#?}",
                        launch.skill_warnings
                    );
                }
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
                    let folder = repo.host_path.join(ancestor).join(".agents/skills");
                    let warning = launch
                        .skill_warnings
                        .iter()
                        .find(|w| {
                            w.kind == SkillWarningKind::RepositoryDiscovery
                                && w.other.as_ref().is_some_and(|o| o.path == folder)
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "{context}: {}: {:#?}",
                                folder.display(),
                                launch.skill_warnings
                            )
                        });
                    assert_eq!(warning.outcome, SkillOutcome::AgentDecides, "{context}");
                    assert!(
                        matches!(
                            &warning.other.as_ref().unwrap().source,
                            SkillSourceKind::RepositoryDiscovery { repository, declared: true }
                                if repository.as_str() == repo.slug.as_str()
                        ),
                        "{context}: {warning:?}"
                    );
                    // The visible folder is still the repository's own. (A
                    // failed build removes attempt-owned session worktrees.)
                    if !worktree {
                        assert!(folder.join("unselected/SKILL.md").is_file(), "{context}");
                    }
                }
            }
            if source == SetupSource::PrimaryRepo {
                // The primary's `.agents/skills` is also a setup candidate
                // that lost to the declared `.codex/skills`.
                let primary_root = setup_root(&w, primary);
                let warning = launch
                    .skill_warnings
                    .iter()
                    .find(|w| w.kind == SkillWarningKind::SetupCandidateNotSelected)
                    .unwrap_or_else(|| panic!("{context}: {:#?}", launch.skill_warnings));
                assert_eq!(
                    warning.subject.path,
                    primary_root.join(".codex/skills"),
                    "{context}"
                );
                assert_eq!(
                    warning.other.as_ref().unwrap().path,
                    primary_root.join(".agents/skills"),
                    "{context}"
                );
                assert_eq!(warning.resolution, SkillResolution::SetSetupDir);
            }
            if overlay == Some("skill(*)") {
                // The selected skill replaces the whole global one.
                let collision = launch
                    .skill_warnings
                    .iter()
                    .find(|w| w.kind == SkillWarningKind::DeliveredNameCollision)
                    .unwrap_or_else(|| panic!("{context}: {:#?}", launch.skill_warnings));
                assert_eq!(collision.subject.source, SkillSourceKind::SelectedSetup);
                assert_eq!(
                    collision.other.as_ref().unwrap().path,
                    globals.join("guide"),
                    "{context}"
                );
            }
            // Each warning reaches the user once, before the agent starts,
            // and none carries skill contents.
            assert!(!launch.skill_warnings.is_empty(), "{context}");
            for warning in &launch.skill_warnings {
                assert_eq!(
                    output.matches(&warning.text()).count(),
                    1,
                    "{context}: {}\n{output}",
                    warning.text()
                );
            }
            assert!(!output.contains(SENTINEL), "{context}: contents leaked");
        }
    }
    assert_eq!(trees.iter().map(|p| files(p)).collect::<Vec<_>>(), before);
}

/// The primary repository a tab selects (the setup root for primary-repo setup).
fn setup_root(w: &World, primary: Option<&str>) -> PathBuf {
    match primary {
        Some("web") => w.web.clone(),
        _ => w.api.clone(),
    }
}
