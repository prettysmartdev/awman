//! Every provider resumes through the same production option and argv builder.
use awman::{
    data::{fs::AuthPathResolver, session::AgentName, settings_profile::NativeSessionId},
    engine::{
        agent::{first_party::FIRST_PARTY_AGENTS, AgentEngine, AgentRunOptions},
        container::options::{PlanMode, ResolvedContainerOptions},
        overlay::OverlayEngine,
    },
};
#[cfg(unix)]
use awman_test_support::TestSandbox;
use std::sync::Arc;
#[test]
fn per_agent_exact_resume_argv_parity_and_parent_option_order() {
    let s = crate::support::sandbox(
        "command::native_resume::per_agent_exact_resume_argv_parity_and_parent_option_order",
    );
    let session = super::settings_profiles::session(&s);
    let runtime = super::settings_profiles::Runtime::new();
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(
        AuthPathResolver::at_home(s.home()),
    ));
    let engine = AgentEngine::new(overlay, runtime);
    for agent in FIRST_PARTY_AGENTS {
        if *agent == "aw" {
            // Exact UUIDs require a live settings profile. Exercise both
            // transports through that lease below.
            continue;
        }
        for headless in [false, true] {
            let run = AgentRunOptions {
                native_session: Some(NativeSessionId::parse("exact-conversation").unwrap()),
                non_interactive: headless,
                structured_output: true,
                initial_prompt: headless.then(|| "follow-up".into()),
                ..Default::default()
            };
            let options = ResolvedContainerOptions::resolve(
                engine
                    .build_options(&session, &AgentName::new(*agent).unwrap(), &run)
                    .unwrap(),
            )
            .unwrap();
            let argv = options.agent_argv().unwrap();
            let selector = match *agent {
                "codex" => "resume",
                "opencode" | "opencode-v2" => "--session",
                "cline" => "--id",
                "antigravity" => "--conversation",
                _ => "--resume",
            };
            if *agent == "copilot" {
                assert_eq!(
                    argv.iter()
                        .filter(|s| s.as_str() == "--resume=exact-conversation")
                        .count(),
                    1
                );
            } else {
                let at = argv.iter().position(|s| s == selector).unwrap();
                assert_eq!(argv[at + 1], "exact-conversation", "{agent} {argv:?}");
            }
            assert!(!argv.iter().any(|s| s == session.id().to_string().as_str()));
            if *agent == "codex" && headless {
                let at = argv.iter().position(|s| s == "resume").unwrap();
                assert_eq!(argv[at + 2], "-");
                assert!(argv.iter().position(|s| s == "--json").unwrap() < at);
            }
            if *agent == "copilot" && headless {
                assert_eq!(&argv[argv.len() - 2..], ["-p", "follow-up"]);
            }
        }
    }
}

#[test]
fn breaking_opencode_layouts_have_distinct_profile_identity() {
    let v1 = awman::engine::agent::first_party::first_party("opencode")
        .unwrap()
        .profile_state
        .unwrap()
        .layout_key();
    let v2 = awman::engine::agent::first_party::first_party("opencode-v2")
        .unwrap()
        .profile_state
        .unwrap()
        .layout_key();
    assert_ne!(v1, v2);
}
#[test]
fn plan_reapplied_on_resume_and_conflicting_provider_selector_refused() {
    let s = crate::support::sandbox(
        "command::native_resume::plan_reapplied_on_resume_and_conflicting_provider_selector_refused",
    );
    let session = super::settings_profiles::session(&s);
    let runtime = super::settings_profiles::Runtime::new();
    let engine = AgentEngine::new(
        Arc::new(OverlayEngine::with_auth_resolver(
            AuthPathResolver::at_home(s.home()),
        )),
        runtime,
    );
    let run = AgentRunOptions {
        native_session: Some(NativeSessionId::parse("exact").unwrap()),
        non_interactive: true,
        plan: Some(PlanMode::Enabled),
        ..Default::default()
    };
    let resolved = ResolvedContainerOptions::resolve(
        engine
            .build_options(&session, &AgentName::new("codex").unwrap(), &run)
            .unwrap(),
    )
    .unwrap();
    let argv = resolved.agent_argv().unwrap();
    assert!(argv.windows(2).any(|w| w == ["--sandbox", "read-only"]));
    assert!(argv.windows(2).any(|w| w == ["resume", "exact"]));
    let conflict = AgentRunOptions {
        agent_flags: Some(vec!["--resume=other".into()]),
        ..run
    };
    assert!(engine
        .build_options(&session, &AgentName::new("codex").unwrap(), &conflict)
        .is_err());

    for (agent, selector) in [
        ("aw", "--resume=other"),
        ("claude", "-r"),
        ("claude", "-c"),
        ("opencode", "-s"),
        ("opencode-v2", "-c"),
        ("copilot", "--continue=latest"),
        ("claude", "--fork-session"),
    ] {
        let conflict = AgentRunOptions {
            native_session: Some(NativeSessionId::parse("exact").unwrap()),
            agent_flags: Some(vec![selector.into()]),
            ..Default::default()
        };
        assert!(
            engine
                .build_options(&session, &AgentName::new(agent).unwrap(), &conflict)
                .is_err(),
            "{agent} accepted conflicting selector {selector}"
        );
    }
}
#[test]
fn translators_preserve_native_identity_and_never_promote_partial_to_native_completion() {
    use awman::{
        data::agent_output_format::AgentOutputFormat as F,
        engine::agent_output::{translator_for, OutputStream},
    };
    for (format, init, done) in [
        (
            F::ClaudeStreamJson,
            r#"{"type":"system","subtype":"init","session_id":"exact"}"#,
            r#"{"type":"result","result":"done"}"#,
        ),
        (
            F::CodexJson,
            r#"{"type":"thread.started","thread_id":"exact"}"#,
            r#"{"type":"turn.completed"}"#,
        ),
        (
            F::CursorStreamJson,
            r#"{"type":"system","subtype":"init","session_id":"exact"}"#,
            r#"{"type":"result","result":"done"}"#,
        ),
        (
            F::OpenCodeJson,
            r#"{"type":"step_start","sessionID":"exact"}"#,
            r#"{"type":"step_finish","part":{"reason":"stop"}}"#,
        ),
        (
            F::OpenCodeV2Json,
            r#"{"type":"step_start","sessionID":"exact"}"#,
            r#"{"type":"step_finish","part":{"reason":"stop"}}"#,
        ),
        (
            F::CopilotJson,
            r#"{"type":"session.start","data":{"sessionId":"exact"}}"#,
            r#"{"type":"session.idle"}"#,
        ),
        (
            F::ClineJson,
            r#"{"type":"task_started","taskId":"exact"}"#,
            r#"{"type":"task_completed"}"#,
        ),
        (
            F::AntigravityStreamJson,
            r#"{"type":"init","conversation_id":"exact"}"#,
            r#"{"type":"result","result":"done"}"#,
        ),
    ] {
        let mut translator = translator_for(format);
        translator.feed_line(OutputStream::Stdout, init);
        assert_eq!(
            translator.native_observation().identity.unwrap().as_str(),
            "exact"
        );
        translator.finish();
        assert!(!translator.native_observation().completed);
        translator.feed_line(OutputStream::Stdout, done);
        assert!(translator.native_observation().completed, "{format:?}");
    }
}

#[tokio::test]
async fn native_stream_requires_exact_first_identity_across_split_frames() {
    use awman::engine::{
        agent_output::{
            native_observation::{with_native_observation, NativeStream},
            AgentOutputFormat,
        },
        agent_runtime::frontend::{AgentFrontend, AgentIo, AgentProgress, AgentStatus},
    };
    struct Frontend(Option<AgentIo>);
    impl awman::data::message::UserMessageSink for Frontend {
        fn write_message(&mut self, _: awman::data::message::UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    #[async_trait::async_trait]
    impl AgentFrontend for Frontend {
        fn report_status(&mut self, _: AgentStatus) {}
        fn report_progress(&mut self, _: AgentProgress) {}
        fn take_io(&mut self) -> AgentIo {
            self.0.take().unwrap()
        }
    }
    for returned in [Some("exact"), Some("prefix-exact"), None] {
        let (stdout, mut output) = tokio::sync::mpsc::unbounded_channel();
        let (stderr, _) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let io = AgentIo {
            stdout,
            stderr,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        };
        let stream = NativeStream::new(Some(NativeSessionId::parse("exact").unwrap()));
        let mut frontend = with_native_observation(
            Box::new(Frontend(Some(io))),
            AgentOutputFormat::CodexJson,
            stream.clone(),
        );
        let io = frontend.take_io();
        if let Some(id) = returned {
            let frame = format!("{{\"type\":\"thread.started\",\"thread_id\":\"{id}\"}}\n");
            io.stdout.send(frame.as_bytes()[..10].to_vec()).unwrap();
            io.stdout.send(frame.as_bytes()[10..].to_vec()).unwrap();
        }
        io.stdout.send(b"{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"answer\"}}\n{\"type\":\"turn.completed\"}\n".to_vec()).unwrap();
        drop(io);
        drop(frontend);
        let mut received = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(bytes) = output.recv().await {
                received.extend(bytes)
            }
        })
        .await
        .unwrap();
        assert_eq!(stream.exact_resume_confirmed(), returned == Some("exact"));
        if returned == Some("exact") {
            assert!(stream.complete());
            assert!(String::from_utf8(received).unwrap().contains("answer"));
        } else {
            assert!(received.is_empty());
        }
    }
}

#[tokio::test]
#[cfg(unix)] // settings profiles are unix-only
async fn profile_plan_patches_both_private_opencode_settings_files() {
    use awman::{
        command::commands::launch_policy::settings_profile::{enter, ProfileRequest},
        data::fs::{agent_profiles::TurnStateAtExit, private_files::create_private_dir},
        engine::agent::first_party::first_party,
    };
    let s = TestSandbox::new();
    let session = super::settings_profiles::session(&s);
    let runtime = super::settings_profiles::Runtime::new();
    create_private_dir(&s.home().join(".config/opencode")).unwrap();
    for file in ["opencode.json", "opencode.jsonc"] {
        std::fs::write(
            s.home().join(".config/opencode").join(file),
            r#"{"model":"selected","default_agent":"build","permission":{"bash":"deny"}}"#,
        )
        .unwrap();
    }
    let agent = AgentName::new("opencode-v2").unwrap();
    let run = AgentRunOptions {
        plan: Some(PlanMode::Enabled),
        ..Default::default()
    };
    let p = enter(
        &session,
        &agent,
        &ProfileRequest::parse(Some("review"), None).unwrap(),
        &run,
        &first_party("opencode-v2").unwrap(),
        runtime.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    let run = AgentRunOptions {
        profile_state: Some(p.run_state()),
        ..run
    };
    let engine = AgentEngine::new(
        Arc::new(OverlayEngine::with_auth_resolver(
            AuthPathResolver::at_home(s.home()),
        )),
        runtime.clone(),
    );
    engine.build_options(&session, &agent, &run).unwrap();
    for file in ["opencode.json", "opencode.jsonc"] {
        let value: serde_json::Value = serde_json::from_slice(
            &std::fs::read(p.run_state().run_dir.join(".config/opencode").join(file)).unwrap(),
        )
        .unwrap();
        assert_eq!(value["default_agent"], "plan");
        assert_eq!(value["permission"]["bash"], "deny");
    }
    p.leave(runtime, TurnStateAtExit::Unknown).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn aw_fresh_container_resumes_owned_uuid_using_recorded_settings() {
    use awman::{
        command::commands::launch_policy::settings_profile::{enter, ProfileRequest},
        data::fs::{agent_profiles::TurnStateAtExit, private_files::create_private_dir},
        engine::agent::first_party::first_party,
    };
    use std::fs;
    const ID: &str = "0193f3c2-0000-7000-8000-00000000000a";
    let s = TestSandbox::new();
    let session = super::settings_profiles::session(&s);
    let runtime = super::settings_profiles::Runtime::new();
    *runtime.home.lock().unwrap() = "/home/awman".into();
    let engine = AgentEngine::new(
        Arc::new(OverlayEngine::with_auth_resolver(
            AuthPathResolver::at_home(s.home()),
        )),
        runtime.clone(),
    );
    let agent = AgentName::new("aw").unwrap();
    let def = first_party("aw").unwrap();
    let config = s.home().join(".aw/manifests");
    create_private_dir(&config).unwrap();
    let manifest = config.join("team.toml");
    fs::write(&manifest, "[aw]\nmanifest=1\n").unwrap();
    let mut launch = AgentRunOptions {
        agent_flags: Some(vec![
            "-m".into(),
            "/home/awman/.aw/manifests/team.toml".into(),
        ]),
        ..Default::default()
    };
    let first = enter(
        &session,
        &agent,
        &ProfileRequest::parse(Some("review"), None).unwrap(),
        &launch,
        &def,
        runtime.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    launch.profile_state = Some(first.run_state());
    super::aw_manifest::approve(&engine, &session, &mut launch);
    let options = engine
        .resolve_agent_options(&session, &agent, &launch, &Default::default())
        .unwrap();
    let state = options
        .overlays
        .iter()
        .find(|o| o.container_path.ends_with(".local/state/aw"))
        .unwrap()
        .host_path
        .clone();
    let fake_session = state.join("sessions").join(ID);
    create_private_dir(&fake_session).unwrap();
    let mut value:serde_json::Value=serde_json::from_str(include_str!("../../fixtures/aw/sessions/state/sessions/0193f3c2-0000-7000-8000-00000000000a/session.json")).unwrap();
    value["manifest"] = serde_json::json!({"name":"team","path":"/home/awman/.aw/manifests/team.toml","chosen":true});
    fs::write(fake_session.join("session.json"), value.to_string()).unwrap();
    fs::write(fake_session.join("conversation.jsonl"),include_bytes!("../../fixtures/aw/sessions/state/sessions/0193f3c2-0000-7000-8000-00000000000a/conversation.jsonl")).unwrap();
    create_private_dir(&fake_session.join("hooks/gate")).unwrap();
    fs::write(fake_session.join("hooks/gate/always-by-origin"), "[]").unwrap();
    drop(options);
    let published = first
        .leave(runtime.clone(), TurnStateAtExit::Complete)
        .await
        .unwrap();
    assert_eq!(
        published.native_sessions.len(),
        1,
        "{:?}",
        published.cleanup
    );
    assert!(!state.exists());
    fs::write(&manifest, "[aw]\nmanifest=1\n# fresh host setup").unwrap();
    fs::write(s.work().join("aw.toml"), "invalid decoy").unwrap();
    for bad in ["last", &ID[..7], "0193f3c2-0000-7000-8000-000000000099"] {
        assert!(enter(
            &session,
            &agent,
            &ProfileRequest::parse(Some("review"), Some(bad)).unwrap(),
            &Default::default(),
            &def,
            runtime.clone()
        )
        .await
        .is_err());
    }
    for headless in [false, true] {
        let mut run = AgentRunOptions {
            native_session: Some(NativeSessionId::parse(ID).unwrap()),
            non_interactive: headless,
            initial_prompt: headless.then(|| "follow up".into()),
            ..Default::default()
        };
        let p = enter(
            &session,
            &agent,
            &ProfileRequest::parse(Some("review"), Some(ID)).unwrap(),
            &run,
            &def,
            runtime.clone(),
        )
        .await
        .unwrap()
        .unwrap();
        run.profile_state = Some(p.run_state());
        let mut conflict = run.clone();
        conflict.agent_flags = Some(vec!["--manifest=/workspace/aw.toml".into()]);
        assert!(engine.inspect_aw(&session, &agent, &conflict).is_err());
        let mut moved = run.clone();
        moved.agent_flags = Some(vec!["--state-dir=/workspace/escape".into()]);
        assert!(engine.inspect_aw(&session, &agent, &moved).is_err());
        moved.agent_flags = None;
        for name in ["AW_STATE_DIR", "AW_DATA_DIR"] {
            moved.env_passthrough = Some(vec![name.into()]);
            let error = engine.inspect_aw(&session, &agent, &moved).err().unwrap();
            assert_eq!(error.code(), "agent_mode_conflict");
            assert!(error.to_string().contains(name), "{error}");
        }
        // The record is the guest's word: only this launch's own mounts and
        // guest home say which manifest it may name.
        let record = run
            .profile_state
            .as_ref()
            .unwrap()
            .run_dir
            .join(format!(".local/state/aw/sessions/{ID}/session.json"));
        let sound = fs::read_to_string(&record).unwrap();
        for path in [
            "/Users/someone/.ssh/aw.toml",
            "/root/.aw/manifests/team.toml",
        ] {
            let forged = sound.replace("/home/awman/.aw/manifests/team.toml", path);
            assert_ne!(forged, sound);
            fs::write(&record, forged).unwrap();
            let error = engine.inspect_aw(&session, &agent, &run).err().unwrap();
            assert!(
                error.to_string().contains("outside this launch's mounts"),
                "{error}"
            );
        }
        fs::write(&record, sound).unwrap();
        fs::remove_file(&manifest).unwrap();
        let missing = engine.inspect_aw(&session, &agent, &run).err().unwrap();
        assert!(matches!(
            missing,
            awman::engine::error::EngineError::NativeResumeUnsupported { .. }
        ));
        fs::write(
            &manifest,
            r#"[aw]
manifest=1
paths={state="/workspace/history"}"#,
        )
        .unwrap();
        assert!(engine.inspect_aw(&session, &agent, &run).is_err());
        fs::write(&manifest, "[aw]\nmanifest=1\n# fresh host setup").unwrap();
        super::aw_manifest::approve(&engine, &session, &mut run);
        let opts = engine
            .resolve_agent_options(&session, &agent, &run, &Default::default())
            .unwrap();
        let mount = |suffix: &str| {
            opts.overlays
                .iter()
                .find(|m| m.container_path.ends_with(suffix))
                .unwrap()
                .host_path
                .clone()
        };
        assert!(fs::read_to_string(mount(".aw").join("manifests/team.toml"))
            .unwrap()
            .contains("fresh host setup"));
        let resumed = mount(".local/state/aw").join("sessions").join(ID);
        assert_ne!(resumed, fake_session);
        assert!(resumed.join("conversation.jsonl").is_file());
        assert!(!resumed.join("hooks").exists());
        assert!(fs::read_to_string(resumed.join("session.json"))
            .unwrap()
            .contains("\"chosen\":false"));
        assert!(!opts.env_literal.iter().any(|v| v.key == "AW_MANIFEST"));
        let argv = opts.agent_argv().unwrap();
        // aw refuses a resume without a selector (AW0152), so the recorded
        // manifest is named explicitly, as for a new session.
        assert_eq!(&argv[..3], ["aw", "--resume", ID]);
        let selector = ["-m", "/home/awman/.aw/manifests/team.toml"];
        if headless {
            assert_eq!(&argv[3..5], selector);
            assert_eq!(&argv[5..], ["-p", "follow up"])
        } else {
            assert_eq!(&argv[3..], selector)
        }
        drop(opts);
        p.leave(runtime.clone(), TurnStateAtExit::Complete)
            .await
            .unwrap();
    }
}
