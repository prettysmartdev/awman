//! Image identity, Unicode project names, companion trust and preserved
//! refusals for custom agents in named projects (WI 0161 findings 1, 4 and
//! 5), through the production commands and an owned fake `docker`.
use super::super::journeys::shared;
use super::named_projects::*;
use super::CONTEXT_HEADING;
use awman::data::project::SetupSource;
use std::collections::BTreeSet;

/// A minimal headless definition whose entrypoint is `pi`.
const PI_LIKE: &str = "schema = 1\ndisplay_name = \"Pi\"\n[run]\ncommand = [\"pi\"]\nnon_interactive = \"--print\"\n[image]\ninstall = [\"true\"]\n";

/// Row 13: `pi`, `pi-` and `pi_` defined together get three distinct, valid
/// references under both setup sources; each is built, inspected and run at
/// that one reference. A 64-character and a mixed-separator name launch.
/// An image left at `pi`'s exact reference by another recipe is rebuilt
/// before `pi` runs.
#[tokio::test(flavor = "multi_thread")]
async fn similar_agent_names_get_distinct_images_built_and_run_at_one_reference() {
    let long = "a".repeat(64);
    let names = ["pi", "pi-", "pi_", long.as_str(), "a-_b"];
    for source in [SetupSource::Project, SetupSource::PrimaryRepo] {
        let w = world("command::project::custom_agents::identity_and_trust::similar_agent_names_get_distinct_images_built_and_run_at_one_reference");
        let record = w.create(&format!("Names {source:?}"), source);
        let setup = setup_of(&w, &record, source);
        for name in names {
            define_as(&w, Scope::Setup, &setup, name, PI_LIKE, None);
        }
        let session = shared(w.tab(record.metadata.id, None, None));
        let mut seen = BTreeSet::new();
        for name in names {
            let what = format!("{source:?} {name}");
            let expected = expected_image(&w, &record, source, name);
            let out = run_as(&w, &session, "exec prompt", &["--agent", name, "go"], "pi").await;
            assert!(
                matches!(out.ran.result, Ok(0)),
                "{what}: {}",
                out.ran.output
            );
            assert_eq!(out.agents.len(), 1, "{what}");
            assert_eq!(image_of(&out.agents[0].launch, "pi"), expected, "{what}");
            assert!(
                built_tags(&out.ran.builds).contains(&expected),
                "{what}: built at the reference it runs"
            );
            assert_eq!(out.agents[0].prompt.matches(CONTEXT_HEADING).count(), 1);
            // A valid reference: lowercase, one tag, components joined by
            // `.`, `_`, `__` or dashes, never ending in a separator.
            let (repo, tag) = expected.rsplit_once(':').unwrap();
            assert_eq!(tag, "latest");
            assert!(repo.len() <= 255, "{what}");
            assert!(
                repo.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c)),
                "{what}: {repo}"
            );
            assert!(!repo.ends_with(['.', '_', '-']), "{what}: {repo}");
            assert!(seen.insert(expected), "{what}: reference reused");
            w.settle_images();
        }
        let tags: Vec<String> = seen.iter().cloned().collect();
        assert!(
            tags.iter().any(|t| t.ends_with("-pi.c5ad6cc121a4:latest")),
            "{tags:?}"
        );
        assert!(
            tags.iter().any(|t| t.ends_with("-pi.506de54180f4:latest")),
            "{tags:?}"
        );
        assert!(tags.iter().any(|t| t.ends_with("-pi:latest")), "{tags:?}");

        // Every image is current now. Leave another recipe's image at `pi`'s
        // exact reference: `pi` is rebuilt there, and `pi-` is not.
        let pi = expected_image(&w, &record, source, "pi");
        let other = expected_image(&w, &record, source, "pi-");
        // The fake engine's image store answers inspections by reference:
        // put `pi-`'s image (its labels and ID) at `pi`'s reference.
        let store = w.docker.dir().join("images");
        let key = |tag: &str| tag.bytes().map(|b| format!("{b:02x}")).collect::<String>();
        for suffix in ["", ".id"] {
            std::fs::copy(
                store.join(format!("{}{suffix}", key(&other))),
                store.join(format!("{}{suffix}", key(&pi))),
            )
            .unwrap();
        }
        let out = run_as(&w, &session, "exec prompt", &["--agent", "pi", "go"], "pi").await;
        assert!(matches!(out.ran.result, Ok(0)), "{}", out.ran.output);
        assert!(
            built_tags(&out.ran.builds).contains(&pi),
            "{source:?}: pi rebuilt"
        );
        let out = run_as(&w, &session, "exec prompt", &["--agent", "pi-", "go"], "pi").await;
        assert!(matches!(out.ran.result, Ok(0)), "{}", out.ran.output);
        assert!(
            !built_tags(&out.ran.builds).contains(&other),
            "{source:?}: pi- current"
        );
    }
}

/// Row 14: projects named with 43 three-byte and 64 four-byte characters
/// reach chat and a headless prompt under both setup sources, for a custom
/// and a built-in agent. The name appears once in the context, unescaped
/// and intact.
#[tokio::test(flavor = "multi_thread")]
async fn unicode_project_names_reach_chat_and_prompts_under_both_setup_sources() {
    for name in ["界".repeat(43), "🚀".repeat(64)] {
        for source in [SetupSource::Project, SetupSource::PrimaryRepo] {
            let w = world("command::project::custom_agents::identity_and_trust::unicode_project_names_reach_chat_and_prompts_under_both_setup_sources");
            let record = w.create(&name, source);
            let setup = setup_of(&w, &record, source);
            define_as(&w, Scope::Global, &setup, "pi", PI_LIKE, None);
            if source == SetupSource::Project {
                std::fs::create_dir_all(record.dir.join(".awman")).unwrap();
                std::fs::write(record.dir.join(".awman/Dockerfile.codex"), "FROM scratch\n")
                    .unwrap();
            }
            let session = shared(w.tab(record.metadata.id, None, None));
            for (agent, command, args) in [
                ("pi", "chat", vec!["--agent", "pi", "--headless"]),
                ("pi", "exec prompt", vec!["--agent", "pi", "go"]),
                ("codex", "exec prompt", vec!["--agent", "codex", "go"]),
            ] {
                let what = format!(
                    "{} chars {source:?} {agent} {command}",
                    name.chars().count()
                );
                let out = run_as(&w, &session, command, &args, agent).await;
                assert!(
                    matches!(out.ran.result, Ok(0)),
                    "{what}: {:?}\n{}",
                    out.ran.result,
                    out.ran.output
                );
                assert!(!out.ran.output.contains("exceeds length limit"), "{what}");
                let launch = &out
                    .ran
                    .launches
                    .iter()
                    .find(|l| starts(l, agent))
                    .unwrap_or_else(|| panic!("{what}: no launch"));
                let text: String = out
                    .agents
                    .first()
                    .map(|d| d.prompt.clone())
                    .filter(|p| p.contains(CONTEXT_HEADING))
                    .unwrap_or_else(|| launch.argv.join("\n"));
                assert_eq!(text.matches(CONTEXT_HEADING).count(), 1, "{what}: {text}");
                assert_eq!(text.matches(name.as_str()).count(), 1, "{what}: {text}");
                w.settle_images();
            }
        }
    }
}

/// Row 4: a companion edited after approval needs approval again, refused
/// before anything is built; a symlinked companion is refused. Approving the
/// edit launches again.
#[tokio::test(flavor = "multi_thread")]
async fn companion_trust_is_checked_before_preparation() {
    let w = world("command::project::custom_agents::identity_and_trust::companion_trust_is_checked_before_preparation");
    let record = w.create("Maki trust", SetupSource::Project);
    let maki = SHIPPED[2];
    let definition = define_shipped(&w, Scope::Global, &record.dir, &maki);
    let companion = definition.parent().unwrap().join("maki.Dockerfile");
    let session = shared(w.tab(record.metadata.id, None, None));
    let ok = run_as(
        &w,
        &session,
        "exec prompt",
        &["--agent", "maki", "go"],
        "maki",
    )
    .await;
    assert!(matches!(ok.ran.result, Ok(0)), "{}", ok.ran.output);
    w.settle_images();

    std::fs::write(&companion, format!("{MAKI_DOCKERFILE}\nRUN echo edited\n")).unwrap();
    for (command, args) in [
        ("chat", vec!["--agent", "maki", "--headless"]),
        ("exec prompt", vec!["--agent", "maki", "go"]),
    ] {
        let out = run_as(&w, &session, command, &args, "maki").await;
        let error = out.ran.result.as_ref().expect_err("edited companion");
        assert!(
            error.to_string().contains("approv") || error.code().contains("untrusted"),
            "{command}: {error}"
        );
        assert!(out.ran.launches.is_empty(), "{command}");
        assert!(out.ran.builds.is_empty(), "{command}: {:?}", out.ran.builds);
    }
    approve(&w, Scope::Global, &record.dir, "maki");
    let ok = run_as(
        &w,
        &session,
        "exec prompt",
        &["--agent", "maki", "go"],
        "maki",
    )
    .await;
    assert!(matches!(ok.ran.result, Ok(0)), "{}", ok.ran.output);
    let recipe = std::fs::read_to_string(record.dir.join(".awman/Dockerfile.maki")).unwrap();
    assert!(recipe.contains("RUN echo edited"), "{recipe}");
    assert!(
        built_tags(&ok.ran.builds).contains(&expected_image(
            &w,
            &record,
            SetupSource::Project,
            "maki"
        )),
        "the reapproved companion change rebuilds its image at launch"
    );

    // A symlinked companion is never followed.
    let elsewhere = w.s.work().join("elsewhere.Dockerfile");
    std::fs::write(&elsewhere, MAKI_DOCKERFILE).unwrap();
    std::fs::remove_file(&companion).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &companion).unwrap();
    let out = run_as(
        &w,
        &session,
        "exec prompt",
        &["--agent", "maki", "go"],
        "maki",
    )
    .await;
    assert!(out.ran.result.is_err(), "symlinked companion");
    assert!(out.ran.launches.is_empty());
    assert!(out.ran.builds.is_empty(), "{:?}", out.ran.builds);
}

/// Row 2 variants: global Maki with a hand-maintained, headerless recipe in
/// the project folder uses it as is; with its image already prepared, it
/// launches without a build.
#[tokio::test(flavor = "multi_thread")]
async fn global_maki_uses_a_hand_maintained_recipe_and_a_prepared_image() {
    let w = world("command::project::custom_agents::identity_and_trust::global_maki_uses_a_hand_maintained_recipe_and_a_prepared_image");
    let record = w.create("Maki manual", SetupSource::Project);
    define_shipped(&w, Scope::Global, &record.dir, &SHIPPED[2]);
    let recipe = record.dir.join(".awman/Dockerfile.maki");
    std::fs::create_dir_all(recipe.parent().unwrap()).unwrap();
    let manual = "FROM scratch\n# HAND_MAINTAINED\n";
    std::fs::write(&recipe, manual).unwrap();
    let session = shared(w.tab(record.metadata.id, None, None));
    let expected = expected_image(&w, &record, SetupSource::Project, "maki");
    for (command, args) in [
        ("chat", vec!["--agent", "maki", "--headless"]),
        ("exec prompt", vec!["--agent", "maki", "go"]),
    ] {
        let out = run_as(&w, &session, command, &args, "maki").await;
        assert!(
            matches!(out.ran.result, Ok(0)),
            "{command}: {}",
            out.ran.output
        );
        assert!(!out.ran.output.contains("Dockerfile outside selected setup"));
        assert_eq!(image_of(&out.agents[0].launch, "maki"), expected);
        assert!(out.agents[0]
            .prompt
            .contains("\"agentDockerfile\":\"/awman/project/.awman/Dockerfile.maki\""));
        assert_eq!(
            std::fs::read_to_string(&recipe).unwrap(),
            manual,
            "used as is"
        );
        w.settle_images();
    }
    // Prepared: the image is current, so nothing is built.
    let workflow = one_step_workflow(&w, "maki");
    let out = run_as(
        &w,
        &session,
        "exec workflow",
        &[workflow.to_str().unwrap()],
        "maki",
    )
    .await;
    assert!(matches!(out.ran.result, Ok(0)), "{}", out.ran.output);
    assert!(
        !built_tags(&out.ran.builds).contains(&expected),
        "{:?}",
        out.ran.builds
    );
    assert_eq!(image_of(&out.agents[0].launch, "maki"), expected);
}

/// Row 15: `workspace.projects = false` still refuses each shipped agent
/// before preparation, defined globally or in the setup, and the Default
/// session still launches it.
#[tokio::test(flavor = "multi_thread")]
async fn projects_false_still_refuses_every_shipped_agent_before_preparation() {
    for agent in SHIPPED {
        for scope in [Scope::Global, Scope::Setup] {
            let w = world("command::project::custom_agents::identity_and_trust::projects_false_still_refuses_every_shipped_agent_before_preparation");
            let record = w.create(&format!("{} off", agent.name), SetupSource::PrimaryRepo);
            define_as(
                &w,
                scope,
                &w.api.clone(),
                agent.name,
                &format!("{}\n[workspace]\nprojects = false\n", agent.toml),
                agent.companion.map(|c| ("maki.Dockerfile", c)),
            );
            let session = shared(w.tab(record.metadata.id, None, None));
            let workflow = one_step_workflow(&w, agent.name);
            for (label, command, args) in routes(agent.name, &workflow).into_iter().skip(1) {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let out = run_as(&w, &session, command, &args, agent.name).await;
                out.refused_before_preparation(
                    "agent_projects_disabled",
                    &format!("{} {scope:?} {label}", agent.name),
                );
            }
            let default = shared(w.default_session(&w.api));
            let out = run_as(
                &w,
                &default,
                "exec prompt",
                &["--agent", agent.name, "go"],
                agent.name,
            )
            .await;
            assert!(matches!(out.ran.result, Ok(0)), "{}", out.ran.output);
        }
    }
}

/// Row 12 (approval): changing `settings.host_paths` changes the approved
/// bytes, so the next launch needs approval again and builds nothing.
#[tokio::test(flavor = "multi_thread")]
async fn changing_host_paths_requires_approval_again() {
    let w = world("command::project::custom_agents::identity_and_trust::changing_host_paths_requires_approval_again");
    seed_host_settings(&w, &SHIPPED[0]);
    let record = w.create("Pi approval", SetupSource::Project);
    let with = |paths: &str| {
        PI.replace(
            "host_dir = \".pi/agent\"\n",
            &format!("host_dir = \".pi/agent\"\nhost_paths = {paths}\n"),
        )
    };
    let path = define_as(
        &w,
        Scope::Global,
        &record.dir,
        "pi",
        &with("[\"settings.json\"]"),
        None,
    );
    let session = shared(w.tab(record.metadata.id, None, None));
    let ok = run_as(&w, &session, "exec prompt", &["--agent", "pi", "go"], "pi").await;
    assert!(matches!(ok.ran.result, Ok(0)), "{}", ok.ran.output);
    w.settle_images();
    std::fs::write(&path, with("[\"settings.json\", \"models.json\"]")).unwrap();
    let out = run_as(&w, &session, "exec prompt", &["--agent", "pi", "go"], "pi").await;
    let error = out.ran.result.as_ref().expect_err("changed selection");
    assert!(
        error.to_string().contains("approv") || error.code().contains("untrusted"),
        "{error}"
    );
    assert!(out.ran.launches.is_empty());
    assert!(out.ran.builds.is_empty());
    approve(&w, Scope::Global, &record.dir, "pi");
    let ok = run_as(&w, &session, "exec prompt", &["--agent", "pi", "go"], "pi").await;
    assert!(matches!(ok.ran.result, Ok(0)), "{}", ok.ran.output);
}

/// Default-agent TUI chat: the instance frontend (the TUI's own command
/// path) launches each shipped agent selected only by `agents.default` in a
/// named project, with the project context once.
#[tokio::test(flavor = "multi_thread")]
async fn default_agent_tui_chat_launches_every_shipped_agent_in_a_named_project() {
    use awman::command::dispatch::{catalogue::CommandCatalogue, parsed_input, Dispatch, Engines};
    use awman::command::instance::{
        feeds::TabCommandFeeds,
        frontend::{DialogChannels, InstanceCommandFrontend},
    };
    use awman::engine::agent_runtime::frontend::AgentIo;
    for agent in SHIPPED {
        for (source, scope) in [
            (SetupSource::Project, Scope::Global),
            (SetupSource::PrimaryRepo, Scope::Setup),
        ] {
            let what = format!("{} {source:?} {scope:?}", agent.name);
            let w = world("command::project::custom_agents::identity_and_trust::default_agent_tui_chat_launches_every_shipped_agent_in_a_named_project");
            let record = w.create(&format!("{} tui", agent.name), source);
            let setup = setup_of(&w, &record, source);
            define_shipped(&w, scope, &setup, &agent);
            // A PTY never reaches end of input: the interactive launch exits
            // without reading it.
            w.docker.on(&["run", "--rm", "-it"]);
            let session = shared(tab_defaulting_to(&w, &record, agent.name));
            let (request_tx, _request_rx) = std::sync::mpsc::channel();
            let (response_tx, response_rx) = std::sync::mpsc::channel();
            drop(response_tx);
            let (stdout, _output) = tokio::sync::mpsc::unbounded_channel();
            let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
            let (_resize_tx, _resize_rx) = tokio::sync::mpsc::unbounded_channel();
            let front = InstanceCommandFrontend::new(
                parsed_input::parse("chat", CommandCatalogue::get()).unwrap(),
                DialogChannels::new(request_tx, response_rx),
                AgentIo {
                    stdout: stdout.clone(),
                    stderr: stdout,
                    stdin_tx,
                    stdin_rx,
                    resize: Some(_resize_rx),
                    initial_size: Some((120, 40)),
                },
                TabCommandFeeds::new(),
            );
            let mark = w.docker.calls().len();
            let outcome = Dispatch::new(front, session, Engines::for_env(w.env.clone()).unwrap())
                .run_command(&["chat"])
                .await;
            assert!(outcome.is_ok(), "{what}: {outcome:?}");
            let calls = w.docker.calls();
            let launches: Vec<_> = calls
                .iter()
                .skip(mark)
                .filter(|c| {
                    c.argv.first().is_some_and(|v| v == "run")
                        && !c.argv.windows(2).any(|p| p == ["--network", "none"])
                        && c.argv.iter().any(|v| v == agent.name)
                })
                .collect();
            assert_eq!(launches.len(), 1, "{what}");
            let argv = &launches[0].argv;
            let expected = expected_image(&w, &record, source, agent.name);
            assert!(argv.contains(&expected), "{what}: {argv:?}");
            assert!(
                argv.iter().any(|a| a.ends_with(":/workspace/repos/web")
                    || a.ends_with(":/workspace/repos/web:rw")),
                "{what}: {argv:?}"
            );
            // The context is the seed operand (Crush, Maki) or the appended
            // system-prompt file (Pi), exactly once.
            let in_argv = argv.iter().filter(|a| a.contains(CONTEXT_HEADING)).count();
            if agent.name == "pi" {
                assert_eq!(in_argv, 0, "{what}");
                let file = argv
                    .windows(2)
                    .find(|p| p[0] == "--append-system-prompt")
                    .map(|p| p[1].clone())
                    .unwrap_or_else(|| panic!("{what}: {argv:?}"));
                assert!(file.starts_with("/awman/prompt/"), "{what}: {file}");
            } else {
                assert_eq!(in_argv, 1, "{what}: {argv:?}");
            }
        }
    }
}

/// Row 15/16 at the shared launch boundary: each shipped custom agent,
/// defined globally, under both setup sources and every runtime kind (a
/// recording stand-in with that runtime's capabilities). Docker, Apple
/// Containers and the builtin runtime build the same project view (recipe
/// guest path, no definition directory mount); Docker Sandboxes refuses the
/// project mounts before any launch.
#[test]
fn shipped_custom_agents_take_the_same_project_view_on_every_runtime() {
    use super::super::chat_exec::{engines, Runtime};
    use awman::command::project::launch_plan::{resolve_launch_plan, LaunchPlanRequest};
    use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
    use awman::data::config::runtime::RuntimeKind;
    use awman::data::session::AgentName;
    use awman::data::workspace::WorkspaceAccess;
    use awman::engine::agent::AgentRunOptions;
    use awman::engine::agent_runtime::{ImageAcquisition, ResolvedAgentOptions};
    use std::sync::Arc;
    for source in [SetupSource::Project, SetupSource::PrimaryRepo] {
        let w = world("command::project::custom_agents::identity_and_trust::shipped_custom_agents_take_the_same_project_view_on_every_runtime");
        let record = w.create(&format!("Runtimes {source:?}"), source);
        let mut session = w.tab(record.metadata.id, None, None);
        ProjectSessionBinder::new(&w.store(), &w.git())
            .with_env(&w.env)
            .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
            .unwrap();
        for agent in SHIPPED {
            let definition = define_shipped(&w, Scope::Global, &record.dir, &agent);
            let definitions = definition.parent().unwrap().to_path_buf();
            let name = AgentName::new(agent.name).unwrap();
            for kind in RuntimeKind::ALL {
                let what = format!("{} {source:?} {kind:?}", agent.name);
                let sbx = *kind == RuntimeKind::DockerSbxExperimental;
                let builtin = *kind == RuntimeKind::BuiltinExperimental;
                let mut runtime = Runtime::new();
                runtime.name = kind.engine_name();
                runtime.caps.arbitrary_host_mounts = !sbx;
                runtime.caps.kit_declarative = sbx;
                runtime.caps.has_image_store = !sbx;
                runtime.caps.per_launch_vm_settings = builtin;
                runtime.caps.image_acquisition = if sbx {
                    ImageAcquisition::Kit
                } else if builtin {
                    ImageAcquisition::Import
                } else {
                    ImageAcquisition::Build
                };
                let runtime = Arc::new(runtime);
                let plan = resolve_launch_plan(
                    &session,
                    runtime.as_ref(),
                    &w.git(),
                    LaunchPlanRequest {
                        access: WorkspaceAccess::ReadWrite,
                        agent: Some(&name),
                        other_guest_paths: vec![],
                        checkouts: &[],
                    },
                );
                if sbx {
                    assert!(plan.is_err(), "{what}: refused before launch");
                    continue;
                }
                let plan = plan.unwrap_or_else(|e| panic!("{what}: {e}"));
                let e = engines(&w.s, &session, runtime.clone());
                let resolved = e
                    .agent_engine
                    .resolve_agent_options(
                        &session,
                        &name,
                        &AgentRunOptions {
                            non_interactive: true,
                            initial_prompt: Some("TASK".into()),
                            workspace_plan: plan,
                            ..Default::default()
                        },
                        &Default::default(),
                    )
                    .unwrap_or_else(|e| panic!("{what}: {e}"));
                let ResolvedAgentOptions::Container(options) = resolved else {
                    panic!("{what}: container options expected");
                };
                assert_eq!(options.builtin_launch.is_some(), builtin, "{what}");
                for guest in ["/workspace/repos/api", "/workspace/repos/web"] {
                    assert!(
                        options
                            .overlays
                            .iter()
                            .any(|o| o.container_path == std::path::Path::new(guest)),
                        "{what}: {guest}"
                    );
                }
                assert!(
                    !options
                        .overlays
                        .iter()
                        .any(|o| o.host_path.starts_with(&definitions)),
                    "{what}: definition directory mounted"
                );
                let recipe = format!(
                    "\"agentDockerfile\":\"/awman/project/.awman/Dockerfile.{}\"",
                    agent.name
                );
                let seeded = options.seeded_prompt.clone().unwrap_or_default();
                // Pi appends the context as a system-prompt file.
                let prompt_file = options
                    .system_prompt_file
                    .as_ref()
                    .and_then(|(a, b, _)| {
                        std::fs::read_to_string(a)
                            .or_else(|_| std::fs::read_to_string(b))
                            .ok()
                    })
                    .unwrap_or_default();
                let delivered = format!("{prompt_file}{seeded}");
                assert_eq!(
                    delivered.matches(CONTEXT_HEADING).count(),
                    1,
                    "{what}: {delivered}"
                );
                assert_eq!(
                    delivered.contains(&recipe),
                    source == SetupSource::Project,
                    "{what}: {delivered}"
                );
                assert!(!delivered.contains(".awman/agents"), "{what}");
            }
        }
    }
}
