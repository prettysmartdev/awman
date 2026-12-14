//! Shipped custom agents (Pi, Crush, Maki) in named projects (WI 0161).
//!
//! Each agent is defined globally (`$AWMAN_HOME/agents`) or in the selected
//! setup (`<setup>/.awman/agents`), under project-owned and
//! primary-repository setup, and launched through default-agent TUI chat,
//! `chat --agent`, headless `exec prompt` and a workflow step against the
//! production Docker backend with an owned fake `docker`. Default sessions are
//! the control. Nothing here runs an agent, a container or a host agent.
use super::super::journeys::{shared, Launch, World};
use super::CONTEXT_HEADING;
use awman::data::project::{ProjectDirName, ProjectRecord, SetupRoot, SetupSource};
use awman::data::session::{AgentName, Session};
use awman::engine::agent::registry::AgentRegistry;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) const PI: &str =
    include_str!("../../../../../skills/create-custom-agent/examples/pi.toml");
pub(super) const CRUSH: &str =
    include_str!("../../../../../skills/create-custom-agent/examples/crush.toml");
pub(super) const MAKI: &str =
    include_str!("../../../../../skills/create-custom-agent/examples/maki.toml");
pub(super) const MAKI_DOCKERFILE: &str =
    include_str!("../../../../../skills/create-custom-agent/examples/maki.Dockerfile");

/// Where a definition lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scope {
    /// `$AWMAN_HOME/agents`, outside every repository and project folder.
    Global,
    /// `<selected setup>/.awman/agents`.
    Setup,
}

/// One shipped agent: its name, definition, companion and entrypoint token.
#[derive(Clone, Copy, Debug)]
pub(super) struct Shipped {
    pub name: &'static str,
    pub toml: &'static str,
    pub companion: Option<&'static str>,
}

pub(super) const SHIPPED: [Shipped; 3] = [
    Shipped {
        name: "pi",
        toml: PI,
        companion: None,
    },
    Shipped {
        name: "crush",
        toml: CRUSH,
        companion: None,
    },
    Shipped {
        name: "maki",
        toml: MAKI,
        companion: Some(MAKI_DOCKERFILE),
    },
];

/// The directory a scope keeps definitions in.
pub(super) fn definitions_dir(w: &World, scope: Scope, setup: &Path) -> PathBuf {
    match scope {
        Scope::Global => w.s.awman_home().join("agents"),
        Scope::Setup => setup.join(".awman/agents"),
    }
}

/// Write `<name>.toml` (and its companion) in `scope` and approve those bytes
/// as the review step does. Returns the definition path.
pub(super) fn define_as(
    w: &World,
    scope: Scope,
    setup: &Path,
    name: &str,
    body: &str,
    companion: Option<(&str, &str)>,
) -> PathBuf {
    let dir = definitions_dir(w, scope, setup);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.toml"));
    std::fs::write(&path, body).unwrap();
    if let Some((file, text)) = companion {
        std::fs::write(dir.join(file), text).unwrap();
    }
    approve(w, scope, setup, name);
    path
}

pub(super) fn approve(w: &World, scope: Scope, setup: &Path, name: &str) {
    let agent = AgentName::new(name).unwrap();
    let root = (scope == Scope::Setup).then_some(setup);
    let untrusted = AgentRegistry::load_untrusted(&w.env, &agent, root).unwrap();
    AgentRegistry::record_approval(&w.env, untrusted.definition(), root).unwrap();
}

pub(super) fn define_shipped(w: &World, scope: Scope, setup: &Path, agent: &Shipped) -> PathBuf {
    define_as(
        w,
        scope,
        setup,
        agent.name,
        agent.toml,
        agent.companion.map(|c| ("maki.Dockerfile", c)),
    )
}

/// A world whose fake engine records the headless task on stdin.
pub(super) fn world(id: &'static str) -> World {
    let w = World::new(id);
    w.docker.on(&["run"]).read_stdin();
    w.docker
        .on(&["run", "-d"])
        .stdout("journey-phase-container\n");
    w
}

/// The selected setup folder of a project.
pub(super) fn setup_of(w: &World, record: &ProjectRecord, source: SetupSource) -> PathBuf {
    match source {
        SetupSource::Project => record.dir.clone(),
        SetupSource::PrimaryRepo => w.api.clone(),
    }
}

/// One agent launch and the text its first prompt delivered.
#[derive(Debug, Clone)]
pub(super) struct Delivered {
    pub launch: Launch,
    pub prompt: String,
}

pub(super) struct Outcome {
    pub ran: super::super::journeys::Ran,
    pub agents: Vec<Delivered>,
    pub verbs: Vec<String>,
}

impl Outcome {
    /// A required refusal: nothing built, inspected for launch, or started.
    pub fn refused_before_preparation(&self, code: &str, what: &str) -> String {
        let error = self
            .ran
            .result
            .as_ref()
            .expect_err(&format!("{what}: expected {code}"));
        assert_eq!(error.code(), code, "{what}: {error}");
        assert_eq!(error.exit_code(), 2, "{what}: {error}");
        assert_eq!(error.stage(), "preflight", "{what}: {error}");
        assert!(self.ran.launches.is_empty(), "{what}");
        assert!(self.ran.builds.is_empty(), "{what}: {:?}", self.ran.builds);
        for verb in ["build", "run", "create", "cp"] {
            assert!(
                !self.verbs.iter().any(|v| v == verb),
                "{what}: docker {verb} ran: {:?}",
                self.verbs
            );
        }
        error.to_string()
    }
}

/// Did `launch` start `entry` (the agent's own command)?
pub(super) fn starts(launch: &Launch, entry: &str) -> bool {
    launch.argv.iter().any(|a| a == entry)
}

/// Run one command and collect the launches of `entry` with what each
/// received first: stdin for a headless CLI, else the argv operand carrying
/// the project context.
pub(super) async fn run_as(
    w: &World,
    session: &Arc<tokio::sync::RwLock<Session>>,
    command: &str,
    args: &[&str],
    entry: &str,
) -> Outcome {
    let mark = w.docker.calls().len();
    let ran = w.run(session, command, args).await;
    collect(w, mark, ran, entry)
}

pub(super) fn collect(
    w: &World,
    mark: usize,
    ran: super::super::journeys::Ran,
    entry: &str,
) -> Outcome {
    let calls: Vec<_> = w.docker.calls().into_iter().skip(mark).collect();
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
        .filter(|(launch, _)| starts(launch, entry))
        .map(|(launch, stdin)| {
            let prompt = if !stdin.trim().is_empty() {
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

/// The image a launch ran: the argument right before the agent's entrypoint.
pub(super) fn image_of<'a>(launch: &'a Launch, entry: &str) -> &'a str {
    let at = launch
        .argv
        .iter()
        .position(|a| a == entry)
        .expect("the agent entrypoint");
    &launch.argv[at - 1]
}

/// The `-t` tag of each build.
pub(super) fn built_tags(builds: &[Vec<String>]) -> Vec<String> {
    builds
        .iter()
        .filter_map(|b| b.windows(2).find(|w| w[0] == "-t").map(|w| w[1].clone()))
        .collect()
}

/// A one-step workflow for `agent`.
pub(super) fn one_step_workflow(w: &World, agent: &str) -> PathBuf {
    let path = w.s.work().join(format!("{agent}-step.toml"));
    std::fs::write(
        &path,
        format!("agent = {agent:?}\n\n[[step]]\nname = \"step\"\nprompt = \"STEP_TASK\"\n"),
    )
    .unwrap();
    path
}

/// The four routes, as (label, command, args).
pub(super) fn routes(
    agent: &str,
    workflow: &Path,
) -> Vec<(&'static str, &'static str, Vec<String>)> {
    vec![
        ("R1 default-agent chat", "chat", vec!["--headless".into()]),
        (
            "R2 chat --agent",
            "chat",
            vec!["--agent".into(), agent.into(), "--headless".into()],
        ),
        (
            "R3 exec prompt",
            "exec prompt",
            vec!["--agent".into(), agent.into(), "PROMPT_TASK".into()],
        ),
        (
            "R4 workflow step",
            "exec workflow",
            vec![workflow.to_str().unwrap().into()],
        ),
    ]
}

/// The reference the production helper gives `agent` under a setup source.
pub(super) fn expected_image(
    w: &World,
    record: &ProjectRecord,
    source: SetupSource,
    agent: &str,
) -> String {
    let root = match source {
        SetupSource::Project => SetupRoot::Project {
            root: record.dir.clone(),
            project_id: record.metadata.id,
            dir_name: ProjectDirName::parse(record.dir.file_name().unwrap().to_str().unwrap())
                .unwrap(),
        },
        SetupSource::PrimaryRepo => SetupRoot::Repo {
            root: w.api.clone(),
        },
    };
    awman::data::image_tags::setup_agent_image_tag(&root, agent)
}

/// A tab whose default agent is `agent` (`agents.default`).
pub(super) fn tab_defaulting_to(w: &World, record: &ProjectRecord, agent: &str) -> Session {
    let mut tab = w.tab(record.metadata.id, None, None);
    tab.add_overrides(awman::data::config::ConfigOverrides::new(vec![(
        "agents.default".into(),
        serde_json::json!(agent),
    )]))
    .unwrap();
    tab
}

/// The common contract of one successful named-project launch.
pub(super) fn assert_project_launch(
    w: &World,
    what: &str,
    d: &Delivered,
    entry: &str,
    expected_image: &str,
    setup: Option<&Path>,
    definitions: &Path,
) {
    let launch = &d.launch;
    assert_eq!(image_of(launch, entry), expected_image, "{what}");
    for (guest, host) in [
        ("/workspace/repos/api", &w.api),
        ("/workspace/repos/web", &w.web),
    ] {
        assert_eq!(launch.host(guest), host.as_path(), "{what}: {guest}");
    }
    match setup {
        Some(setup) => {
            assert_eq!(launch.host("/awman/project"), setup, "{what}");
            assert!(
                d.prompt.contains(&format!(
                    "\"agentDockerfile\":\"/awman/project/.awman/Dockerfile.{entry}\""
                )),
                "{what}: the prompt names the effective recipe: {}",
                d.prompt
            );
        }
        None => {
            assert!(!launch.mounts.contains_key("/awman/project"), "{what}");
            assert!(!d.prompt.contains("agentDockerfile"), "{what}");
        }
    }
    assert_eq!(
        d.prompt.matches(CONTEXT_HEADING).count(),
        1,
        "{what}: context once: {}",
        d.prompt
    );
    // Neither the companion nor the definition directory reaches the guest.
    let definitions = definitions.to_string_lossy();
    for text in launch.argv.iter().chain(std::iter::once(&d.prompt)) {
        assert!(!text.contains(definitions.as_ref()), "{what}: {text}");
        assert!(!text.contains(".awman/agents"), "{what}: {text}");
        assert!(!text.contains("maki.Dockerfile"), "{what}: {text}");
    }
    for (guest, (host, _)) in &launch.mounts {
        assert!(
            !host.starts_with(definitions.as_ref()),
            "{what}: {guest} mounts the definition directory"
        );
    }
}

/// Matrix rows 1-3 and 5: one agent under both scopes and both setup
/// sources over R1-R4, then the Default-session control.
async fn launches_everywhere(id: &'static str, agent: Shipped) {
    for source in [SetupSource::Project, SetupSource::PrimaryRepo] {
        for scope in [Scope::Global, Scope::Setup] {
            let w = world(id);
            seed_host_settings(&w, &agent);
            let record = w.create(&format!("{} {source:?} {scope:?}", agent.name), source);
            let setup_root = setup_of(&w, &record, source);
            let definition = define_shipped(&w, scope, &setup_root, &agent);
            let definitions = definition.parent().unwrap().to_path_buf();
            let session = shared(tab_defaulting_to(&w, &record, agent.name));
            let expected = expected_image(&w, &record, source, agent.name);
            let mount = (source == SetupSource::Project).then_some(record.dir.as_path());
            let workflow = one_step_workflow(&w, agent.name);
            for (label, command, args) in routes(agent.name, &workflow) {
                let what = format!("{} {source:?} {scope:?} {label}", agent.name);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let (out, staged) = run_inspecting(&w, &session, command, &args, agent.name).await;
                assert!(
                    matches!(out.ran.result, Ok(0)),
                    "{what}: {:?}\n{}",
                    out.ran.result,
                    out.ran.output
                );
                assert!(
                    !out.ran.output.contains("Dockerfile outside selected setup"),
                    "{what}"
                );
                assert_eq!(out.agents.len(), 1, "{what}: {}", out.ran.output);
                // The agent image is built at, and run from, one reference.
                let tags = built_tags(&out.ran.builds);
                for tag in &tags {
                    if tag.ends_with(&format!("-{}:latest", agent.name)) {
                        assert_eq!(tag, &expected, "{what}");
                    }
                }
                if label.starts_with("R1") {
                    assert!(tags.contains(&expected), "{what}: {tags:?}");
                }
                assert_project_launch(
                    &w,
                    &what,
                    &out.agents[0],
                    agent.name,
                    &expected,
                    mount,
                    &definitions,
                );
                assert_seeded_settings(&w, &what, &agent, &staged);
                if label.starts_with("R3") {
                    assert!(out.agents[0].prompt.contains("PROMPT_TASK"), "{what}");
                }
                if label.starts_with("R4") {
                    assert!(out.agents[0].prompt.contains("STEP_TASK"), "{what}");
                }
                w.settle_images();
            }
            // The recipe the image was built from is the effective one in the
            // selected setup; a companion's body is carried under the header.
            let recipe = std::fs::read_to_string(
                setup_root.join(format!(".awman/Dockerfile.{}", agent.name)),
            )
            .unwrap();
            if let Some(companion) = agent.companion {
                assert!(
                    recipe.contains("RUN test -x \"$(command -v maki)\""),
                    "{recipe}"
                );
                assert!(!recipe.starts_with(companion), "generated header first");
            }
        }
    }
    // Default control: one `/workspace` mount, no project section, the
    // repository's own image reference.
    let w = world(id);
    define_shipped(&w, Scope::Setup, &w.api.clone(), &agent);
    let session = shared(w.default_session(&w.api));
    let expected = session.read().await.agent_image_tag(agent.name);
    assert_eq!(expected, format!("awman-api-{}:latest", agent.name));
    for (label, command, args) in [
        ("R2", "chat", vec!["--agent", agent.name, "--headless"]),
        (
            "R3",
            "exec prompt",
            vec!["--agent", agent.name, "PROMPT_TASK"],
        ),
    ] {
        let out = run_as(&w, &session, command, &args, agent.name).await;
        assert!(
            matches!(out.ran.result, Ok(0)),
            "Default {label}: {:?}\n{}",
            out.ran.result,
            out.ran.output
        );
        let d = &out.agents[0];
        assert_eq!(image_of(&d.launch, agent.name), expected);
        assert_eq!(d.launch.host("/workspace"), w.api.as_path());
        assert!(!d
            .launch
            .mounts
            .keys()
            .any(|g| g.starts_with("/workspace/repos")));
        assert!(!d.prompt.contains(CONTEXT_HEADING), "Default {label}");
        w.settle_images();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pi_launches_in_named_projects_under_every_scope_and_setup_source() {
    launches_everywhere(
        "command::project::custom_agents::named_projects::pi_launches_in_named_projects_under_every_scope_and_setup_source",
        SHIPPED[0],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn crush_launches_in_named_projects_under_every_scope_and_setup_source() {
    launches_everywhere(
        "command::project::custom_agents::named_projects::crush_launches_in_named_projects_under_every_scope_and_setup_source",
        SHIPPED[1],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn maki_launches_in_named_projects_under_every_scope_and_setup_source() {
    launches_everywhere(
        "command::project::custom_agents::named_projects::maki_launches_in_named_projects_under_every_scope_and_setup_source",
        SHIPPED[2],
    )
    .await;
}

/// One staged (non-repository) mount of a held launch, as the agent saw it.
#[derive(Debug, Clone)]
pub(super) struct Staged {
    pub guest: String,
    pub host: PathBuf,
    pub read_only: bool,
    /// Mode of the mounted directory (or file).
    pub mode: u32,
    /// Relative path → (bytes, mode) of every regular file under it.
    pub files: std::collections::BTreeMap<PathBuf, (Vec<u8>, u32)>,
}

fn mode_of(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

fn snapshot(guest: &str, host: &Path, read_only: bool) -> Staged {
    fn walk(
        root: &Path,
        dir: &Path,
        out: &mut std::collections::BTreeMap<PathBuf, (Vec<u8>, u32)>,
    ) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                walk(root, &path, out);
            } else if meta.is_file() {
                out.insert(
                    path.strip_prefix(root).unwrap().into(),
                    (std::fs::read(&path).unwrap(), mode_of(&meta)),
                );
            }
        }
    }
    let meta = std::fs::symlink_metadata(host).unwrap();
    let mut files = std::collections::BTreeMap::new();
    if meta.is_dir() {
        walk(host, host, &mut files);
    } else {
        files.insert(
            PathBuf::new(),
            (std::fs::read(host).unwrap(), mode_of(&meta)),
        );
    }
    Staged {
        guest: guest.into(),
        host: host.into(),
        read_only,
        mode: mode_of(&meta),
        files,
    }
}

/// Like [`run_as`], but the first launch of `entry` is held while every
/// mount outside the repositories and the setup folder is snapshotted. After
/// the command, each snapshotted host path must be gone (cleanup), and a
/// context delivered through a mounted file counts as the prompt.
pub(super) async fn run_inspecting(
    w: &World,
    session: &Arc<tokio::sync::RwLock<Session>>,
    command: &str,
    args: &[&str],
    entry: &str,
) -> (Outcome, Vec<Staged>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let _ = std::fs::remove_file(w.docker.dir().join("release"));
    w.docker.on(&["run"]).read_stdin().hold_until_released();
    let mark = w.docker.calls().len();
    let done = Arc::new(AtomicBool::new(false));
    let (docker, flag, entry_owned) = (w.docker.clone(), done.clone(), entry.to_string());
    let keep: Vec<PathBuf> = vec![w.api.clone(), w.web.clone()];
    let watcher = std::thread::spawn(move || {
        let mut staged = Vec::new();
        // The first held launch, or none when the command ends without one.
        let held = awman_test_support::wait::wait_for(
            "a held launch or the end of the command",
            std::time::Duration::from_secs(30),
            || match docker.calls().into_iter().skip(mark).find(|c| c.held) {
                Some(call) => Some(Some(call)),
                None if flag.load(Ordering::SeqCst) => Some(None),
                None => None,
            },
        );
        if let Some(call) = held {
            if call.argv.contains(&entry_owned) {
                for spec in call.argv.windows(2).filter(|p| p[0] == "-v").map(|p| &p[1]) {
                    let (spec, ro) = match spec.strip_suffix(":ro") {
                        Some(rest) => (rest, true),
                        None => (spec.trim_end_matches(":rw"), false),
                    };
                    let (host, guest) = spec.rsplit_once(':').unwrap();
                    let host = Path::new(host);
                    if guest.starts_with("/workspace") || guest == "/awman/project" {
                        continue;
                    }
                    if keep.iter().any(|k| host.starts_with(k)) || !host.exists() {
                        continue;
                    }
                    staged.push(snapshot(guest, host, ro));
                }
            }
        }
        docker.release();
        staged
    });
    let ran = w.run(session, command, args).await;
    done.store(true, Ordering::SeqCst);
    let staged = watcher.join().unwrap();
    // Restore the non-holding default for later commands of this world.
    w.docker.on(&["run"]).read_stdin();
    let mut outcome = collect(w, mark, ran, entry);
    for d in &mut outcome.agents {
        if !d.prompt.contains(CONTEXT_HEADING) {
            if let Some(file) = staged
                .iter()
                .find(|s| s.guest.starts_with("/awman/prompt/"))
                .and_then(|s| s.files.values().next())
            {
                let context = String::from_utf8_lossy(&file.0).into_owned();
                d.prompt = format!("{context}{}", d.prompt);
            }
        }
    }
    for s in &staged {
        if s.guest.starts_with("/awman/prompt/")
            || s.guest.contains("/.pi/")
            || s.guest.contains("/.config/")
        {
            assert!(
                !s.host.exists(),
                "staged {} left behind at {}",
                s.guest,
                s.host.display()
            );
        }
    }
    (outcome, staged)
}

/// The host settings directory and seeded file of a shipped agent.
pub(super) fn host_settings(agent: &Shipped) -> Option<(&'static str, &'static str)> {
    match agent.name {
        "pi" => Some((".pi/agent", "settings.json")),
        "crush" => Some((".config/crush", "crush.json")),
        _ => None,
    }
}

pub(super) fn seeded_bytes(agent: &str) -> String {
    format!("{{\"seeded-for\":\"{agent}\"}}\n")
}

/// Seed the private HOME with the agent's settings file.
pub(super) fn seed_host_settings(w: &World, agent: &Shipped) {
    if let Some((dir, file)) = host_settings(agent) {
        let dir = w.s.home().join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), seeded_bytes(agent.name)).unwrap();
    }
}

/// The seeded settings reached the guest as one private, writable copy; an
/// agent without `host_dir` gets no settings copy at all.
pub(super) fn assert_seeded_settings(w: &World, what: &str, agent: &Shipped, staged: &[Staged]) {
    let is_settings_copy = |s: &Staged| {
        s.host
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("awman-agent-settings-"))
    };
    match host_settings(agent) {
        None => assert!(
            !staged.iter().any(is_settings_copy),
            "{what}: no settings staged for an agent without host_dir: {staged:#?}"
        ),
        Some((dir, file)) => {
            let guest = format!("/home/awman/{dir}");
            let settings = staged
                .iter()
                .find(|s| s.guest == guest)
                .unwrap_or_else(|| panic!("{what}: no settings mount at {guest}: {staged:#?}"));
            assert!(is_settings_copy(settings), "{what}: a private copy");
            assert!(!settings.read_only, "{what}: settings are writable");
            assert_eq!(settings.mode, 0o700, "{what}: settings directory mode");
            let (bytes, mode) = settings.files.get(Path::new(file)).unwrap_or_else(|| {
                panic!("{what}: {file} missing from {:?}", settings.files.keys())
            });
            assert_eq!(
                String::from_utf8_lossy(bytes),
                seeded_bytes(agent.name),
                "{what}"
            );
            assert_eq!(*mode, 0o600, "{what}: {file} mode");
            assert!(
                !settings.host.starts_with(w.s.home()),
                "{what}: a copy, not HOME"
            );
        }
    }
}
