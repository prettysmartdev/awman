//! An ordinary on/off setting passed through `env()` must not damage what the
//! agent prints, while a credential beside it stays hidden (#159).
use crate::command::project::journeys::World;
use serde_json::json;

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

/// Claude's stream for one successful turn. The numbers are bare, as Claude
/// prints them.
fn turn(answer: &str) -> String {
    let init = json!({"type": "system", "subtype": "init", "session_id": ID});
    let result = json!({
        "type": "result", "subtype": "success", "is_error": false, "session_id": ID,
        "num_turns": 1, "result": answer,
        "modelUsage": {"claude": {"contextWindow": 1_000_000, "maxOutputTokens": 32_000}},
    });
    format!("{init}\n{result}\n")
}

/// `exec prompt` with `variable` and the credential granted, in a settings
/// profile, which needs Claude's own final result to succeed.
fn strict_run(w: &World, variable: &str) -> awman_test_support::Output {
    let grants = format!("env({variable}),env({KEY})");
    crate::support::awman(&w.s)
        .current_dir(&w.api)
        .args(["exec", "prompt", "--headless", "--automation"])
        .args(["--agent", "claude", "--settings-profile", "review"])
        .args(["--overlay", &grants, "say hello"])
        .run()
}

#[test]
fn an_on_off_setting_leaves_claudes_result_whole() {
    let mut w = world("security::setting_grants::an_on_off_setting_leaves_claudes_result_whole");
    for value in ["1", "0", "true", "false"] {
        w.s.env_mut().set(SWITCH, value);
        let answer = format!("OK1 0 true false {CANARY}");
        w.docker.on(&["run"]).stdout(&turn(&answer));
        let output = strict_run(&w, SWITCH);
        let (out, err) = (output.stdout_text(), output.stderr_text());
        assert!(output.exit.success(), "{value}: {out}{err}");
        assert!(out.contains("OK1 0 true false ***"), "{value}: {out}{err}");
        assert!(!out.contains(CANARY) && !err.contains(CANARY));
    }
}

/// A grant that is no on/off setting is still masked. That must not hide that
/// Claude finished when it also is one of the numbers in Claude's result.
#[test]
fn a_masked_number_does_not_hide_that_claude_finished() {
    let mut w =
        world("security::setting_grants::a_masked_number_does_not_hide_that_claude_finished");
    const LIMIT: &str = "CLAUDE_CODE_MAX_OUTPUT_TOKENS";
    w.s.env_mut().set(LIMIT, "32000");
    w.docker.on(&["run"]).stdout(&turn("limit 32000 reached"));
    let output = strict_run(&w, LIMIT);
    let (out, err) = (output.stdout_text(), output.stderr_text());
    assert!(output.exit.success(), "{out}{err}");
    assert!(out.contains("limit *** reached"), "{out}{err}");
}

#[test]
fn an_on_off_setting_leaves_plain_output_and_workflow_steps_whole() {
    let mut w = world(
        "security::setting_grants::an_on_off_setting_leaves_plain_output_and_workflow_steps_whole",
    );
    w.s.env_mut().set(SWITCH, "1");
    std::fs::write(
        w.api.join("w.toml"),
        "agent = 'claude'\n[[step]]\nname = 'only'\nprompt = 'hello'\n",
    )
    .unwrap();
    w.docker
        .on(&["run"])
        .stdout(&format!("DONE-1101 {CANARY}\n"));
    let grants = format!("env({SWITCH}),env({KEY})");
    for command in [
        ["exec", "prompt", "say hello"],
        ["exec", "workflow", "w.toml"],
    ] {
        let output = crate::support::awman(&w.s)
            .current_dir(&w.api)
            .args(&command[..2])
            .args(["--headless", "--agent", "claude", "--overlay", &grants])
            .arg(command[2])
            .run();
        let (out, err) = (output.stdout_text(), output.stderr_text());
        assert!(output.exit.success(), "{command:?}: {out}{err}");
        assert!(out.contains("DONE-1101 ***"), "{command:?}: {out}{err}");
    }
}
