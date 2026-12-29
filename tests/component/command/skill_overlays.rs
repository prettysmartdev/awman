//! A pulled skill library requested with `skill(LIB)` reaches every agent:
//! each of its skills is mounted directly in the agent's native skills
//! directory (`<native>/<skill>/SKILL.md`, the one depth agents discover),
//! through the production `chat`, `exec prompt` and `exec workflow` commands
//! against a recording runtime. Nothing is launched; the library lives in
//! the test's private data home.
use crate::support;
use awman::command::{
    commands::{
        api_server::event_bus::EventBus,
        chat::ChatCommand,
        exec_prompt::{ExecPromptCommand, ExecPromptCommandFlags},
        exec_workflow::{ExecWorkflowCommand, ExecWorkflowCommandFlags},
        Command,
    },
    dispatch::Engines,
    error::CommandError,
    launch::SessionLaunchFlags,
};
use awman::data::{
    config::flags::PrerequisiteFlags,
    fs::{
        skill_library::{write_library_meta, SkillLibraryMeta},
        ApiPaths, AuthPathResolver, SkillDirs,
    },
    session::{AgentHandle, AgentName, Session, SessionOpenOptions},
    WorkflowStateStore,
};
use awman::engine::{
    agent::{first_party::first_party, AgentEngine, AgentRunOptions},
    agent_runtime::{
        execution::AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition,
    },
    auth::AuthEngine,
    container::options::{OverlayPermission, ResolvedContainerOptions},
    error::EngineError,
    git::GitEngine,
    overlay::OverlayEngine,
};
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use awman_test_support::{
    fixtures::{ConfigTree, RepoBuilder},
    TestSandbox,
};
use serde_json::json;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

/// Every built-in agent; each declares a native skills directory.
const BUILTIN: &[&str] = &[
    "claude",
    "codex",
    "opencode",
    "opencode-v2",
    "cursor",
    "antigravity",
    "aw",
    "copilot",
    "cline",
];
const SKILLS: [&str; 2] = ["alpha", "beta"];

struct Runtime {
    caps: Capabilities,
    launches: Mutex<Vec<ResolvedContainerOptions>>,
}

impl AgentRuntimeEngine for Runtime {
    fn protected_git_view(&self) -> bool {
        true
    }
    fn probe_agent_cli_version(
        &self,
        _: &str,
        _: &awman::engine::agent::definition::CliMajorRequirement,
    ) -> awman::engine::container::agent_version::CliVersionStatus {
        awman::engine::container::agent_version::CliVersionStatus::Unknown {
            reason: "test runtime".into(),
        }
    }
    fn remove_agent_checked(&self, _: &AgentHandle, _: &str) -> Result<(), EngineError> {
        Err(EngineError::NotImplemented(
            "identity-checked agent removal",
        ))
    }
    fn import_image_in(
        &self,
        request: &awman::engine::agent_runtime::ImageImportRequest,
        _: &awman::data::config::env::EnvSnapshot,
        sink: &mut dyn awman::data::message::UserMessageSink,
        cancel: &awman::engine::oci::CancelToken,
    ) -> Result<awman::engine::agent_runtime::ImportedImage, EngineError> {
        self.import_image_cancellable(request, sink, cancel)
    }
    fn image_exists(&self, _: &str) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn inspect_image(
        &self,
        _: &str,
    ) -> Result<Option<awman::engine::container::runtime::ImageMetadata>, EngineError> {
        Err(EngineError::UnsupportedOnRuntime {
            operation: "inspect image",
            runtime: "recording",
        })
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(None)
    }
    fn build_image(
        &self,
        _: &awman::engine::container::BuildRequest,
        _: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        panic!("unexpected build")
    }
    fn runtime_name(&self) -> &'static str {
        "recording"
    }
    fn display_name(&self) -> &'static str {
        "recording"
    }
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn is_available(&self) -> bool {
        true
    }
    fn build(
        &self,
        options: awman::engine::container::options::ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        self.launches.lock().unwrap().push(options);
        Err(EngineError::Other("captured by test runtime".into()))
    }
    fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_all_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn list_all_with_label(&self, _: &str, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        Ok(vec![])
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        unreachable!()
    }
    fn stop(
        &self,
        _: &AgentHandle,
        _: &awman::engine::agent_runtime::StopRequest,
    ) -> Result<awman::engine::agent_runtime::StopOutcome, EngineError> {
        unreachable!()
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        unreachable!()
    }
}

struct Fixture {
    session: Session,
    engines: Engines,
    runtime: Arc<Runtime>,
}

impl Fixture {
    fn take_launches(&self) -> Vec<ResolvedContainerOptions> {
        std::mem::take(&mut *self.runtime.launches.lock().unwrap())
    }
}

const WORKFLOW: &str =
    "title = 'one'\n\n[[step]]\nname = 'run'\nprompt = 'look around'\noverlays = ['skill(kpsh)']\n";

/// A repository and engines over a recording runtime, with the `kpsh`
/// library pulled into the sandbox's private data home: two skills, one with
/// a helper file, beside a README that is not a skill.
fn fixture(s: &TestSandbox, name: &str) -> Fixture {
    let repo = RepoBuilder::new(s, name)
        .file("README.md", "fixture\n")
        .file("workflow.toml", WORKFLOW)
        .init();
    ConfigTree::new()
        .global(json!({"agents": {"auth":{"refresh":{"enabled":false}}}}))
        .write(s, Some(repo.path()));
    let session = Session::open_at_git_root(
        repo.path().to_path_buf(),
        repo.path().to_path_buf(),
        SessionOpenOptions {
            env: Some(support::env_snapshot(s)),
            ..Default::default()
        },
    )
    .unwrap();
    let library = SkillDirs::from_env(session.env(), None)
        .unwrap()
        .library_dir("kpsh");
    for skill in SKILLS {
        let dir = library.join("skills").join(skill);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {skill}\ndescription: kpsh {skill}\n---\n"),
        )
        .unwrap();
    }
    std::fs::create_dir_all(library.join("skills/beta/references")).unwrap();
    std::fs::write(library.join("skills/beta/references/notes.md"), "notes").unwrap();
    std::fs::write(library.join("skills/README.md"), "not a skill").unwrap();
    std::fs::write(library.join("README.md"), "library readme").unwrap();
    write_library_meta(
        &library,
        &SkillLibraryMeta {
            source: "https://github.com/example/kpsh".into(),
            owner: "example".into(),
            repo: "kpsh".into(),
            subdir: "skills".into(),
            sparse: false,
        },
    )
    .unwrap();
    let env = session.env().clone();
    let runtime = Arc::new(Runtime {
        caps: Capabilities {
            image_acquisition: ImageAcquisition::Build,
            per_launch_vm_settings: false,
        },
        launches: Default::default(),
    });
    let auth = AuthPathResolver::at_home(s.home());
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
    let engines = Engines {
        runtime: runtime.clone(),
        container_runtime: None,
        git_engine: Arc::new(GitEngine::with_env(env.clone())),
        overlay_engine: overlay.clone(),
        auth_engine: Arc::new(AuthEngine::with_paths(
            auth,
            ApiPaths::from_env(&env).unwrap(),
        )),
        agent_engine: Arc::new(AgentEngine::new(overlay, runtime.clone())),
        workflow_state_store: Arc::new(WorkflowStateStore::new(&session)),
        credential_monitor: None,
        global_config: Arc::new(Default::default()),
        ephemeral_secrets: Arc::new(Default::default()),
        lease_workflow_review: None,
    };
    Fixture {
        session,
        engines,
        runtime,
    }
}

/// Each library skill is mounted read-only at `<native>/<skill>` (never
/// nested under the library's name) with its whole tree, and nothing else
/// claims its destination.
fn assert_library_delivered(launch: &ResolvedContainerOptions, native: &str, context: &str) {
    let native = Path::new(native);
    assert!(
        !launch
            .overlays
            .iter()
            .any(|m| m.container_path.ends_with(native.join("kpsh"))),
        "{context}: library mounted as one nested skill: {:?}",
        launch.overlays
    );
    for skill in SKILLS {
        let mount = launch
            .overlays
            .iter()
            .find(|m| m.container_path.ends_with(native.join(skill)))
            .unwrap_or_else(|| panic!("{context}: no {skill} mount in {:?}", launch.overlays));
        assert_eq!(mount.permission, OverlayPermission::ReadOnly, "{context}");
        assert!(
            std::fs::read_to_string(mount.host_path.join("SKILL.md"))
                .unwrap()
                .contains(&format!("name: {skill}")),
            "{context}"
        );
        assert_eq!(
            launch
                .overlays
                .iter()
                .filter(|m| m.container_path == mount.container_path)
                .count(),
            1,
            "{context}: {skill} shares its destination"
        );
    }
    let beta = launch
        .overlays
        .iter()
        .find(|m| m.container_path.ends_with(native.join("beta")))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(beta.host_path.join("references/notes.md")).unwrap(),
        "notes"
    );
}

fn session_flags(agent: &str, non_interactive: bool) -> SessionLaunchFlags {
    SessionLaunchFlags {
        non_interactive,
        agent: Some(agent.into()),
        overlay: vec!["skill(kpsh)".into()],
        ..Default::default()
    }
}

async fn run_prompt(f: &Fixture, agent: &str) -> Result<(), CommandError> {
    let bus = EventBus::new(1024);
    let frontend = ApiDispatchFrontend::new("exec prompt", &[], bus.sender());
    let flags = ExecPromptCommandFlags {
        prompt: Some("use the kpsh skills".into()),
        session: session_flags(agent, true),
        ..Default::default()
    };
    ExecPromptCommand::new(flags, f.engines.clone(), f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await
        .map(|_| ())
}

#[tokio::test(flavor = "multi_thread")]
async fn exec_prompt_delivers_every_library_skill_to_every_builtin_agent() {
    let s = support::sandbox(
        "command::skill_overlays::exec_prompt_delivers_every_library_skill_to_every_builtin_agent",
    );
    let f = fixture(&s, "skills-prompt");
    // awman can inspect aw's manifest only on Unix; elsewhere aw is refused.
    let aw = cfg!(unix);
    if aw {
        super::aw_manifest::seed(
            &f.engines.agent_engine,
            &f.session,
            &mut AgentRunOptions::default(),
        );
    }
    for agent in BUILTIN.iter().filter(|agent| aw || **agent != "aw") {
        let native = first_party(agent)
            .and_then(|def| def.skills_mount)
            .unwrap_or_else(|| panic!("{agent} has no native skills directory"));
        let result = run_prompt(&f, agent).await;
        let launches = f.take_launches();
        assert_eq!(launches.len(), 1, "{agent}: {result:?}");
        assert_library_delivered(&launches[0], &native, agent);
        if *agent == "aw" {
            assert_eq!(native, ".agents/skills");
            // Delivered skills are reachable by an `aw:skills` hook the user
            // configured; they are not an additional directory.
            assert!(
                launches[0].agent_add_dirs.is_empty(),
                "{:?}",
                launches[0].agent_add_dirs
            );
        }
    }
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_and_workflow_steps_deliver_the_library_like_exec_prompt() {
    let s = support::sandbox(
        "command::skill_overlays::chat_and_workflow_steps_deliver_the_library_like_exec_prompt",
    );
    let f = fixture(&s, "skills-chat");
    // `chat` is the launch a TUI tab dispatches.
    let bus = EventBus::new(1024);
    let frontend = ApiDispatchFrontend::new("chat", &[], bus.sender());
    let result = ChatCommand::new(
        session_flags("claude", false),
        f.engines.clone(),
        f.session.clone(),
    )
    .run_with_frontend(Box::new(frontend))
    .await;
    let launches = f.take_launches();
    assert_eq!(launches.len(), 1, "{:?}", result.map(|_| ()));
    assert_library_delivered(&launches[0], ".claude/skills", "chat");

    // The step's own `skill(kpsh)` overlay reaches the step's agent.
    let bus = EventBus::new(1024);
    let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let flags = ExecWorkflowCommandFlags {
        workflow: Some("workflow.toml".into()),
        work_item: None,
        non_interactive: true,
        plan: false,
        allow_docker: false,
        worktree: false,
        yolo: false,
        yolo_authorized: false,
        auto: true,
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
        stored_prerequisite_policy: None,
        overlay_source: awman::data::config::overlays::OverlaySource::Cli,
    };
    let result = ExecWorkflowCommand::new(flags, f.engines.clone(), f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await;
    let launches = f.take_launches();
    assert_eq!(launches.len(), 1, "{:?}", result.map(|_| ()));
    assert_library_delivered(&launches[0], ".codex/skills", "exec workflow");
    s.finish();
}

fn write_custom(session: &Session, name: &str, skills_dir: Option<&str>) {
    let definitions = awman::data::fs::agent_dirs::AgentDirs::from_env(session.env(), None)
        .unwrap()
        .global_dir();
    std::fs::create_dir_all(&definitions).unwrap();
    let settings = skills_dir
        .map(|dir| format!("[settings]\nskills_dir = '{dir}'\n"))
        .unwrap_or_default();
    std::fs::write(
        definitions.join(format!("{name}.toml")),
        format!(
            "schema = 1\ndisplay_name = 'Custom'\n[run]\ncommand = ['custom-agent']\n{settings}\
             [system_prompt]\ndelivery = 'none'\n[image]\nneeds_node = false\ninstall = ['true']\n"
        ),
    )
    .unwrap();
}

#[test]
fn a_custom_agent_receives_library_skills_in_its_skills_dir_and_one_without_is_refused() {
    let s = support::sandbox(
        "command::skill_overlays::a_custom_agent_receives_library_skills_in_its_skills_dir_and_one_without_is_refused",
    );
    let f = fixture(&s, "skills-custom");
    write_custom(&f.session, "custom", Some(".custom/skills"));
    write_custom(&f.session, "plain", None);
    let run = AgentRunOptions {
        named_skills: vec!["kpsh".into()],
        ..Default::default()
    };
    let options = f
        .engines
        .agent_engine
        .build_options(&f.session, &AgentName::new("custom").unwrap(), &run)
        .unwrap();
    let launch = ResolvedContainerOptions::resolve_in(options, f.session.env()).unwrap();
    assert_library_delivered(&launch, ".custom/skills", "custom");

    // No native skills directory: refused by name, never silently dropped.
    let error = f
        .engines
        .agent_engine
        .build_options(&f.session, &AgentName::new("plain").unwrap(), &run)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("skill_delivery_unsupported") && error.contains("plain"),
        "{error}"
    );
    s.finish();
}

/// Pull a second library, `zeta`, whose `alpha` skill shares a name with
/// the `kpsh` library's.
fn pull_zeta(f: &Fixture) -> std::path::PathBuf {
    let library = SkillDirs::from_env(f.session.env(), None)
        .unwrap()
        .library_dir("zeta");
    let dir = library.join("skills/alpha");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: alpha\ndescription: SENTINEL-BODY-0160\n---\n",
    )
    .unwrap();
    write_library_meta(
        &library,
        &SkillLibraryMeta {
            source: "https://github.com/example/zeta".into(),
            owner: "example".into(),
            repo: "zeta".into(),
            subdir: "skills".into(),
            sparse: false,
        },
    )
    .unwrap();
    library.to_path_buf()
}

/// `exec prompt` in a Default session with `overlays`; returns the result
/// and the frontend's event log.
async fn prompt_with(
    f: &Fixture,
    agent: &str,
    overlays: &[&str],
) -> (Result<(), CommandError>, String) {
    let bus = EventBus::new(1024);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("exec prompt", &[], bus.sender());
    let flags = ExecPromptCommandFlags {
        prompt: Some("use the skills".into()),
        session: SessionLaunchFlags {
            overlay: overlays.iter().map(|o| o.to_string()).collect(),
            ..session_flags(agent, true)
        },
        ..Default::default()
    };
    let result = ExecPromptCommand::new(flags, f.engines.clone(), f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await
        .map(|_| ());
    let mut output = String::new();
    while let Ok(event) = log.try_recv() {
        output.push_str(&serde_json::to_string(&event).unwrap());
        output.push('\n');
    }
    (result, output)
}

fn reported_warning_count(output: &str, text: &str) -> usize {
    use awman::data::execution_event::{EventPayload, ExecutionEvent};
    output
        .lines()
        .map(|line| serde_json::from_str::<ExecutionEvent>(line).unwrap())
        .filter(|event| {
            matches!(&event.payload, EventPayload::StatusMessage { phase, message }
                if phase == "warn" && message == text)
        })
        .count()
}

/// WI 0160, Default session: two libraries delivering one skill name launch
/// with a deterministic winner (the lower library slug, whatever the overlay
/// order) and a warning naming both, the winner and the fix. An explicit
/// `skill(LIB/SKILL)` wins over a whole library.
#[tokio::test(flavor = "multi_thread")]
async fn two_libraries_sharing_a_skill_name_warn_with_a_deterministic_winner() {
    use awman::data::skill_warning::{
        SkillOutcome, SkillResolution, SkillSourceKind, SkillWarningKind,
    };
    let s = support::sandbox(
        "command::skill_overlays::two_libraries_sharing_a_skill_name_warn_with_a_deterministic_winner",
    );
    let f = fixture(&s, "skills-collide");
    let zeta = pull_zeta(&f);
    let kpsh = SkillDirs::from_env(f.session.env(), None)
        .unwrap()
        .library_dir("kpsh")
        .to_path_buf();
    for (overlays, winner, loser, explicit) in [
        (["skill(kpsh)", "skill(zeta)"], &kpsh, &zeta, false),
        (["skill(zeta)", "skill(kpsh)"], &kpsh, &zeta, false),
        (["skill(kpsh)", "skill(zeta/alpha)"], &zeta, &kpsh, true),
    ] {
        let context = format!("{overlays:?}");
        let (result, output) = prompt_with(&f, "codex", &overlays).await;
        let launches = f.take_launches();
        assert_eq!(launches.len(), 1, "{context}: {result:?}");
        let launch = &launches[0];
        let alpha = launch
            .overlays
            .iter()
            .find(|m| m.container_path.ends_with(".codex/skills/alpha"))
            .unwrap();
        assert_eq!(
            alpha.host_path,
            winner.join("skills/alpha").canonicalize().unwrap(),
            "{context}"
        );
        assert_eq!(
            launch
                .overlays
                .iter()
                .filter(|m| m.container_path == alpha.container_path)
                .count(),
            1
        );
        let collisions: Vec<_> = launch
            .skill_warnings
            .iter()
            .filter(|w| w.kind == SkillWarningKind::DeliveredNameCollision)
            .collect();
        assert_eq!(
            collisions.len(),
            1,
            "{context}: {:#?}",
            launch.skill_warnings
        );
        let warning = collisions[0];
        assert_eq!(warning.outcome, SkillOutcome::SubjectWins);
        assert_eq!(warning.subject.skills, ["alpha"]);
        assert_eq!(
            warning.subject.path,
            winner.join("skills/alpha").canonicalize().unwrap()
        );
        assert_eq!(
            warning.other.as_ref().unwrap().path,
            loser.join("skills/alpha").canonicalize().unwrap()
        );
        if explicit {
            assert_eq!(
                warning.subject.source,
                SkillSourceKind::Overlay {
                    reference: "zeta/alpha".into()
                }
            );
            assert_eq!(
                warning.resolution,
                SkillResolution::ChangeSkillOverlay {
                    reference: "zeta/alpha".into()
                }
            );
        } else {
            assert_eq!(
                warning.subject.source,
                SkillSourceKind::Library {
                    library: "kpsh".into()
                }
            );
            assert_eq!(warning.resolution, SkillResolution::RenameOrRemoveSkill);
            assert!(warning
                .text()
                .contains("the library kpsh wins for this session"));
        }
        // Reported once, through the frontend, with names and paths only.
        assert_eq!(
            reported_warning_count(&output, &warning.text()),
            1,
            "{context}\n{output}"
        );
        assert!(!output.contains("SENTINEL-BODY-0160"), "{context}");
        assert!(!warning.text().contains("SENTINEL-BODY-0160"));
    }
    s.finish();
}

/// WI 0160, Default session: an explicitly requested skill that the agent
/// also discovers in the repository launches; the warning names both paths
/// and says the agent's own precedence decides.
#[tokio::test(flavor = "multi_thread")]
async fn a_default_session_skill_also_found_in_the_repository_warns_and_launches() {
    use awman::data::skill_warning::{SkillOutcome, SkillSourceKind, SkillWarningKind};
    let s = support::sandbox(
        "command::skill_overlays::a_default_session_skill_also_found_in_the_repository_warns_and_launches",
    );
    let f = fixture(&s, "skills-repo");
    let folder = f.session.git_root().join(".agents/skills");
    std::fs::create_dir_all(folder.join("alpha")).unwrap();
    std::fs::write(folder.join("alpha/SKILL.md"), "SENTINEL-BODY-0160").unwrap();
    let home_skill = s.home().join(".codex/skills/alpha");
    // Native settings copying is Unix-only. Exercise repository collisions
    // everywhere, and prove the unsupported-copy refusal below on Windows.
    if cfg!(unix) {
        std::fs::create_dir_all(&home_skill).unwrap();
        std::fs::write(home_skill.join("SKILL.md"), "NATIVE-SKILL-SENTINEL").unwrap();
    }
    // Parent folders are outside the mounted repository. Even a same-named
    // skill there must neither warn nor be mounted into this session.
    let outside = f
        .session
        .git_root()
        .parent()
        .unwrap()
        .join(".agents/skills/beta");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("SKILL.md"), "OUTSIDE-REPO-SENTINEL").unwrap();
    for reference in ["skill(kpsh)", "skill(kpsh/alpha)"] {
        let (result, output) = prompt_with(&f, "codex", &[reference]).await;
        let launches = f.take_launches();
        assert_eq!(launches.len(), 1, "{result:?}");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("captured by test runtime"));
        let chosen = SkillDirs::from_env(f.session.env(), None)
            .unwrap()
            .library_dir("kpsh")
            .join("skills/alpha")
            .canonicalize()
            .unwrap();
        let mounted = launches[0]
            .overlays
            .iter()
            .find(|m| m.container_path.ends_with(".codex/skills/alpha"))
            .expect("the requested skill must actually be delivered");
        assert_eq!(mounted.host_path, chosen);
        assert_eq!(mounted.permission, OverlayPermission::ReadOnly);
        for mount in &launches[0].overlays {
            assert!(
                !mount.container_path.starts_with("/workspace/.agents"),
                "repository was hidden: {mount:?}"
            );
            assert!(
                !mount.host_path.starts_with(outside.parent().unwrap()),
                "parent skills were mounted: {mount:?}"
            );
            assert!(
                !mount
                    .host_path
                    .to_string_lossy()
                    .contains("awman-skill-mask"),
                "{mount:?}"
            );
        }
        let warning = launches[0]
            .skill_warnings
            .iter()
            .find(|w| w.kind == SkillWarningKind::RepositoryDiscovery)
            .unwrap_or_else(|| panic!("{:#?}", launches[0].skill_warnings));
        assert_eq!(warning.outcome, SkillOutcome::AgentDecides);
        assert_eq!(warning.subject.skills, ["alpha"]);
        let other = warning.other.as_ref().unwrap();
        assert_eq!(other.path, folder);
        assert_eq!(other.skills, ["alpha"]);
        assert!(matches!(
            other.source,
            SkillSourceKind::RepositoryDiscovery { declared: true, .. }
        ));
        let text = warning.text();
        assert!(
            text.contains("the agent's own precedence decides"),
            "{text}"
        );
        assert!(text.contains(&folder.display().to_string()), "{text}");
        // Every collision of this launch arrives in one report.
        let report =
            awman::data::skill_warning::SkillReport::partition(&launches[0].skill_warnings)
                .messages();
        assert_eq!(report.len(), 1, "{report:#?}");
        assert_eq!(
            reported_warning_count(&output, &report[0].text),
            1,
            "{output}"
        );
        assert_eq!(output.matches("skill collision:").count(), 1, "{output}");
        assert!(!output.contains("SENTINEL-BODY-0160"));
        assert!(!output.contains("OUTSIDE-REPO-SENTINEL"));
        assert!(!output.contains("NATIVE-SKILL-SENTINEL"));
        assert_eq!(
            launches[0].skill_warnings.len(),
            if cfg!(unix) { 2 } else { 1 },
            "{:#?}",
            launches[0].skill_warnings
        );
        assert!(text.contains("alpha"));
        assert!(
            text.contains("To resolve: rename or remove one of the two skills"),
            "{text}"
        );
        assert_eq!(warning.subject.path, chosen);
        if !cfg!(unix) {
            continue;
        }
        let replaced = launches[0]
            .skill_warnings
            .iter()
            .find(|w| w.kind == SkillWarningKind::AgentSettingsReplaced)
            .expect("native replacement warning must reach the launch");
        assert_eq!(replaced.subject.path, chosen);
        assert_eq!(replaced.subject.skills, ["alpha"]);
        assert_eq!(replaced.outcome, SkillOutcome::SubjectWins);
        let native = replaced.other.as_ref().unwrap();
        assert_eq!(native.path, home_skill);
        assert_eq!(
            native.source,
            SkillSourceKind::AgentSettings {
                agent: "codex".into()
            }
        );
        let text = replaced.text();
        assert!(text.contains("agent settings for codex"), "{text}");
        assert!(text.contains(&home_skill.display().to_string()), "{text}");
        assert!(
            text.contains("wins for this session. To resolve:"),
            "{text}"
        );
    }
    // Repository folders alone, or names unrelated to the requested skill,
    // do not generate Default-session collision warnings.
    for overlays in [vec![], vec!["skill(kpsh/beta)"]] {
        let (result, output) = prompt_with(&f, "codex", &overlays).await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("captured by test runtime"));
        let launches = f.take_launches();
        assert_eq!(launches.len(), 1);
        assert!(
            launches[0].skill_warnings.is_empty(),
            "{:#?}",
            launches[0].skill_warnings
        );
        assert!(!output.contains("skill collision:"), "{output}");
    }
    if !cfg!(unix) {
        std::fs::create_dir_all(&home_skill).unwrap();
        std::fs::write(home_skill.join("SKILL.md"), "NATIVE-SKILL-SENTINEL").unwrap();
        for reference in ["skill(kpsh)", "skill(kpsh/alpha)"] {
            let (result, _) = prompt_with(&f, "codex", &[reference]).await;
            let error = result.unwrap_err();
            assert!(
                matches!(
                    &error,
                    CommandError::Engine(EngineError::HostSettings { agent, relative, source })
                        if agent == "codex" && relative == ".codex"
                            && matches!(source.as_ref(), EngineError::Config(message)
                                if message == "secure session config copying is unavailable on this platform")
                ),
                "{error:?}"
            );
            assert!(f.take_launches().is_empty());
        }
    }
    assert_eq!(
        std::fs::read_to_string(home_skill.join("SKILL.md")).unwrap(),
        "NATIVE-SKILL-SENTINEL"
    );
    s.finish();
}

#[cfg(unix)]
#[test]
fn a_library_skill_linking_out_of_the_library_is_refused_and_one_skill_can_be_chosen() {
    let s = support::sandbox(
        "command::skill_overlays::a_library_skill_linking_out_of_the_library_is_refused_and_one_skill_can_be_chosen",
    );
    let f = fixture(&s, "skills-links");
    let agent = AgentName::new("claude").unwrap();
    let build = |names: &[&str]| {
        f.engines.agent_engine.build_options(
            &f.session,
            &agent,
            &AgentRunOptions {
                named_skills: names.iter().map(|n| n.to_string()).collect(),
                ..Default::default()
            },
        )
    };
    // `skill(kpsh/beta)` delivers only beta, at the native depth.
    let launch =
        ResolvedContainerOptions::resolve_in(build(&["kpsh/beta"]).unwrap(), f.session.env())
            .unwrap();
    let skills: Vec<_> = launch
        .overlays
        .iter()
        .filter(|m| {
            m.container_path
                .parent()
                .is_some_and(|p| p.ends_with(".claude/skills"))
        })
        .map(|m| m.container_path.file_name().unwrap().to_owned())
        .collect();
    assert_eq!(skills, ["beta"]);

    let library = SkillDirs::from_env(f.session.env(), None)
        .unwrap()
        .library_dir("kpsh");
    let outside = s.work().join("outside-skill");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("SKILL.md"), "outside").unwrap();
    std::os::unix::fs::symlink(&outside, library.join("skills/escape")).unwrap();
    let error = build(&["kpsh"]).unwrap_err().to_string();
    assert!(
        error.contains("kpsh/escape") && error.contains("outside"),
        "{error}"
    );
    s.finish();
}
