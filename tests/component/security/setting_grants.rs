//! An ordinary setting passed through `env()` must not damage what the agent
//! prints or saves, while a credential beside it stays hidden everywhere (#159).
use super::login_values::held_run;
use crate::command::project::journeys::World;
use crate::support::no_secrets;
use serde_json::json;
use std::time::Duration;

const SWITCH: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
const KEY: &str = "GITHUB_TOKEN";
const CANARY: &str = "synthetic-setting-grant-canary";
const ID: &str = "11111111-1111-4111-8111-111111111111";

fn world(id: &'static str) -> World {
    let mut w = World::new(id);
    let config = json!({"runtime": {"kind": "docker"}, "agents": {"auth": {"mode": "none", "refresh": {"enabled": false}}}});
    awman_test_support::fixtures::ConfigTree::new()
        .global(config)
        .write(&w.s, None);
    std::fs::write(w.api.join(".awman/Dockerfile.claude"), "FROM scratch\n").unwrap();
    w.docker
        .on(&["run", "--rm", "--network", "none"])
        .stdout("HOME=/home/awman\n");
    w.docker.on(&["info"]).stdout("daemon-a\n");
    w.docker.on(&["inspect"]).stderr("no such object\n").exit(1);
    w.s.env_mut().set(KEY, CANARY);
    w
}

/// Claude's stream for one turn. The numbers are bare, as Claude prints them.
fn turn(answer: &str, failed: bool) -> String {
    let init = json!({"type": "system", "subtype": "init", "session_id": ID});
    let result = json!({
        "type": "result", "subtype": "success", "is_error": failed, "session_id": ID,
        "num_turns": 1, "result": answer,
        "modelUsage": {"claude": {"contextWindow": 1_000_000, "maxOutputTokens": 32_000}},
    });
    format!("{init}\n{result}\n")
}

/// `exec prompt` with `variable` and the credential granted, in a settings
/// profile, which needs Claude's own final result to succeed.
fn strict(w: &World, variable: &str, extra: &[&str]) -> awman_test_support::OwnedCommand {
    let grants = format!("env({variable}),env({KEY})");
    crate::support::awman(&w.s)
        .current_dir(&w.api)
        .args(["exec", "prompt", "--headless", "--automation"])
        .args(["--agent", "claude", "--settings-profile", "review"])
        .args(["--overlay", &grants])
        .args(extra)
        .arg("say hello")
}

#[test]
fn a_short_setting_leaves_claudes_result_whole() {
    let mut w = world("security::setting_grants::a_short_setting_leaves_claudes_result_whole");
    for value in ["1", "0", "true", "false", "10", "32000", "success"] {
        w.s.env_mut().set(SWITCH, value);
        let answer = format!("OK1 {value} {CANARY}");
        w.docker.on(&["run"]).stdout(&turn(&answer, false));
        let output = strict(&w, SWITCH, &[]).run();
        let (out, err) = (output.stdout_text(), output.stderr_text());
        assert!(output.exit.success(), "{value}: {out}{err}");
        assert!(
            out.contains(&format!("OK1 {value} ***")),
            "{value}: {out}{err}"
        );
        assert!(!out.contains(CANARY) && !err.contains(CANARY));
    }
}

#[test]
fn a_short_setting_does_not_hide_that_claude_reported_a_failure() {
    let mut w = world(
        "security::setting_grants::a_short_setting_does_not_hide_that_claude_reported_a_failure",
    );
    w.s.env_mut().set("LOG_LEVEL", "error");
    w.docker.on(&["run"]).stdout(&turn("gave up", true)).exit(0);
    let output = strict(&w, "LOG_LEVEL", &[]).run();
    let (out, err) = (output.stdout_text(), output.stderr_text());
    assert!(!output.exit.success(), "{out}{err}");
    assert!(err.contains("agent_turn_failed"), "{out}{err}");
}

#[test]
fn a_short_setting_leaves_the_saved_conversation_whole() {
    let mut w =
        world("security::setting_grants::a_short_setting_leaves_the_saved_conversation_whole");
    // Part of the conversation's ID as well.
    w.s.env_mut().set("RETRIES", "11");
    let run = w.docker.on(&["run"]);
    run.stdout(&turn("done", false)).hold_after_output();
    let mut child = strict(&w, "RETRIES", &[]).spawn();
    let (call, copy) = held_run(&w);
    let work = copy.join(".claude/projects/work");
    std::fs::create_dir_all(&work).unwrap();
    let line = json!({"sessionId": ID, "count": 11, "text": CANARY}).to_string();
    std::fs::write(work.join(format!("{ID}.jsonl")), format!("{line}\n")).unwrap();
    w.docker.release_call(&call);
    let exit = child.wait(Duration::from_secs(30));
    assert!(exit.success(), "{exit:?} {}", child.stderr_so_far());
    let home = w.s.awman_home();
    no_secrets::assert_absent(&home, &[CANARY]);
    let whole = line.replace(CANARY, "***");
    assert!(!no_secrets::files_with(&home, &[&whole]).is_empty());

    w.docker.on(&["run"]).stdout(&turn("resumed", false));
    let output = strict(&w, "RETRIES", &["--agent-session", ID]).run();
    let (out, err) = (output.stdout_text(), output.stderr_text());
    assert!(output.exit.success(), "{out}{err}");
}

/// Its lines of punctuation stay readable, in the output and in the profile,
/// and each long string in it is hidden on its own, also inside a JSON string.
#[test]
fn a_pretty_printed_json_credential_hides_its_strings_and_no_punctuation() {
    let mut w = world(
        "security::setting_grants::a_pretty_printed_json_credential_hides_its_strings_and_no_punctuation",
    );
    const PART: &str = "synthetic-private-key \"quoted\" part";
    let credential = json!({"type": "service_account", "nested": {"private_key": PART}});
    let credential = serde_json::to_string_pretty(&credential).unwrap();
    w.s.env_mut().set("SERVICE_KEY", &credential);
    let settings = w.s.home().join(".claude/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    std::fs::write(settings, r#"{"permissions":{"deny":["Bash(rm *)"]}}"#).unwrap();
    let quoted = serde_json::to_string(PART).unwrap();
    let answer = format!("a {{ b }} {PART} then {quoted}");
    // The second run reads what the first one saved in the profile.
    for _ in 0..2 {
        w.docker.on(&["run"]).stdout(&turn(&answer, false));
        let output = strict(&w, "SERVICE_KEY", &[]).run();
        let (out, err) = (output.stdout_text(), output.stderr_text());
        assert!(output.exit.success(), "{out}{err}");
        assert!(out.contains(r#"a { b } *** then "***""#), "{out}{err}");
        assert!(!out.contains("synthetic-private-key"), "{out}");
    }
}

#[test]
fn plain_output_workflow_steps_and_their_setup_follow_the_same_rule() {
    let mut w = world(
        "security::setting_grants::plain_output_workflow_steps_and_their_setup_follow_the_same_rule",
    );
    w.s.env_mut().set(SWITCH, "1");
    let phase = |kind: &str| {
        format!("[[{kind}]]\ntype = 'run_shell'\ncommand = '{kind}'\noverlays = ['env({KEY})']\n")
    };
    let workflow = format!(
        "agent = 'claude'\n{}[[step]]\nname = 'only'\nprompt = 'hello'\n{}",
        phase("setup"),
        phase("teardown")
    );
    std::fs::write(w.api.join("w.toml"), workflow).unwrap();
    w.docker
        .on(&["run"])
        .stdout(&format!("DONE-1101 {CANARY}\n"));
    w.docker.on(&["run", "-d"]).stdout("phase-container\n");
    let prints = format!("PHASE-1101 {CANARY}\n");
    let grants = format!("env({SWITCH}),env({KEY})");
    for (command, last, exit) in [
        ("prompt", "say hello", 0),
        ("workflow", "w.toml", 0),
        ("workflow", "w.toml", 3),
    ] {
        let phase = w.docker.on(&["exec"]).stdout(&prints);
        drop(phase.stderr(&prints).exit(exit));
        let output = crate::support::awman(&w.s)
            .current_dir(&w.api)
            .args(["exec", command])
            .args(["--headless", "--agent", "claude", "--overlay", &grants])
            .arg(last)
            .run();
        let all = output.stdout_text() + &output.stderr_text();
        assert!(!all.contains(CANARY), "{command} {exit}: {all}");
        assert_eq!(output.exit.success(), exit == 0, "{command}: {all}");
        if exit == 0 {
            assert!(all.contains("DONE-1101 ***"), "{command}: {all}");
        }
        if command == "workflow" {
            let phases = if exit == 0 { 4 } else { 2 };
            let seen = all.matches("PHASE-1101 ***").count();
            assert!(seen >= phases, "{seen}: {all}");
        }
        no_secrets::assert_absent(&w.s.awman_home(), &[CANARY]);
        no_secrets::assert_absent(&w.api, &[CANARY]);
    }
}
