//! A real daemon process, killed with SIGKILL at each point of a command and
//! started again on what it left. However often that happens, no command runs a
//! second time unless its caller asked for it, no step that finished runs
//! again, nothing starts beside an old container, and no secret stays on disk.
//!
//! Each point is reached by holding the one call that marks it: of the fake
//! `docker`, of awman's Git, or of a push at the remote. Then the daemon is
//! killed. Two states lie between two writes of awman, where nothing can be
//! held. There the daemon is killed just before them, and the next write is
//! made with awman's own code; those tests are marked CONSTRUCTED.
#![cfg(unix)]
mod logins;
mod owners;
mod pushes;
mod same_pid;
mod secrets;
mod world;

use serde_json::{json, Value};
use world::*;

/// What was sent, and so what a restart may do with it.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    LeasedPrompt,
    LeasedWorkflow,
    Prompt,
    PromptToRerun,
    Workflow,
}
use Kind::*;

impl Kind {
    fn epoch(self) -> Option<u64> {
        [LeasedPrompt, LeasedWorkflow].contains(&self).then_some(1)
    }
    fn is_workflow(self) -> bool {
        [LeasedWorkflow, Workflow].contains(&self)
    }
    fn goes_on(self) -> bool {
        [PromptToRerun, Workflow].contains(&self)
    }

    /// The status and the failure code after a kill in the middle of it.
    fn outcome(self) -> (&'static str, Option<&'static str>) {
        match self {
            LeasedPrompt | LeasedWorkflow => ("cancelled", Some("daemon_restarted")),
            Prompt => ("error", Some("execution_lost")),
            PromptToRerun | Workflow => DONE,
        }
    }

    fn body(self, session: &str, workflow: &str) -> Value {
        let mut body = prompt(session, self.epoch());
        if self.is_workflow() {
            body["subcommand"] = json!("exec workflow");
            body["args"] = json!([workflow, "--agent", "claude"]);
        }
        if self == PromptToRerun {
            body["on_restart"] = json!("rerun");
        }
        body
    }
}

const DONE: (&str, Option<&str>) = ("done", None);

fn prompt(session: &str, epoch: Option<u64>) -> Value {
    let mut body = json!({"session_id": session, "subcommand": "exec prompt",
        "args": ["--agent", "claude", "say hello"]});
    if let Some(epoch) = epoch {
        body["lease_epoch"] = json!(epoch);
    }
    body
}

fn assert_ended(value: &Value, (status, code): (&str, Option<&str>)) {
    let seen = value["result"]["failure"]["code"].as_str();
    assert_eq!(
        (value["status"].as_str(), seen),
        (Some(status), code),
        "{value}"
    );
}

/// The command under test.
struct Target {
    kind: Kind,
    session: String,
    command: String,
}

impl Target {
    async fn submit(w: &World, kind: Kind, session: String, workflow: &str) -> Self {
        let command = w.submit(&kind.body(&session, workflow)).await;
        Self {
            kind,
            session,
            command,
        }
    }

    async fn local(w: &World, kind: Kind) -> Self {
        let session = w.session(kind.epoch(), json!({})).await;
        Self::submit(w, kind, session, "steps.toml").await
    }

    /// How often each of its prompts was given to an agent.
    fn launches(&self, w: &World) -> Vec<usize> {
        let launches = w.launches(&self.command);
        let prompts: &[&str] = if self.kind.is_workflow() {
            &[FIRST, SECOND]
        } else {
            &["say hello"]
        };
        let given = |prompt: &&str| {
            let with = |stdin: &[u8]| String::from_utf8_lossy(stdin).contains(prompt);
            launches.iter().filter(|(_, run)| with(&run.stdin)).count()
        };
        let counts: Vec<usize> = prompts.iter().map(given).collect();
        assert_eq!(
            counts.iter().sum::<usize>(),
            launches.len(),
            "{launches:#?}"
        );
        counts
    }

    /// Its last agent, which runs. A workflow's first step has finished.
    async fn last_agent(&self, w: &World) -> Agent {
        let first = w.agent(&self.command, 1).await;
        if !self.kind.is_workflow() {
            return first;
        }
        w.docker.release_call(&first.run);
        let last = w.agent(&self.command, 2).await;
        assert_eq!(self.launches(w), [1, 1]);
        last
    }

    /// awman has started again, and the runtime does not confirm yet that the
    /// command's containers are gone: nothing was launched, and nothing can be.
    async fn assert_waits(
        &self,
        w: &World,
        container: Option<&str>,
        launched: &[usize],
    ) -> Option<String> {
        let value = w
            .until(
                &self.command,
                "its containers are not confirmed gone",
                |v| v["cleanup_status"] == "pending",
            )
            .await;
        if self.kind.goes_on() {
            assert_eq!(value["status"], "queued", "{value}");
        } else {
            assert_ended(&value, self.kind.outcome());
        }
        let next = prompt(&self.session, self.kind.epoch());
        let waiting = if let Some(container) = container {
            // The runtime says that it removed it, and lists it again.
            let waiting = w.submit(&next).await;
            w.removed(container, 3).await;
            assert_eq!(w.view(&waiting).await["status"], "queued");
            assert!(w.launches(&waiting).is_empty());
            Some(waiting)
        } else {
            // One try has failed for sure when the next one begins.
            w.looked_for(&self.command, 2).await;
            let refused = w.ask("POST", COMMANDS, Some(next)).await;
            assert_eq!(code(&refused), (409, "session_cleanup_pending"));
            None
        };
        assert_eq!(
            self.launches(w),
            launched,
            "launched beside its old container"
        );
        waiting
    }

    /// Kill awman in the middle of the command, and again while it recovers.
    /// `container` still runs. `let_go` ends what was held for the first kill.
    async fn interrupt(&self, w: &mut World, container: Option<&str>, let_go: impl FnOnce(&World)) {
        let launched = self.launches(w);
        w.crash();
        let_go(w);
        w.agents_finish();
        match container {
            Some(container) => w.list(container),
            None => w.answers(false),
        }
        w.boot().await;
        let first = self.assert_waits(w, container, &launched).await;
        w.crash_and_boot().await;
        let second = self.assert_waits(w, container, &launched).await;
        let free = w.docker.calls().len();
        match container {
            Some(container) => w.unlist(container),
            None => w.answers(true),
        }
        let value = w.settled(&self.command).await;
        assert!(!w.has_survivors(), "a runtime client outlived its command");
        assert_ended(&value, self.kind.outcome());
        let again = w.launches(&self.command);
        let early = again.iter().filter(|(at, _)| *at < free).count();
        assert_eq!(early, launched.iter().sum::<usize>());
        let mut expected = launched;
        match self.kind {
            // Exactly once more.
            PromptToRerun => expected[0] += 1,
            // What had not finished, once more.
            Workflow if container.is_some() => expected[1] += 1,
            Workflow => expected = vec![1, 1],
            _ => {}
        }
        assert_eq!(self.launches(w), expected);
        assert_eq!(value["attempt"], if self.kind.goes_on() { 2 } else { 1 });
        for waited in [first, second].iter().flatten() {
            assert_ended(&w.settled(waited).await, DONE);
            let launches = w.launches(waited);
            assert!(launches.len() == 1 && launches[0].0 >= free);
        }
    }

    /// The end of the command stands: its session works, also after another
    /// kill, and nothing of the command is ever started or told again.
    async fn is_over(&self, w: &mut World) {
        let launched = self.launches(w);
        let ended = w.settled(&self.command).await;
        for killed in [false, true] {
            if killed {
                w.crash_and_boot().await;
            }
            let next = prompt(&self.session, self.kind.epoch());
            let next = w.submit_when_free(&next).await;
            assert_ended(&w.settled(&next).await, DONE);
            assert_eq!(w.launches(&next).len(), 1);
            assert_eq!(w.settled(&self.command).await, ended);
            assert_eq!(self.launches(w), launched);
            assert_eq!(w.terminal_events(&self.session, &self.command), 1);
        }
    }
}

/// The command waits behind another one, which runs.
async fn queued(w: &mut World, kind: Kind) -> Target {
    w.agents_wait();
    let before = if kind.epoch().is_some() {
        LeasedPrompt
    } else {
        Prompt
    };
    let first = Target::local(w, before).await;
    let agent = first.last_agent(w).await;
    let session = first.session.clone();
    let target = Target::submit(w, kind, session, "steps.toml").await;
    assert_eq!(w.view(&target.command).await["status"], "queued");
    w.crash();
    w.agents_finish();
    w.list(&agent.container);
    for _ in 0..2 {
        w.boot().await;
        first.assert_waits(w, Some(&agent.container), &[1]).await;
        let value = w.view(&target.command).await;
        assert_eq!(value["status"], "queued", "{value}");
        assert_eq!(target.launches(w).iter().sum::<usize>(), 0);
        w.crash();
    }
    w.boot().await;
    w.unlist(&agent.container);
    assert_ended(&w.settled(&first.command).await, before.outcome());
    // It never ran, so it runs now: once.
    let value = w.settled(&target.command).await;
    assert_ended(&value, DONE);
    assert_eq!(value["attempt"], 1);
    assert!(target.launches(w).iter().all(|count| *count == 1));
    let launched = w.launches(&target.command)[0].0;
    assert!(launched >= w.gone_after(&agent.container));
    assert_eq!(first.launches(w), [1]);
    target
}

/// It is claimed, and the first answer of the runtime is still to come.
async fn before_its_launch(w: &mut World, kind: Kind) -> Target {
    let session = w.session(kind.epoch(), json!({})).await;
    w.docker.on(&["image", "inspect"]).hold_until_released();
    let target = Target::submit(w, kind, session, "steps.toml").await;
    let held = w.held("image").await;
    assert_eq!(w.view(&target.command).await["status"], "running");
    let let_go = |w: &World| {
        let missing = w.docker.on(&["image", "inspect"]);
        missing.stderr("No such image\n").exit(1);
        w.docker.release_call(&held);
    };
    target.interrupt(w, None, let_go).await;
    target
}

/// The same in a remote session, where the workflow needs no worktree.
async fn while_its_agent_runs_in_a_clone(w: &mut World, kind: Kind) -> Target {
    w.agents_wait();
    let session = w.session(kind.epoch(), w.pushed()).await;
    let target = Target::submit(w, kind, session, "steps.toml").await;
    interrupted_agent(w, &target).await;
    target
}

/// `docker run` is under way. It outlives awman, and so does its container.
async fn while_its_agent_runs(w: &mut World, kind: Kind) -> Target {
    w.agents_wait();
    let target = Target::local(w, kind).await;
    interrupted_agent(w, &target).await;
    target
}

async fn interrupted_agent(w: &mut World, target: &Target) {
    let agent = target.last_agent(w).await;
    let container = Some(agent.container.as_str());
    target
        .interrupt(w, container, |w| {
            assert!(w.has_survivors(), "`docker run` was to outlive awman");
        })
        .await;
}

/// Its last agent has exited, and awman is looking at the result.
async fn at_its_result(w: &mut World, kind: Kind) -> Target {
    w.agents_wait();
    let target = Target::local(w, kind).await;
    let agent = target.last_agent(w).await;
    w.hold_results();
    w.docker.release_call(&agent.run);
    w.wait_for_result();
    target
}

async fn before_its_end_is_recorded(w: &mut World, kind: Kind) -> Target {
    let target = at_its_result(w, kind).await;
    target.interrupt(w, None, World::release_results).await;
    target
}

/// CONSTRUCTED: its end was fixed against the end of a lease, and is not
/// written yet. So nobody knows what it was.
async fn with_an_end_fixed_but_not_written(w: &mut World, kind: Kind) -> Target {
    let target = at_its_result(w, kind).await;
    let seal = |w: &World| {
        w.release_results();
        let id = target.command.parse().unwrap();
        assert_eq!(w.store().seal_completion(&id).unwrap(), None);
    };
    target.interrupt(w, None, seal).await;
    target
}

/// Its end is in its file and not in its row.
async fn recorded(w: &mut World, kind: Kind) -> Target {
    w.agents_wait();
    let target = Target::local(w, kind).await;
    let agent = target.last_agent(w).await;
    w.refuse_final_rows(true);
    w.docker.release_call(&agent.run);
    let file = w.paths();
    let file = file.command_completion_path(&target.session, &target.command);
    awman_test_support::wait_for("its end is recorded", PATIENCE, || {
        file.exists().then_some(())
    });
    w.crash();
    w.refuse_final_rows(false);
    w.agents_finish();
    target
}

/// What it recorded about its end stands, whatever its kind.
async fn keeps_its_end(w: &mut World, target: &Target) {
    let launched = target.launches(w);
    for _ in 0..2 {
        w.boot().await;
        w.crash();
    }
    w.boot().await;
    let value = w.settled(&target.command).await;
    assert_ended(&value, DONE);
    assert_eq!(value["attempt"], 1);
    assert_eq!(target.launches(w), launched);
}

async fn before_its_row_is_written(w: &mut World, kind: Kind) -> Target {
    let target = recorded(w, kind).await;
    let row = w.store().get_command(&target.command).unwrap().unwrap();
    assert_eq!(row.status.as_str(), "running");
    keeps_its_end(w, &target).await;
    target
}

/// CONSTRUCTED: its row is written, and nobody was told yet.
async fn before_its_end_is_published(w: &mut World, kind: Kind) -> Target {
    let target = recorded(w, kind).await;
    let (session, command) = (&target.session, &target.command);
    let end = w.paths().read_command_completion(session, command).unwrap();
    let written = w.store().finalize_running_command(command, &end.unwrap());
    assert!(written.unwrap());
    assert_eq!(w.terminal_events(session, command), 0);
    keeps_its_end(w, &target).await;
    target
}

/// Its agent is done, and the remote has its push and does not answer yet.
async fn during_its_push(w: &mut World, kind: Kind) -> Target {
    let session = w.session(kind.epoch(), w.pushed()).await;
    w.hold_pushes();
    let target = Target::submit(w, kind, session, "steps.toml").await;
    w.wait_for_push();
    target.interrupt(w, None, World::release_pushes).await;
    target
}

/// It was cancelled, its agent is gone, and its teardown runs. awman is killed
/// there. Returns the teardown's container too, which still runs.
async fn killed_in_its_teardown(w: &mut World, kind: Kind) -> (Target, String) {
    w.agents_wait();
    w.docker.on(&["exec"]).hold_until_released();
    let session = w.session(kind.epoch(), json!({})).await;
    let target = Target::submit(w, kind, session, "teardown.toml").await;
    let agent = target.last_agent(w).await;
    let cancel = format!("{COMMANDS}/{}/cancel", target.command);
    assert_eq!(w.ask("POST", &cancel, None).await.0, 202);
    w.removed(&agent.container, 1).await;
    w.docker.release_call(&agent.run);
    let step = w.held("exec").await;
    assert_eq!(w.teardowns().len(), 1);
    let calls = w.docker.calls();
    let mut phases = calls
        .iter()
        .filter(|call| call.argv.starts_with(&["run".into(), "-d".into()]));
    let phase = name_of(phases.next_back().unwrap()).to_owned();

    w.crash();
    w.docker.on(&["exec"]).stdout("phase step finished\n");
    w.docker.release_call(&step);
    w.agents_finish();
    w.list(&phase);
    (target, phase)
}

async fn during_its_teardown(w: &mut World, kind: Kind) -> Target {
    let (target, phase) = killed_in_its_teardown(w, kind).await;
    for _ in 0..2 {
        w.boot().await;
        w.removed(&phase, 1).await;
        let value = w.view(&target.command).await;
        assert_ended(&value, ("cancelled", Some("cancelled")));
        assert_eq!(value["cleanup_status"], "pending", "{value}");
        assert_eq!(w.teardowns().len(), 1, "it tore down beside a container");
        w.crash();
    }
    w.boot().await;
    w.unlist(&phase);
    let value = w.settled(&target.command).await;
    assert_ended(&value, ("cancelled", Some("cancelled")));
    // The interrupted teardown runs once more, and no step does.
    let teardowns = w.teardowns();
    assert_eq!(teardowns.len(), 2);
    assert!(teardowns[1] >= w.gone_after(&phase));
    assert_eq!(target.launches(w), [1, 1]);
    target
}

macro_rules! kill {
    ($($point:ident: $($test:ident = $kind:ident),+;)+) => {$(
        mod $point {
            use super::{Kind, World};
            $(#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $test() {
                let id = concat!("daemon::kill_points::", stringify!($point), "::", stringify!($test));
                let mut w = World::start(id, None).await;
                let target = super::$point(&mut w, Kind::$kind).await;
                target.is_over(&mut w).await;
                w.finish().await;
            })+
        }
    )+};
}

kill! {
    queued: leased_prompt = LeasedPrompt, prompt = Prompt, prompt_to_rerun = PromptToRerun,
        workflow = Workflow;
    before_its_launch: leased_prompt = LeasedPrompt, prompt = Prompt,
        prompt_to_rerun = PromptToRerun, workflow = Workflow, leased_workflow = LeasedWorkflow;
    while_its_agent_runs: leased_prompt = LeasedPrompt, prompt = Prompt,
        prompt_to_rerun = PromptToRerun, workflow = Workflow, leased_workflow = LeasedWorkflow;
    while_its_agent_runs_in_a_clone: prompt_to_rerun = PromptToRerun, workflow = Workflow,
        leased_workflow = LeasedWorkflow;
    before_its_end_is_recorded: leased_prompt = LeasedPrompt, prompt = Prompt,
        prompt_to_rerun = PromptToRerun, workflow = Workflow, leased_workflow = LeasedWorkflow;
    with_an_end_fixed_but_not_written: leased_prompt = LeasedPrompt,
        prompt_to_rerun = PromptToRerun;
    before_its_row_is_written: leased_prompt = LeasedPrompt, prompt = Prompt,
        prompt_to_rerun = PromptToRerun, workflow = Workflow;
    before_its_end_is_published: leased_prompt = LeasedPrompt, prompt = Prompt,
        prompt_to_rerun = PromptToRerun, workflow = Workflow;
    during_its_push: leased_prompt = LeasedPrompt, prompt = Prompt,
        prompt_to_rerun = PromptToRerun, workflow = Workflow, leased_workflow = LeasedWorkflow;
    during_its_teardown: workflow = Workflow, leased_workflow = LeasedWorkflow;
}
