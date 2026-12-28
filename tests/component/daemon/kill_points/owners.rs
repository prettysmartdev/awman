//! The lease of a session ends while its command runs: nothing of the next
//! owner starts before every container of the last one is confirmed gone, also
//! when awman is killed in between.
use super::*;

/// Epoch 1's last agent runs, and its container can't be removed. `end` ends
/// the lease. awman is killed while it kills the container, and once more
/// while it goes on with that. The session is epoch 2's then.
async fn killed_while_it_ends(id: &'static str, kind: Kind, failure: &str, expires: bool) {
    let mut w = World::start(id, None).await;
    w.agents_wait();
    let session = w.session(Some(1), json!({})).await;
    let old = Target::submit(&w, kind, session.clone(), "teardown.toml").await;
    let agent = old.last_agent(&w).await;
    let launched = old.launches(&w);
    w.keep(&agent.container);
    w.docker
        .on(&["rm"])
        .ending_with(&[&agent.container])
        .hold_until_released();
    let answer = if expires {
        w.claim(&session, 1, 2_000).await
    } else {
        w.claim(&session, 2, LONG).await
    };
    assert_eq!(answer.0, 200, "{}", answer.1);
    let kill = w.held("rm").await;
    w.crash();
    w.docker.release_call(&kill);
    w.keep(&agent.container);
    w.agents_finish();

    let mut waiting = vec![];
    for _ in 0..2 {
        w.boot().await;
        w.removed(&agent.container, 1).await;
        let gone = w
            .ask("POST", COMMANDS, Some(prompt(&session, Some(1))))
            .await;
        assert_eq!(code(&gone), (409, "lease_lost"));
        assert_eq!(w.claim(&session, 2, LONG).await.0, 200);
        let next = w
            .ask("POST", COMMANDS, Some(prompt(&session, Some(2))))
            .await;
        match code(&next) {
            (202, _) => waiting.push(next.1["id"].as_str().unwrap().to_owned()),
            refused => assert_eq!(refused, (409, "session_cleanup_pending")),
        }
        assert!(waiting.iter().all(|next| w.launches(next).is_empty()));
        assert_eq!(old.launches(&w), launched);
        w.crash();
    }
    w.boot().await;
    w.unlist(&agent.container);
    let ended = w.settled(&old.command).await;
    assert!(!w.has_survivors(), "a runtime client outlived its command");
    assert_ended(&ended, ("cancelled", Some(failure)));
    waiting.push(w.submit_when_free(&prompt(&session, Some(2))).await);
    w.crash_and_boot().await;
    for next in &waiting {
        w.settled(next).await;
        let launches = w.launches(next);
        assert!(launches.len() <= 1);
        let gone = w.gone_after(&agent.container);
        assert!(launches.iter().all(|(at, _)| *at >= gone));
    }
    let last = w.submit_when_free(&prompt(&session, Some(2))).await;
    assert_ended(&w.settled(&last).await, DONE);
    assert_eq!(w.settled(&old.command).await, ended);
    assert_eq!(old.launches(&w), launched);
    assert_eq!(w.terminal_events(&session, &old.command), 1);
    assert!(w.teardowns().is_empty(), "it tore down without its lease");
    w.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn during_a_takeover_from_a_prompt() {
    let id = "daemon::kill_points::owners::during_a_takeover_from_a_prompt";
    killed_while_it_ends(id, LeasedPrompt, "lease_lost", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn during_a_takeover_from_a_workflow() {
    let id = "daemon::kill_points::owners::during_a_takeover_from_a_workflow";
    killed_while_it_ends(id, LeasedWorkflow, "lease_lost", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn just_after_the_lease_of_a_prompt_expired() {
    let id = "daemon::kill_points::owners::just_after_the_lease_of_a_prompt_expired";
    killed_while_it_ends(id, LeasedPrompt, "lease_expired", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn just_after_the_lease_of_a_workflow_expired() {
    let id = "daemon::kill_points::owners::just_after_the_lease_of_a_workflow_expired";
    killed_while_it_ends(id, LeasedWorkflow, "lease_expired", true).await;
}

/// The teardown that a cancelled workflow owes runs under its lease. The next
/// owner has the workspace for itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owed_teardown_ends_with_its_lease() {
    let id = "daemon::kill_points::owners::an_owed_teardown_ends_with_its_lease";
    let mut w = World::start(id, None).await;
    let (old, phase) = killed_in_its_teardown(&mut w, LeasedWorkflow).await;
    w.boot().await;
    w.removed(&phase, 1).await;
    assert_eq!(w.claim(&old.session, 2, LONG).await.0, 200);
    w.unlist(&phase);
    let ended = w.settled(&old.command).await;
    assert_eq!(ended["status"], "cancelled", "{ended}");
    let next = w.submit_when_free(&prompt(&old.session, Some(2))).await;
    assert_ended(&w.settled(&next).await, DONE);
    w.crash_and_boot().await;
    assert_eq!(w.settled(&old.command).await, ended);
    assert_eq!(w.teardowns().len(), 1, "it tore down without its lease");
    assert_eq!(old.launches(&w), [1, 1]);
    w.finish().await;
}

/// Four owners one after another, each with an agent that runs when the next
/// one takes over. awman is killed in the middle of the second takeover.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_epochs_never_have_a_container_at_once() {
    let id = "daemon::kill_points::owners::two_epochs_never_have_a_container_at_once";
    let mut w = World::start(id, None).await;
    w.agents_wait();
    let session = w.session(Some(1), json!({})).await;
    let mut command = w.submit(&prompt(&session, Some(1))).await;
    let mut owners = vec![(command.clone(), w.agent(&command, 1).await)];
    for epoch in 2..=4 {
        let (_, last) = owners.last().unwrap();
        w.keep(&last.container);
        let (status, taken) = w.claim(&session, epoch, LONG).await;
        assert_eq!(status, 200, "{taken}");
        assert_eq!(taken["stopping"], json!([command]));
        w.removed(&last.container, 1).await;
        if epoch == 3 {
            w.crash_and_boot().await;
            w.removed(&last.container, 1).await;
        }
        let next = prompt(&session, Some(epoch));
        let early = w.ask("POST", COMMANDS, Some(next.clone())).await;
        if early.0 == 202 {
            let early = early.1["id"].as_str().unwrap();
            assert!(w.launches(early).is_empty());
            w.end(last);
            command = early.to_owned();
        } else {
            assert_eq!(code(&early), (409, "session_cleanup_pending"));
            w.end(last);
            command = w.submit_when_free(&next).await;
        }
        let agent = w.agent(&command, 1).await;
        owners.push((command.clone(), agent));
    }
    for pair in owners.windows(2) {
        let [(old, agent), (new, _)] = pair else {
            unreachable!()
        };
        let launches = w.launches(new);
        assert!(launches[0].0 >= w.gone_after(&agent.container));
        assert_ended(&w.settled(old).await, ("cancelled", Some("lease_lost")));
        assert_eq!((w.launches(old).len(), launches.len()), (1, 1));
    }
    let (last, agent) = owners.pop().unwrap();
    w.docker.release_call(&agent.run);
    assert_ended(&w.settled(&last).await, DONE);
    w.finish().await;
}
