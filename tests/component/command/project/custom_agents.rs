//! Default-on named-project support for custom agents (WI 0142 §3a).
//!
//! A "Pi-like" custom definition (no `[workspace]` table, no
//! `additional_dirs` opt-in, no `[system_prompt]` declaration) is launched
//! through the production `chat`, `exec prompt` and `exec workflow` commands
//! against the production Docker backend with an owned fake `docker`. Each
//! launch must mount the primary and the selected secondary repository at
//! their stable paths, set the admitted cwd, pass no guessed directory flag
//! and deliver the rendered project context once, in front of the task.
//! `workspace.projects = false` is the only opt-out and refuses before
//! anything is prepared. Nothing here runs an agent or a container.

use super::journeys::{shared, Launch, World};
use awman::command::project::ops::*;
use awman::command::project::session::BindingAuthorizer;
use awman::data::project::*;
use awman::data::session::AgentName;
use awman::engine::agent::registry::AgentRegistry;
use std::path::{Path, PathBuf};

const CONTEXT_HEADING: &str = "## Project workspace";

/// What a user who never heard of projects wrote for a CLI such as Pi.
const PI: &str = r#"schema = 1
display_name = "Pi"
[run]
command = ["pi"]
non_interactive = "--print"
[image]
install = ["true"]
"#;

/// Write `<root>/.awman/agents/pi.toml` and approve exactly those bytes, as
/// the review step does.
fn define(w: &World, root: &Path, body: &str) -> PathBuf {
    let path = root.join(".awman/agents/pi.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
    let agent = AgentName::new("pi").unwrap();
    let untrusted = AgentRegistry::load_untrusted(&w.env, &agent, Some(root)).unwrap();
    AgentRegistry::record_approval(&w.env, untrusted.definition(), Some(root)).unwrap();
    path
}

/// A world whose fake engine records what a headless agent reads on stdin
/// (a custom CLI's task channel), and marker files in both repositories.
fn world(id: &'static str) -> World {
    let w = World::new(id);
    w.docker.on(&["run"]).read_stdin();
    w.docker
        .on(&["run", "-d"])
        .stdout("journey-phase-container\n");
    std::fs::write(w.api.join("API_MARKER"), "api marker\n").unwrap();
    std::fs::write(w.web.join("WEB_MARKER"), "web marker\n").unwrap();
    w
}

/// Where a setup source keeps agent definitions.
fn setup_root(w: &World, record: &ProjectRecord, source: SetupSource) -> PathBuf {
    match source {
        SetupSource::Project => record.dir.clone(),
        SetupSource::PrimaryRepo => w.api.clone(),
    }
}

/// One agent launch with the text its first prompt delivered: stdin for a
/// headless custom CLI, else the argv operand.
struct Delivered {
    launch: Launch,
    prompt: String,
}

struct Outcome {
    ran: super::journeys::Ran,
    agents: Vec<Delivered>,
    /// Every `docker` invocation the command made, by its first argument.
    verbs: Vec<String>,
}

async fn run(
    w: &World,
    session: &std::sync::Arc<tokio::sync::RwLock<awman::data::session::Session>>,
    command: &str,
    args: &[&str],
) -> Outcome {
    let mark = w.docker.calls().len();
    let ran = w.run(session, command, args).await;
    let calls: Vec<_> = w.docker.calls().into_iter().skip(mark).collect();
    // The same filter `Launch::parse` applies, so the two lists line up.
    let stdin: Vec<String> = calls
        .iter()
        .filter(|c| {
            c.argv.first().is_some_and(|a| a == "run")
                && !c.argv.windows(2).any(|w| w == ["--network", "none"])
        })
        .map(|c| String::from_utf8_lossy(&c.stdin).into_owned())
        .collect();
    assert_eq!(stdin.len(), ran.launches.len());
    let agents = ran
        .launches
        .iter()
        .cloned()
        .zip(stdin)
        .filter(|(launch, _)| launch.argv.iter().any(|a| a == "pi"))
        .map(|(launch, stdin)| {
            let prompt = if stdin.contains(CONTEXT_HEADING) || !stdin.trim().is_empty() {
                stdin
            } else {
                launch
                    .argv
                    .iter()
                    .find(|a| a.contains(CONTEXT_HEADING))
                    .cloned()
                    .unwrap_or_default()
            };
            Delivered { launch, prompt }
        })
        .collect();
    Outcome {
        ran,
        agents,
        verbs: calls
            .iter()
            .filter_map(|c| c.argv.first().cloned())
            .collect(),
    }
}

/// The agent's own argv: everything after the entrypoint token.
fn agent_argv(launch: &Launch) -> &[String] {
    let at = launch
        .argv
        .iter()
        .position(|a| a == "pi")
        .expect("the pi entrypoint");
    &launch.argv[at..]
}

/// The contract of one project launch of the Pi-like definition.
fn assert_delivered(
    w: &World,
    delivered: &Delivered,
    setup: Option<&Path>,
    cwd: &str,
    task: Option<&str>,
) {
    let Delivered { launch, prompt } = delivered;
    // Both repositories at their stable paths, read-write, and the files in
    // them are the ones the agent reads: the mounts' sources hold the markers.
    for (guest, host, marker) in [
        ("/workspace/repos/api", &w.api, "API_MARKER"),
        ("/workspace/repos/web", &w.web, "WEB_MARKER"),
    ] {
        assert_eq!(launch.host(guest), host.as_path(), "{guest}");
        assert!(!launch.read_only(guest), "{guest}");
        assert!(launch.host(guest).join(marker).is_file(), "{marker}");
    }
    match setup {
        Some(setup) => assert_eq!(launch.host("/awman/project"), setup),
        None => assert!(!launch.mounts.contains_key("/awman/project")),
    }
    assert_eq!(launch.cwd, cwd);
    // No parent directory and nothing of the awman home is exposed.
    for (guest, (host, _)) in &launch.mounts {
        for repo in [&w.api, &w.web] {
            assert!(
                !repo.starts_with(host) || host == repo,
                "{guest} mounts a parent of a repository"
            );
        }
    }
    // No directory flag was guessed: the agent's argv names no mounted path
    // as an argument of its own, and no known directory flag.
    let argv = agent_argv(launch);
    for arg in argv {
        assert!(
            !["--add-dir", "--include-dir", "--dir", "--workspace"].contains(&arg.as_str()),
            "guessed flag {arg}: {argv:?}"
        );
        assert!(
            !arg.starts_with("/workspace/repos/") && arg != "/awman/project",
            "directory operand {arg}: {argv:?}"
        );
    }
    assert!(launch.add_dirs.is_empty(), "{:?}", launch.add_dirs);
    // The project context, once, in front of the task.
    assert_eq!(
        prompt.matches(CONTEXT_HEADING).count(),
        1,
        "context delivered once: {prompt:?}"
    );
    assert!(prompt.starts_with(CONTEXT_HEADING), "{prompt:?}");
    for needle in [
        "\"path\":\"/workspace/repos/api\"",
        "\"path\":\"/workspace/repos/web\"",
        &format!("\"cwd\":\"{cwd}\""),
    ] {
        assert!(prompt.contains(needle), "{needle} missing: {prompt}");
    }
    if let Some(task) = task {
        assert!(
            prompt.trim_end().ends_with(&format!("\n---\n{task}")),
            "task preserved after the context: {prompt:?}"
        );
    }
}

const WORKFLOW: &str = r#"
agent = "pi"

[[setup]]
type = "run_shell"
command = "true"

[[step]]
name = "api"
prompt = "change the API"

[[step]]
name = "client"
prompt = "change the client"
repo = "web"
depends_on = ["api"]
"#;

/// The reported failure: "agent pi cannot access the required project
/// directories". With the option omitted, chat, exec prompt and a workflow
/// (a primary step and a secondary-cwd step) all launch, under both setup
/// sources.
#[tokio::test(flavor = "multi_thread")]
async fn a_pi_like_definition_launches_in_a_named_project_through_chat_exec_and_workflow() {
    for source in [SetupSource::Project, SetupSource::PrimaryRepo] {
        let w = world(
            "command::project::custom_agents::a_pi_like_definition_launches_in_a_named_project_through_chat_exec_and_workflow",
        );
        let record = w.create("Pi project", source);
        let root = setup_root(&w, &record, source);
        define(&w, &root, PI);
        let setup = (source == SetupSource::Project).then_some(record.dir.as_path());
        let session = shared(w.tab(record.metadata.id, None, None));

        let chat = run(&w, &session, "chat", &["--agent", "pi", "--headless"]).await;
        chat.ran.succeeded();
        assert_eq!(chat.agents.len(), 1, "{}", chat.ran.output);
        assert_delivered(&w, &chat.agents[0], setup, "/workspace/repos/api", None);
        w.settle_images();

        let exec = run(
            &w,
            &session,
            "exec prompt",
            &["--agent", "pi", "change both repositories"],
        )
        .await;
        exec.ran.succeeded();
        assert_eq!(exec.agents.len(), 1, "{}", exec.ran.output);
        assert_delivered(
            &w,
            &exec.agents[0],
            setup,
            "/workspace/repos/api",
            Some("change both repositories"),
        );

        let workflow = w.s.work().join("pi.toml");
        std::fs::write(&workflow, WORKFLOW).unwrap();
        let ran = run(&w, &session, "exec workflow", &[workflow.to_str().unwrap()]).await;
        ran.ran.succeeded();
        assert_eq!(ran.agents.len(), 2, "{}", ran.ran.output);
        assert_delivered(
            &w,
            &ran.agents[0],
            setup,
            "/workspace/repos/api",
            Some("change the API"),
        );
        // The secondary repository is the cwd; the primary stays mounted.
        assert_delivered(
            &w,
            &ran.agents[1],
            setup,
            "/workspace/repos/web",
            Some("change the client"),
        );
    }
}

/// A tab opened on the secondary repository, a read-only launch and a
/// workflow step that mounts a repository subset: the agent gets exactly the
/// admitted checkout map, and the context describes what is mounted.
#[tokio::test(flavor = "multi_thread")]
async fn secondary_cwd_read_only_and_repository_subsets_reach_a_pi_like_agent() {
    let w = world(
        "command::project::custom_agents::secondary_cwd_read_only_and_repository_subsets_reach_a_pi_like_agent",
    );
    let record = w.create("Pi subsets", SetupSource::PrimaryRepo);
    define(&w, &w.api, PI);

    // A tab opened on the secondary repository takes its primary-repository
    // setup (and so its definitions) from that repository.
    define(&w, &w.web, PI);
    // Secondary cwd selected by the tab.
    let web_tab = shared(w.tab(record.metadata.id, Some("web"), None));
    let chat = run(&w, &web_tab, "chat", &["--agent", "pi", "--headless"]).await;
    chat.ran.succeeded();
    assert_delivered(&w, &chat.agents[0], None, "/workspace/repos/web", None);
    w.settle_images();

    // Read-only: every repository mount is read-only and the context says so.
    let session = shared(w.tab(record.metadata.id, None, None));
    let exec = run(
        &w,
        &session,
        "exec prompt",
        &["--agent", "pi", "--read-only-workspace", "inspect"],
    )
    .await;
    exec.ran.succeeded();
    let delivered = &exec.agents[0];
    for guest in ["/workspace/repos/api", "/workspace/repos/web"] {
        assert!(delivered.launch.read_only(guest), "{guest}");
    }
    assert!(delivered.prompt.contains("\"access\":\"read-only\""));
    assert!(!delivered.prompt.contains("\"access\":\"read-write\""));
    assert!(delivered.prompt.trim_end().ends_with("\n---\ninspect"));

    // A step restricted to one repository never sees the other.
    let workflow = w.s.work().join("subset.toml");
    std::fs::write(
        &workflow,
        r#"
agent = "pi"

[[step]]
name = "client"
prompt = "change only the client"
repo = "web"
repos = ["web"]
"#,
    )
    .unwrap();
    let ran = run(&w, &session, "exec workflow", &[workflow.to_str().unwrap()]).await;
    ran.ran.succeeded();
    let step = &ran.agents[0];
    assert_eq!(step.launch.cwd, "/workspace/repos/web");
    assert_eq!(step.launch.host("/workspace/repos/web"), w.web.as_path());
    assert!(
        !step.launch.mounts.contains_key("/workspace/repos/api"),
        "the omitted repository is not mounted: {:?}",
        step.launch.mounts
    );
    assert_eq!(step.prompt.matches(CONTEXT_HEADING).count(), 1);
    assert!(step.prompt.contains("\"path\":\"/workspace/repos/web\""));
    assert!(!step.prompt.contains("\"path\":\"/workspace/repos/api\""));
    assert!(step.prompt.contains("This step mounts 1 of 2"));
    assert!(step
        .prompt
        .trim_end()
        .ends_with("\n---\nchange only the client"));
}

/// Legacy `additional_dirs` values against an omitted and an explicit
/// `projects = true`: every combination launches. Only a declared flag is
/// passed, once per additional directory; nothing else adds an argument.
#[tokio::test(flavor = "multi_thread")]
async fn legacy_directory_modes_stay_eligible_and_only_a_declared_flag_is_passed() {
    for projects in ["", "projects = true\n"] {
        for mode in ["unsupported", "unrestricted", "flag"] {
            let w = world(
                "command::project::custom_agents::legacy_directory_modes_stay_eligible_and_only_a_declared_flag_is_passed",
            );
            let record = w.create("Pi modes", SetupSource::Project);
            let flag = if mode == "flag" {
                "additional_dirs_flag = \"--include-dir\"\n"
            } else {
                ""
            };
            define(
                &w,
                &record.dir,
                &format!("{PI}[workspace]\n{projects}additional_dirs = \"{mode}\"\n{flag}"),
            );
            let session = shared(w.tab(record.metadata.id, None, None));
            let exec = run(&w, &session, "exec prompt", &["--agent", "pi", "go"]).await;
            exec.ran.succeeded();
            let delivered = &exec.agents[0];
            let argv = agent_argv(&delivered.launch);
            let passed: Vec<&String> = argv
                .windows(2)
                .filter(|pair| pair[0] == "--include-dir")
                .map(|pair| &pair[1])
                .collect();
            if mode == "flag" {
                // Each admitted additional directory exactly once.
                let mut sorted = passed.clone();
                sorted.sort();
                assert_eq!(
                    sorted,
                    ["/awman/project", "/workspace/repos/web"],
                    "{projects:?} {mode}: {argv:?}"
                );
            } else {
                assert!(passed.is_empty(), "{projects:?} {mode}: {argv:?}");
                assert!(
                    !argv.iter().any(|a| a.starts_with("/workspace/repos/")),
                    "{projects:?} {mode}: {argv:?}"
                );
            }
            assert_eq!(delivered.prompt.matches(CONTEXT_HEADING).count(), 1);
            assert!(delivered.prompt.trim_end().ends_with("\n---\ngo"));
        }
    }
}

fn disabled_refusal(outcome: &Outcome, definition: &Path, what: &str) {
    let error = outcome.ran.result.as_ref().expect_err(what);
    assert_eq!(error.code(), "agent_projects_disabled", "{what}: {error}");
    assert_eq!(error.exit_code(), 2, "{what}");
    assert_eq!(error.http_status(), 409, "{what}");
    assert_eq!(error.stage(), "preflight", "{what}");
    let text = error.to_string();
    assert!(
        text.contains("workspace.projects = false"),
        "{what}: {text}"
    );
    assert!(
        text.contains(&definition.display().to_string()),
        "{what}: names the definition: {text}"
    );
    assert!(text.contains("'pi'"), "{what}: {text}");
    // Nothing was prepared: no image inspected or built, no container (agent
    // or workflow setup) created, no credential or profile staged for one.
    assert!(outcome.ran.launches.is_empty(), "{what}");
    assert!(outcome.ran.builds.is_empty(), "{what}");
    for verb in ["build", "run", "exec", "image", "tag", "create", "cp"] {
        assert!(
            !outcome.verbs.iter().any(|v| v == verb),
            "{what}: docker {verb} ran: {:?}",
            outcome.verbs
        );
    }
}

/// `workspace.projects = false` refuses every named-project launch before
/// preparation (a single-repository project too, and whatever directory mode
/// the definition also declares), names the setting and the definition, and
/// leaves Default sessions working.
#[tokio::test(flavor = "multi_thread")]
async fn projects_false_refuses_every_named_project_launch_before_preparation() {
    for extra in [
        "[workspace]\nprojects = false\n",
        "[workspace]\nprojects = false\nadditional_dirs = \"unrestricted\"\n",
        "[workspace]\nprojects = false\nadditional_dirs = \"flag\"\nadditional_dirs_flag = \"--include-dir\"\n",
    ] {
        let w = world(
            "command::project::custom_agents::projects_false_refuses_every_named_project_launch_before_preparation",
        );
        let record = w.create("Pi disabled", SetupSource::PrimaryRepo);
        let definition = define(&w, &w.api, &format!("{PI}{extra}"));
        let session = shared(w.tab(record.metadata.id, None, None));
        let git = w.git();
        let worktrees = |repo: &Path| git.list_worktrees(repo).unwrap().len();
        let before = (worktrees(&w.api), worktrees(&w.web));

        let setup_marker = w.s.work().join("setup-ran");
        let workflow = w.s.work().join("disabled.toml");
        // Debug-quoted below: a valid TOML string for a Windows path too.
        let setup_command = format!("touch {}", setup_marker.display());
        std::fs::write(
            &workflow,
            format!(
                r#"
agent = "codex"

[[setup]]
type = "run_shell"
command = {:?}

[setup.on_failure]
agent = "pi"
prompt = "repair the setup"
max_attempts = 2

[[step]]
name = "ok"
prompt = "fine"
"#,
                setup_command
            ),
        )
        .unwrap();
        let direct = w.s.work().join("direct.toml");
        std::fs::write(&direct, WORKFLOW).unwrap();
        for (command, args) in [
            ("chat", vec!["--agent", "pi", "--headless"]),
            (
                "chat",
                // A worktree-creating launch: its names are discovered and
                // reviewed before trust, and nothing is created when refused.
                vec!["--agent", "pi", "--headless", "--branch", "pi-topic"],
            ),
            ("exec prompt", vec!["--agent", "pi", "do it"]),
            ("exec workflow", vec![direct.to_str().unwrap()]),
            // Only a remediation agent is disabled: still refused before setup.
            ("exec workflow", vec![workflow.to_str().unwrap()]),
        ] {
            let outcome = run(&w, &session, command, &args).await;
            disabled_refusal(&outcome, &definition, &format!("{command} {args:?}"));
        }
        assert!(!setup_marker.exists());
        assert_eq!((worktrees(&w.api), worktrees(&w.web)), before);

        // A single-repository project is a named project too.
        let (store, git) = (w.store(), w.git());
        let single = ProjectOperations::new(&store, &git, &w.env, BindingAuthorizer::LocalOwner)
            .create(&ProjectDraft {
                name: "Pi single".into(),
                repos: vec![RepoDraft {
                    slug: Some("api".into()),
                    source: RepoDraftSource::Local {
                        path: w.api.clone(),
                    },
                    mount_scope: None,
                }],
                primary: 0,
                setup_source: SetupSource::PrimaryRepo,
                default_agent: None,
            })
            .unwrap_or_else(|e| panic!("create single: {} {}", e.code, e.message))
            .record;
        let single = shared(w.tab(single.metadata.id, None, None));
        let outcome = run(&w, &single, "exec prompt", &["--agent", "pi", "do it"]).await;
        disabled_refusal(&outcome, &definition, "single-repository project");

        // The same definition still launches outside a project, with no
        // project context invented for it.
        let default = shared(w.default_session(&w.api));
        let outcome = run(&w, &default, "exec prompt", &["--agent", "pi", "do it"]).await;
        outcome.ran.succeeded();
        let delivered = &outcome.agents[0];
        assert_eq!(delivered.launch.host("/workspace"), w.api.as_path());
        assert!(!delivered.prompt.contains(CONTEXT_HEADING));
        assert!(delivered.prompt.contains("do it"));
    }
}

mod engine_boundary {
    //! The same contract at the option builder and the ACP/automation
    //! boundary, with a recording runtime: what each first-prompt channel
    //! carries, and that an admitted definition stays the one launched.
    use super::super::chat_exec::{engines, flags, frontend, Runtime};
    use super::super::launch_plan::{fixture, plan, Fixture};
    use super::{CONTEXT_HEADING, PI};
    use awman::command::commands::{chat::ChatCommand, Command};
    use awman::data::config::{ConfigOverrides, LaunchMode};
    use awman::data::session::AgentName;
    use awman::data::worker::lease_images::LeaseImageBinding;
    use awman::data::workspace::WorkspaceAccess;
    use awman::engine::agent::definition::{AdditionalDirsMode, PROJECT_CONTEXT_SEPARATOR};
    use awman::engine::agent::registry::AgentRegistry;
    use awman::engine::agent::AgentRunOptions;
    use awman::engine::agent_runtime::ResolvedAgentOptions;
    use awman::engine::error::EngineError;
    use std::path::Path;
    use std::sync::Arc;

    fn pi() -> AgentName {
        AgentName::new("pi").unwrap()
    }

    /// Write and approve the definition in the fixture's setup root, and
    /// give the session a ready image for it (no build in these tests).
    fn define(f: &mut Fixture, body: &str) -> std::path::PathBuf {
        let root = f.pin.setup_root.path().to_path_buf();
        let path = root.join(".awman/agents/pi.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        let untrusted = AgentRegistry::load_untrusted(&f.env, &pi(), Some(&root)).unwrap();
        AgentRegistry::record_approval(&f.env, untrusted.definition(), Some(&root)).unwrap();
        f.session
            .add_overrides(ConfigOverrides::new(vec![(
                "agents.auth.refresh.enabled".into(),
                serde_json::json!(false),
            )]))
            .unwrap();
        f.session.set_lease_images(LeaseImageBinding {
            project: format!("sha256:{}", "b".repeat(64)),
            agents: [("pi".into(), format!("sha256:{}", "a".repeat(64)))].into(),
        });
        path
    }

    fn container(
        resolved: ResolvedAgentOptions,
    ) -> awman::engine::container::options::ResolvedContainerOptions {
        match resolved {
            ResolvedAgentOptions::Container(options) => *options,
            _ => panic!("container options expected"),
        }
    }

    fn mounted(
        options: &awman::engine::container::options::ResolvedContainerOptions,
        guest: &str,
    ) -> bool {
        options
            .overlays
            .iter()
            .any(|m| m.container_path == Path::new(guest))
    }

    /// Interactive seed, the out-of-band channel and a rebuilt (retried)
    /// prompt: one context, the same text on every channel.
    #[test]
    fn the_interactive_seed_and_the_out_of_band_channel_carry_the_same_context_once() {
        let s = crate::support::sandbox(
            "command::project::custom_agents::engine_boundary::the_interactive_seed_and_the_out_of_band_channel_carry_the_same_context_once",
        );
        let mut f = fixture(&s, true, false);
        define(&mut f, PI);
        let e = engines(&s, &f.session, Arc::new(Runtime::new()));
        let definition = AgentRegistry::resolve_for_session(&f.session, &pi()).unwrap();
        assert!(definition.projects);
        assert_eq!(definition.additional_dirs, AdditionalDirsMode::Mounted);
        let base = AgentRunOptions {
            workspace_plan: Some(plan(&f, WorkspaceAccess::ReadWrite)),
            // Context guidance a declared system prompt would have carried.
            system_prompt: Some("CONTEXT GUIDANCE".into()),
            ..Default::default()
        };
        let build = |run: &AgentRunOptions| {
            container(
                e.agent_engine
                    .resolve_agent_options_for(
                        &f.session,
                        &pi(),
                        &definition,
                        run,
                        &Default::default(),
                    )
                    .unwrap(),
            )
        };

        // Interactive, with a seed: context, separator, the seed verbatim.
        let seeded = build(&AgentRunOptions {
            initial_prompt: Some("review the client".into()),
            ..base.clone()
        });
        let seed = seeded.seeded_prompt.clone().unwrap();
        assert!(seed.starts_with(CONTEXT_HEADING), "{seed}");
        assert!(seed.ends_with(&format!("{PROJECT_CONTEXT_SEPARATOR}review the client")));
        assert!(seed.contains("CONTEXT GUIDANCE"));
        assert_eq!(seed.matches(CONTEXT_HEADING).count(), 1);
        for guest in [
            "/workspace/repos/api",
            "/workspace/repos/web",
            "/awman/project",
        ] {
            assert!(mounted(&seeded, guest), "{guest}");
            assert!(seed.contains(guest), "{guest}");
        }
        // No system-prompt option and no directory argument were invented.
        assert!(seeded.system_prompt_inline.is_none());
        assert!(seeded.agent_add_dirs.is_empty());
        assert!(seeded.interactive);

        // Interactive, no seed: the context is the seed.
        let bare = build(&base).seeded_prompt.unwrap();
        assert!(bare.starts_with(CONTEXT_HEADING));
        assert_eq!(
            format!("{bare}{PROJECT_CONTEXT_SEPARATOR}review the client"),
            seed
        );

        // A retry that builds from an already composed prompt adds nothing.
        let again = build(&AgentRunOptions {
            initial_prompt: Some(seed.clone()),
            ..base.clone()
        });
        assert_eq!(again.seeded_prompt.as_deref(), Some(seed.as_str()));

        // Out of band (interactive automation, ACP): argv carries no prompt,
        // and the caller is handed exactly the context the seed led with.
        let withheld = AgentRunOptions {
            first_prompt_out_of_band: true,
            ..base.clone()
        };
        assert!(build(&withheld).seeded_prompt.is_none());
        let context = e
            .agent_engine
            .project_first_prompt_context(&f.session, &pi(), &definition, &withheld)
            .unwrap()
            .unwrap();
        assert_eq!(context, bare);
    }

    /// A custom ACP definition in a named project is admitted and built:
    /// the ACP entrypoint, the admitted cwd, every root mounted, no prompt
    /// and no directory flag in argv (the session carries both).
    #[tokio::test]
    async fn a_custom_acp_agent_is_admitted_and_built_with_the_project_roots() {
        let s = crate::support::sandbox(
            "command::project::custom_agents::engine_boundary::a_custom_acp_agent_is_admitted_and_built_with_the_project_roots",
        );
        let mut f = fixture(&s, true, true);
        define(
            &mut f,
            &format!("{PI}[acp]\ncommand = [\"pi\", \"--acp\"]\n"),
        );
        let rt = Arc::new(Runtime::new());
        let e = engines(&s, &f.session, rt.clone());
        let mut flags = flags();
        flags.agent = Some("pi".into());
        flags.launch_mode = Some(LaunchMode::Acp);
        flags.overlay = Vec::new();
        let error = ChatCommand::new(flags, e, f.session)
            .run_with_frontend(Box::new(frontend("chat")))
            .await
            .unwrap_err();
        // The recording runtime refuses after capture; nothing earlier did.
        assert!(
            error.to_string().contains("captured project launch"),
            "{error}"
        );
        let launches = rt.launches.lock().unwrap();
        let launch = launches.last().expect("the ACP launch was built");
        assert!(launch.acp);
        assert_eq!(
            launch.working_dir.as_deref(),
            Some(Path::new("/workspace/repos/api/src"))
        );
        for guest in [
            "/workspace/repos/api",
            "/workspace/repos/web",
            "/awman/project",
        ] {
            assert!(mounted(launch, guest), "{guest}");
        }
        assert!(launch.seeded_prompt.is_none());
        assert!(launch.agent_add_dirs.is_empty());
        assert!(launch.system_prompt_inline.is_none());
    }

    /// A definition switched to `projects = false` after admission: the
    /// launch that admitted it keeps its pinned view; any new resolution
    /// (unapproved, then re-approved) refuses.
    #[test]
    fn a_definition_toggled_after_admission_uses_the_pinned_view_or_refuses() {
        let s = crate::support::sandbox(
            "command::project::custom_agents::engine_boundary::a_definition_toggled_after_admission_uses_the_pinned_view_or_refuses",
        );
        let mut f = fixture(&s, false, false);
        let path = define(&mut f, PI);
        let root = f.pin.setup_root.path().to_path_buf();
        let e = engines(&s, &f.session, Arc::new(Runtime::new()));
        let admitted = AgentRegistry::resolve_for_session(&f.session, &pi()).unwrap();
        let run = AgentRunOptions {
            workspace_plan: Some(plan(&f, WorkspaceAccess::ReadWrite)),
            non_interactive: true,
            initial_prompt: Some("task".into()),
            ..Default::default()
        };
        let pinned = || {
            e.agent_engine.resolve_agent_options_for(
                &f.session,
                &pi(),
                &admitted,
                &run,
                &Default::default(),
            )
        };
        let by_name = || {
            e.agent_engine
                .resolve_agent_options(&f.session, &pi(), &run, &Default::default())
        };
        assert!(by_name().is_ok());

        // Edited, not yet approved: a new resolution refuses as untrusted.
        std::fs::write(&path, format!("{PI}[workspace]\nprojects = false\n")).unwrap();
        assert!(matches!(
            by_name(),
            Err(EngineError::AgentDefinitionUntrusted { .. })
        ));
        assert!(mounted(
            &container(pinned().unwrap()),
            "/workspace/repos/web"
        ));

        // Approved again: a new admission refuses, naming the setting.
        let untrusted = AgentRegistry::load_untrusted(&f.env, &pi(), Some(&root)).unwrap();
        AgentRegistry::record_approval(&f.env, untrusted.definition(), Some(&root)).unwrap();
        match by_name() {
            Err(EngineError::AgentProjectsDisabled { agent, definition }) => {
                assert_eq!(agent, "pi");
                assert!(
                    Path::new(&definition).ends_with(".awman/agents/pi.toml"),
                    "{definition}"
                );
            }
            other => panic!("expected the projects opt-out, got {other:?}"),
        }
        let toggled = AgentRegistry::resolve_for_session(&f.session, &pi()).unwrap();
        assert!(!toggled.projects);
        // The pinned snapshot is still the admitted one, and a queued job's
        // frozen definition bytes differ from the toggled definition's, so
        // its revalidation refuses rather than combining the two.
        let options = container(pinned().unwrap());
        assert!(options
            .seeded_prompt
            .as_deref()
            .is_some_and(|p| p.starts_with(CONTEXT_HEADING) && p.ends_with("\n---\ntask")));
        assert_ne!(
            format!("{:?}", admitted.definition()),
            format!("{:?}", toggled.definition())
        );
    }
}

#[cfg(unix)]
mod identity_and_trust;
#[cfg(unix)] // named projects are Unix-only
mod named_projects;
mod routes;
#[cfg(unix)]
mod settings_and_skills;
