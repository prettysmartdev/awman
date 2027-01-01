//! Ready's host-auth phase against a recording pinger: no host agents run.
use super::*;
use crate::data::setup_step::SetupStep;
use crate::data::{
    config::env::EnvSnapshot,
    fs::AuthPathResolver,
    message::{MessageLevel, UserMessage, UserMessageSink},
    session::SessionOpenOptions,
};
use crate::engine::overlay::OverlayEngine;
use awman_test_support::{TestCase, TestSandbox};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};

#[derive(Default)]
struct Pinger {
    calls: Mutex<Vec<String>>,
    failures: HashMap<String, LocalAgentPingResult>,
    barrier: Option<tokio::sync::Barrier>,
    pending: Vec<String>,
    active: Arc<AtomicUsize>,
}

struct ActivePing(Arc<AtomicUsize>);
impl Drop for ActivePing {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl ReadyHostPing for Pinger {
    async fn ping(&self, def: &crate::engine::agent::ResolvedAgent) -> LocalAgentPingResult {
        self.calls.lock().unwrap().push(def.name.clone());
        self.active.fetch_add(1, Ordering::SeqCst);
        let _active = ActivePing(self.active.clone());
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        if self.pending.contains(&def.name) {
            std::future::pending::<()>().await;
        }
        self.failures
            .get(&def.name)
            .cloned()
            .unwrap_or_else(|| LocalAgentPingResult::Ok {
                greeting: "Hello".into(),
                response: "Hi".into(),
            })
    }
}

#[derive(Default)]
struct Frontend {
    messages: Vec<UserMessage>,
    steps: Vec<(SetupStep, StepStatus)>,
    active_pings: Option<Arc<AtomicUsize>>,
    results: Vec<LocalAgentPingResult>,
}
impl UserMessageSink for Frontend {
    fn write_message(&mut self, message: UserMessage) {
        self.messages.push(message);
    }
    fn replay_queued(&mut self) {}
}
impl crate::engine::agent::AgentImageFrontend for Frontend {
    fn report_step_status(&mut self, step: &SetupStep, status: StepStatus) {
        self.steps.push((step.clone(), status));
    }
    fn container_frontend(
        &mut self,
    ) -> Box<dyn crate::engine::agent_runtime::frontend::AgentFrontend> {
        panic!("host-auth checks must not launch a container")
    }
    fn audit_session(
        &mut self,
        _: crate::data::launch_metadata::LaunchFacts,
    ) -> crate::engine::agent::AuditSession<'_> {
        panic!("host-auth checks must not run an audit")
    }
}
impl ReadyFrontend for Frontend {
    fn ask_create_dockerfile(&mut self, _: &Path) -> Result<bool, EngineError> {
        panic!("host-auth checks must not prompt for a Dockerfile")
    }
    fn report_phase(&mut self, _: &ReadyPhase) {}
    fn report_summary(&mut self, _: &ReadySummary) {}
    fn report_ping(&mut self, result: &LocalAgentPingResult) {
        if let Some(active) = &self.active_pings {
            assert_eq!(
                active.load(Ordering::SeqCst),
                0,
                "reported before the batch finished"
            );
        }
        self.results.push(result.clone());
    }
}

fn engine(sandbox: &TestSandbox, selected: &str, pinger: Arc<Pinger>) -> ReadyEngine {
    engine_with(sandbox, selected, pinger, PreparationPolicy::Full, None)
}

/// A ready engine over `runtime`, else the sandbox's Docker runtime.
fn engine_with(
    sandbox: &TestSandbox,
    selected: &str,
    pinger: Arc<Pinger>,
    preparation: PreparationPolicy,
    runtime: Option<Arc<dyn AgentRuntimeEngine>>,
) -> ReadyEngine {
    let env = EnvSnapshot::from_full_env(
        sandbox
            .env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    let session = Arc::new(
        Session::open_at_directory_root(
            sandbox.work(),
            SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let runtime = runtime.unwrap_or_else(|| {
        Arc::new(crate::engine::container::ContainerRuntime::docker_in(
            env.clone(),
        ))
    });
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(
        AuthPathResolver::at_home(sandbox.home()),
    ));
    let agent_engine = Arc::new(AgentEngine::new(overlay.clone(), runtime.clone()));
    let mut engine = ReadyEngine::new(
        None,
        sandbox.awman_home(),
        session,
        runtime,
        agent_engine,
        ReadyEngineOptions {
            agent: AgentName::new(selected).unwrap(),
            only_agents: Vec::new(),
            refresh: None,
            image_policy: ready_policy(false),
            preparation,
            cancel: Default::default(),
        },
    );
    engine.host_agent = pinger;
    engine.phase = ReadyPhase::CheckingLocalAgent;
    engine
}

fn dockerfiles(sandbox: &TestSandbox, names: &[&str]) {
    let dir = sandbox.work().join(".awman");
    std::fs::create_dir_all(&dir).unwrap();
    for name in names {
        std::fs::write(dir.join(format!("Dockerfile.{name}")), "FROM scratch\n").unwrap();
    }
}

#[tokio::test]
async fn greetings_cover_repo_agents_and_selected_agent_in_one_success_row() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::greetings_cover_repo_agents_and_selected_agent_in_one_success_row",
    ));
    // The selected agent is included even without its own Dockerfile.
    dockerfiles(&sandbox, &["claude", "copilot"]);
    let pinger = Arc::new(Pinger::default());
    let mut engine = engine(&sandbox, "codex", pinger.clone());
    assert_eq!(
        engine.step(&mut Frontend::default()).await.unwrap(),
        ReadyPhase::RunningAudit
    );
    assert_eq!(
        *pinger.calls.lock().unwrap(),
        ["claude", "codex", "copilot"]
    );
    let summary = engine.summary();
    assert_eq!(summary.local_agent, StepStatus::Done);
    assert_eq!(
        summary.auth_rows(),
        vec![("Auth: claude, codex, copilot".into(), StepStatus::Done)]
    );
}

#[tokio::test]
async fn failed_greetings_do_not_stop_other_agents_and_share_one_failure_row() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::failed_greetings_do_not_stop_other_agents_and_share_one_failure_row",
    ));
    dockerfiles(&sandbox, &["claude", "codex", "copilot"]);
    let pinger = Arc::new(Pinger {
        failures: HashMap::from([
            ("claude".into(), LocalAgentPingResult::TimedOut),
            ("codex".into(), LocalAgentPingResult::NotInstalled),
        ]),
        ..Default::default()
    });
    let mut engine = engine(&sandbox, "claude", pinger.clone());
    let mut frontend = Frontend::default();
    engine.step(&mut frontend).await.unwrap();
    // The default is checked once and failures do not prevent later pings.
    assert_eq!(
        *pinger.calls.lock().unwrap(),
        ["claude", "codex", "copilot"]
    );
    let summary = engine.summary();
    assert!(matches!(summary.local_agent, StepStatus::Failed(_)));
    assert_eq!(
        summary.auth_rows(),
        vec![
            ("Auth: copilot".into(), StepStatus::Done),
            (
                "Auth: claude".into(),
                StepStatus::Warn("claude: host ping timed out after 10 seconds".into())
            ),
            ("Auth: codex".into(), StepStatus::Failed(String::new())),
        ]
    );
    assert!(frontend
        .messages
        .iter()
        .any(|m| m.text.contains("claude: host ping timed out")));
    assert!(frontend
        .messages
        .iter()
        .any(|m| m.text.contains("codex: not installed")));
}

/// Containers have their own aw, so a host without a usable one is no problem.
#[tokio::test]
async fn an_aw_host_check_that_cannot_run_is_skipped_and_a_failed_one_names_its_code() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::an_aw_host_check_that_cannot_run_is_skipped_and_a_failed_one_names_its_code",
    ));
    let skipped = StepStatus::Skipped;
    let failed = |text: &str| StepStatus::Failed(text.into());
    for (result, status, text) in [
        (
            LocalAgentPingResult::Declined("hook \"shell\" may run programs".into()),
            skipped.clone(),
            "aw: host check skipped (hook \"shell\" may run programs). This does not affect containers.",
        ),
        (
            LocalAgentPingResult::NotInstalled,
            skipped,
            "aw: not installed on this machine. This does not affect containers.",
        ),
        (
            LocalAgentPingResult::Error {
                code: Some("AW0114".into()),
            },
            failed("aw: error AW0114 (run aw on this machine to see why)"),
            "aw: error AW0114 (run aw on this machine to see why)",
        ),
        (
            LocalAgentPingResult::Error { code: None },
            failed("aw: error (run aw on this machine to see why)"),
            "aw: error (run aw on this machine to see why)",
        ),
    ] {
        let pinger = Arc::new(Pinger {
            failures: HashMap::from([("aw".into(), result)]),
            ..Default::default()
        });
        let mut engine = engine(&sandbox, "aw", pinger);
        let mut frontend = Frontend::default();
        engine.step(&mut frontend).await.unwrap();
        assert_eq!(engine.summary().local_agent, status);
        let message = frontend.messages.iter().find(|m| m.text == text);
        let level = &message.unwrap_or_else(|| panic!("{text}")).level;
        let quiet = status == StepStatus::Skipped;
        assert_eq!(matches!(level, MessageLevel::Info), quiet, "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn host_checks_start_together_timeout_at_ten_seconds_and_report_after_the_batch() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::host_checks_start_together_timeout_at_ten_seconds_and_report_after_the_batch",
    ));
    dockerfiles(&sandbox, &["claude", "codex", "copilot"]);
    let pinger = Arc::new(Pinger {
        barrier: Some(tokio::sync::Barrier::new(3)),
        pending: vec!["claude".into(), "codex".into()],
        ..Default::default()
    });
    let mut frontend = Frontend {
        active_pings: Some(pinger.active.clone()),
        ..Default::default()
    };
    let mut engine = engine(&sandbox, "claude", pinger.clone());
    let start = tokio::time::Instant::now();
    engine.step(&mut frontend).await.unwrap();
    assert_eq!(start.elapsed(), std::time::Duration::from_secs(10));
    assert_eq!(
        *pinger.calls.lock().unwrap(),
        ["claude", "codex", "copilot"]
    );
    assert_eq!(frontend.results.len(), 3);
    assert_eq!(
        frontend.results[..2],
        [
            LocalAgentPingResult::TimedOut,
            LocalAgentPingResult::TimedOut
        ]
    );
    assert!(matches!(
        frontend.results[2],
        LocalAgentPingResult::Ok { .. }
    ));
    let summary = engine.summary();
    assert!(matches!(summary.local_agent, StepStatus::Warn(_)));
    let warning = &summary.auth_rows()[1];
    assert_eq!(warning.0, "Auth: claude, codex");
    assert!(matches!(&warning.1, StepStatus::Warn(reason) if reason.contains("10 seconds")));
}

#[tokio::test]
async fn skipped_custom_ping_does_not_skip_other_agents_or_bypass_trust() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::skipped_custom_ping_does_not_skip_other_agents_or_bypass_trust",
    ));
    dockerfiles(&sandbox, &["localonly", "claude", "untrusted"]);
    let definition = r#"schema = 1
display_name = "Local Only"
[run]
command = ["localonly"]
[image]
install = ["echo install"]
"#;
    let global = sandbox.awman_home().join("agents");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(global.join("localonly.toml"), definition).unwrap();
    let repo = sandbox.work().join(".awman/agents");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("untrusted.toml"),
        format!("{definition}\n[ping]\ncommand = [\"untrusted\"]\n"),
    )
    .unwrap();
    let pinger = Arc::new(Pinger::default());
    let mut engine = engine(&sandbox, "localonly", pinger.clone());
    let mut frontend = Frontend::default();
    engine.step(&mut frontend).await.unwrap();
    assert_eq!(*pinger.calls.lock().unwrap(), ["claude"]);
    let summary = engine.summary();
    assert_eq!(
        summary.agent_auth[1],
        ("localonly".into(), StepStatus::Skipped)
    );
    assert!(matches!(
        &summary.agent_auth[2],
        (name, StepStatus::Failed(reason))
            if name == "untrusted" && reason.contains("has not been approved")
    ));
    assert!(frontend
        .messages
        .iter()
        .any(|m| m.text.contains("host check skipped")));
    assert_eq!(
        summary.auth_rows(),
        vec![
            ("Auth: claude".into(), StepStatus::Done),
            ("Auth: untrusted".into(), StepStatus::Failed(String::new())),
        ]
    );
}

/// Session setup's `CreatingDockerfile` with `runtime.dockerfile` set to
/// `configured`: what one step does to the repository.
async fn create_project_dockerfile(
    sandbox: &TestSandbox,
    configured: &serde_json::Value,
) -> Result<ReadyPhase, EngineError> {
    let dir = sandbox.work().join(".awman");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        serde_json::json!({"runtime": {"dockerfile": configured}}).to_string(),
    )
    .unwrap();
    let mut engine = engine(sandbox, "claude", Arc::new(Pinger::default()));
    engine.phase = ReadyPhase::CreatingDockerfile;
    engine.step(&mut Frontend::default()).await
}

#[tokio::test]
async fn setup_creates_a_configured_dockerfile_with_missing_parents_and_never_overwrites() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::contracts::setup_creates_a_configured_dockerfile_with_missing_parents_and_never_overwrites",
    ));
    let target = sandbox.work().join("missing/Project.Dockerfile");
    create_project_dockerfile(&sandbox, &"missing/Project.Dockerfile".into())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        crate::data::templates::project_dockerfile_dev()
    );
    // A file that appeared after Preflight's existence check is kept.
    std::fs::write(&target, "FROM mine\n").unwrap();
    create_project_dockerfile(&sandbox, &"missing/Project.Dockerfile".into())
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "FROM mine\n");
}

#[tokio::test]
async fn setup_never_creates_a_dockerfile_outside_the_git_root() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::contracts::setup_never_creates_a_dockerfile_outside_the_git_root",
    ));
    let outside_dir = sandbox.root().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside = outside_dir.join("Dockerfile");
    let err = create_project_dockerfile(&sandbox, &outside.display().to_string().into())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("outside the git root"), "{err}");
    assert!(!outside.exists());

    #[cfg(unix)]
    {
        // Through a committed directory link, and to a dangling final link.
        std::os::unix::fs::symlink(&outside_dir, sandbox.work().join("docker")).unwrap();
        std::os::unix::fs::symlink(outside_dir.join("gone"), sandbox.work().join("dangling"))
            .unwrap();
        for (configured, why) in [
            (
                "docker/Project.Dockerfile",
                "symbolic link or not a directory",
            ),
            ("dangling", "is a symbolic link"),
        ] {
            let err = create_project_dockerfile(&sandbox, &configured.into())
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(why), "{configured}: {err}");
        }
        assert_eq!(std::fs::read_dir(&outside_dir).unwrap().count(), 0);
    }
}

/// WI 0163: sessions keep a stale image when its rebuild fails, but
/// `ready --build` is the explicit escape hatch and still fails hard.
#[tokio::test]
async fn ready_build_failure_is_still_a_failed_stage_not_an_image_stale_warning() {
    use crate::engine::agent::image_freshness::test_runtime::BuildRuntime;
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::ready_build_failure_is_still_a_failed_stage_not_an_image_stale_warning",
    ));
    std::fs::write(
        sandbox.work().join("Dockerfile.dev"),
        "FROM scratch\nRUN false\n",
    )
    .unwrap();
    let env = EnvSnapshot::from_full_env(
        sandbox
            .env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    let session = Arc::new(
        Session::open_at_directory_root(
            sandbox.work(),
            SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let runtime = Arc::new(BuildRuntime::default());
    let tag = crate::data::image_tags::project_image_tag(&sandbox.work());
    let previous = runtime.install(&tag, Some("previous"));
    runtime.fail(&tag, true);
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(
        AuthPathResolver::at_home(sandbox.home()),
    ));
    let mut engine = ReadyEngine::new(
        None,
        sandbox.awman_home(),
        session,
        runtime.clone(),
        Arc::new(AgentEngine::new(overlay, runtime.clone())),
        ReadyEngineOptions {
            agent: AgentName::new("claude").unwrap(),
            only_agents: Vec::new(),
            refresh: None,
            image_policy: crate::engine::image_prep::BuildPolicy::Ready {
                build: true,
                no_cache: true,
                refresh: false,
            },
            preparation: crate::data::preparation::PreparationPolicy::Full,
            cancel: Default::default(),
        },
    );
    engine.phase = ReadyPhase::BuildingBaseImage;
    let mut frontend = Frontend::default();
    let store = crate::engine::agent::image_freshness::runtime_build_store(
        runtime.as_ref(),
        engine.session.env(),
    );
    let reference = crate::engine::image_prep::AgentImagePreparer::normalize_build_reference(&tag);
    let locks =
        crate::data::image_build_lock::ImageBuildLockStore::under_data_home(&sandbox.awman_home());
    let held = locks.try_lock(&store, &reference).unwrap().unwrap();
    let phase = {
        let step = engine.step(&mut frontend);
        tokio::pin!(step);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut step)
                .await
                .is_err(),
            "ready must wait for a session holding the same project build lease"
        );
        assert!(runtime.built().is_empty());
        drop(held);
        step.await.unwrap()
    };
    assert_eq!(phase, ReadyPhase::BuildingAgentImage);
    assert_eq!(
        runtime.built(),
        std::slice::from_ref(&tag),
        "--build rebuilds a labeled image"
    );
    assert!(
        matches!(&engine.summary().base_image, StepStatus::Failed(m) if m.contains("RUN false")),
        "{:?}",
        engine.summary().base_image
    );
    assert!(!engine.summary().is_ready());
    assert!(!frontend
        .messages
        .iter()
        .any(|m| m.text.contains("[image] warning")));
    assert_eq!(runtime.id(&tag), Some(previous));

    // The same build-capability path serves Docker and Apple Containers.
    // Plain ready may reuse these images, but must not claim it built them.
    engine.options.image_policy = ready_policy(false);
    engine.phase = ReadyPhase::BuildingBaseImage;
    frontend.steps.clear();
    dockerfiles(&sandbox, &["claude"]);
    let agent_tag = crate::data::image_tags::agent_image_tag(&sandbox.work(), "claude");
    runtime.install(&agent_tag, Some("previous-agent"));
    engine.step(&mut frontend).await.unwrap();
    assert_eq!(engine.summary().base_image, StepStatus::Done);
    assert_eq!(engine.summary().agent_image, StepStatus::Done);
    assert!(frontend.steps.is_empty(), "{:?}", frontend.steps);
    assert_eq!(runtime.built(), vec![tag], "reuse must not build again");
}

/// WI 0157: a host-installed `opencode` or `cursor-agent` can never satisfy
/// readiness for a pinned agent; no host binary is executed for them.
#[tokio::test]
async fn pinned_agents_are_never_pinged_on_the_host() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::contracts::pinned_agents_are_never_pinged_on_the_host",
    ));
    dockerfiles(&sandbox, &["opencode", "opencode-v2", "cursor"]);
    let pinger = Arc::new(Pinger::default());
    let mut engine = engine(&sandbox, "opencode", pinger.clone());
    let mut frontend = Frontend::default();
    engine.step(&mut frontend).await.unwrap();
    assert!(pinger.calls.lock().unwrap().is_empty());
    let summary = engine.summary();
    for (name, status) in &summary.agent_auth {
        assert_eq!(*status, StepStatus::Skipped, "{name}");
    }
    assert_eq!(summary.local_agent, StepStatus::Skipped);
    assert!(frontend.messages.iter().any(|m| m
        .text
        .contains("readiness is checked inside the agent image")));
}

/// Ready with the default agent's image present: run `verify_agent_cli` with
/// the image answering `--version` with `line`.
async fn verify_with(
    agent: &str,
    line: Option<&str>,
) -> (StepStatus, Vec<UserMessage>, Vec<(String, String)>) {
    use crate::engine::agent::image_freshness::test_runtime::BuildRuntime;
    let id: &'static str =
        Box::leak(format!("engine::ready::contracts::verify_agent_cli::{agent}").into_boxed_str());
    let sandbox = TestSandbox::for_test(TestCase::component(id));
    let mut engine = engine(&sandbox, agent, Arc::new(Pinger::default()));
    let runtime = Arc::new(BuildRuntime::default());
    *runtime.cli_version_line.lock().unwrap() = line.map(str::to_string);
    engine.runtime = runtime.clone();
    engine.definition = Some(
        engine
            .agent_engine
            .resolve_definition(&engine.session, &AgentName::new(agent).unwrap())
            .unwrap(),
    );
    engine.summary.agent_image = StepStatus::Done;
    let mut frontend = Frontend::default();
    engine
        .verify_agent_cli(&mut frontend, "awman-x-agent:latest")
        .await;
    let probes = runtime.version_probes.lock().unwrap().clone();
    (engine.summary().agent_image, frontend.messages, probes)
}

#[tokio::test]
async fn ready_reports_the_cli_version_that_runs_inside_the_image() {
    let (status, messages, probes) = verify_with("opencode-v2", Some("opencode v2.3.2")).await;
    assert_eq!(status, StepStatus::Done);
    assert_eq!(
        probes,
        vec![("awman-x-agent:latest".to_string(), "opencode".to_string())]
    );
    assert!(messages
        .iter()
        .any(|m| m.text == "OpenCode 2 CLI 2.3.2 verified inside awman-x-agent:latest"));

    let (status, _, _) = verify_with("opencode", Some("1.19.6")).await;
    assert_eq!(status, StepStatus::Done);
    let (status, _, probes) = verify_with("cursor", Some("2026.11.17-f532c45")).await;
    assert_eq!(status, StepStatus::Done);
    assert!(probes.is_empty());
}

#[tokio::test]
async fn a_v1_binary_never_satisfies_opencode_v2_readiness_or_vice_versa() {
    let (status, _, _) = verify_with("opencode-v2", Some("1.19.6")).await;
    assert!(
        matches!(&status, StepStatus::Failed(m) if m.contains("expected opencode 2.x, found 1.19.6")
            && m.contains("Update .awman/Dockerfile.opencode-v2")),
        "{status:?}"
    );
    let (status, _, _) = verify_with("opencode", Some("opencode v2.3.2")).await;
    assert!(
        matches!(&status, StepStatus::Failed(m) if m.contains("expected opencode 1.x")),
        "{status:?}"
    );
    let (status, _, _) = verify_with("cursor", Some("")).await;
    assert_eq!(status, StepStatus::Done);
}

#[tokio::test]
async fn major_checks_accept_upgrades_and_only_warn_when_unprobed() {
    let (status, _, _) = verify_with("opencode", Some("1.20.0")).await;
    assert_eq!(status, StepStatus::Done);
    let (status, _, _) = verify_with("opencode", None).await;
    assert!(
        matches!(&status, StepStatus::Warn(m) if m.contains("could not verify")),
        "{status:?}"
    );
    let (status, _, probes) = verify_with("cursor", None).await;
    assert_eq!(status, StepStatus::Done);
    assert!(probes.is_empty());
    // An agent without a major requirement is untouched (no probe).
    let (status, _, probes) = verify_with("claude", Some("garbage")).await;
    assert_eq!(status, StepStatus::Done);
    assert!(probes.is_empty());
}

// ---- `ready --prepare-only` (PreparationPolicy::ImagesOnly) ----

use crate::data::preparation::{AuthenticationCheck, PreparationPolicy};

fn images_only(sandbox: &TestSandbox, selected: &str, pinger: Arc<Pinger>) -> ReadyEngine {
    engine_with(
        sandbox,
        selected,
        pinger,
        PreparationPolicy::ImagesOnly,
        None,
    )
}

/// `ready`'s image policy, with `--build` when `build`.
fn ready_policy(build: bool) -> crate::engine::image_prep::BuildPolicy {
    crate::engine::image_prep::BuildPolicy::Ready {
        build,
        no_cache: false,
        refresh: false,
    }
}

/// A frontend that fails the test on any audit prompt or container launch.
/// (`Frontend` already panics on both; this documents the intent.)
fn assert_no_agent_ran(pinger: &Pinger, frontend: &Frontend) {
    assert!(
        pinger.calls.lock().unwrap().is_empty(),
        "preparation-only pinged a host agent: {:?}",
        pinger.calls.lock().unwrap()
    );
    assert!(
        frontend.results.is_empty(),
        "no ping result may be reported"
    );
}

#[tokio::test]
async fn prepare_only_skips_pings_for_selected_and_discovered_agents() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::prepare_only_skips_pings_for_selected_and_discovered_agents",
    ));
    dockerfiles(&sandbox, &["claude", "codex", "copilot"]);
    let pinger = Arc::new(Pinger::default());
    let mut engine = images_only(&sandbox, "claude", pinger.clone());
    engine.phase = ReadyPhase::CheckingNonDefaultAgents;
    let mut frontend = Frontend::default();
    // Image checks finish, then the ping and the audit phases are skipped.
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::RebuildingAfterAudit
    );
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::Complete
    );
    assert_no_agent_ran(&pinger, &frontend);
    let summary = engine.summary();
    assert_eq!(summary.preparation_policy, PreparationPolicy::ImagesOnly);
    assert_eq!(summary.authentication(), AuthenticationCheck::NotChecked);
    assert_eq!(summary.local_agent, StepStatus::Skipped);
    assert_eq!(summary.audit, StepStatus::Skipped);
    assert!(summary.agent_auth.is_empty());
    assert!(summary.auth_rows().is_empty());
    assert!(frontend
        .messages
        .iter()
        .any(|m| m.text.contains("authentication not checked")));
}

#[tokio::test]
async fn prepare_only_never_pings_even_if_the_ping_phase_is_entered() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::prepare_only_never_pings_even_if_the_ping_phase_is_entered",
    ));
    dockerfiles(&sandbox, &["claude", "codex"]);
    let pinger = Arc::new(Pinger::default());
    let mut engine = images_only(&sandbox, "claude", pinger.clone());
    // `engine_with` starts at CheckingLocalAgent: the arm that pings.
    let mut frontend = Frontend::default();
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::RebuildingAfterAudit
    );
    assert_no_agent_ran(&pinger, &frontend);
}

#[tokio::test]
async fn prepare_only_never_reaches_the_template_audit() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::prepare_only_never_reaches_the_template_audit",
    ));
    dockerfiles(&sandbox, &["claude"]);
    let pinger = Arc::new(Pinger::default());
    let mut engine = images_only(&sandbox, "claude", pinger.clone());
    // Even a forced `refresh` flag at the audit phase must not prompt for or
    // run the audit (the test frontend panics if it is asked).
    engine.phase = ReadyPhase::RunningAudit;
    engine.options.refresh = None;
    let mut frontend = Frontend::default();
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::RebuildingAfterAudit
    );
    assert_eq!(engine.summary().audit, StepStatus::Skipped);
    assert_no_agent_ran(&pinger, &frontend);
}

/// `ready` refuses `--prepare-only --refresh` as invalid usage (Layer 2);
/// an engine handed both anyway still never pings or audits.
#[tokio::test]
async fn prepare_only_never_audits_even_with_an_audit_request() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::prepare_only_never_audits_even_with_an_audit_request",
    ));
    let pinger = Arc::new(Pinger::default());
    let mut engine = images_only(&sandbox, "claude", pinger.clone());
    engine.options.refresh = Some(super::RefreshAudit {
        launcher: Arc::new(NoAudits),
        scope: None,
        allow_docker: false,
        non_interactive: true,
    });
    engine.phase = ReadyPhase::CheckingNonDefaultAgents;
    let mut frontend = Frontend::default();
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::RebuildingAfterAudit
    );
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::Complete
    );
    assert_eq!(engine.summary().audit, StepStatus::Skipped);
    assert_no_agent_ran(&pinger, &frontend);
}

#[tokio::test]
async fn prepare_only_keeps_definition_trust_failures() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::prepare_only_keeps_definition_trust_failures",
    ));
    let repo = sandbox.work().join(".awman/agents");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("untrusted.toml"),
        "schema = 1\ndisplay_name = \"U\"\n[run]\ncommand = [\"u\"]\n[image]\ninstall = [\"echo i\"]\n[ping]\ncommand = [\"u\"]\n",
    )
    .unwrap();
    let pinger = Arc::new(Pinger::default());
    let mut engine = images_only(&sandbox, "untrusted", pinger.clone());
    engine.phase = ReadyPhase::Preflight;
    let mut frontend = Frontend::default();
    let error = engine.run_to_completion(&mut frontend).await.unwrap_err();
    assert!(
        matches!(error, EngineError::AgentDefinitionUntrusted { .. }),
        "{error}"
    );
    assert!(matches!(
        engine.summary().agent_definition,
        Some(StepStatus::Failed(_))
    ));
    assert_no_agent_ran(&pinger, &frontend);
}

#[tokio::test]
async fn prepare_only_build_failure_is_a_failure_and_still_reports_authentication_skipped() {
    use crate::engine::agent::image_freshness::test_runtime::BuildRuntime;
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::prepare_only_build_failure_is_a_failure_and_still_reports_authentication_skipped",
    ));
    std::fs::write(
        sandbox.work().join("Dockerfile.dev"),
        "FROM scratch\nRUN false\n",
    )
    .unwrap();
    dockerfiles(&sandbox, &["claude"]);
    let pinger = Arc::new(Pinger::default());
    let runtime = Arc::new(BuildRuntime::default());
    let tag = crate::data::image_tags::project_image_tag(&sandbox.work());
    runtime.fail(&tag, true);
    let mut engine = engine_with(
        &sandbox,
        "claude",
        pinger.clone(),
        PreparationPolicy::ImagesOnly,
        Some(runtime),
    );
    engine.options.image_policy = ready_policy(true);
    engine.phase = ReadyPhase::Preflight;
    let mut frontend = Frontend::default();
    let summary = engine.run_to_completion(&mut frontend).await.unwrap();
    assert!(!summary.is_ready() && !summary.images_ready());
    assert!(matches!(summary.base_image, StepStatus::Failed(_)));
    assert_eq!(summary.authentication(), AuthenticationCheck::NotChecked);
    assert_eq!(summary.outcome_line(), "awman is not ready.");
    assert_no_agent_ran(&pinger, &frontend);
}

#[tokio::test]
async fn prepare_only_success_says_authentication_was_not_checked() {
    use crate::engine::agent::image_freshness::test_runtime::BuildRuntime;
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::prepare_only_success_says_authentication_was_not_checked",
    ));
    std::fs::write(sandbox.work().join("Dockerfile.dev"), "FROM scratch\n").unwrap();
    dockerfiles(&sandbox, &["claude", "codex"]);
    let pinger = Arc::new(Pinger::default());
    let runtime = Arc::new(BuildRuntime::default());
    runtime.install(
        &crate::data::image_tags::project_image_tag(&sandbox.work()),
        Some("p"),
    );
    for agent in ["claude", "codex"] {
        runtime.install(
            &crate::data::image_tags::agent_image_tag(&sandbox.work(), agent),
            Some(agent),
        );
    }
    let mut engine = engine_with(
        &sandbox,
        "claude",
        pinger.clone(),
        PreparationPolicy::ImagesOnly,
        Some(runtime),
    );
    engine.phase = ReadyPhase::Preflight;
    let mut frontend = Frontend::default();
    let summary = engine.run_to_completion(&mut frontend).await.unwrap();
    assert!(summary.images_ready(), "{:?}", summary.not_ready_reason());
    assert_eq!(summary.authentication(), AuthenticationCheck::NotChecked);
    assert_eq!(
        summary.outcome_line(),
        "awman images are ready; authentication was not checked."
    );
    let rows = summary.rows();
    assert!(rows
        .iter()
        .any(|(label, _)| label == "Authentication (not checked)"));
    assert!(!rows
        .iter()
        .any(|(label, _)| label == "Audit" || label == "Local agent"));
    assert_no_agent_ran(&pinger, &frontend);
}

#[tokio::test]
async fn default_policy_still_runs_the_full_checks() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::default_policy_still_runs_the_full_checks",
    ));
    dockerfiles(&sandbox, &["claude", "codex"]);
    let pinger = Arc::new(Pinger::default());
    let mut engine = engine(&sandbox, "claude", pinger.clone());
    engine.phase = ReadyPhase::CheckingNonDefaultAgents;
    let mut frontend = Frontend::default();
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::CheckingLocalAgent
    );
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::RunningAudit
    );
    assert_eq!(*pinger.calls.lock().unwrap(), ["claude", "codex"]);
    let summary = engine.summary();
    assert_eq!(summary.preparation_policy, PreparationPolicy::Full);
    assert_eq!(summary.authentication(), AuthenticationCheck::Passed);
}

/// A `ReadyEngine` over the in-memory importing runtime, built from the
/// session's resolved builtin inputs exactly as `ReadyCommand` builds it.
fn importing_engine(
    sandbox: &TestSandbox,
    store: Arc<crate::engine::image_prep::contracts::Store>,
    build: bool,
) -> ReadyEngine {
    let env = EnvSnapshot::from_full_env(
        sandbox
            .env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    std::fs::write(sandbox.work().join("Dockerfile.dev"), "FROM scratch\n").unwrap();
    dockerfiles(sandbox, &["claude"]);
    let session = Session::open_at_git_root(
        sandbox.work(),
        sandbox.work(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let resolved = ReadyEngine::builtin_inputs(&session, store.as_ref()).unwrap();
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(
        AuthPathResolver::at_home(sandbox.home()),
    ));
    let agent_engine = Arc::new(AgentEngine::new(overlay.clone(), store.clone()));
    ReadyEngine::new(
        resolved,
        sandbox.awman_home(),
        Arc::new(session),
        store,
        agent_engine,
        ReadyEngineOptions {
            agent: AgentName::new("claude").unwrap(),
            only_agents: Vec::new(),
            refresh: None,
            image_policy: ready_policy(build),
            preparation: PreparationPolicy::Full,
            cancel: Default::default(),
        },
    )
}

#[tokio::test]
async fn missing_source_failure_text_names_tag_and_config_fields() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::missing_source_failure_text_names_tag_and_config_fields",
    ));
    let store = Arc::new(crate::engine::image_prep::contracts::Store::default());
    let mut engine = importing_engine(&sandbox, store.clone(), false);
    let tag = crate::data::image_tags::agent_image_tag(&sandbox.work(), "claude");
    let setup = crate::engine::image_prep::image_setup_root(&engine.session);
    engine
        .prepare_images(&setup, &mut Frontend::default())
        .await;
    let summary = engine.summary();
    let Some(StepStatus::Failed(text)) = &summary.image_source else {
        panic!(
            "expected a failed image source, got {:?}",
            summary.image_source
        )
    };
    assert_eq!(summary.agent_image, StepStatus::Failed(text.clone()));
    assert!(
        text.starts_with(&format!(
            "no image source is configured for '{tag}' (agent claude)"
        )),
        "{text}"
    );
    for needle in [
        "`runtime.builtin.imageSource`".to_string(),
        format!("`runtime.builtin.images[\"{tag}\"]`"),
        crate::data::config::repo_config_path(&sandbox.work())
            .display()
            .to_string(),
        r#"{"type":"docker-local"}"#.to_string(),
        "`runtime.builtin.builder.enabled`".to_string(),
    ] {
        assert!(text.contains(&needle), "{needle}: {text}");
    }
    assert!(!text.chars().any(char::is_control), "{text}");
    assert!(!summary.is_ready());
    assert!(store.imports.lock().unwrap().is_empty());
    sandbox.finish();
}

#[tokio::test]
async fn an_installed_image_without_a_source_stays_done() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::an_installed_image_without_a_source_stays_done",
    ));
    let store = Arc::new(crate::engine::image_prep::contracts::Store::default());
    let tag = crate::data::image_tags::agent_image_tag(&sandbox.work(), "claude");
    store.installed.lock().unwrap().insert(
        tag.clone(),
        crate::engine::image_prep::contracts::identity(&tag),
    );
    let mut engine = importing_engine(&sandbox, store.clone(), false);
    let setup = crate::engine::image_prep::image_setup_root(&engine.session);
    engine
        .prepare_images(&setup, &mut Frontend::default())
        .await;
    let summary = engine.summary();
    assert_eq!(summary.agent_image, StepStatus::Done);
    assert_eq!(summary.image_source, Some(StepStatus::Done));
    assert!(store.imports.lock().unwrap().is_empty());
    sandbox.finish();
}

/// These contracts never reach an audit; a launch here is a test failure.
struct NoAudits;
#[async_trait::async_trait]
impl crate::engine::agent::audit::AuditLauncher for NoAudits {
    async fn build(
        &self,
        _: &crate::data::session::Session,
        agent: &crate::data::session::AgentName,
        _: &crate::engine::agent::AgentRunOptions,
        _: &mut dyn crate::engine::agent::AgentImageFrontend,
    ) -> Result<crate::engine::agent::audit::BuiltAudit, crate::engine::error::EngineError> {
        panic!("audit for {agent} must not launch in this contract")
    }
}

/// `ready --build` prepares every agent Dockerfile through the one pass. An
/// untrusted one is a required failure reported once, on the pass's row; the
/// other-agent check neither decides nor reports it again.
#[tokio::test]
async fn ready_build_reports_an_untrusted_other_agent_once() {
    use crate::data::setup_step::ReadyStep;
    use crate::engine::agent::image_freshness::test_runtime::BuildRuntime;
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::ready_build_reports_an_untrusted_other_agent_once",
    ));
    std::fs::write(sandbox.work().join("Dockerfile.dev"), "FROM scratch\n").unwrap();
    dockerfiles(&sandbox, &["claude", "stranger"]);
    let runtime = Arc::new(BuildRuntime::default());
    let mut engine = engine_with(
        &sandbox,
        "claude",
        Arc::new(Pinger::default()),
        PreparationPolicy::ImagesOnly,
        Some(runtime.clone()),
    );
    engine.options.image_policy = ready_policy(true);
    engine.phase = ReadyPhase::Preflight;
    let mut frontend = Frontend::default();
    let summary = engine.run_to_completion(&mut frontend).await.unwrap();
    let stranger: SetupStep = ReadyStep::BuildAgentImageFor("stranger".into()).into();
    let rows: Vec<_> = frontend
        .steps
        .iter()
        .filter(|(step, _)| *step == stranger)
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(matches!(rows[0].1, StepStatus::Failed(_)));
    assert!(summary
        .image_results
        .iter()
        .any(|r| r.agent == "stranger" && r.has_failure() && !r.optional));
    assert_eq!(summary.base_image, StepStatus::Done);
    assert_eq!(summary.agent_image, StepStatus::Done);
    assert_eq!(
        runtime.built().len(),
        2,
        "the base and the selected agent: {:?}",
        runtime.built()
    );
}

/// A building-runtime `ReadyEngine` over `runtime` for `sandbox`'s work
/// directory with `policy` (and the `refresh` audit request, if any).
fn building_engine(
    sandbox: &TestSandbox,
    runtime: Arc<crate::engine::agent::image_freshness::test_runtime::BuildRuntime>,
    policy: crate::engine::image_prep::BuildPolicy,
    refresh: Option<super::RefreshAudit>,
) -> ReadyEngine {
    let env = EnvSnapshot::from_full_env(
        sandbox
            .env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    let session = Arc::new(
        Session::open_at_directory_root(
            sandbox.work(),
            SessionOpenOptions {
                env: Some(env),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(
        AuthPathResolver::at_home(sandbox.home()),
    ));
    ReadyEngine::new(
        None,
        sandbox.awman_home(),
        session,
        runtime.clone(),
        Arc::new(AgentEngine::new(overlay, runtime)),
        ReadyEngineOptions {
            agent: AgentName::new("claude").unwrap(),
            only_agents: Vec::new(),
            refresh,
            image_policy: policy,
            preparation: crate::data::preparation::PreparationPolicy::Full,
            cancel: Default::default(),
        },
    )
}

/// Round-4 F3: API session setup is one setup-image pass. Stale installed
/// images are rebuilt by the pass itself (its own progress rows, no
/// separate refresh before it), each recipe read once and built from a
/// private staged copy of exactly the bytes its inputs label hashes.
#[tokio::test]
async fn session_setup_is_one_pass_that_builds_exactly_the_hashed_recipe_bytes() {
    use crate::engine::agent::image_freshness::test_runtime::BuildRuntime;
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::session_setup_is_one_pass_that_builds_exactly_the_hashed_recipe_bytes",
    ));
    let recipe = "FROM scratch\nRUN echo v2\n";
    std::fs::write(sandbox.work().join("Dockerfile.dev"), recipe).unwrap();
    dockerfiles(&sandbox, &["claude"]);
    let runtime = Arc::new(BuildRuntime::default());
    let base = crate::data::image_tags::project_image_tag(&sandbox.work());
    let agent = crate::data::image_tags::agent_image_tag(&sandbox.work(), "claude");
    runtime.install(&base, Some("stale-base"));
    runtime.install(&agent, Some("stale-agent"));
    let mut engine = building_engine(
        &sandbox,
        runtime.clone(),
        crate::engine::image_prep::BuildPolicy::SessionSetup,
        None,
    );
    engine.phase = ReadyPhase::BuildingBaseImage;
    let mut frontend = Frontend::default();
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::BuildingAgentImage
    );
    // One pass: each stale image rebuilt once, on the pass's own rows.
    assert_eq!(runtime.built(), vec![base.clone(), agent.clone()]);
    for step in [ReadyStep::BuildBaseImage, ReadyStep::BuildAgentImage] {
        let step: SetupStep = step.into();
        assert!(
            frontend
                .steps
                .iter()
                .any(|(s, status)| *s == step && *status == StepStatus::Done),
            "{step}: {:?}",
            frontend.steps
        );
    }
    assert_eq!(engine.summary().base_image, StepStatus::Done);
    assert_eq!(engine.summary().agent_image, StepStatus::Done);
    // The base built exactly the bytes its label hashes, from a private
    // copy rather than the live recipe.
    let built = runtime.recipes.lock().unwrap().clone();
    let paths = runtime.recipe_paths.lock().unwrap().clone();
    assert_eq!(built[0], recipe);
    let hashed = crate::data::image_inputs::project_inputs_at(
        Some(built[0].as_bytes()),
        &crate::data::image_inputs::DirBuildContext::new(sandbox.work()),
        "Dockerfile.dev",
    )
    .hash;
    assert_eq!(runtime.label(&base).as_deref(), Some(hashed.as_str()));
    assert_ne!(paths[0], sandbox.work().join("Dockerfile.dev"));
    assert!(paths[0].starts_with(sandbox.awman_home()), "{:?}", paths[0]);
    // The agent built a staged copy of its recipe bytes.
    assert_eq!(built[1], "FROM scratch\n");
    assert_ne!(paths[1], sandbox.work().join(".awman/Dockerfile.claude"));
    // A second setup finds both current and builds nothing.
    engine.phase = ReadyPhase::BuildingBaseImage;
    engine.step(&mut frontend).await.unwrap();
    assert_eq!(runtime.built().len(), 2);
}

/// An audit launcher that refuses, so the contract never starts an agent.
struct RefusedAudits;
#[async_trait::async_trait]
impl crate::engine::agent::audit::AuditLauncher for RefusedAudits {
    async fn build(
        &self,
        _: &crate::data::session::Session,
        _: &crate::data::session::AgentName,
        _: &crate::engine::agent::AgentRunOptions,
        _: &mut dyn crate::engine::agent::AgentImageFrontend,
    ) -> Result<crate::engine::agent::audit::BuiltAudit, crate::engine::error::EngineError> {
        Err(EngineError::Other("audit refused in this contract".into()))
    }
}

/// Round 7 finding 4: `ready --refresh` checks whether the project
/// Dockerfile is customised through the recipe reader on the blocking pool.
/// A FIFO there is refused (never opened, so the audit never hangs) and
/// counted as customised, with the reader's refusal shown beside the usual
/// warning.
#[cfg(unix)]
#[tokio::test]
async fn refresh_audit_does_not_hang_on_a_fifo_dockerfile() {
    use crate::engine::agent::image_freshness::test_runtime::BuildRuntime;
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::refresh_audit_does_not_hang_on_a_fifo_dockerfile",
    ));
    dockerfiles(&sandbox, &["claude"]);
    let dockerfile = sandbox.work().join("Dockerfile.dev");
    nix::unistd::mkfifo(&dockerfile, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
    let mut engine = building_engine(
        &sandbox,
        Arc::new(BuildRuntime::default()),
        ready_policy(false),
        Some(super::RefreshAudit {
            launcher: Arc::new(RefusedAudits),
            scope: None,
            allow_docker: false,
            non_interactive: true,
        }),
    );
    engine.phase = ReadyPhase::RunningAudit;
    let mut frontend = Frontend::default();
    let next = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        engine.step(&mut frontend),
    )
    .await
    .expect("a FIFO Dockerfile must not block the audit")
    .unwrap();
    assert_eq!(next, ReadyPhase::RebuildingAfterAudit);
    let texts: Vec<_> = frontend.messages.iter().map(|m| m.text.as_str()).collect();
    assert!(
        texts.iter().any(|t| t.contains("cannot be used")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("has been customised; audit may overwrite changes.")),
        "{texts:?}"
    );
}

/// Round-4 F4: `ready --refresh` reports the audit image's typed failure
/// (here the base image's build failure), never a generic stand-in.
#[tokio::test]
async fn refresh_audit_reports_the_typed_image_failure() {
    use crate::engine::agent::image_freshness::test_runtime::BuildRuntime;
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::ready::refresh_audit_reports_the_typed_image_failure",
    ));
    std::fs::write(
        sandbox.work().join("Dockerfile.dev"),
        "FROM scratch\nRUN false\n",
    )
    .unwrap();
    dockerfiles(&sandbox, &["claude"]);
    let runtime = Arc::new(BuildRuntime::default());
    let base = crate::data::image_tags::project_image_tag(&sandbox.work());
    runtime.fail(&base, true);
    let mut engine = building_engine(
        &sandbox,
        runtime,
        ready_policy(false),
        Some(super::RefreshAudit {
            launcher: Arc::new(NoAudits),
            scope: None,
            allow_docker: false,
            non_interactive: true,
        }),
    );
    engine.phase = ReadyPhase::BuildingBaseImage;
    let mut frontend = Frontend::default();
    engine.step(&mut frontend).await.unwrap();
    assert!(matches!(
        engine.image_error.as_deref(),
        Some(EngineError::BaseImageBuildFailed { tag, .. }) if *tag == base
    ));
    engine.phase = ReadyPhase::RunningAudit;
    assert_eq!(
        engine.step(&mut frontend).await.unwrap(),
        ReadyPhase::RebuildingAfterAudit
    );
    let StepStatus::Failed(audit) = engine.summary().audit else {
        panic!("{:?}", engine.summary().audit)
    };
    assert!(
        audit.contains(&base) && audit.contains("RUN false"),
        "{audit}"
    );
    assert!(!audit.contains("could not be prepared"), "{audit}");
}
