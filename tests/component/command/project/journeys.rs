//! Journeys that span the WI 0045 branches: a two-repository project is
//! created through the project operations, tabs pin it, and `chat`, `exec
//! prompt` and `exec workflow` run through `Dispatch` against the production
//! Docker backend with an owned fake `docker`. Nothing here starts an engine,
//! a container or an agent.

use crate::support;
use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::dispatch::catalogue::FrontendKind;
use awman::command::dispatch::{Dispatch, Engines};
use awman::command::error::CommandError;
use awman::command::project::ops::*;
use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
use awman::data::config::env::EnvSnapshot;
use awman::data::project::*;
use awman::data::session::{Session, SessionOpenOptions};
use awman::engine::git::GitEngine;
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use awman_test_support::fakes::{docker_cli_baseline, FakeCli};
use awman_test_support::fixtures::{ConfigTree, RepoBuilder};
use awman_test_support::TestSandbox;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) const REPO_CONTEXT: &str = "/awman/context/repo";
pub(crate) const PROJECT_CONTEXT: &str = "/awman/context/project";

/// Two private repositories, a private configured awman home and a fake
/// Docker CLI that accepts every call.
pub(crate) struct World {
    pub s: TestSandbox,
    pub api: PathBuf,
    pub web: PathBuf,
    pub env: EnvSnapshot,
    pub docker: FakeCli,
}

impl World {
    pub fn new(id: &'static str) -> World {
        let mut s = support::sandbox(id);
        s.env_mut().set("AWMAN_TEST_DOCKER", "1");
        s.env_mut().set("JOURNEY_PROJECT_VAR", "from-project");
        s.env_mut().set("JOURNEY_REPO_VAR", "from-repo");
        let docker = s.install_fake(support::fake_cli_exe(), "docker");
        docker_cli_baseline(&docker);
        // The home-directory probe prints environment lines; the metadata
        // query returns JSON. No input labels, so every image looks stale and
        // is rebuilt, which shows each build's Dockerfile and context. A
        // built image then carries the labels it was built with, as a real
        // engine's does, so a build's inputs label can be verified.
        docker.enable_docker_image_store();
        docker
            .on(&["image", "inspect"])
            .stdout(r#"[{"Id":"sha256:journey","Config":{"Labels":{}},"Size":1}]"#);
        docker
            .on(&["image", "inspect", "--format"])
            .stdout("HOME=/home/awman\n");
        for verb in ["build", "run", "exec", "stop", "rm", "kill", "ps", "tag"] {
            docker.on(&[verb]);
        }
        // A detached (workflow setup/teardown) container reports its id.
        docker
            .on(&["run", "-d"])
            .stdout("journey-phase-container\n");
        let repo = |name: &str| {
            RepoBuilder::new(&s, name)
                .file("Dockerfile.dev", "FROM scratch\n")
                .file(".awman/Dockerfile.codex", "FROM scratch\n")
                .file("src/lib.rs", "// source\n")
                .init()
                .path()
                .canonicalize()
                .unwrap()
        };
        let (api, web) = (repo("api"), repo("web"));
        ConfigTree::new()
            .global(json!({"runtime":{"kind":"docker"},"agents":{"auth":{"refresh":{"enabled":false}}}}))
            .write(&s, None);
        let env = support::env_snapshot(&s);
        World {
            s,
            api,
            web,
            env,
            docker,
        }
    }

    /// Make the fake engine report the images built so far as installed with
    /// the labels they were built with, as a real engine would. A workflow
    /// requires current images before its first step.
    pub fn settle_images(&self) {
        for call in self.docker.calls() {
            if call.argv.first().is_none_or(|a| a != "build") {
                continue;
            }
            let after = |flag: &str| -> Vec<&String> {
                call.argv
                    .windows(2)
                    .filter(|w| w[0] == flag)
                    .map(|w| &w[1])
                    .collect()
            };
            let tag = after("-t")[0];
            let labels: BTreeMap<&str, &str> = after("--label")
                .into_iter()
                .filter_map(|label| label.split_once('='))
                .collect();
            let row = json!([{"Id": "sha256:journey", "Config": {"Labels": labels}, "Size": 1}]);
            self.docker
                .on(&["image", "inspect", tag])
                .stdout(&row.to_string());
        }
    }

    pub fn git(&self) -> GitEngine {
        GitEngine::with_env(self.env.clone())
    }

    pub fn store(&self) -> ProjectStore {
        ProjectStore::from_env(&self.env).unwrap()
    }

    pub fn record(&self, id: ProjectId) -> ProjectRecord {
        self.store().find(id).unwrap()
    }

    /// Create a project over `api` (primary) and `web` through the typed
    /// operation every frontend uses.
    pub fn create(&self, name: &str, setup_source: SetupSource) -> ProjectRecord {
        let (git, store) = (self.git(), self.store());
        ProjectOperations::new(&store, &git, &self.env, BindingAuthorizer::LocalOwner)
            .create(&ProjectDraft {
                name: name.into(),
                repos: [("api", &self.api), ("web", &self.web)]
                    .into_iter()
                    .map(|(slug, path)| RepoDraft {
                        slug: Some(slug.into()),
                        source: RepoDraftSource::Local { path: path.clone() },
                        mount_scope: None,
                    })
                    .collect(),
                primary: 0,
                setup_source,
                default_agent: None,
            })
            .unwrap_or_else(|e| panic!("create {name}: {} {}", e.code, e.message))
            .record
    }

    /// A Default session rooted at `root`.
    pub fn default_session(&self, root: &Path) -> Session {
        Session::open_at_git_root(
            root.to_path_buf(),
            root.to_path_buf(),
            SessionOpenOptions {
                env: Some(self.env.clone()),
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// A project tab's session: membership from the project's current record,
    /// optionally selecting another bound repo as its primary.
    pub fn tab(&self, project: ProjectId, primary: Option<&str>, subdir: Option<&str>) -> Session {
        let (git, store) = (self.git(), self.store());
        let record = self.record(project);
        let primary = primary.map(|slug| record.metadata.binding_by_slug(slug).unwrap().id);
        let (membership, pin) = ProjectSessionBinder::new(&store, &git)
            .with_env(&self.env)
            .membership_for_tab(
                project,
                primary,
                subdir.map(str::to_string),
                &BindingAuthorizer::LocalOwner,
            )
            .unwrap();
        let mut session = self.default_session(&pin.primary_binding().host_root);
        session.set_project_membership(membership).unwrap();
        session
    }

    /// Run one command exactly as a frontend does. Returns the result, the
    /// logged output and the `docker run` launches it made.
    pub async fn run(
        &self,
        session: &Arc<tokio::sync::RwLock<Session>>,
        command: &str,
        args: &[&str],
    ) -> Ran {
        let engines = Engines::for_env(self.env.clone()).unwrap();
        let bus = EventBus::new(4096);
        let mut log = bus.subscribe_log();
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        // A local user's invocation. The API worker admits named projects only
        // with a prepared invocation snapshot, which `remote` covers.
        let frontend =
            ApiDispatchFrontend::for_frontend(command, &args, bus.sender(), FrontendKind::Cli)
                .deferring_done();
        let mark = self.docker.calls().len();
        let path: Vec<&str> = command.split(' ').collect();
        // Match the instance executor: command futures can contain a whole
        // workflow, so keep that state off the journey's test-thread stack.
        let dispatch = Dispatch::new(frontend, session.clone(), engines);
        let result = Box::pin(dispatch.run_command(&path))
            .await
            .map(|outcome| outcome.exit_code());
        let mut output = String::new();
        while let Ok(event) = log.try_recv() {
            output.push_str(&serde_json::to_string(&event).unwrap());
            output.push('\n');
        }
        let calls: Vec<_> = self.docker.calls().into_iter().skip(mark).collect();
        Ran {
            result,
            output,
            launches: calls
                .iter()
                .filter_map(|c| Launch::parse(&c.argv))
                .collect(),
            builds: calls
                .into_iter()
                .filter(|c| c.argv.first().is_some_and(|a| a == "build"))
                .map(|c| c.argv)
                .collect(),
        }
    }
}

pub(crate) fn shared(session: Session) -> Arc<tokio::sync::RwLock<Session>> {
    Arc::new(tokio::sync::RwLock::new(session))
}

#[tokio::test]
async fn project_skill_authoring_then_delivery_and_removal() {
    let world =
        World::new("command::project::journeys::project_skill_authoring_then_delivery_and_removal");
    let project = world.create("Skill owner", SetupSource::Project);
    let other = world.create("Other project", SetupSource::Project);
    let session = shared(world.tab(project.metadata.id, None, None));
    let skill = project.dir.join(".awman/skills/release-skill");
    let other_skills = other.dir.join(".awman/skills");
    let global = world.s.awman_home().join("skills");
    assert!(!skill.exists());
    assert!(!other_skills.exists());
    assert!(!global.exists());

    world.docker.on(&["run"]).hold_until_released();
    let docker = world.docker.clone();
    let authored = skill.clone();
    let agent = std::thread::spawn(move || {
        let call = docker.wait_until_held(std::time::Duration::from_secs(30));
        let launch = Launch::parse(&call.argv).unwrap();
        assert!(!launch.mounts.get("/awman/project").unwrap().1);
        std::fs::write(authored.join("SKILL.md"), "authored skill\n").unwrap();
        std::fs::write(authored.join("helper.txt"), "authored helper\n").unwrap();
        docker.release();
    });
    let result = world
        .run(
            &session,
            "new skill",
            &[
                "--project",
                "--headless",
                "--title",
                "release-skill",
                "--prompt",
                "release steps",
            ],
        )
        .await;
    agent.join().unwrap();
    result.succeeded();

    std::fs::remove_file(world.docker.dir().join("release")).unwrap();
    let previous_calls = world.docker.calls().len();
    world.docker.on(&["run"]).hold_until_released();
    let docker = world.docker.clone();
    let agent = std::thread::spawn(move || {
        let call = awman_test_support::wait::wait_for(
            "second fake docker launch",
            std::time::Duration::from_secs(30),
            || {
                docker
                    .calls()
                    .into_iter()
                    .skip(previous_calls)
                    .find(|call| call.held)
            },
        );
        let launch = Launch::parse(&call.argv).unwrap();
        let captured =
            launch
                .mounts
                .get("/home/awman/.claude/skills")
                .map(|(carrier, read_only)| {
                    (
                        *read_only,
                        std::fs::read_to_string(carrier.join("release-skill/SKILL.md")),
                        std::fs::read_to_string(carrier.join("release-skill/helper.txt")),
                    )
                });
        docker.release();
        let (read_only, body, helper) =
            captured.unwrap_or_else(|| panic!("native skills mount missing: {:?}", launch.mounts));
        assert!(read_only);
        assert_eq!(body.unwrap(), "authored skill\n");
        assert_eq!(helper.unwrap(), "authored helper\n");
    });
    let result = world.run(&session, "chat", &["--headless"]).await;
    agent.join().unwrap();
    result.succeeded();
    assert!(!result.output.contains("skill collision:"));

    std::fs::remove_dir_all(&skill).unwrap();
    world.docker.on(&["run"]);
    let result = world.run(&session, "chat", &["--headless"]).await;
    result.succeeded();
    assert!(!result
        .only()
        .mounts
        .contains_key("/home/awman/.claude/skills"));
    assert!(!result.output.contains("skill collision:"));
    assert!(!other_skills.exists());
    assert!(!global.exists());
}

pub(crate) struct Ran {
    pub result: Result<i32, CommandError>,
    pub output: String,
    pub launches: Vec<Launch>,
    pub builds: Vec<Vec<String>>,
}

impl Ran {
    pub fn succeeded(&self) {
        assert!(
            matches!(self.result, Ok(0)),
            "{:?}\n{}",
            self.result,
            self.output
        );
    }
    pub fn only(&self) -> &Launch {
        assert_eq!(
            self.launches.len(),
            1,
            "{:?}\n{}",
            self.launches,
            self.output
        );
        &self.launches[0]
    }
}

/// One `docker run` as the engine asked for it.
#[derive(Debug, Clone)]
pub(crate) struct Launch {
    /// guest path → (host source, read-only)
    pub mounts: BTreeMap<String, (PathBuf, bool)>,
    pub cwd: String,
    pub add_dirs: Vec<String>,
    pub env: Vec<String>,
    pub argv: Vec<String>,
}

impl Launch {
    fn parse(argv: &[String]) -> Option<Launch> {
        // `run --rm --network none` is the image inspection probe, not a launch.
        if argv.first().is_none_or(|a| a != "run")
            || argv.windows(2).any(|w| w == ["--network", "none"])
        {
            return None;
        }
        let values = |flag: &str| -> Vec<String> {
            argv.windows(2)
                .filter(|w| w[0] == flag)
                .map(|w| w[1].clone())
                .collect()
        };
        let mounts = values("-v")
            .into_iter()
            .map(|spec| {
                let (spec, read_only) = match spec.strip_suffix(":ro") {
                    Some(rest) => (rest.to_string(), true),
                    None => (spec.trim_end_matches(":rw").to_string(), false),
                };
                let (host, guest) = spec.rsplit_once(':').expect("host:guest mount");
                (guest.to_string(), (PathBuf::from(host), read_only))
            })
            .collect();
        let cwd = values("-w")
            .into_iter()
            .chain(values("--workdir"))
            .next()
            .unwrap_or_default();
        Some(Launch {
            mounts,
            cwd,
            add_dirs: values("--add-dir"),
            env: values("-e"),
            argv: argv.to_vec(),
        })
    }

    /// The repository and project-setup mounts, without per-launch scratch.
    pub fn workspace(&self) -> BTreeMap<String, (PathBuf, bool)> {
        self.mounts
            .iter()
            .filter(|(guest, _)| {
                matches!(
                    guest.as_str(),
                    "/workspace/repos/api" | "/workspace/repos/web" | "/awman/project"
                )
            })
            .map(|(g, m)| (g.clone(), m.clone()))
            .collect()
    }

    pub fn host(&self, guest: &str) -> &Path {
        &self
            .mounts
            .get(guest)
            .unwrap_or_else(|| panic!("no mount at {guest}: {:?}", self.mounts))
            .0
    }

    pub fn read_only(&self, guest: &str) -> bool {
        self.mounts[guest].1
    }

    /// Whether any delivered argument (prompt included) mentions `text`.
    pub fn mentions(&self, text: &str) -> bool {
        self.argv.iter().any(|a| a.contains(text))
    }
}

const CONTEXTS: [&str; 4] = [
    "--overlay",
    "context(project),context(repo)",
    "--agent",
    "codex",
];

fn args<'a>(head: &[&'a str], tail: &[&'a str]) -> Vec<&'a str> {
    head.iter().chain(tail).copied().collect()
}

/// Everything a named-project agent launch must satisfy: both repositories at
/// their slug paths, the project setup mount, the chosen cwd, directory
/// permission for every other mount and a prompt naming the same paths.
fn assert_project_launch(w: &World, launch: &Launch, setup: &Path, cwd: &str) {
    let expected: BTreeMap<String, (PathBuf, bool)> = [
        ("/workspace/repos/api", w.api.clone()),
        ("/workspace/repos/web", w.web.clone()),
        ("/awman/project", setup.to_path_buf()),
    ]
    .into_iter()
    .map(|(guest, host)| (guest.to_string(), (host, false)))
    .collect();
    assert_eq!(launch.workspace(), expected);
    assert_eq!(launch.cwd, cwd);
    for guest in expected.keys() {
        assert!(
            guest == cwd || launch.add_dirs.contains(guest),
            "no directory permission for {guest}: {:?}",
            launch.add_dirs
        );
        assert!(launch.mentions(guest), "prompt omits {guest}");
    }
    for path in [
        "/awman/project/config.json",
        "/awman/project/Dockerfile.dev",
        "/awman/project/.awman/Dockerfile.codex",
    ] {
        assert!(launch.mentions(path), "prompt omits {path}");
    }
    assert!(launch.mentions(&format!("\"cwd\":\"{cwd}\"")), "prompt cwd");
    // No common parent, host path or unrelated awman state is exposed.
    let config_home = awman::data::fs::data_paths::config_home(&w.env).unwrap();
    for (guest, (host, _)) in &launch.mounts {
        for repo in [&w.api, &w.web] {
            assert!(
                !repo.starts_with(host) || host == repo,
                "{guest} mounts a parent of a repository: {}",
                host.display()
            );
        }
        assert!(
            !config_home.starts_with(host),
            "{guest} exposes the awman home"
        );
        assert_ne!(*host, config_home.join("projects"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_repo_project_has_one_mount_and_prompt_map_in_chat_exec_and_workflow() {
    let w = World::new(
        "command::project::journeys::two_repo_project_has_one_mount_and_prompt_map_in_chat_exec_and_workflow",
    );
    let record = w.create("Payments", SetupSource::Project);
    let session = shared(w.tab(record.metadata.id, None, None));

    let chat = w
        .run(&session, "chat", &args(&CONTEXTS, &["--headless"]))
        .await;
    chat.succeeded();
    let chat = chat.only().clone();
    w.settle_images();
    assert_project_launch(&w, &chat, &record.dir, "/workspace/repos/api");

    let exec = w
        .run(&session, "exec prompt", &args(&CONTEXTS, &["change both"]))
        .await;
    exec.succeeded();
    let exec = exec.only().clone();
    assert_project_launch(&w, &exec, &record.dir, "/workspace/repos/api");

    let workflow = w.s.work().join("journey.toml");
    std::fs::write(
        &workflow,
        r#"
agent = "codex"
overlays = ["context(project)", "context(repo)"]

[[setup]]
type = "run_shell"
command = "true"
repo = "web"

[[step]]
name = "api"
prompt = "change the API"

[[step]]
name = "client"
prompt = "change the client"
repo = "web"
depends_on = ["api"]

[[teardown]]
type = "run_shell"
command = "true"
"#,
    )
    .unwrap();
    let ran = w
        .run(&session, "exec workflow", &[workflow.to_str().unwrap()])
        .await;
    ran.succeeded();
    let (agents, phases): (Vec<_>, Vec<_>) =
        ran.launches.iter().partition(|l| l.mentions("change the "));
    assert_eq!(agents.len(), 2, "{}", ran.output);
    assert_project_launch(&w, agents[0], &record.dir, "/workspace/repos/api");
    assert_project_launch(&w, agents[1], &record.dir, "/workspace/repos/web");
    // Setup and teardown containers hold the identical binding map.
    assert!(!phases.is_empty(), "{}", ran.output);
    for phase in &phases {
        assert_eq!(phase.workspace(), chat.workspace(), "{:?}", phase.argv);
    }
    // Project and repository knowledge are the same stores in every phase.
    for launch in agents.iter().copied().chain([&exec]) {
        for guest in [PROJECT_CONTEXT, REPO_CONTEXT] {
            assert_eq!(launch.host(guest), chat.host(guest), "{guest}");
        }
    }
    assert_ne!(chat.host(PROJECT_CONTEXT), chat.host(REPO_CONTEXT));
    // Nothing was written into a bound repository.
    for repo in [&w.api, &w.web] {
        let status =
            w.s.command("git")
                .args(["status", "--porcelain", "--untracked-files=all"])
                .current_dir(repo)
                .run();
        status.assert_success();
        // Run state keeps its existing place beside the primary checkout; no
        // Dockerfile, settings, definition or workflow file is added.
        let added: Vec<_> = status
            .stdout_text()
            .lines()
            .filter(|line| {
                !(line.starts_with("?? .awman/workflows/") && line.ends_with("-workflow.json"))
            })
            .map(str::to_string)
            .collect();
        assert!(added.is_empty(), "{}: {added:?}", repo.display());
    }

    // A missing second repository fails every launch path before any container.
    std::fs::rename(&w.web, w.s.work().join("moved-web")).unwrap();
    for (command, args) in [
        ("chat", vec!["--agent", "codex", "--headless"]),
        ("exec prompt", vec!["--agent", "codex", "again"]),
        ("exec workflow", vec![workflow.to_str().unwrap()]),
    ] {
        let ran = w.run(&session, command, &args).await;
        let error = ran.result.expect_err(command);
        assert_eq!(error.code(), "project_binding_unavailable", "{error}");
        assert!(
            ran.launches.is_empty() && ran.builds.is_empty(),
            "{command}"
        );
    }
    // The tab stays a project tab; it never falls back to Default.
    assert!(session.read().await.project_membership().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn setup_source_selects_settings_images_and_definitions_together() {
    let w = World::new(
        "command::project::journeys::setup_source_selects_settings_images_and_definitions_together",
    );
    ConfigTree::new()
        .global(json!({
            "runtime":{"kind":"docker"},
            "agents":{"stuckTimeout":"90s","auth":{"refresh":{"enabled":false}}}
        }))
        .repo(json!({"agents":{"stuckTimeout":"30s"}, "overlays": ["env(JOURNEY_REPO_VAR)"]}))
        .write(&w.s, Some(&w.api));
    ConfigTree::new()
        .repo(json!({"agents":{"stuckTimeout":"5s"}, "overlays": ["env(JOURNEY_SIBLING_VAR)"]}))
        .write(&w.s, Some(&w.web));
    let primary = w.create("Primary setup", SetupSource::PrimaryRepo);
    let owned = w.create("Owned setup", SetupSource::Project);
    for record in [&primary, &owned] {
        let store = w.store();
        let current = w.record(record.metadata.id);
        let updated = store
            .update_settings(current.metadata.id, &current.revision, &mut |value| {
                value["agents"]["stuckTimeout"] = json!("60s");
                value["overlays"] = json!(["env(JOURNEY_PROJECT_VAR)"]);
                Ok(())
            })
            .unwrap();
        assert_eq!(updated.metadata, record.metadata);
    }
    let definition = |root: &Path, marker: &str| {
        let dir = root.join(".awman/skills").join(marker);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), marker).unwrap();
    };
    definition(&owned.dir, "project-skill");

    // Primary-repo setup: repo settings win over project over global, and the
    // sibling repository's settings never participate.
    let session = shared(w.tab(primary.metadata.id, None, None));
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "go"])
        .await;
    ran.succeeded();
    let launch = ran.only();
    {
        let session = session.read().await;
        let config = session.effective_config();
        assert_eq!(config.agent_stuck_timeout().as_secs(), 30);
        assert_eq!(config.setup_source(), Some(SetupSource::PrimaryRepo));
        assert_eq!(session.setup_root().path(), w.api);
        assert!(launch.argv.contains(&session.agent_image_tag("codex")));
        assert_eq!(
            session.agent_image_tag("codex"),
            awman::data::agent_image_tag(&w.api, "codex")
        );
    }
    // Overlays are additive across the layers that participate.
    assert!(launch.env.iter().any(|e| e.starts_with("JOURNEY_REPO_VAR")));
    assert!(launch
        .env
        .iter()
        .any(|e| e.starts_with("JOURNEY_PROJECT_VAR")));
    assert!(!launch.mounts.contains_key("/awman/project"));
    assert!(!launch.mentions("/awman/project"));

    // Project-owned setup: the project replaces the primary repo's settings,
    // Dockerfiles and images; the repositories are only runtime mounts.
    let session = shared(w.tab(owned.metadata.id, None, None));
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "go"])
        .await;
    ran.succeeded();
    let launch = ran.only();
    let session = session.read().await;
    let config = session.effective_config();
    assert_eq!(config.agent_stuck_timeout().as_secs(), 60);
    assert_eq!(config.setup_source(), Some(SetupSource::Project));
    assert_eq!(session.setup_root().path(), owned.dir);
    assert_eq!(session.definition_root(), owned.dir);
    let tag = session.agent_image_tag("codex");
    assert_ne!(tag, awman::data::agent_image_tag(&w.api, "codex"));
    assert!(launch.argv.contains(&tag), "{:?}", launch.argv);
    assert!(!launch.env.iter().any(|e| e.starts_with("JOURNEY_REPO_VAR")));
    assert!(launch
        .env
        .iter()
        .any(|e| e.starts_with("JOURNEY_PROJECT_VAR")));
    assert_eq!(launch.host("/awman/project"), owned.dir);
    assert!(!ran.builds.is_empty(), "{}", ran.output);
    for build in &ran.builds {
        let context = PathBuf::from(build.last().unwrap());
        assert!(
            !context.starts_with(&w.api) && !context.starts_with(&w.web),
            "a project-owned build used a repository as context: {build:?}"
        );
        assert!(
            !build.iter().any(|a| a.starts_with(w.api.to_str().unwrap())
                || a.starts_with(w.web.to_str().unwrap())),
            "{build:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn project_knowledge_survives_restart_worktrees_and_reruns_and_stays_per_project() {
    let w = World::new(
        "command::project::journeys::project_knowledge_survives_restart_worktrees_and_reruns_and_stays_per_project",
    );
    let first = w.create("First", SetupSource::PrimaryRepo);
    let second = w.create("Second", SetupSource::PrimaryRepo);
    let session = shared(w.tab(first.metadata.id, None, None));
    let ran = w
        .run(&session, "exec prompt", &args(&CONTEXTS, &["remember"]))
        .await;
    ran.succeeded();
    let before = ran.only().clone();
    w.settle_images();
    let project_notes = before.host(PROJECT_CONTEXT).to_path_buf();
    let repo_notes = before.host(REPO_CONTEXT).to_path_buf();
    std::fs::write(project_notes.join("decision.md"), "shared\n").unwrap();

    // Restart: a new instance restores the project, and a new tab in it.
    let id = session.read().await.id().to_owned();
    let membership = session.read().await.project_membership().cloned();
    {
        let mut instance = awman::command::instance::projects::InstanceProjects::open_for_hint(
            &w.env,
            Some("journey"),
        )
        .unwrap();
        instance.record_tab_opened(id, membership.clone());
    }
    let instance = awman::command::instance::projects::InstanceProjects::open_for_hint(
        &w.env,
        Some("journey"),
    )
    .unwrap();
    // Sessions do not survive a restart; the project organization does.
    assert!(instance.membership_of(&id).is_none());
    assert!(instance.state().open.contains(&first.metadata.id));
    let restored = shared(w.tab(first.metadata.id, None, None));
    let workflow = w.s.work().join("remember.toml");
    std::fs::write(
        &workflow,
        r#"
agent = "codex"
overlays = ["context(project)", "context(repo)"]

[[step]]
name = "recall"
prompt = "recall the decision"
"#,
    )
    .unwrap();
    // Two consecutive runs of the same workflow, then an isolated worktree run.
    let first_run = w
        .run(&restored, "exec workflow", &[workflow.to_str().unwrap()])
        .await;
    first_run.succeeded();
    let again = w
        .run(&restored, "exec workflow", &[workflow.to_str().unwrap()])
        .await;
    again.succeeded();
    let isolated = w
        .run(
            &restored,
            "exec workflow",
            &["--worktree", workflow.to_str().unwrap()],
        )
        .await;
    if cfg!(windows) {
        assert_eq!(
            isolated.result.as_ref().unwrap_err().code(),
            "project_workspace_invalid"
        );
        assert!(isolated.launches.is_empty());
    } else {
        isolated.succeeded();
    }
    let mut launches = first_run.launches.clone();
    launches.extend(again.launches.clone());
    if !cfg!(windows) {
        launches.extend(isolated.launches.clone());
    }
    assert_eq!(
        launches.len(),
        if cfg!(windows) { 2 } else { 3 },
        "{}\n{}",
        again.output,
        isolated.output
    );
    for launch in &launches {
        assert_eq!(launch.host(PROJECT_CONTEXT), project_notes);
        assert_eq!(launch.host(REPO_CONTEXT), repo_notes);
    }
    assert_eq!(
        std::fs::read_to_string(project_notes.join("decision.md")).unwrap(),
        "shared\n"
    );
    if !cfg!(windows) {
        let worktree = &isolated.launches[0];
        for (slug, original) in [("api", &w.api), ("web", &w.web)] {
            let guest = format!("/workspace/repos/{slug}");
            assert_ne!(worktree.host(&guest), original, "{slug} was not isolated");
            // awman's managed run checkout (it may be merged and removed by now).
            assert!(
                worktree
                    .host(&guest)
                    .starts_with(w.s.home().join(".awman/worktrees")),
                "{slug}: {}",
                worktree.host(&guest).display()
            );
        }
    }

    // Changing the primary changes repository knowledge, not project knowledge.
    let session = shared(w.tab(first.metadata.id, Some("web"), None));
    let ran = w
        .run(&session, "exec prompt", &args(&CONTEXTS, &["web side"]))
        .await;
    ran.succeeded();
    let web_primary = ran.only();
    assert_eq!(web_primary.cwd, "/workspace/repos/web");
    assert_eq!(web_primary.host(PROJECT_CONTEXT), project_notes);
    assert_ne!(web_primary.host(REPO_CONTEXT), repo_notes);
    assert_eq!(web_primary.host("/awman/context/repos/api"), repo_notes);

    // Another project over the same repositories shares only repo knowledge.
    let session = shared(w.tab(second.metadata.id, None, None));
    let ran = w
        .run(
            &session,
            "exec prompt",
            &args(&CONTEXTS, &["other project"]),
        )
        .await;
    ran.succeeded();
    let other = ran.only();
    assert_ne!(other.host(PROJECT_CONTEXT), project_notes);
    assert_eq!(other.host(REPO_CONTEXT), repo_notes);
    assert!(!other.host(PROJECT_CONTEXT).join("decision.md").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn default_sessions_keep_their_workspace_after_named_projects_exist() {
    let w = World::new(
        "command::project::journeys::default_sessions_keep_their_workspace_after_named_projects_exist",
    );
    let session = shared(w.default_session(&w.api));
    let before = w
        .run(&session, "exec prompt", &["--agent", "codex", "go"])
        .await;
    before.succeeded();
    let before = before.only().workspace();
    w.create("Later", SetupSource::Project);
    let after = w
        .run(&session, "exec prompt", &["--agent", "codex", "go"])
        .await;
    after.succeeded();
    let launch = after.only();
    assert_eq!(launch.workspace(), before);
    assert_eq!(launch.host("/workspace"), w.api);
    assert_eq!(launch.cwd, "/workspace");
    assert!(!launch.mentions("/workspace/repos") && !launch.mentions("/awman/project"));
    assert!(session.read().await.project_membership().is_none());
    // Project knowledge has no Default identity and aliases nothing.
    for command in ["chat", "exec prompt"] {
        let mut argv = args(&["--agent", "codex"], &["--overlay", "context(project)"]);
        argv.push(if command == "chat" {
            "--headless"
        } else {
            "go"
        });
        let refused = w.run(&session, command, &argv).await;
        assert_eq!(
            refused.result.expect_err(command).code(),
            "project_context_scope"
        );
        assert!(refused.launches.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn setup_edits_persist_for_the_next_invocation_and_planning_cannot_write() {
    let w = World::new(
        "command::project::journeys::setup_edits_persist_for_the_next_invocation_and_planning_cannot_write",
    );
    let record = w.create("Editable", SetupSource::Project);
    let session = shared(w.tab(record.metadata.id, None, None));
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "edit setup"])
        .await;
    ran.succeeded();
    let launch = ran.only();
    assert!(!launch.read_only("/awman/project"));
    assert!(!launch
        .env
        .iter()
        .any(|e| e.starts_with("JOURNEY_PROJECT_VAR")));
    let active = session.read().await.clone();

    // The agent edits the live mount: exactly the host folder it was given.
    let mounted = launch.host("/awman/project").to_path_buf();
    assert_eq!(mounted, record.dir);
    let config = mounted.join("config.json");
    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    value["overlays"] = json!(["env(JOURNEY_PROJECT_VAR)"]);
    value["agents"]["stuckTimeout"] = json!("77s");
    std::fs::write(&config, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    let dockerfile = mounted.join("Dockerfile.dev");
    let mut text = std::fs::read_to_string(&dockerfile).unwrap();
    text.push_str("RUN echo agent-added-tool\n");
    std::fs::write(&dockerfile, &text).unwrap();
    // The invocation that already resolved its settings keeps them.
    assert_ne!(
        active.effective_config().agent_stuck_timeout().as_secs(),
        77
    );

    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "use it"])
        .await;
    ran.succeeded();
    assert!(ran
        .only()
        .env
        .iter()
        .any(|e| e.starts_with("JOURNEY_PROJECT_VAR")));
    assert_eq!(
        session
            .read()
            .await
            .effective_config()
            .agent_stuck_timeout()
            .as_secs(),
        77
    );
    assert_ne!(
        active.effective_config().agent_stuck_timeout().as_secs(),
        77
    );
    assert_eq!(std::fs::read_to_string(&dockerfile).unwrap(), text);

    // Planning mounts every repository and the setup read-only.
    for (command, tail) in [("chat", "--headless"), ("exec prompt", "inspect")] {
        let ran = w
            .run(&session, command, &["--agent", "codex", "--plan", tail])
            .await;
        ran.succeeded();
        let launch = ran.only();
        for guest in [
            "/workspace/repos/api",
            "/workspace/repos/web",
            "/awman/project",
        ] {
            assert!(launch.read_only(guest), "{command}: {guest} is writable");
        }
    }

    // Malformed settings are diagnosed before any container.
    let valid = std::fs::read(&config).unwrap();
    std::fs::write(&config, b"{ not json").unwrap();
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "broken"])
        .await;
    let error = ran.result.expect_err("malformed config");
    assert!(ran.launches.is_empty() && ran.builds.is_empty(), "{error}");
    std::fs::write(&config, &valid).unwrap();

    // Rewriting the project's own bindings from inside a run needs approval.
    let mut value: serde_json::Value = serde_json::from_slice(&valid).unwrap();
    let extra = w.s.home().display().to_string();
    value["project"]["repos"][1]["source"]["root"] = json!(extra);
    std::fs::write(&config, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "widen"])
        .await;
    let error = ran.result.expect_err("tampered metadata");
    assert!(ran.launches.is_empty() && ran.builds.is_empty(), "{error}");
    assert!(session.read().await.project_membership().is_some());
}

/// Renaming a project changes its label only.
#[test]
fn renaming_a_project_keeps_tab_membership_its_folder_and_repo_slugs() {
    let w = World::new(
        "command::project::journeys::renaming_a_project_keeps_tab_membership_its_folder_and_repo_slugs",
    );
    let record = w.create("Before", SetupSource::PrimaryRepo);
    let session = w.tab(record.metadata.id, None, None);
    let mut instance =
        awman::command::instance::projects::InstanceProjects::open_for_hint(&w.env, None).unwrap();
    instance.record_tab_opened(
        session.id().to_owned(),
        session.project_membership().cloned(),
    );
    let (git, store) = (w.git(), w.store());
    ProjectOperations::new(&store, &git, &w.env, BindingAuthorizer::LocalOwner)
        .edit(
            record.metadata.id,
            &w.record(record.metadata.id).revision,
            ProjectEdit::Rename {
                name: "After".into(),
            },
        )
        .unwrap();
    let renamed = w.tab(record.metadata.id, None, None);
    assert_eq!(renamed.project_membership(), session.project_membership());
    let after = w.record(record.metadata.id);
    assert_eq!(after.dir, record.dir);
    assert_eq!(
        after
            .metadata
            .repos
            .iter()
            .map(|r| r.slug.clone())
            .collect::<Vec<_>>(),
        record
            .metadata
            .repos
            .iter()
            .map(|r| r.slug.clone())
            .collect::<Vec<_>>()
    );
}

/// The creation wizards submit `project setup --audit` into a project tab.
#[tokio::test(flavor = "multi_thread")]
async fn project_setup_runs_the_refresh_audit_from_a_project_tab_and_reports_failure() {
    let w = World::new(
        "command::project::journeys::project_setup_runs_the_refresh_audit_from_a_project_tab_and_reports_failure",
    );
    // The command box and an `argv` submission parse the same command.
    let parsed = Dispatch::<ApiDispatchFrontend>::parse_command_box_input("project setup --audit")
        .expect("the wizard's audit command parses");
    assert_eq!(parsed.path, ["project", "setup"]);

    let owned = w.create("Toolchain", SetupSource::Project);
    let session = shared(w.tab(owned.metadata.id, None, None));
    let ran = w
        .run(
            &session,
            "project setup",
            &["--agent", "codex", "--no-audit", "--build"],
        )
        .await;
    ran.succeeded();
    assert!(ran.launches.is_empty(), "declined: {:?}", ran.launches);
    assert!(!ran.builds.is_empty(), "{}", ran.output);
    for build in &ran.builds {
        assert_eq!(Path::new(build.last().unwrap()), owned.dir, "{build:?}");
    }
    w.settle_images();

    let ran = w
        .run(&session, "project setup", &["--agent", "codex", "--audit"])
        .await;
    ran.succeeded();
    let audit = ran.only();
    // Security review M12: repositories are read-only for the audit; only
    // the project folder is writable.
    for guest in ["/workspace/repos/api", "/workspace/repos/web"] {
        assert!(audit.read_only(guest), "{guest}");
    }
    assert!(!audit.read_only("/awman/project"));
    assert!(audit.mentions("/awman/project/Dockerfile.dev"));

    // A failing refresh agent is not successful preparation.
    w.docker.on(&["run"]).stderr("audit agent failed\n").exit(3);
    let ran = w
        .run(&session, "project setup", &["--agent", "codex", "--audit"])
        .await;
    assert!(
        matches!(ran.result, Ok(1)),
        "{:?}\n{}",
        ran.result,
        ran.output
    );
    assert!(w.record(owned.metadata.id).dir.is_dir());

    // A project that uses the primary repo's setup has no project audit.
    let primary = w.create("Repo setup", SetupSource::PrimaryRepo);
    let session = shared(w.tab(primary.metadata.id, None, None));
    w.docker.on(&["run"]);
    let ran = w
        .run(&session, "project setup", &["--agent", "codex", "--audit"])
        .await;
    assert_eq!(
        ran.result.expect_err("primary-repo setup").code(),
        "project_setup_not_project_owned"
    );
    assert!(ran.launches.is_empty() && ran.builds.is_empty());
}

/// A project edit reaches a tab that already ran, at its next invocation.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_binding_set_reaches_the_tabs_next_invocation() {
    let w = World::new(
        "command::project::journeys::a_changed_binding_set_reaches_the_tabs_next_invocation",
    );
    let record = w.create("Growing", SetupSource::PrimaryRepo);
    let session = shared(w.tab(record.metadata.id, None, None));
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "go"])
        .await;
    ran.succeeded();
    assert!(ran.only().mounts.contains_key("/workspace/repos/web"));

    let (git, store) = (w.git(), w.store());
    let operations = ProjectOperations::new(&store, &git, &w.env, BindingAuthorizer::LocalOwner);
    let web = record.metadata.binding_by_slug("web").unwrap().id;
    operations
        .edit(
            record.metadata.id,
            &w.record(record.metadata.id).revision,
            ProjectEdit::RemoveRepo { repo: web },
        )
        .unwrap();
    // The finished invocation's pin is unchanged until the next command.
    assert_eq!(session.read().await.project().unwrap().bindings.len(), 2);
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "again"])
        .await;
    ran.succeeded();
    let launch = ran.only();
    assert!(!launch.mounts.contains_key("/workspace/repos/web"));
    assert!(!launch.mentions("/workspace/repos/web"));
    assert_eq!(launch.host("/workspace/repos/api"), w.api);
    assert_eq!(session.read().await.project().unwrap().bindings.len(), 1);
}

/// A restored session whose project admission no longer holds stays
/// unlaunchable: the next command must not authorize it afresh.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_admission_lapsed_is_never_reauthorized_by_a_command() {
    let w = World::new(
        "command::project::journeys::a_session_whose_admission_lapsed_is_never_reauthorized_by_a_command",
    );
    let record = w.create("Lapsed", SetupSource::PrimaryRepo);
    let mut restored = w.tab(record.metadata.id, None, None);
    restored.require_mount_revalidation("the saved admission no longer holds");
    let session = shared(restored);
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "go"])
        .await;
    let error = ran.result.expect_err("lapsed admission");
    assert_eq!(error.code(), "project_unavailable", "{error}");
    assert!(ran.launches.is_empty() && ran.builds.is_empty());
    let session = session.read().await;
    assert!(session.project().is_none());
    assert!(session.project_membership().is_some(), "never Default");
}

/// A new tab's first command: readiness prepares the selected setup source's
/// images, in both setup modes, without launching any agent.
#[tokio::test(flavor = "multi_thread")]
async fn readiness_in_a_new_project_tab_prepares_the_selected_setup_images() {
    let w = World::new(
        "command::project::journeys::readiness_in_a_new_project_tab_prepares_the_selected_setup_images",
    );
    for (name, source) in [
        ("Owned", SetupSource::Project),
        ("Primary", SetupSource::PrimaryRepo),
    ] {
        let record = w.create(name, source);
        if source == SetupSource::Project {
            std::fs::write(record.dir.join(".awman/Dockerfile.codex"), "FROM scratch\n").unwrap();
        }
        let session = shared(w.tab(record.metadata.id, None, None));
        let ran = w
            .run(&session, "ready", &["--prepare-only", "--build"])
            .await;
        if cfg!(windows) {
            assert_eq!(
                ran.result.unwrap_err().code(),
                "project_runtime_unsupported"
            );
            assert!(ran.launches.is_empty() && ran.builds.is_empty());
            continue;
        }
        ran.succeeded();
        assert!(ran.launches.is_empty(), "{:?}", ran.launches);
        let root = session.read().await.setup_root().path().to_path_buf();
        assert_eq!(
            root,
            if source == SetupSource::Project {
                record.dir.clone()
            } else {
                w.api.clone()
            }
        );
        assert!(!ran.builds.is_empty(), "{}", ran.output);
        for build in &ran.builds {
            assert_eq!(Path::new(build.last().unwrap()), root, "{name}: {build:?}");
        }
    }
}

/// Changing the primary moves the working directory only: the saved
/// project-owned choice, its settings and its build context stay.
#[tokio::test(flavor = "multi_thread")]
async fn changing_the_primary_keeps_project_owned_setup_and_its_build_context() {
    let w = World::new(
        "command::project::journeys::changing_the_primary_keeps_project_owned_setup_and_its_build_context",
    );
    let record = w.create("Pinned setup", SetupSource::Project);
    let session = shared(w.tab(record.metadata.id, None, None));
    let first = w
        .run(&session, "exec prompt", &["--agent", "codex", "go"])
        .await;
    first.succeeded();
    let before = session.read().await.agent_image_tag("codex");
    assert!(!first.builds.is_empty(), "{}", first.output);

    let (git, store) = (w.git(), w.store());
    let web = record.metadata.binding_by_slug("web").unwrap().id;
    ProjectOperations::new(&store, &git, &w.env, BindingAuthorizer::LocalOwner)
        .edit(
            record.metadata.id,
            &w.record(record.metadata.id).revision,
            ProjectEdit::SetPrimary { repo: web },
        )
        .unwrap();
    assert_eq!(
        w.record(record.metadata.id).metadata.setup_source,
        SetupSource::Project
    );
    // A new tab starts in the new primary with the same setup and images.
    let session = shared(w.tab(record.metadata.id, None, None));
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "go"])
        .await;
    ran.succeeded();
    let launch = ran.only();
    assert_eq!(launch.cwd, "/workspace/repos/web");
    assert_eq!(launch.host("/awman/project"), record.dir);
    assert_eq!(session.read().await.setup_root().path(), record.dir);
    assert_eq!(session.read().await.agent_image_tag("codex"), before);
    // The same setup folder builds the same images: the new primary reuses
    // them, and any build uses the project folder as its context.
    for build in first.builds.iter().chain(&ran.builds) {
        assert_eq!(Path::new(build.last().unwrap()), record.dir, "{build:?}");
    }
}

/// Security review M3 / behaviour review F06: a running project workflow
/// holds the project's use and writable-setup leases, so another caller
/// cannot delete the project (or edit its settings) under its containers.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_workflow_holds_the_project_lease_against_deletion() {
    let w = World::new(
        "command::project::journeys::a_running_workflow_holds_the_project_lease_against_deletion",
    );
    let record = w.create("Payments", SetupSource::Project);
    let session = shared(w.tab(record.metadata.id, None, None));
    // Build and settle the images first, as the two-repo journey does.
    w.run(&session, "chat", &args(&CONTEXTS, &["--headless"]))
        .await
        .succeeded();
    w.settle_images();
    let workflow = w.s.work().join("held.toml");
    std::fs::write(
        &workflow,
        r#"
agent = "codex"

[[setup]]
type = "run_shell"
command = "true"

[[step]]
name = "api"
prompt = "change the API"
"#,
    )
    .unwrap();
    // The setup container blocks until released.
    w.docker
        .on(&["run", "-d"])
        .stdout("journey-phase-container\n")
        .hold_until_released();
    let record = w.record(record.metadata.id);
    // The workflow may block its runtime thread on the held container, so
    // the competing caller runs on its own thread.
    let (docker, env) = (w.docker.clone(), w.env.clone());
    let (id, revision) = (record.metadata.id, record.revision.clone());
    let attempt = std::thread::spawn(move || {
        docker.wait_until_held(std::time::Duration::from_secs(15));
        let git = GitEngine::with_env(env.clone());
        let store = ProjectStore::from_env(&env).unwrap();
        let ops = ProjectOperations::new(&store, &git, &env, BindingAuthorizer::LocalOwner);
        let deleted = ops.delete(id, &revision).map_err(|e| e.code.to_string());
        let edited = store.update_settings(id, &revision, &mut |doc| {
            doc["agents"] = json!({"default": "claude"});
            Ok(())
        });
        docker.release();
        (deleted, edited.is_err())
    });
    let ran = w
        .run(&session, "exec workflow", &[workflow.to_str().unwrap()])
        .await;
    let (deleted, edit_refused) = attempt.join().unwrap();
    assert_eq!(deleted.unwrap_err(), "project_in_use", "{}", ran.output);
    assert!(edit_refused, "a writable setup mount blocks settings edits");
    // Behaviour review F04: the run's workflow state is private to the
    // project, never written into a bound repository.
    for repo in [&w.api, &w.web] {
        assert!(
            !repo.join(".awman/workflows").exists(),
            "workflow state written into {}",
            repo.display()
        );
    }
    let state = awman::data::fs::data_paths::data_home(&w.env)
        .unwrap()
        .join("project-workflow-state")
        .join(record.metadata.id.to_string());
    assert!(state.is_dir(), "{}", ran.output);
    // After the run, the lease is released and the project can be deleted.
    let record = w.record(record.metadata.id);
    let (git, store) = (w.git(), w.store());
    ProjectOperations::new(&store, &git, &w.env, BindingAuthorizer::LocalOwner)
        .delete(record.metadata.id, &record.revision)
        .unwrap();
}

/// Security review M4 / behaviour review F16: a workflow freezes every
/// repository-context identity at admission. An agent that rewrites a bound
/// repository's `origin` during step one cannot redirect step two's
/// `/awman/context/repos/<slug>` mount to another repository's knowledge.
#[tokio::test(flavor = "multi_thread")]
async fn workflow_steps_keep_the_repo_context_identity_admitted_at_start() {
    let w = World::new(
        "command::project::journeys::workflow_steps_keep_the_repo_context_identity_admitted_at_start",
    );
    w.s.command("git")
        .args([
            "remote",
            "add",
            "origin",
            "https://example.com/team/web.git",
        ])
        .current_dir(&w.web)
        .label("git remote add")
        .run()
        .assert_success();
    let record = w.create("Payments", SetupSource::Project);
    let session = shared(w.tab(record.metadata.id, None, None));
    w.run(&session, "chat", &args(&CONTEXTS, &["--headless"]))
        .await
        .succeeded();
    w.settle_images();
    let workflow = w.s.work().join("contexts.toml");
    std::fs::write(
        &workflow,
        r#"
agent = "codex"
overlays = ["context(repo)"]

[[step]]
name = "first"
prompt = "first change"

[[step]]
name = "second"
prompt = "second change"
depends_on = ["first"]
"#,
    )
    .unwrap();
    // Hold the first agent container; meanwhile its agent "rewrites" origin.
    w.docker.on(&["run"]).hold_until_released();
    let docker = w.docker.clone();
    let web = w.web.clone();
    let agent = std::thread::spawn(move || {
        docker.wait_until_held(std::time::Duration::from_secs(15));
        // What `git remote set-url` writes, without a second process.
        let config = web.join(".git/config");
        let text = std::fs::read_to_string(&config).unwrap();
        let rewritten = text.replace(
            "https://example.com/team/web.git",
            "https://example.com/victim/secret.git",
        );
        let changed = rewritten != text;
        std::fs::write(&config, rewritten).unwrap();
        docker.release();
        changed
    });
    let ran = w
        .run(&session, "exec workflow", &[workflow.to_str().unwrap()])
        .await;
    assert!(agent.join().unwrap());
    ran.succeeded();
    let steps: Vec<_> = ran
        .launches
        .iter()
        .filter(|l| l.mentions(" change"))
        .collect();
    assert_eq!(steps.len(), 2, "{}", ran.output);
    let guest = "/awman/context/repos/web";
    assert_eq!(steps[0].host(guest), steps[1].host(guest));
    assert!(
        !steps[1].host(guest).to_string_lossy().contains("victim"),
        "{}",
        steps[1].host(guest).display()
    );
}

/// Behaviour review F12: in a project-owned tab an unscoped `config set`
/// is refused with guidance instead of writing an ignored repository
/// setting and reporting success.
#[tokio::test(flavor = "multi_thread")]
async fn unscoped_config_edits_in_a_project_owned_tab_never_write_the_repo() {
    let w = World::new(
        "command::project::journeys::unscoped_config_edits_in_a_project_owned_tab_never_write_the_repo",
    );
    let record = w.create("Payments", SetupSource::Project);
    let session = shared(w.tab(record.metadata.id, None, None));
    let before = std::fs::read(w.api.join(".awman/config.json")).ok();
    let ran = w
        .run(&session, "config set", &["agents.default", "claude"])
        .await;
    assert!(
        ran.result.is_err() || ran.result.as_ref().is_ok_and(|c| *c != 0),
        "{}",
        ran.output
    );
    assert!(
        ran.output.contains("--project") || format!("{:?}", ran.result).contains("--project"),
        "{}",
        ran.output
    );
    assert_eq!(std::fs::read(w.api.join(".awman/config.json")).ok(), before);
}
