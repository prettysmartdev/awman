//! Host-settings budget recovery (WI 0165) through the production `chat`
//! and `exec prompt` commands, an owned fake `docker` and private homes.
//!
//! The interactive journeys run the TUI's (and the relayed CLI's)
//! `InstanceCommandFrontend`: each recovery stage is a dialog request, and a
//! scripted responder answers it as a person would. Unattended journeys run
//! the API dispatch frontend, which can never ask. Nothing executes a
//! provider on the host; the agent "runs" as a fake `docker run`.
//!
//! Copy-dependent journeys require Unix's secure traversal. Other platforms
//! must refuse existing settings before budget recovery; authority checks
//! apply on every platform.

use super::project::journeys::{shared, World};
#[cfg(unix)]
use awman::command::dispatch::catalogue::CommandCatalogue;
use awman::command::dispatch::catalogue::FrontendKind;
#[cfg(unix)]
use awman::command::dispatch::parsed_input;
use awman::command::dispatch::{Dispatch, Engines};
#[cfg(unix)]
use awman::command::error::CommandError;
#[cfg(unix)]
use awman::command::instance::{
    feeds::TabCommandFeeds,
    frontend::{DialogChannels, InstanceCommandFrontend},
};
#[cfg(unix)]
use awman::data::dialog::{DialogRequest, DialogResponse};
#[cfg(unix)]
use awman::data::host_settings_recovery::ExclusionsAction;
#[cfg(unix)]
use awman::data::session::Session;
#[cfg(unix)]
use awman::engine::agent_runtime::frontend::AgentIo;
use awman_test_support::fixtures::ConfigTree;
use serde_json::{json, Value};
#[cfg(unix)]
use std::collections::VecDeque;
use std::path::PathBuf;

const BLOB: usize = 6000;

/// A world whose global config limits host-settings copies to 4 KiB, with
/// `~/.codex` holding a small instruction file and a 6,000-byte plugin cache
/// entry: over the limit until a person (or config) decides otherwise.
fn world(id: &'static str, extra_global: Value) -> World {
    let w = World::new(id);
    let mut global = json!({
        "runtime": {"kind": "docker"},
        "agents": {
            "auth": {"refresh": {"enabled": false}},
            "hostSettings": {"maxBytes": "4KiB"}
        }
    });
    merge(&mut global, extra_global);
    ConfigTree::new().global(global).write(&w.s, None);
    let codex = w.s.home().join(".codex");
    std::fs::create_dir_all(codex.join("plugins/cache")).unwrap();
    std::fs::write(codex.join("AGENTS.md"), "host instructions\n").unwrap();
    std::fs::write(codex.join("plugins/cache/blob"), vec![b'x'; BLOB]).unwrap();
    // A PTY never reaches end of input: the interactive launch exits
    // without reading it.
    w.docker.on(&["run", "--rm", "-it"]);
    w
}

fn merge(base: &mut Value, extra: Value) {
    match (base, extra) {
        (Value::Object(base), Value::Object(extra)) => {
            for (key, value) in extra {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, extra) => *base = extra,
    }
}

fn global_config(w: &World) -> Value {
    serde_json::from_str(&std::fs::read_to_string(w.s.awman_home().join("config.json")).unwrap())
        .unwrap()
}

/// What the scripted person answers, in order.
#[cfg(unix)]
enum Reply {
    Key(char),
    Text(&'static str),
    Exclusions(ExclusionsAction),
    Dismiss,
    Raw(Box<DialogResponse>),
    /// Do something to the world first (a host file grows), then answer.
    After(Box<dyn FnOnce() + Send>, Box<Reply>),
}

#[cfg(unix)]
impl Reply {
    fn response(self) -> DialogResponse {
        match self {
            Reply::Key(key) => DialogResponse::Char(key),
            Reply::Text(text) => DialogResponse::Text(text.into()),
            Reply::Exclusions(action) => DialogResponse::HostSettingsExclusions(action),
            Reply::Dismiss => DialogResponse::Dismissed,
            Reply::Raw(response) => *response,
            Reply::After(before, reply) => {
                before();
                reply.response()
            }
        }
    }
}

#[cfg(unix)]
struct Interactive {
    result: Result<i32, CommandError>,
    /// Every dialog the command asked, in order.
    asked: Vec<DialogRequest>,
    /// `docker run` launches of codex.
    launches: usize,
}

/// Run `command_line` (`chat --agent codex`) in `session` through the
/// instance frontend of `kind`, answering each dialog with the next reply.
/// A question beyond the script is interrupted (and fails the command).
#[cfg(unix)]
async fn interactive(
    w: &World,
    session: Session,
    command_line: &str,
    kind: FrontendKind,
    replies: Vec<Reply>,
) -> Interactive {
    interactive_with_engines(
        w,
        session,
        command_line,
        kind,
        replies,
        Engines::for_env(w.env.clone()).unwrap(),
    )
    .await
}

#[cfg(unix)]
async fn interactive_with_engines(
    w: &World,
    session: Session,
    command_line: &str,
    kind: FrontendKind,
    replies: Vec<Reply>,
    engines: Engines,
) -> Interactive {
    let (request_tx, request_rx) = std::sync::mpsc::channel::<DialogRequest>();
    let (response_tx, response_rx) = std::sync::mpsc::channel();
    let responder = std::thread::spawn(move || {
        let mut replies: VecDeque<Reply> = replies.into();
        let mut asked = Vec::new();
        while let Ok(request) = request_rx.recv() {
            asked.push(request);
            let response = replies
                .pop_front()
                .map_or(DialogResponse::Interrupted, Reply::response);
            if response_tx.send(response).is_err() {
                break;
            }
        }
        asked
    });
    let (stdout, _output) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_resize_tx, resize_rx) = tokio::sync::mpsc::unbounded_channel();
    let front = InstanceCommandFrontend::new(
        parsed_input::parse(command_line, CommandCatalogue::get()).unwrap(),
        DialogChannels::new(request_tx, response_rx),
        AgentIo {
            stdout: stdout.clone(),
            stderr: stdout,
            stdin_tx,
            stdin_rx,
            resize: Some(resize_rx),
            initial_size: Some((120, 40)),
        },
        TabCommandFeeds::new(),
    )
    .with_kind(kind)
    .with_input_available(true);
    let mark = w.docker.calls().len();
    let path: Vec<&str> = if command_line.starts_with("exec workflow") {
        vec!["exec", "workflow"]
    } else if command_line.starts_with("exec prompt") {
        vec!["exec", "prompt"]
    } else {
        vec!["chat"]
    };
    let result = Dispatch::new(front, shared(session), engines)
        .run_command(&path)
        .await
        .map(|outcome| outcome.exit_code());
    let asked = responder.join().unwrap();
    Interactive {
        result,
        asked,
        launches: codex_launches(w, mark),
    }
}

fn codex_launches(w: &World, mark: usize) -> usize {
    w.docker
        .calls()
        .iter()
        .skip(mark)
        .filter(|c| {
            c.argv.first().is_some_and(|a| a == "run") && c.argv.iter().any(|a| a == "codex")
        })
        .count()
}

#[cfg(unix)]
const ALL_FALSE: &str = r#"{"consumerOnboardingComplete":false,"enterpriseOnboardingComplete":false,"onboardingComplete":false}"#;

#[cfg(unix)]
fn antigravity_world(id: &'static str) -> World {
    let w = World::new(id);
    ConfigTree::new()
        .global(json!({"runtime":{"kind":"docker"},"agents":{"auth":{"mode":"none","refresh":{"enabled":false}}}}))
        .write(&w.s, None);
    std::fs::write(
        w.api.join(".awman/Dockerfile.antigravity"),
        "FROM scratch\n",
    )
    .unwrap();
    std::fs::create_dir_all(w.s.home().join(".gemini/antigravity-cli/cache")).unwrap();
    w.docker.on(&["run", "--rm", "-it"]);
    w
}

#[cfg(unix)]
fn antigravity_engines(w: &World, consumer: bool) -> Engines {
    use awman::data::fs::AuthPathResolver;
    use awman::engine::{
        agent::AgentEngine, auth::keychain::AgentSecretFile, overlay::OverlayEngine,
    };
    use std::sync::Arc;

    let mut engines = Engines::for_env(w.env.clone()).unwrap();
    let overlay = Arc::new(
        OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(w.s.home()))
            .with_env(w.env.clone())
            .with_secret_files_provider(Arc::new(move |agent| {
                if consumer && agent.as_str() == "antigravity" {
                    vec![AgentSecretFile {
                        relative_path: "antigravity-cli/antigravity-oauth-token".into(),
                        contents: br#"{"token":{"access_token":"fixture","token_type":"Bearer"},"auth_method":"consumer"}"#.to_vec(),
                        mode: 0o600,
                    }]
                } else {
                    vec![]
                }
            })),
    );
    engines.overlay_engine = overlay.clone();
    engines.agent_engine = Arc::new(AgentEngine::new(overlay, engines.runtime.clone()));
    engines
}

#[cfg(unix)]
fn antigravity_launches(w: &World, mark: usize) -> usize {
    w.docker
        .calls()
        .iter()
        .skip(mark)
        .filter(|call| {
            call.argv.first().is_some_and(|arg| arg == "run")
                && call.argv.iter().any(|arg| arg == "agy")
        })
        .count()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn antigravity_incomplete_interactive_task_refused_but_chat_and_print_allowed() {
    let w = antigravity_world("command::host_settings_recovery::antigravity_incomplete_interactive_task_refused_but_chat_and_print_allowed");
    let onboarding =
        w.s.home()
            .join(".gemini/antigravity-cli/cache/onboarding.json");
    std::fs::write(&onboarding, ALL_FALSE).unwrap();
    let engines = antigravity_engines(&w, true);
    let mark = w.docker.calls().len();
    let refused = interactive_with_engines(
        &w,
        w.default_session(&w.api),
        "exec prompt --agent antigravity PRIVATE_TASK_SENTINEL",
        FrontendKind::Tui,
        vec![],
        engines.clone(),
    )
    .await;
    let error = refused.result.unwrap_err();
    assert_eq!(
        (
            error.code(),
            error.stage(),
            error.exit_code(),
            error.http_status()
        ),
        ("antigravity_setup_required", "preflight", 2, 409),
        "{error}"
    );
    assert!(error.to_string().contains("host settings"));
    assert!(error.to_string().contains("--settings-profile"));
    assert!(!error.to_string().contains("PRIVATE_TASK_SENTINEL"));
    assert_eq!(antigravity_launches(&w, mark), 0);
    assert!(w.docker.calls().iter().skip(mark).all(|call| !call
        .argv
        .iter()
        .any(|arg| arg.contains("PRIVATE_TASK_SENTINEL"))));
    assert!(refused.asked.is_empty());

    for command in [
        "chat --agent antigravity",
        "exec prompt --headless --agent antigravity print-task",
    ] {
        let mark = w.docker.calls().len();
        let ran = interactive_with_engines(
            &w,
            w.default_session(&w.api),
            command,
            FrontendKind::Tui,
            vec![],
            engines.clone(),
        )
        .await;
        assert_eq!(ran.result.unwrap(), 0, "{command}");
        assert_eq!(antigravity_launches(&w, mark), 1, "{command}");
    }
    assert_eq!(std::fs::read_to_string(&onboarding).unwrap(), ALL_FALSE);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn antigravity_setup_evidence_and_route_control_task_preflight() {
    let w = antigravity_world("command::host_settings_recovery::antigravity_setup_evidence_and_route_control_task_preflight");
    let cli = w.s.home().join(".gemini/antigravity-cli");
    let onboarding = cli.join("cache/onboarding.json");
    // The optional theme is absent in every case. Unknown provider/schema
    // shapes and missing credentials retain the native launch path.
    for (state, settings, consumer, refused) in [
        (None, "{}", true, true),
        (Some(ALL_FALSE), "{}", true, true),
        (
            Some(r#"{"consumerOnboardingComplete":true,"onboardingComplete":true}"#),
            "{}",
            true,
            false,
        ),
        (Some("{}"), "{}", true, false),
        (Some(r#"{"futureSetup":true}"#), "{}", true, false),
        (
            Some(r#"{"consumerOnboardingComplete":false}"#),
            "{}",
            true,
            false,
        ),
        (
            Some(r#"{"enterpriseOnboardingComplete":true,"onboardingComplete":true}"#),
            "{}",
            true,
            false,
        ),
        (
            Some(ALL_FALSE),
            r#"{"modelProvider":"gemini"}"#,
            true,
            false,
        ),
        (Some(ALL_FALSE), "{}", false, false),
    ] {
        match state {
            Some(state) => std::fs::write(&onboarding, state).unwrap(),
            None if onboarding.exists() => std::fs::remove_file(&onboarding).unwrap(),
            None => {}
        }
        std::fs::write(cli.join("settings.json"), settings).unwrap();
        let mark = w.docker.calls().len();
        let ran = interactive_with_engines(
            &w,
            w.default_session(&w.api),
            "exec prompt --agent antigravity task",
            FrontendKind::RELAYED_TUI,
            vec![],
            antigravity_engines(&w, consumer),
        )
        .await;
        if refused {
            assert_eq!(
                ran.result.unwrap_err().code(),
                "antigravity_setup_required",
                "{state:?} {settings} {consumer}"
            );
            assert_eq!(antigravity_launches(&w, mark), 0);
        } else {
            assert_eq!(ran.result.unwrap(), 0, "{state:?} {settings} {consumer}");
            assert_eq!(antigravity_launches(&w, mark), 1);
        }
    }

    // A complete host marker is ineffective when excluded from the staged
    // source. The private copy, and only that copy, decides preflight.
    std::fs::write(
        &onboarding,
        r#"{"consumerOnboardingComplete":true,"onboardingComplete":true}"#,
    )
    .unwrap();
    let mut config = global_config(&w);
    config["agents"]["hostSettings"] =
        json!({"overrides":{"antigravity":{"exclude":[".gemini/antigravity-cli/cache"]}}});
    ConfigTree::new().global(config).write(&w.s, None);
    let mark = w.docker.calls().len();
    let ran = interactive_with_engines(
        &w,
        w.default_session(&w.api),
        "exec prompt --agent antigravity task",
        FrontendKind::Tui,
        vec![],
        antigravity_engines(&w, true),
    )
    .await;
    assert_eq!(ran.result.unwrap_err().code(), "antigravity_setup_required");
    assert_eq!(antigravity_launches(&w, mark), 0);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn antigravity_workflow_records_setup_required_before_delivering_task() {
    use awman::data::{workflow_state::StepState, WorkflowStateStore};
    let w = antigravity_world("command::host_settings_recovery::antigravity_workflow_records_setup_required_before_delivering_task");
    std::fs::write(
        w.s.home()
            .join(".gemini/antigravity-cli/cache/onboarding.json"),
        ALL_FALSE,
    )
    .unwrap();
    let workflow = w.api.join(".awman/workflows/setup.toml");
    std::fs::create_dir_all(workflow.parent().unwrap()).unwrap();
    std::fs::write(
        &workflow,
        "title='Setup required'\n[[step]]\nname='work'\nprompt='PRIVATE_TASK_SENTINEL'\n",
    )
    .unwrap();
    let mark = w.docker.calls().len();
    let ran = interactive_with_engines(
        &w,
        w.default_session(&w.api),
        "exec workflow .awman/workflows/setup.toml --agent antigravity",
        FrontendKind::Tui,
        vec![Reply::Key('\n')],
        antigravity_engines(&w, true),
    )
    .await;
    let error = ran.result.unwrap_err();
    assert_eq!(
        (error.code(), error.stage(), error.exit_code()),
        ("antigravity_setup_required", "preflight", 2),
        "{error}; asked: {:#?}",
        ran.asked
    );
    assert_eq!(antigravity_launches(&w, mark), 0);
    assert!(w.docker.calls().iter().skip(mark).all(|call| !call
        .argv
        .iter()
        .any(|arg| arg.contains("PRIVATE_TASK_SENTINEL"))));
    let state = WorkflowStateStore::at_git_root(&w.api)
        .load(None, "Setup required")
        .unwrap()
        .unwrap();
    let Some(StepState::Failed {
        exit_code: -1,
        error_message: Some(message),
    }) = state.status_of("work")
    else {
        panic!(
            "unexpected workflow step state: {:?}",
            state.status_of("work")
        );
    };
    assert_eq!(message, &error.to_string());
    assert!(!message.contains("PRIVATE_TASK_SENTINEL"));
}

/// The overview's title and the keyed answers it offered.
#[cfg(unix)]
fn overview(request: &DialogRequest) -> Option<(&str, &str, Vec<char>)> {
    match request {
        DialogRequest::Custom {
            title, body, keys, ..
        } if title.contains("over the copy limit") => {
            Some((title, body, keys.iter().map(|(k, _)| *k).collect()))
        }
        _ => None,
    }
}

#[cfg(unix)]
fn text_titles(asked: &[DialogRequest]) -> Vec<String> {
    asked
        .iter()
        .filter_map(|r| match r {
            DialogRequest::TextInput { title, .. } => Some(title.clone()),
            _ => None,
        })
        .collect()
}

/// Staging directories of settings copies left in the world's temporary
/// roots (every copy is owned by a guard and removed).
fn leftover_staging(w: &World) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for root in [w.s.tmp(), std::env::temp_dir()] {
        for entry in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("awman-agent-settings-")
                && std::fs::read_dir(entry.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|e| e.path().join("plugins/cache/blob").exists())
            {
                found.push(entry.path());
            }
        }
    }
    found
}

fn host_blob(w: &World) -> PathBuf {
    w.s.home().join(".codex/plugins/cache/blob")
}

#[cfg(not(unix))]
#[tokio::test(flavor = "multi_thread")]
async fn platform_refusal_is_not_a_budget_failure_and_a_larger_limit_cannot_bypass_it() {
    let w = world(
        "command::host_settings_recovery::platform_refusal_is_not_a_budget_failure_and_a_larger_limit_cannot_bypass_it",
        json!({}),
    );
    let original_config = global_config(&w);
    let original_blob = std::fs::read(host_blob(&w)).unwrap();
    for extra in [
        vec![],
        vec!["--yolo"],
        vec![
            "--set",
            "agents.hostSettings.overrides.codex.maxBytes=64KiB",
        ],
    ] {
        let mut args = vec!["--agent", "codex"];
        args.extend(extra);
        args.push("PRIVATE_TASK_SENTINEL");
        let session = shared(w.default_session(&w.api));
        let ran = w.run(&session, "exec prompt", &args).await;
        let error = ran.result.unwrap_err();
        assert_eq!((error.code(), error.exit_code()), ("internal", 1));
        assert!(error.to_string().contains(
            "codex host settings (~/.codex): invalid configuration: secure session config copying is unavailable on this platform"
        ));
        assert!(error.details().is_none(), "no budget report or recovery");
        assert!(ran.launches.is_empty(), "no task may start");
        assert!(leftover_staging(&w).is_empty());
        assert_eq!(global_config(&w), original_config);
        assert_eq!(std::fs::read(host_blob(&w)).unwrap(), original_blob);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn unattended_launches_refuse_with_a_structured_report_and_explicit_config_recovers() {
    let w = world(
        "command::host_settings_recovery::unattended_launches_refuse_with_a_structured_report_and_explicit_config_recovers",
        json!({}),
    );
    let session = shared(w.default_session(&w.api));
    for extra in [vec![], vec!["--yolo"]] {
        let mut args = vec!["--agent", "codex"];
        args.extend(extra.iter().copied());
        args.push("PRIVATE_TASK_SENTINEL");
        let ran = w.run(&session, "exec prompt", &args).await;
        let error = ran.result.unwrap_err();
        assert_eq!(
            (
                error.code(),
                error.exit_code(),
                error.stage(),
                error.http_status()
            ),
            ("host_settings_budget_exceeded", 2, "preflight", 409),
            "{extra:?}: {error}"
        );
        assert!(ran.launches.is_empty(), "nothing started: {extra:?}");
        let message = error.to_string();
        assert!(
            message.starts_with(
                "codex host settings (~/.codex) are larger than the 4KiB copy limit (agents.hostSettings.maxBytes, global)."
            ),
            "{message}"
        );
        let details = error.details().expect("structured details");
        assert_eq!(details["agent"], "codex");
        assert_eq!(details["root"], ".codex");
        assert_eq!(details["dimension"], "bytes");
        assert_eq!(details["limit"], 4096);
        assert_eq!(details["limit_source"], "global");
        assert_eq!(details["observations_complete"], false);
        assert_eq!(
            details["policy"],
            json!({
                "max_bytes": 4096, "max_bytes_source": "global",
                "max_entries": 5000, "max_entries_source": "default",
                "exclude": [], "exclude_source": "default"
            })
        );
        // A bounded inventory of the root, never contents.
        assert_eq!(details["inventory"]["path"], ".codex");
        assert_eq!(details["inventory"]["complete"], true);
        assert_eq!(details["remediation"]["raise_limit"][0], "awman");
        assert_eq!(
            details["remediation"]["raise_limit"],
            json!([
                "awman",
                "exec",
                "prompt",
                "--agent",
                "codex",
                "--set",
                "agents.hostSettings.overrides.codex.maxBytes=64MiB"
            ])
        );
        assert_eq!(
            details["remediation"]["save"],
            json!([
                "awman",
                "config",
                "set",
                "agents.hostSettings.overrides.codex.maxBytes",
                "64MiB"
            ])
        );
        let text = details.to_string();
        assert!(!text.contains("PRIVATE_TASK_SENTINEL"), "{text}");
        assert!(!text.contains("xxxx"), "no file contents: {text}");
        assert!(leftover_staging(&w).is_empty());
    }
    assert_eq!(std::fs::metadata(host_blob(&w)).unwrap().len(), BLOB as u64);

    // Explicit configuration is sufficient: an exclusion in the repository
    // config, then a per-agent limit, each launch without a question.
    for repo in [
        json!({"agents": {"hostSettings": {"overrides": {"codex": {"exclude": [".codex/plugins"]}}}}}),
        json!({"agents": {"hostSettings": {"overrides": {"codex": {"maxBytes": "64KiB"}}}}}),
    ] {
        ConfigTree::new()
            .repo(repo.clone())
            .write(&w.s, Some(&w.api));
        let session = shared(w.default_session(&w.api));
        let ran = w
            .run(&session, "exec prompt", &["--agent", "codex", "go"])
            .await;
        assert_eq!(
            ran.result.as_ref().ok(),
            Some(&0),
            "{repo}: {:?}",
            ran.result
        );
        assert_eq!(ran.launches.len(), 1, "{repo}");
    }
    assert_eq!(std::fs::metadata(host_blob(&w)).unwrap().len(), BLOB as u64);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_relayed_headless_cli_never_asks_and_carries_details_on_the_wire() {
    let w = world(
        "command::host_settings_recovery::a_relayed_headless_cli_never_asks_and_carries_details_on_the_wire",
        json!({}),
    );
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "exec prompt --agent codex --headless task",
        FrontendKind::RELAYED_CLI,
        vec![],
    )
    .await;
    assert!(ran.asked.is_empty(), "never asks: {:?}", ran.asked);
    assert_eq!(ran.launches, 0);
    let error = ran.result.unwrap_err();
    assert_eq!(error.code(), "host_settings_budget_exceeded");
    let wire = awman::command::instance::relay::command_result_wire(&Err(error));
    assert_eq!(wire.exit_code, 2);
    let details = wire.error.unwrap().details.expect("details relayed");
    assert_eq!(
        details["remediation"]["exclude"]
            .as_array()
            .unwrap()
            .last()
            .unwrap(),
        "agents.hostSettings.overrides.codex.exclude=<path>"
    );

    // `--set` is the scripted remedy, applied by dispatch for this frontend.
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "exec prompt --agent codex --headless --set agents.hostSettings.overrides.codex.maxBytes=64KiB task",
        FrontendKind::RELAYED_CLI,
        vec![],
    )
    .await;
    assert_eq!(ran.result.as_ref().ok(), Some(&0), "{:?}", ran.result);
    assert_eq!(ran.launches, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_caller_cannot_supply_host_settings_overrides() {
    let w = world(
        "command::host_settings_recovery::a_remote_caller_cannot_supply_host_settings_overrides",
        json!({}),
    );
    let bus = awman::command::commands::api_server::event_bus::EventBus::new(64);
    let args: Vec<String> = [
        "--agent",
        "codex",
        "--set",
        "agents.hostSettings.overrides.codex.exclude=.codex/plugins",
        "go",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    let frontend = awman::frontend::api::command_frontend::ApiDispatchFrontend::for_frontend(
        "exec prompt",
        &args,
        bus.sender(),
        FrontendKind::Daemon {
            feature: awman::data::daemon_state::FeatureName::Worker,
            listener: awman::data::daemon_state::CommandListener::Network,
        },
    );
    let mark = w.docker.calls().len();
    let error = Dispatch::new(
        frontend,
        shared(w.default_session(&w.api)),
        Engines::for_env(w.env.clone()).unwrap(),
    )
    .run_command(&["exec", "prompt"])
    .await
    .unwrap_err();
    assert_eq!(
        (error.code(), error.exit_code()),
        ("invalid_request", 2),
        "{error}"
    );
    assert!(error
        .to_string()
        .contains("agents.hostSettings.overrides.codex.exclude"));
    assert_eq!(codex_launches(&w, mark), 0);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn headless_tui_launches_refuse_without_any_recovery_dialog() {
    let w = world(
        "command::host_settings_recovery::headless_tui_launches_refuse_without_any_recovery_dialog",
        json!({}),
    );
    for (kind, command) in [
        (FrontendKind::Tui, "chat --agent codex --headless"),
        (FrontendKind::RELAYED_TUI, "chat --agent codex --headless"),
        (
            FrontendKind::Tui,
            "exec prompt --agent codex --headless PRIVATE_TASK_SENTINEL",
        ),
    ] {
        let ran = interactive(&w, w.default_session(&w.api), command, kind, vec![]).await;
        let error = ran.result.unwrap_err();
        assert_eq!(
            (error.code(), error.exit_code()),
            ("host_settings_budget_exceeded", 2),
            "{kind:?}: {error}"
        );
        assert!(
            ran.asked.is_empty(),
            "{kind:?}: headless invocation asked {:#?}",
            ran.asked
        );
        assert_eq!(ran.launches, 0);
        assert!(!error
            .details()
            .unwrap()
            .to_string()
            .contains("PRIVATE_TASK_SENTINEL"));
    }

    // JSON implies headless through the catalogue. Exercise the workflow
    // launcher too, whose command-owned recovery context is built separately.
    w.settle_images();
    let workflows = w.api.join(".awman/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(
        workflows.join("budget.toml"),
        "title='Budget'\n[[step]]\nname='work'\nprompt='PRIVATE_TASK_SENTINEL'\n",
    )
    .unwrap();
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "exec workflow .awman/workflows/budget.toml --agent codex --json",
        FrontendKind::RELAYED_TUI,
        vec![],
    )
    .await;
    let error = ran.result.unwrap_err();
    assert_eq!(
        (error.code(), error.exit_code()),
        ("host_settings_budget_exceeded", 2),
        "{error}; asked: {:#?}",
        ran.asked
    );
    assert!(ran.asked.is_empty(), "JSON workflow asked {:#?}", ran.asked);
    assert_eq!(ran.launches, 0);
    assert!(!error
        .details()
        .unwrap()
        .to_string()
        .contains("PRIVATE_TASK_SENTINEL"));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cancellation_at_the_budget_recovery_boundary_wins_over_unattended_diagnostics() {
    use awman::{
        command::launch::{
            host_settings_recovery::HostSettingsRecovery, HostSettingsDecisions, LaunchReports,
            RecoveryAuthority, RecoveryContext,
        },
        data::{
            message::{UserMessage, UserMessageSink},
            session::AgentName,
        },
        engine::{agent::AgentRunOptions, error::EngineError},
    };
    let w = world(
        "command::host_settings_recovery::cancellation_at_the_budget_recovery_boundary_wins_over_unattended_diagnostics",
        json!({}),
    );
    let session = w.default_session(&w.api);
    let engines = Engines::build(&session).unwrap();
    let agent = AgentName::new("codex").unwrap();
    let error = engines
        .agent_engine
        .build_options(&session, &agent, &AgentRunOptions::default())
        .unwrap_err();
    let EngineError::HostSettingsBudget(report) = error else {
        panic!("expected a budget failure: {error}")
    };
    let decisions = HostSettingsDecisions::default();
    let cancel = tokio_util::sync::CancellationToken::new();
    // A real refused copy has completed; Ctrl-C arrives at its command handoff.
    cancel.cancel();
    struct Sink;
    impl UserMessageSink for Sink {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    impl LaunchReports for Sink {}
    let recovery = HostSettingsRecovery {
        engines: &engines,
        session: &session,
        agent: &agent,
        definition: awman::engine::agent::registry::AgentRegistry::resolve_for_session(
            &session, &agent,
        )
        .unwrap()
        .definition(),
        decisions: &decisions,
        context: RecoveryContext {
            command: &["chat"],
            named_agent: true,
            authority: RecoveryAuthority::UNATTENDED,
        },
        cancel: Some(&cancel),
        after_retry: false,
    };
    let error = recovery
        .resolve(*report, &mut Sink)
        .await
        .expect_err("cancelled recovery must refuse");
    assert_eq!(error.exit_code(), 130, "{error}");
    assert!(leftover_staging(&w).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_callers_cannot_supply_host_settings_overrides() {
    let w = world(
        "command::host_settings_recovery::queued_callers_cannot_supply_host_settings_overrides",
        json!({}),
    );
    for assignment in [
        "agents.hostSettings.overrides.codex.exclude=.codex/plugins",
        "agents.hostSettings.overrides.codex.maxBytes=64KiB",
        "agents.hostSettings.maxEntries=20000",
    ] {
        let bus = awman::command::commands::api_server::event_bus::EventBus::new(64);
        let args: Vec<String> = ["--agent", "codex", "--set", assignment, "go"]
            .iter()
            .map(|a| a.to_string())
            .collect();
        let frontend = awman::frontend::api::command_frontend::ApiDispatchFrontend::for_frontend(
            "exec prompt",
            &args,
            bus.sender(),
            FrontendKind::WORKER_LOCAL,
        );
        let mark = w.docker.calls().len();
        let result = Dispatch::new(
            frontend,
            shared(w.default_session(&w.api)),
            Engines::for_env(w.env.clone()).unwrap(),
        )
        .run_command(&["exec", "prompt"])
        .await;
        let error = result.unwrap_err();
        assert_eq!(
            (error.code(), error.exit_code()),
            ("invalid_request", 2),
            "{error}"
        );
        assert_eq!(codex_launches(&w, mark), 0);
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_larger_limit_retries_once_and_launches_the_agent_once() {
    let w = world(
        "command::host_settings_recovery::a_larger_limit_retries_once_and_launches_the_agent_once",
        json!({}),
    );
    let before = global_config(&w);
    for kind in [
        FrontendKind::Tui,
        FrontendKind::RELAYED_TUI,
        FrontendKind::RELAYED_CLI,
    ] {
        let ran = interactive(
            &w,
            w.default_session(&w.api),
            "chat --agent codex",
            kind,
            vec![
                Reply::Key('l'),
                // Invalid, kept and asked again with the reason.
                Reply::Text("lots"),
                Reply::Text("64KiB"),
                // Empty keeps the entry limit.
                Reply::Text(""),
                Reply::Key('o'),
            ],
        )
        .await;
        assert_eq!(
            ran.result.as_ref().ok(),
            Some(&0),
            "{kind:?}: {:?} {:#?}",
            ran.result,
            ran.asked
        );
        assert_eq!(ran.launches, 1, "{kind:?}: started exactly once");
        let (_, body, keys) = overview(&ran.asked[0]).expect("overview first");
        assert!(
            body.contains("larger than the 4KiB copy limit (agents.hostSettings.maxBytes, global)"),
            "{body}"
        );
        assert!(body.contains("Pending changes: none"), "{body}");
        // Nothing pending yet: no retry-with-changes or save offered.
        assert_eq!(keys, vec!['s', 'l', 'x', 'r'], "{kind:?}");
        assert_eq!(
            text_titles(&ran.asked),
            ["Size limit", "Size limit", "Entry limit"],
            "{kind:?}"
        );
        match &ran.asked[2] {
            DialogRequest::TextInput {
                prompt,
                default_text,
                ..
            } => {
                assert!(prompt.starts_with("lots was not accepted"), "{prompt}");
                // A TUI box opens on the rejected text to correct it; a CLI
                // line shows the current value, which Enter keeps.
                let expected = if kind == FrontendKind::RELAYED_CLI {
                    "4KiB"
                } else {
                    "lots"
                };
                assert_eq!(default_text.as_deref(), Some(expected), "{kind:?}");
            }
            other => panic!("{other:?}"),
        }
        let (_, body, keys) = overview(&ran.asked[4]).expect("overview again");
        assert!(body.contains("size limit 4KiB → 64KiB"), "{body}");
        assert_eq!(keys, vec!['s', 'l', 'x', 'o', 'v', 'r']);
        assert_eq!(ran.asked.len(), 5, "{kind:?}: {:#?}", ran.asked);
    }
    assert_eq!(
        global_config(&w),
        before,
        "a one-launch retry writes nothing"
    );
    assert!(leftover_staging(&w).is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_exclusion_leaves_the_path_out_of_the_private_copy_only() {
    let w = world(
        "command::host_settings_recovery::an_exclusion_leaves_the_path_out_of_the_private_copy_only",
        json!({}),
    );
    let _ = std::fs::remove_file(w.docker.dir().join("release"));
    w.docker.on(&["run", "--rm", "-it"]).hold_until_released();
    let docker = w.docker.clone();
    let watcher = std::thread::spawn(move || {
        let call = docker.wait_until_held(std::time::Duration::from_secs(30));
        let copy = call
            .argv
            .windows(2)
            .filter(|p| p[0] == "-v")
            .filter_map(|p| {
                let spec = p[1].trim_end_matches(":ro").trim_end_matches(":rw");
                let (host, guest) = spec.rsplit_once(':')?;
                guest.ends_with("/.codex").then(|| PathBuf::from(host))
            })
            .next()
            .expect("a private .codex copy is mounted");
        let seen = (
            copy.join("AGENTS.md").exists(),
            copy.join("plugins/cache/blob").exists(),
            copy.join("plugins/cache").exists(),
        );
        docker.release();
        (copy, seen)
    });
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "chat --agent codex",
        FrontendKind::Tui,
        vec![
            Reply::Key('x'),
            Reply::Exclusions(ExclusionsAction::Add),
            // Outside the agent's settings: refused, kept, asked again.
            Reply::Text(".claude/plugins"),
            Reply::Text(".codex/plugins/cache"),
            Reply::Dismiss,
            Reply::Key('o'),
        ],
    )
    .await;
    let (copy, (instructions, blob, cache)) = watcher.join().unwrap();
    w.docker.on(&["run", "--rm", "-it"]);
    assert_eq!(
        ran.result.as_ref().ok(),
        Some(&0),
        "{:?} {:#?}",
        ran.result,
        ran.asked
    );
    assert_eq!(ran.launches, 1);
    assert!(instructions, "retained entries are copied");
    assert!(!blob && !cache, "the excluded path is absent from the copy");
    assert!(!copy.exists(), "the private copy is removed after the run");
    assert_eq!(
        std::fs::metadata(host_blob(&w)).unwrap().len(),
        BLOB as u64,
        "host untouched"
    );
    // The exclusion views carried the fixed warning and, the second time,
    // the proposed entry.
    let views: Vec<_> = ran
        .asked
        .iter()
        .filter_map(|r| match r {
            DialogRequest::HostSettingsExclusions(view) => Some(view),
            _ => None,
        })
        .collect();
    assert_eq!(views.len(), 2);
    assert!(views[0].entries.is_empty(), "nothing preselected");
    assert!(views[0].warning.contains("awman cannot tell"));
    assert_eq!(views[1].entries.len(), 1);
    assert_eq!(views[1].entries[0].path, ".codex/plugins/cache");
    assert!(views[1].entries[0].proposed);
    match &ran.asked[3] {
        DialogRequest::TextInput {
            prompt,
            default_text,
            ..
        } => {
            assert!(
                prompt.contains(".claude/plugins was not accepted: it is not inside ~/.codex"),
                "{prompt}"
            );
            assert_eq!(default_text.as_deref(), Some(".claude/plugins"));
        }
        other => panic!("{other:?}"),
    }
}

/// Save at `key` and retry; returns the run and the file that was written.
#[cfg(unix)]
async fn save_and_retry(w: &World, session: Session, key: char) -> Interactive {
    interactive(
        w,
        session,
        "chat --agent codex",
        FrontendKind::Tui,
        vec![
            Reply::Key('l'),
            Reply::Text("64KiB"),
            Reply::Text(""),
            Reply::Key('v'),
            Reply::Key(key),
            Reply::Key('\n'),
        ],
    )
    .await
}

#[cfg(unix)]
fn scope_question(asked: &[DialogRequest]) -> Vec<(char, String)> {
    asked
        .iter()
        .find_map(|r| match r {
            DialogRequest::Custom { title, keys, .. } if title.starts_with("Save for codex") => {
                Some(keys.clone())
            }
            _ => None,
        })
        .expect("scope question")
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn save_and_retry_writes_only_the_agent_override_at_the_chosen_scope() {
    let w = world(
        "command::host_settings_recovery::save_and_retry_writes_only_the_agent_override_at_the_chosen_scope",
        json!({"agents": {"flags": {"codex": ["--unrelated"]}}}),
    );
    // Global.
    let ran = save_and_retry(&w, w.default_session(&w.api), 'g').await;
    assert_eq!(
        ran.result.as_ref().ok(),
        Some(&0),
        "{:?} {:#?}",
        ran.result,
        ran.asked
    );
    assert_eq!(ran.launches, 1);
    let keys: Vec<char> = scope_question(&ran.asked).iter().map(|k| k.0).collect();
    assert_eq!(
        keys,
        vec!['r', 'g', 'b'],
        "repo and global for a Default session"
    );
    match ran.asked.last().unwrap() {
        DialogRequest::Review(review) => {
            let body = format!("{:?}", review.body);
            assert!(
                body.contains("agents.hostSettings.overrides.codex.maxBytes = 64KiB"),
                "{body}"
            );
        }
        other => panic!("{other:?}"),
    }
    let global = global_config(&w);
    assert_eq!(
        global["agents"]["hostSettings"]["overrides"]["codex"]["maxBytes"],
        "64KiB"
    );
    assert_eq!(
        global["agents"]["hostSettings"]["maxBytes"], "4KiB",
        "common limit kept"
    );
    assert_eq!(
        global["agents"]["flags"]["codex"],
        json!(["--unrelated"]),
        "unrelated keys kept"
    );
    assert_eq!(global["runtime"]["kind"], "docker");

    // The saved value applies to the next launch without a question.
    let next = interactive(
        &w,
        w.default_session(&w.api),
        "chat --agent codex",
        FrontendKind::Tui,
        vec![],
    )
    .await;
    assert_eq!(next.result.as_ref().ok(), Some(&0), "{:?}", next.result);
    assert!(next.asked.is_empty(), "{:#?}", next.asked);

    // Repository: grows past the saved global limit, saved for the repo.
    std::fs::write(host_blob(&w), vec![b'x'; 70 * 1024]).unwrap();
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "chat --agent codex",
        FrontendKind::Tui,
        vec![
            Reply::Key('l'),
            Reply::Text("128KiB"),
            Reply::Text(""),
            Reply::Key('v'),
            Reply::Key('r'),
            Reply::Key('\n'),
        ],
    )
    .await;
    assert_eq!(
        ran.result.as_ref().ok(),
        Some(&0),
        "{:?} {:#?}",
        ran.result,
        ran.asked
    );
    let (_, body, _) = overview(&ran.asked[0]).unwrap();
    assert!(
        body.contains("64KiB copy limit (agents.hostSettings.overrides.codex.maxBytes, global)"),
        "growth beyond a saved limit gets the same recovery: {body}"
    );
    let repo: Value =
        serde_json::from_str(&std::fs::read_to_string(w.api.join(".awman/config.json")).unwrap())
            .unwrap();
    assert_eq!(
        repo["agents"]["hostSettings"]["overrides"]["codex"]["maxBytes"],
        "128KiB"
    );
    assert_eq!(
        global_config(&w)["agents"]["hostSettings"]["overrides"]["codex"]["maxBytes"],
        "64KiB",
        "the global file is not touched by a repo save"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn saving_in_a_named_project_offers_the_project_and_names_a_masking_layer() {
    use awman::data::project::SetupSource;
    let w = world(
        "command::host_settings_recovery::saving_in_a_named_project_offers_the_project_and_names_a_masking_layer",
        json!({}),
    );
    // A repository value for codex masks a global save.
    ConfigTree::new()
        .repo(json!({"agents": {"hostSettings": {"overrides": {"codex": {"maxBytes": "2KiB"}}}}}))
        .write(&w.s, Some(&w.api));
    let record = w.create("Budget project", SetupSource::PrimaryRepo);
    let ran = save_and_retry(&w, w.tab(record.metadata.id, None, None), 'p').await;
    assert_eq!(
        ran.result.as_ref().ok(),
        Some(&0),
        "{:?} {:#?}",
        ran.result,
        ran.asked
    );
    assert_eq!(ran.launches, 1);
    let keys = scope_question(&ran.asked);
    let shown: Vec<char> = keys.iter().map(|k| k.0).collect();
    assert_eq!(shown, vec!['r', 'p', 'g', 'b']);
    let global = keys.iter().find(|k| k.0 == 'g').unwrap();
    assert!(global.1.contains("overridden by repo"), "{global:?}");
    let project = keys.iter().find(|k| k.0 == 'p').unwrap();
    assert!(project.1.contains("overridden by repo"), "{project:?}");
    let record = w.record(record.metadata.id);
    assert_eq!(
        record.settings.to_value()["agents"]["hostSettings"]["overrides"]["codex"]["maxBytes"],
        "64KiB"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_save_says_nothing_was_saved_and_still_offers_the_one_launch_retry() {
    let w = world(
        "command::host_settings_recovery::a_failed_save_says_nothing_was_saved_and_still_offers_the_one_launch_retry",
        json!({}),
    );
    let path = w.s.awman_home().join("config.json");
    let edited = path.clone();
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "chat --agent codex",
        FrontendKind::Tui,
        vec![
            Reply::Key('l'),
            Reply::Text("64KiB"),
            Reply::Text(""),
            Reply::Key('v'),
            Reply::Key('g'),
            // Someone edits the global config while the review is open: the
            // save refuses rather than overwrite their change.
            Reply::After(
                Box::new(move || {
                    let mut value: Value =
                        serde_json::from_str(&std::fs::read_to_string(&edited).unwrap()).unwrap();
                    value["agents"]["flags"] = json!({"codex": ["--concurrent"]});
                    std::fs::write(&edited, serde_json::to_string_pretty(&value).unwrap()).unwrap();
                }),
                Box::new(Reply::Key('\n')),
            ),
            Reply::Key('o'),
        ],
    )
    .await;
    assert_eq!(
        ran.result.as_ref().ok(),
        Some(&0),
        "{:?} {:#?}",
        ran.result,
        ran.asked
    );
    assert_eq!(ran.launches, 1);
    let global = global_config(&w);
    assert_eq!(
        global["agents"]["flags"]["codex"],
        json!(["--concurrent"]),
        "their edit kept"
    );
    assert!(
        global["agents"]["hostSettings"].get("overrides").is_none(),
        "nothing saved: {global}"
    );
    let (_, _, keys) = overview(ran.asked.last().unwrap()).expect("back to the overview");
    assert!(keys.contains(&'o'), "{keys:?}");
    match ran.asked.last().unwrap() {
        DialogRequest::Custom { body, .. } => {
            assert!(body.contains("Nothing was saved"), "{body}")
        }
        other => panic!("{other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_ends_130_with_nothing_started_or_left_staged() {
    let w = world(
        "command::host_settings_recovery::cancelling_ends_130_with_nothing_started_or_left_staged",
        json!({}),
    );
    let before = global_config(&w);
    // Dismissing a limit question goes straight back to the overview.
    let dismissed = interactive(
        &w,
        w.default_session(&w.api),
        "chat --agent codex",
        FrontendKind::RELAYED_CLI,
        vec![Reply::Key('l'), Reply::Dismiss, Reply::Dismiss],
    )
    .await;
    assert_eq!(dismissed.result.unwrap_err().exit_code(), 130);
    assert_eq!(text_titles(&dismissed.asked), ["Size limit"]);
    assert!(overview(&dismissed.asked[2]).is_some());
    for reply in [Reply::Dismiss, Reply::Key('s')] {
        let ran = interactive(
            &w,
            w.default_session(&w.api),
            "chat --agent codex",
            FrontendKind::Tui,
            // `s` then an interrupt inside the size view.
            vec![reply],
        )
        .await;
        let error = ran.result.unwrap_err();
        assert_eq!(error.exit_code(), 130, "{error}");
        assert_eq!(ran.launches, 0);
        assert!(leftover_staging(&w).is_empty());
    }
    assert_eq!(global_config(&w), before);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_grows_past_the_new_limit_reports_again_without_escalating() {
    let w = world(
        "command::host_settings_recovery::a_source_that_grows_past_the_new_limit_reports_again_without_escalating",
        json!({}),
    );
    let blob = host_blob(&w);
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "chat --agent codex",
        FrontendKind::Tui,
        vec![
            Reply::Key('l'),
            Reply::Text("8KiB"),
            Reply::Text(""),
            Reply::After(
                Box::new(move || std::fs::write(&blob, vec![b'x'; 20 * 1024]).unwrap()),
                Box::new(Reply::Key('o')),
            ),
            // The second report: dismiss it.
            Reply::Dismiss,
        ],
    )
    .await;
    assert_eq!(ran.result.unwrap_err().exit_code(), 130);
    assert_eq!(ran.launches, 0);
    let overviews: Vec<_> = ran.asked.iter().filter_map(overview).collect();
    assert_eq!(overviews.len(), 3, "{:#?}", ran.asked);
    let (_, body, _) = &overviews[2];
    assert!(
        body.contains(
            "larger than the 8KiB copy limit (agents.hostSettings.maxBytes, this_launch)"
        ),
        "the new limit is reported, never raised by awman: {body}"
    );
    assert!(
        body.contains("size limit 4KiB → 8KiB"),
        "pending changes kept: {body}"
    );
    // It says the retry was refused, so the same-looking overview is not
    // mistaken for the first one (found driving the real CLI).
    assert!(body.starts_with("The retry was refused too"), "{body}");
    assert!(!overviews[0].1.starts_with("The retry was refused"));
    assert!(leftover_staging(&w).is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn size_inspection_lists_contributors_and_toggles_a_proposed_exclusion() {
    let w = world(
        "command::host_settings_recovery::size_inspection_lists_contributors_and_toggles_a_proposed_exclusion",
        json!({}),
    );
    use awman::data::host_settings_recovery::SizesAction;
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "chat --agent codex",
        FrontendKind::Tui,
        vec![
            Reply::Key('s'),
            // Row 0 is the largest: the plugins folder. Open it, go up,
            // toggle it into the proposal, then finish.
            Reply::Raw(Box::new(DialogResponse::HostSettingsSizes(
                SizesAction::Open(0),
            ))),
            Reply::Raw(Box::new(DialogResponse::HostSettingsSizes(SizesAction::Up))),
            Reply::Raw(Box::new(DialogResponse::HostSettingsSizes(
                SizesAction::ToggleExclude(0),
            ))),
            Reply::Dismiss,
            Reply::Key('o'),
        ],
    )
    .await;
    assert_eq!(
        ran.result.as_ref().ok(),
        Some(&0),
        "{:?} {:#?}",
        ran.result,
        ran.asked
    );
    assert_eq!(ran.launches, 1);
    let views: Vec<_> = ran
        .asked
        .iter()
        .filter_map(|r| match r {
            DialogRequest::HostSettingsSizes(view) => Some(view),
            _ => None,
        })
        .collect();
    assert_eq!(views.len(), 4, "{:#?}", ran.asked);
    assert_eq!(views[0].inventory.path, ".codex");
    assert!(views[0].inventory.complete);
    assert_eq!(views[0].inventory.rows[0].path, ".codex/plugins");
    assert!(views[0].proposed.is_empty(), "nothing preselected");
    assert!(!views[0].can_go_up);
    assert_eq!(views[1].inventory.path, ".codex/plugins");
    assert!(views[1].can_go_up);
    assert_eq!(views[3].proposed, vec![0], "the toggled row is marked");
    let (_, body, _) = overview(&ran.asked[ran.asked.len() - 1]).unwrap();
    assert!(body.contains("leave out 1 path:"), "{body}");
    assert!(body.contains("The copy is estimated at"), "{body}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn restoring_an_inherited_exclusion_invalidates_the_remaining_size_estimate() {
    let w = world(
        "command::host_settings_recovery::restoring_an_inherited_exclusion_invalidates_the_remaining_size_estimate",
        json!({"agents":{"hostSettings":{"overrides":{"codex":{"exclude":[".codex/plugins/hidden"]}}}}}),
    );
    let hidden = w.s.home().join(".codex/plugins/hidden");
    std::fs::create_dir(&hidden).unwrap();
    std::fs::write(hidden.join("unmeasured"), vec![b'h'; 20_000]).unwrap();
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "chat --agent codex",
        FrontendKind::Tui,
        vec![
            Reply::Key('s'),
            Reply::Dismiss,
            Reply::Key('x'),
            Reply::Exclusions(ExclusionsAction::Remove(0)),
            Reply::Exclusions(ExclusionsAction::Done),
            Reply::Dismiss,
        ],
    )
    .await;
    assert_eq!(ran.result.unwrap_err().exit_code(), 130);
    assert_eq!(ran.launches, 0);
    let views: Vec<_> = ran
        .asked
        .iter()
        .filter_map(|request| match request {
            DialogRequest::HostSettingsExclusions(view) => Some(view),
            _ => None,
        })
        .collect();
    assert_eq!(views.len(), 2);
    assert!(views[0].remaining.is_some());
    assert!(views[1].entries.is_empty());
    assert!(
        views[1].remaining.is_none(),
        "restored content was never inventoried"
    );
    assert_eq!(
        std::fs::metadata(hidden.join("unmeasured")).unwrap().len(),
        20_000
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_custom_agents_preflight_decision_carries_into_the_build() {
    use awman::data::session::AgentName;
    use awman::engine::agent::registry::AgentRegistry;
    let w = world(
        "command::host_settings_recovery::a_custom_agents_preflight_decision_carries_into_the_build",
        json!({}),
    );
    // A synthetic custom agent: the generic mechanism, no vendor knowledge.
    let definition = w.api.join(".awman/agents/pi.toml");
    std::fs::create_dir_all(definition.parent().unwrap()).unwrap();
    std::fs::write(
        &definition,
        include_str!("../../../skills/create-custom-agent/examples/pi.toml"),
    )
    .unwrap();
    let agent = AgentName::new("pi").unwrap();
    let untrusted = AgentRegistry::load_untrusted(&w.env, &agent, Some(&w.api)).unwrap();
    AgentRegistry::record_approval(&w.env, untrusted.definition(), Some(&w.api)).unwrap();
    let pi = w.s.home().join(".pi/agent");
    std::fs::create_dir_all(pi.join("future-vendor-cache")).unwrap();
    std::fs::write(pi.join("settings.json"), "{}\n").unwrap();
    std::fs::write(pi.join("future-vendor-cache/blob"), vec![b'x'; BLOB]).unwrap();
    // Workflow admission has the same diagnostic as prompted preflight.
    // A JSON caller must receive it before images or a step are started.
    let workflow = w.api.join(".awman/workflows/custom.toml");
    std::fs::create_dir_all(workflow.parent().unwrap()).unwrap();
    std::fs::write(
        &workflow,
        "title='Custom'\n[[step]]\nname='one'\nprompt='work'\n",
    )
    .unwrap();
    let before = w.docker.calls().len();
    let refused = interactive(
        &w,
        w.default_session(&w.api),
        "exec workflow .awman/workflows/custom.toml --agent pi --json",
        FrontendKind::RELAYED_TUI,
        vec![],
    )
    .await;
    let error = refused.result.unwrap_err();
    assert_eq!(error.code(), "host_settings_budget_exceeded", "{error}");
    let details = error.details().unwrap();
    assert_eq!(details["agent"], "pi");
    assert_eq!(details["inventory"]["complete"], true);
    assert!(refused.asked.is_empty());
    assert!(!w.docker.calls().iter().skip(before).any(|c| c
        .argv
        .first()
        .is_some_and(|cmd| matches!(cmd.as_str(), "build" | "run"))));
    w.docker.on(&["run"]).read_stdin();
    w.docker.on(&["run", "--rm", "-it"]);
    let mark = w.docker.calls().len();
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "chat --agent pi",
        FrontendKind::Tui,
        vec![
            Reply::Key('x'),
            Reply::Exclusions(ExclusionsAction::Add),
            Reply::Text(".pi/agent/future-vendor-cache"),
            Reply::Dismiss,
            Reply::Key('o'),
        ],
    )
    .await;
    assert!(ran.result.is_ok(), "{:?} {:#?}", ran.result, ran.asked);
    let overviews: Vec<_> = ran.asked.iter().filter_map(overview).collect();
    // Overview, exclusions, path, exclusions, overview: the build reuses
    // admission's decision, so nobody is asked again.
    assert_eq!(
        ran.asked.len(),
        5,
        "admission's decision is the build's: {:#?}",
        ran.asked
    );
    assert!(
        overviews[0].1.contains("pi host settings (~/.pi/agent)"),
        "{}",
        overviews[0].1
    );
    let launches = w
        .docker
        .calls()
        .iter()
        .skip(mark)
        .filter(|c| c.argv.first().is_some_and(|a| a == "run") && c.argv.iter().any(|a| a == "pi"))
        .count();
    assert_eq!(launches, 1);
    assert!(
        pi.join("future-vendor-cache/blob").exists(),
        "host untouched"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_reuses_one_launch_decision_for_the_same_agent() {
    use awman::data::dialog::WorkflowChoice;
    let w = world(
        "command::host_settings_recovery::a_workflow_reuses_one_launch_decision_for_the_same_agent",
        json!({}),
    );
    let workflow = w.api.join(".awman/workflows/budget.toml");
    std::fs::create_dir_all(workflow.parent().unwrap()).unwrap();
    std::fs::write(&workflow, "title='Budget'\n[[step]]\nname='one'\nprompt='first'\n[[step]]\nname='two'\ndepends_on=['one']\nprompt='second'\n").unwrap();
    let before = global_config(&w);
    let ran = interactive(
        &w,
        w.default_session(&w.api),
        "exec workflow .awman/workflows/budget.toml --agent codex",
        FrontendKind::RELAYED_TUI,
        vec![
            Reply::Key('\n'), // Accept the image prerequisite review.
            Reply::Key('l'),
            Reply::Text("64KiB"),
            Reply::Text(""),
            Reply::Key('o'),
            Reply::Raw(Box::new(DialogResponse::Workflow(
                WorkflowChoice::LaunchNext,
            ))),
            Reply::Raw(Box::new(DialogResponse::Workflow(
                WorkflowChoice::FinishWorkflow,
            ))),
        ],
    )
    .await;
    assert_eq!(
        ran.result.as_ref().ok(),
        Some(&0),
        "{:?} {:#?}",
        ran.result,
        ran.asked
    );
    assert_eq!(ran.launches, 2, "{:#?}", ran.asked);
    assert_eq!(ran.asked.iter().filter_map(overview).count(), 2);
    assert_eq!(global_config(&w), before);
}
