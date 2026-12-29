//! What an agent prints of its login file is hidden in the API and in every
//! file of awman, while it runs, after a kill and on a second attach.
use super::*;
use crate::engine::container::attached_output;
use crate::security::login_values::{Login, LOGINS, TOKEN};
use crate::support::no_secrets::assert_absent;

/// The launch's list of login files, as its container has it.
fn label(run: &awman_test_support::fakes::Call) -> &str {
    let mut args = run.argv.iter();
    args.find_map(|arg| arg.strip_prefix("awman.output-secret-files="))
        .expect("a list of login files")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_printed_login_is_hidden_by_the_daemon_and_after_its_kill() {
    let id =
        "daemon::kill_points::logins::a_printed_login_is_hidden_by_the_daemon_and_after_its_kill";
    let mut w = World::start(id, None).await;
    let config = json!({"runtime": {"kind": "docker"},
        "daemon": {"features": {"engine": {"enabled": true}, "squad": {"envPersistence": "none"},
            "worker": {"enabled": true, "push": {"workDirs": {"allow": [&w.seed]}}}}}});
    // Refresh stays on, so that Claude gets its login as a file too.
    let path = awman::data::config::file::global_config_path(&crate::support::env_snapshot(&w.s));
    std::fs::write(path.unwrap(), config.to_string()).unwrap();
    w.crash_and_boot().await;
    // awman's own look into the image is no agent.
    w.docker.on(&["run", "--rm", "--network", "none"]);
    // One file of each agent is enough here. The daemon would ask the system's
    // own store for the others.
    let mut agents = std::collections::BTreeSet::new();
    let once = |login: &&Login| !login.kept_in_store() && agents.insert(login.agent);
    for login in LOGINS.iter().filter(once) {
        login.log_in(&w.s);
        // More than awman buffers before it writes to its log.
        let printed = format!("{}\n", login.printed()).repeat(500);
        let run = w.docker.on(&["run", "--rm"]).read_stdin();
        run.stdout(&printed).stderr(&printed).hold_after_output();
        let session = w.session(None, json!({})).await;
        let mut body = prompt(&session, None);
        body["args"] = json!(["--agent", login.agent, "say hello"]);
        let command = w.submit(&body).await;
        let agent = w.agent(&command, 1).await;
        for text in
            attached_output(&w.s, &w.docker, Some(label(&agent.run)), &login.printed()).await
        {
            login.assert_hidden(&text);
        }
        let log = w.view(&command).await["log_path"].clone();
        awman_test_support::wait_for("the agent's output is logged", PATIENCE, || {
            let log = std::fs::read_to_string(log.as_str().unwrap()).unwrap();
            log.contains(&login.seen()).then_some(())
        });
        assert_absent(&w.s.awman_home(), &[TOKEN]);
        w.crash();
        w.docker.release_call(&agent.run);
        w.boot().await;
        let ended = w.settled(&command).await;
        assert_ended(&ended, ("error", Some("execution_lost")));
        let events = w.paths().read_command_events_raw(&session, &command);
        login.assert_hidden(&events.unwrap());
        assert!(!ended.to_string().contains(TOKEN), "{ended}");
        assert_absent(&w.s.awman_home(), &[TOKEN]);
        std::fs::remove_file(w.s.home().join(login.file)).unwrap();
    }
    w.finish().await;
}
