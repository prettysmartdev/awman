//! The values of an agent's login file never show in what the agent prints,
//! on any surface, while its ordinary output stays readable. One table of
//! login files serves every surface; the daemon's part is in
//! `daemon::kill_points::logins` and attach in `engine::container`.
use crate::command::project::journeys::{shared, World};
use crate::support::no_secrets;
use awman::command::commands::api_server::event_bus::EventBus;
use awman::command::dispatch::{catalogue::FrontendKind, Dispatch, Engines};
use awman::data::fs::{api_command_log::CommandLogWriter, ApiPaths, AuthPathResolver};
use awman::data::ids::{CommandId, WorkerSessionId};
use awman::engine::{agent::AgentEngine, auth::keychain::AgentSecretFile, overlay::OverlayEngine};
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use awman_test_support::{
    fakes::{Call, FakeCli},
    wait_for, OwnedCommand, TestSandbox,
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Duration};

pub(crate) const TOKEN: &str = "test-login/0123456789+abcdefghij=";

/// One login file of an agent, below its home folder.
pub(crate) struct Login {
    pub agent: &'static str,
    pub file: &'static str,
    /// What it holds, with `TOKEN` for the login.
    contents: &'static str,
    /// A short word that it holds as well.
    pub word: &'static str,
}

pub(crate) const LOGINS: &[Login] = &[
    // Kept by the system's own store on macOS, where a test has none.
    #[cfg(target_os = "linux")]
    Login {
        agent: "claude",
        file: ".claude/.credentials.json",
        contents: r#"{"claudeAiOauth":{"accessToken":"TOKEN","expiresAt":4102444800000,"scopes":["user:inference"],"subscriptionType":"team"}}"#,
        word: "team",
    },
    Login {
        agent: "codex",
        file: ".codex/auth.json",
        contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"TOKEN"}}"#,
        word: "chatgpt",
    },
    Login {
        agent: "opencode",
        file: ".local/share/opencode/auth.json",
        contents: r#"{"anthropic":{"type":"oauth","access":"TOKEN"}}"#,
        word: "oauth",
    },
    Login {
        agent: "copilot",
        file: ".copilot/config.json",
        // Copilot writes this file with comments above.
        contents: "// This file is managed automatically.\n{\n\"theme\":\"midnight\",\"copilot_tokens\":{\"github.com:me\":\"TOKEN\"}\n}\n",
        word: "midnight",
    },
    Login {
        agent: "copilot",
        file: ".copilot/mcp-oauth-config/server.json",
        contents: r#"{"accessToken":"TOKEN","tokenType":"bearer"}"#,
        word: "bearer",
    },
    Login {
        agent: "copilot",
        file: ".copilot/mcp-secrets/server",
        contents: "TOKEN\n",
        word: "server",
    },
    Login {
        agent: "cline",
        file: ".cline/data/secrets.json",
        contents: r#"{"apiKey":"TOKEN","mode":"act"}"#,
        word: "act",
    },
    Login {
        agent: "cline",
        file: ".cline/data/settings/providers.json",
        contents: r#"{"lastUsedProvider":"anthropic","providers":{"anthropic":{"settings":{"apiKey":"TOKEN"}}}}"#,
        word: "anthropic",
    },
    Login {
        agent: "antigravity",
        file: AGY_FILE,
        contents: r#"{"token":{"access_token":"TOKEN","token_type":"Bearer"},"auth_method":"consumer"}"#,
        word: "consumer",
    },
];
const AGY_FILE: &str = ".gemini/antigravity-cli/antigravity-oauth-token";

impl Login {
    pub fn contents(&self) -> String {
        self.contents.replace("TOKEN", TOKEN)
    }

    /// Whether awman takes it from the system's store and writes the file.
    pub fn kept_in_store(&self) -> bool {
        self.agent == "antigravity"
    }

    /// Log the agent in on this host.
    pub fn log_in(&self, s: &TestSandbox) {
        assert!(!self.kept_in_store());
        let path = s.home().join(self.file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, self.contents()).unwrap();
    }

    /// The same where the system's store is a fake of its command-line tool.
    /// awman asks that tool only without test isolation; its `PATH`, home and
    /// `docker` stay those of the sandbox.
    fn log_in_with_store(&self, s: &mut TestSandbox) {
        if !self.kept_in_store() {
            return self.log_in(s);
        }
        for (tool, verb) in [
            ("secret-tool", "lookup"),
            ("security", "find-generic-password"),
        ] {
            let store = s.install_fake(crate::support::fake_cli_exe(), tool);
            store.on(&[verb]).stdout(&self.contents());
        }
        s.env_mut().set("AWMAN_TEST_ISOLATION", "0");
    }

    /// What the agent prints, and what of it may be seen.
    pub fn printed(&self) -> String {
        format!("signed in with {TOKEN} as {} today", self.word)
    }
    pub fn seen(&self) -> String {
        self.printed().replace(TOKEN, "***")
    }

    #[track_caller]
    pub fn assert_hidden(&self, text: &str) {
        let Login { agent, file, .. } = self;
        assert!(!text.contains(TOKEN), "{agent} {file}: {text}");
        assert!(text.contains(&self.seen()), "{agent} {file}: {text}");
    }
}

/// A world whose agent is logged in. Refresh is on, so that Claude gets its
/// login as a file too.
fn world(id: &'static str, login: &Login) -> World {
    let w = World::new(id);
    let config = json!({"runtime": {"kind": "docker"}});
    awman_test_support::fixtures::ConfigTree::new()
        .global(config)
        .write(&w.s, None);
    let dockerfile = format!(".awman/Dockerfile.{}", login.agent);
    std::fs::write(w.api.join(dockerfile), "FROM scratch\n").unwrap();
    // awman's own look into the image is no agent.
    w.docker
        .on(&["run", "--rm", "--network", "none"])
        .stdout("HOME=/home/awman\n");
    w.docker.on(&["info"]).stdout("daemon-a\n");
    w.docker.on(&["inspect"]).stderr("no such object\n").exit(1);
    w
}

fn prints(docker: &FakeCli, login: &Login, exit: i32) {
    let line = format!("{}\n", login.printed());
    docker.on(&["run"]).stdout(&line).stderr(&line).exit(exit);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_printed_login_is_hidden_in_api_events_command_logs_and_the_failure() {
    for login in LOGINS {
        let w = world(
            "security::login_values::a_printed_login_is_hidden_in_api_events_command_logs_and_the_failure",
            login,
        );
        let mut engines = Engines::for_env(w.env.clone()).unwrap();
        if login.kept_in_store() {
            let contents = login.contents().into_bytes();
            let overlay = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(w.s.home()));
            let overlay = Arc::new(overlay.with_env(w.env.clone()).with_secret_files_provider(
                Arc::new(move |_| {
                    vec![AgentSecretFile {
                        relative_path: AGY_FILE.strip_prefix(".gemini/").unwrap().into(),
                        contents: contents.clone(),
                        mode: 0o600,
                    }]
                }),
            ));
            engines.overlay_engine = overlay.clone();
            engines.agent_engine = Arc::new(AgentEngine::new(overlay, engines.runtime.clone()));
        } else {
            login.log_in(&w.s);
        }
        let paths = ApiPaths::from_root(w.s.work().join("logs"));
        for exit in [0, 1] {
            prints(&w.docker, login, exit);
            let (session, command) = (WorkerSessionId::new(), CommandId::new());
            let (session, command) = (session.as_str(), command.as_str());
            paths.prepare_command_dir(session, command).unwrap();
            let mut log = CommandLogWriter::open_append(&paths, session, command)
                .await
                .unwrap();
            let bus = EventBus::new(4096);
            let mut events = bus.subscribe_log();
            let args = ["--agent", login.agent, "say hello"].map(String::from);
            let frontend = ApiDispatchFrontend::for_frontend(
                "exec prompt",
                &args,
                bus.sender(),
                FrontendKind::Cli,
            )
            .deferring_done();
            let dispatch =
                Dispatch::new(frontend, shared(w.default_session(&w.api)), engines.clone());
            let result = Box::pin(dispatch.run_command(&["exec", "prompt"])).await;
            // The run may end before all of the agent's output is on the bus.
            // The daemon waits for it like this before it ends the command.
            assert!(bus.wait_output_drained(Duration::from_secs(30)).await);
            let mut seen = String::new();
            while let Ok(event) = events.try_recv() {
                seen.push_str(&serde_json::to_string(&event).unwrap());
                log.write_event(&event).await;
            }
            log.flush().await;
            login.assert_hidden(&seen);
            // The end of a failed run quotes what the agent printed last.
            let end = match result {
                Ok(outcome) => format!("{outcome:?}"),
                Err(error) => error.to_string(),
            };
            assert!(!end.contains(TOKEN), "{end}");
            for file in [
                paths.command_log_path(session, command),
                paths.command_events_log_path(session, command),
            ] {
                login.assert_hidden(&std::fs::read_to_string(file).unwrap());
            }
        }
    }
}

#[test]
fn a_printed_login_is_hidden_in_the_terminal() {
    for login in LOGINS {
        let mut w = world(
            "security::login_values::a_printed_login_is_hidden_in_the_terminal",
            login,
        );
        login.log_in_with_store(&mut w.s);
        for exit in [0, 1] {
            prints(&w.docker, login, exit);
            let output = crate::support::awman(&w.s)
                .current_dir(&w.api)
                .args([
                    "exec",
                    "prompt",
                    "--headless",
                    "--agent",
                    login.agent,
                    "say hello",
                ])
                .run();
            let (out, err) = (output.stdout_text(), output.stderr_text());
            assert_eq!(output.exit.success(), exit == 0, "{out}{err}");
            login.assert_hidden(&out);
            assert!(!err.contains(TOKEN), "{err}");
        }
        no_secrets::assert_absent(&w.s.awman_home(), &[TOKEN]);
    }
}

/// `exec prompt` with the settings profile `review`.
fn profile_run(w: &World, login: &Login, extra: &[&str]) -> OwnedCommand {
    crate::support::awman(&w.s)
        .current_dir(&w.api)
        .args(["exec", "prompt", "--headless", "--agent", login.agent])
        .args(["--settings-profile", "review"])
        .args(extra)
}

/// The run that is held now, and its private copy of the profile.
pub(super) fn held_run(w: &World) -> (Call, PathBuf) {
    let run = wait_for("the agent runs", Duration::from_secs(30), || {
        let mut calls = w.docker.calls().into_iter();
        calls.find(|call| call.held && call.exit.is_none())
    });
    let manifests = no_secrets::files_with(&w.s.awman_home(), &["launch_attempted"]);
    let profile = manifests
        .iter()
        .find(|file| file.ends_with("manifest.json"));
    let runs = profile.expect("a profile's record").with_file_name("runs");
    let mut runs = std::fs::read_dir(runs).unwrap();
    (run, runs.next().unwrap().unwrap().path())
}

/// The login file's values are hidden in the history that a run leaves, both
/// when it ends and when its awman is killed. In a settings profile only the
/// login files that awman writes itself are there.
#[test]
fn a_printed_login_is_hidden_in_saved_history_also_after_a_crash() {
    const SAVED: &str = "11111111-1111-4111-8111-111111111111";
    const LOST: &str = "22222222-2222-4222-8222-222222222222";
    let written = |login: &&Login| ["claude", "antigravity"].contains(&login.agent);
    for login in LOGINS.iter().filter(written) {
        let mut w = world(
            "security::login_values::a_printed_login_is_hidden_in_saved_history_also_after_a_crash",
            login,
        );
        login.log_in_with_store(&mut w.s);
        let home = w.s.awman_home();
        let starts = |id: &str| {
            json!({"type": "system", "subtype": "init", "session_id": id}).to_string()
                + "\n"
                + &json!({"type": "init", "conversation_id": id}).to_string()
                + "\n"
        };
        // The agent writes what it prints into its conversation.
        let converse = |id: &str| {
            let (run, copy) = held_run(&w);
            let file = copy.join(match login.agent {
                "claude" => format!(".claude/projects/work/{id}.jsonl"),
                _ => format!(".gemini/antigravity-cli/conversations/{id}.jsonl"),
            });
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let line = json!({"sessionId": id, "conversation_id": id, "text": login.printed()});
            std::fs::write(&file, format!("{line}\n")).unwrap();
            run
        };
        let assert_saved = |id: &str| {
            no_secrets::assert_absent(&home, &[TOKEN]);
            let files = no_secrets::files_with(&home, &[&login.seen()]);
            let saved = files.iter().any(|file| file.to_string_lossy().contains(id));
            assert!(saved, "{}: {files:?}", login.agent);
        };

        let done = json!({"type": "result", "subtype": "success", "result": "done"});
        let run = w.docker.on(&["run"]);
        run.stdout(&format!("{}{done}\n", starts(SAVED)))
            .hold_after_output();
        let mut ends = profile_run(&w, login, &["say hello"]).spawn();
        w.docker.release_call(&converse(SAVED));
        let exit = ends.wait(Duration::from_secs(30));
        assert!(exit.success(), "{exit:?} {}", ends.stderr_so_far());
        assert_saved(SAVED);

        let run = w.docker.on(&["run"]);
        run.stdout(&starts(LOST)).hold_after_output();
        let mut lost = profile_run(&w, login, &["say hello"]).spawn();
        let run = converse(LOST);
        wait_for(
            "the run's record names its conversation",
            Duration::from_secs(30),
            || {
                let named = no_secrets::files_with(&home, &[LOST]);
                named
                    .iter()
                    .any(|file| file.ends_with("manifest.json"))
                    .then_some(())
            },
        );
        lost.kill_and_reap();
        w.docker.release_call(&run);
        let run = w.docker.on(&["run"]);
        run.stdout(&format!("{}{done}\n", starts(LOST)));
        let resumed = profile_run(&w, login, &["--agent-session", LOST, "go on"]).run();
        resumed.assert_success();
        assert_saved(LOST);
    }
}

/// So there is nothing of the others to hide in a settings profile's history.
#[test]
fn a_settings_profile_gets_no_login_file_of_the_host() {
    for login in LOGINS
        .iter()
        .filter(|login| login.agent != "claude" && !login.kept_in_store())
    {
        let w = world(
            "security::login_values::a_settings_profile_gets_no_login_file_of_the_host",
            login,
        );
        login.log_in(&w.s);
        w.docker
            .on(&["run"])
            .stdout("working\n")
            .hold_after_output();
        let mut run = profile_run(&w, login, &["say hello"]).spawn();
        let (_, copy) = held_run(&w);
        let held = no_secrets::files_with(&w.s.awman_home(), &[TOKEN]);
        assert!(held.is_empty(), "{}: {held:?}", login.agent);
        assert!(copy.is_dir());
        run.kill_and_reap();
        w.docker.release();
    }
}
