//! `awman clean` end to end: the production command over a private data home,
//! a private repository and a fake Docker CLI.
//!
//! The rules of each store have their own tests next to its source
//! (`engine::cleanup::*`). These cover what the command adds: one plan from
//! every store, the preview, the confirmation, the order and the results.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use awman::command::commands::clean::{
    CleanCommand, CleanCommandFrontend, CleanFlags, CleanOutcome,
};
use awman::command::commands::Command;
use awman::command::dispatch::catalogue::CommandCatalogue;
use awman::command::dispatch::outcomes::CommandOutcome;
use awman::command::dispatch::{parsed_input, Engines};
use awman::command::error::CommandError;
use awman::command::instance::feeds::TabCommandFeeds;
use awman::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
use awman::data::checkout_allocation::{
    AllocationOwner, AllocationOwnerKind, CheckoutAllocation, CheckoutAllocationStore, NameOrigin,
    CHECKOUT_ALLOCATION_SCHEMA,
};
use awman::data::checkout_paths::{NamingPolicy, WorktreePaths};
use awman::data::cleanup::{CleanupReport, CleanupState};
use awman::data::config::env::EnvSnapshot;
use awman::data::dialog::{DialogRequest, DialogResponse, ReviewBody};
use awman::data::fs::context_dirs::ContextDirResolver;
use awman::data::fs::{ApiPaths, DataPaths};
use awman::data::ids::WorkerSessionId;
use awman::data::message::{UserMessage, UserMessageSink};
use awman::data::session::{Session, SessionOpenOptions};
use awman::data::workflow_state::{StepState, WorkflowState};
use awman::data::workflow_state_store::WorkflowStateStore;
use awman::engine::agent_runtime::frontend::AgentIo;
use awman_test_support::fakes::FakeCli;
use awman_test_support::fixtures::{ConfigTree, RepoBuilder};
use awman_test_support::{Exit, TestSandbox};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::support;

const SOCKET: &str = "unix:///private/docker.sock";
const CONTAINER_FORMAT: &str = r#"{"id":{{json .Id}},"name":{{json .Name}},"state":{{json .State.Status}},"finished":{{json .State.FinishedAt}},"image":{{json .Image}},"labels":{{json .Config.Labels}},"networks":{{json .NetworkSettings.Networks}}}"#;
const IMAGE_FORMAT: &str = r#"{"id":{{json .Id}},"tags":{{json .RepoTags}},"digests":{{json .RepoDigests}},"size":{{json .Size}},"labels":{{json .Config.Labels}}}"#;

/// The repository label of a named project that no longer exists.
const GONE: &str = "project-6a0f4b52-0b1c-4e0e-9a59-3d1f3f2f7c11";

macro_rules! world {
    ($name:literal) => {
        World::new(concat!("command::clean::", $name))
    };
}

struct World {
    s: TestSandbox,
    repo: PathBuf,
    docker: FakeCli,
}

/// The id sorted first is a running container, so that a rule for a batch
/// never answers for the inspection of one candidate.
fn id(digit: char) -> String {
    digit.to_string().repeat(64)
}

fn image_id(digit: char) -> String {
    format!("sha256:{}", id(digit))
}

fn container(digit: char, name: &str, state: &str, labels: serde_json::Value) -> String {
    json!({"id": id(digit), "name": format!("/{name}"), "state": state,
        "finished": "2026-01-01T00:00:00Z", "image": image_id('9'), "labels": labels})
    .to_string()
}

fn image(digit: char, tags: &[&str], repo: &str) -> String {
    json!({"id": image_id(digit), "tags": tags, "digests": [], "size": 3 << 20,
        "labels": {"dev.awman.repo": repo, "dev.awman.inputs": "aa"}})
    .to_string()
}

impl World {
    fn new(test: &'static str) -> Self {
        let mut s = support::sandbox(test);
        s.env_mut().set("AWMAN_TEST_DOCKER", "1");
        let docker = s.install_fake(support::fake_cli_exe(), "docker");
        docker
            .on(&["context", "inspect"])
            .stdout(&format!("{SOCKET}\n"));
        let repo = RepoBuilder::new(&s, "app")
            .file("a", "a")
            .init()
            .path()
            .canonicalize()
            .unwrap();
        ConfigTree::new()
            .global(json!({"runtime":{"kind":"docker"},"agents":{"auth":{"refresh":{"enabled":false}}}}))
            .write(&s, None);
        let world = Self { s, repo, docker };
        world.store(&[], &[]);
        world
    }

    fn env(&self) -> EnvSnapshot {
        support::env_snapshot(&self.s)
    }

    fn on(&self, args: &[&str]) -> awman_test_support::fakes::Rule {
        let mut all = vec!["--host", SOCKET];
        all.extend_from_slice(args);
        self.docker.on(&all)
    }

    /// Everything the engine holds, answered to listings, batches and single
    /// inspections.
    fn store(&self, containers: &[String], images: &[String]) {
        let ids = |rows: &[String]| -> String {
            rows.iter()
                .map(|row| {
                    let row: serde_json::Value = serde_json::from_str(row).unwrap();
                    format!("{}\n", row["id"].as_str().unwrap())
                })
                .collect()
        };
        self.on(&["ps"]).stdout(&ids(containers));
        self.on(&["image", "ls"]).stdout(&ids(images));
        self.on(&["network", "ls"]);
        for (kind, format, rows) in [
            ("container", CONTAINER_FORMAT, containers),
            ("image", IMAGE_FORMAT, images),
        ] {
            let args = [kind, "inspect", "--format", format];
            self.on(&args).stdout(&(rows.join("\n") + "\n"));
            for (row, id) in rows.iter().zip(ids(rows).lines()).skip(1) {
                let mut args = args.to_vec();
                args.push(id);
                self.on(&args).stdout(&format!("{row}\n"));
            }
        }
    }

    /// A running container, a stopped one, one without awman's label; an
    /// image in use, one of a deleted project, one of a Default repository and
    /// one that lost its tag.
    fn populate_docker(&self) {
        let awman = json!({"awman": "true"});
        self.store(
            &[
                container('1', "awman-1-1", "running", awman.clone()),
                container('2', "awman-2-2", "exited", awman),
                container('3', "awman-impostor", "exited", json!(null)),
                container('4', "awman-custom", "exited", json!({"awman":"true"})),
            ],
            &[
                image('9', &["awman-web:latest"], "origin-a"),
                image('a', &["awman-gone:latest"], GONE),
                image('b', &["awman-old:latest"], "origin-b"),
                image('c', &[], GONE),
            ],
        );
        self.on(&["container", "rm"]);
        self.on(&["image", "rm"]);
    }

    /// A finished or resumable run and its context directory. No run record
    /// is written, as before those existed.
    fn run(&self, name: &str, step: StepState) -> (PathBuf, PathBuf) {
        let mut state = WorkflowState::new(name.into(), &[], "hash".into(), None);
        state.set_status("build", step);
        let store = WorkflowStateStore::at_git_root(&self.repo);
        store.save(&state).unwrap();
        let context = ContextDirResolver::from_env(&self.env())
            .unwrap()
            .workflow_dir(state.invocation_id);
        std::fs::create_dir_all(&context).unwrap();
        std::fs::write(context.join("notes.md"), "scratch").unwrap();
        (store.path_for(&state).unwrap(), context)
    }

    fn backup(&self) -> PathBuf {
        let root = ApiPaths::from_env(&self.env())
            .unwrap()
            .root()
            .to_path_buf();
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("awman.db.pre-migration");
        std::fs::write(&path, vec![0; 2048]).unwrap();
        path
    }

    /// The payload of a closed API session with no command.
    fn closed_session(&self) -> PathBuf {
        let paths = ApiPaths::from_env(&self.env()).unwrap();
        let db = DataPaths::from_env(&self.env())
            .unwrap()
            .open_session_store(paths.root())
            .unwrap();
        let id = WorkerSessionId::new().to_string();
        let at = "2026-01-01T00:00:00Z";
        db.insert_session(&id, "/work", at).unwrap();
        assert!(db.close_session(&id, at).unwrap());
        let payload = paths.session_dir(&id);
        std::fs::create_dir_all(&payload).unwrap();
        std::fs::write(payload.join("output.log"), "log").unwrap();
        payload
    }

    /// A clean, published worktree whose registration is gone.
    fn orphan_worktree(&self) -> PathBuf {
        let git = |args: &[&str]| {
            self.s
                .command(Path::new("git"))
                .current_dir(&self.repo)
                .args(args)
                .run()
                .assert_success();
        };
        let remote = self.s.work().join("remote.git");
        git(&["init", "-q", "--bare", remote.to_str().unwrap()]);
        git(&["remote", "add", "origin", remote.to_str().unwrap()]);
        let path = WorktreePaths::from_env(&self.env())
            .unwrap()
            .named(&self.repo, "done");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "awman/done",
            path.to_str().unwrap(),
        ]);
        git(&["push", "-q", "origin", "--all"]);
        CheckoutAllocationStore::from_env(&self.env())
            .unwrap()
            .save(&CheckoutAllocation {
                schema_version: CHECKOUT_ALLOCATION_SCHEMA,
                owner: AllocationOwner {
                    kind: AllocationOwnerKind::SessionBranch {
                        branch: "awman/done".into(),
                    },
                    project: None,
                },
                repo_key: awman::data::checkout_paths::repo_key(&self.repo),
                repo_root: self.repo.clone(),
                branch: "awman/done".into(),
                worktree_path: path.clone(),
                binding: None,
                branch_origin: NameOrigin::Explicit,
                branch_created: true,
                leaf: "done".into(),
                leaf_origin: NameOrigin::Explicit,
                base_commit: None,
                policy: NamingPolicy::default(),
                created_at: chrono::Utc::now(),
            })
            .unwrap();
        std::fs::remove_file(path.join(".git")).unwrap();
        git(&["worktree", "prune"]);
        path
    }

    fn cli(&self, args: &[&str]) -> (Exit, String, String) {
        let out = support::awman(&self.s)
            .current_dir(&self.repo)
            .arg("clean")
            .args(args)
            .run();
        (out.exit, out.stdout_text(), out.stderr_text())
    }

    fn command(&self, flags: CleanFlags) -> CleanCommand {
        let session = Session::open_at_git_root(
            self.repo.clone(),
            self.repo.clone(),
            SessionOpenOptions {
                env: Some(self.env()),
                ..Default::default()
            },
        )
        .unwrap();
        CleanCommand::new(flags, Engines::for_env(self.env()).unwrap(), session)
    }

    /// The removals sent to Docker, without the pinned endpoint.
    fn removals(&self) -> Vec<Vec<String>> {
        self.docker
            .calls()
            .into_iter()
            .filter(|c| c.argv.iter().any(|a| a == "rm"))
            .map(|c| c.argv[2..].to_vec())
            .collect()
    }
}

type Answer = dyn FnMut(&CleanupReport) -> Result<bool, CommandError> + Send + Sync;

/// A frontend that answers the confirmation with `answer`.
struct Scripted {
    answer: Box<Answer>,
    log: Arc<Mutex<Vec<String>>>,
}

fn scripted(
    answer: impl FnMut(&CleanupReport) -> Result<bool, CommandError> + Send + Sync + 'static,
) -> (Box<Scripted>, Arc<Mutex<Vec<String>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let frontend = Scripted {
        answer: Box::new(answer),
        log: log.clone(),
    };
    (Box::new(frontend), log)
}

impl UserMessageSink for Scripted {
    fn write_message(&mut self, message: UserMessage) {
        self.log.lock().unwrap().push(message.text);
    }
    fn replay_queued(&mut self) {}
}

impl CleanCommandFrontend for Scripted {
    fn confirm_deletion(&mut self, plan: &CleanupReport) -> Result<bool, CommandError> {
        (self.answer)(plan)
    }
}

fn never(_: &CleanupReport) -> Result<bool, CommandError> {
    panic!("this run must not ask")
}

fn state_of(outcome: &CleanOutcome, label: &str) -> (CleanupState, String) {
    let report = outcome.report.as_ref().expect("a report");
    let item = report.items.iter().find(|i| i.label.contains(label));
    let item = item.unwrap_or_else(|| panic!("{label} not in {report:#?}"));
    (item.state, item.reason.clone())
}

/// Every file below `root`, with its content.
fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                found.insert(entry.path(), Vec::new());
                pending.push(entry.path());
            } else {
                found.insert(
                    entry.path(),
                    std::fs::read(entry.path()).unwrap_or_default(),
                );
            }
        }
    }
    found
}

fn assert_lines(text: &str, expected: &[&str]) {
    for part in expected {
        assert!(text.contains(part), "{part:?} is missing from:\n{text}");
    }
}

/// The network goes once every container on it is gone: with the stopped one
/// that the same run removes, but not while another one is left on it, by ID
/// or by name, running or not.
#[tokio::test]
async fn the_docker_network_is_removed_only_when_no_container_is_on_it() {
    let w = world!("the_docker_network_is_removed_only_when_no_container_is_on_it");
    let awman = json!({"awman": "true"});
    let network = id('f');
    let on = |row: String, networks: serde_json::Value| {
        let mut row: serde_json::Value = serde_json::from_str(&row).unwrap();
        row["networks"] = networks;
        row.to_string()
    };
    let by_id = json!({"awman-agents": {"NetworkID": network}});
    let elsewhere = container('1', "other", "running", json!(null));
    let stopped = on(
        container('2', "awman-2-2", "exited", awman.clone()),
        by_id.clone(),
    );
    let describe = |labels: &serde_json::Value| {
        let row = json!({"id": network, "name": "awman-agents", "labels": labels});
        w.on(&["network", "ls"]).stdout(&format!("{network}\n"));
        w.on(&["network", "inspect"]).stdout(&format!("{row}\n"));
    };
    w.on(&["container", "rm"]);
    w.on(&["network", "rm"]);
    describe(&awman);

    let preview = || async {
        let flags = CleanFlags {
            dry_run: true,
            ..Default::default()
        };
        let (frontend, _) = scripted(never);
        let outcome = w.command(flags).run_with_frontend(frontend).await.unwrap();
        state_of(&outcome, "awman-agents")
    };
    let created = json!({(network.as_str()): {"NetworkID": ""}});
    for holder in [
        container('3', "awman-3-3", "running", awman.clone()),
        container('3', "someone-elses", "exited", json!(null)),
    ] {
        for networks in [&by_id, &created] {
            let holder = on(holder.clone(), networks.clone());
            w.store(&[elsewhere.clone(), stopped.clone(), holder], &[]);
            describe(&awman);
            let (state, reason) = preview().await;
            assert_eq!(state, CleanupState::Retained);
            assert!(reason.contains("a container still uses it"), "{reason}");
        }
    }

    // Only the stopped container is on it. The fake goes on listing that one
    // after its removal, as Docker does when a launch came in between.
    w.store(&[elsewhere.clone(), stopped], &[]);
    describe(&awman);
    assert_eq!(preview().await.0, CleanupState::Eligible);
    let (exit, stdout, stderr) = w.cli(&["--yes"]);
    assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
    assert!(w.removals().iter().all(|argv| argv[0] != "network"));

    w.store(&[elsewhere], &[]);
    describe(&awman);
    let (exit, stdout, stderr) = w.cli(&["--yes"]);
    assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
    let removed = vec!["network".to_string(), "rm".into(), network.clone()];
    assert_eq!(w.removals().last(), Some(&removed));

    // Somebody else's network of that name is listed and kept.
    describe(&json!({}));
    let (state, reason) = preview().await;
    assert_eq!(state, CleanupState::Retained);
    assert!(reason.contains("no awman ownership label"), "{reason}");
}

#[tokio::test]
async fn a_dry_run_lists_every_store_and_changes_nothing() {
    let w = world!("a_dry_run_lists_every_store_and_changes_nothing");
    w.populate_docker();
    let (finished, context) = w.run("finished", StepState::Succeeded);
    w.run("cancelled", StepState::Cancelled);
    let backup = w.backup();
    let worktree = w.orphan_worktree();
    let before = (tree(&w.s.awman_home()), tree(&w.repo));
    let calls = w.docker.calls().len();

    let (frontend, log) = scripted(never);
    let flags = CleanFlags {
        dry_run: true,
        ..Default::default()
    };
    let outcome = w.command(flags).run_with_frontend(frontend).await.unwrap();

    assert!(outcome.dry_run && !outcome.nothing_to_clean);
    assert_eq!((outcome.deleted, outcome.errors), (0, 0));
    let text = log.lock().unwrap().join("\n");
    assert_lines(
        &text,
        &[
            "Stopped containers and sessions (1):",
            "- awman-2-2 [Docker (unix:///private/docker.sock)] size unknown",
            "awman-impostor [Docker (unix:///private/docker.sock)] size unknown: \
             it has no awman ownership label",
            "- awman-gone:latest [Docker (unix:///private/docker.sock)] 3.0 MiB \
             logical, reclaimable unknown",
            "owning repository or task cannot be proved absent",
            "untagged image cccccccccccc",
            "it lost its tag",
            "a container still uses it",
            "awman.db.pre-migration",
            "finished (",
            "can be resumed",
            "done",
            "Skipped:",
            "Docker cannot show which build cache is awman's",
            "Nothing was deleted.",
        ],
    );
    assert!([&finished, &context, &backup, &worktree]
        .iter()
        .all(|p| p.exists()));
    assert_eq!(before, (tree(&w.s.awman_home()), tree(&w.repo)));
    for call in w.docker.calls().into_iter().skip(calls) {
        assert!(
            call.argv
                .iter()
                .any(|a| ["inspect", "ps", "ls"].contains(&a.as_str())),
            "not a read: {:?}",
            call.argv
        );
    }

    // The CLI prints the same plan and needs no answer.
    let (exit, stdout, stderr) = w.cli(&["--dry-run", "--squad-env"]);
    assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
    assert_lines(
        &stdout,
        &["awman-2-2", "awman.db.pre-migration", "Retained:"],
    );
    assert!(finished.exists() && backup.exists() && w.removals().is_empty());
}

#[tokio::test]
async fn yes_deletes_the_reviewed_entries_in_stage_order_and_repeats_as_a_no_op() {
    let w = world!("yes_deletes_the_reviewed_entries_in_stage_order_and_repeats_as_a_no_op");
    w.populate_docker();
    let (finished, context) = w.run("finished", StepState::Succeeded);
    let (cancelled, resumable) = w.run("cancelled", StepState::Cancelled);
    let backup = w.backup();
    let worktree = w.orphan_worktree();
    let session = w.closed_session();

    let (exit, stdout, stderr) = w.cli(&["--yes"]);
    assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
    // By full id, never by force and never as a prune.
    assert_eq!(
        w.removals(),
        [
            vec!["container".to_string(), "rm".into(), id('2')],
            vec![
                "image".into(),
                "rm".into(),
                "--no-prune".into(),
                image_id('a')
            ],
        ]
    );
    // The context goes with its state although only that state proved it done.
    for path in [&finished, &context, &backup, &worktree, &session] {
        assert_eq!(
            path.exists(),
            !cfg!(unix),
            "{}\n{stdout}{stderr}",
            path.display()
        );
    }
    assert!(cancelled.exists() && resumable.exists());
    assert_lines(
        &format!("{stdout}{stderr}"),
        &[
            "deleted: awman-2-2",
            if cfg!(unix) {
                "Deleted 7, retained"
            } else {
                "Deleted 2, retained"
            },
        ],
    );
    if !cfg!(unix) {
        assert_lines(
            &stdout,
            &["identity-bound filesystem cleanup is not supported"],
        );
    }

    w.store(&[], &[]);
    let (exit, stdout, stderr) = w.cli(&["--yes"]);
    assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
    assert_lines(&format!("{stdout}{stderr}"), &["Nothing to clean."]);
    assert_eq!(w.removals().len(), 2);
}

#[test]
fn a_failed_deletion_exits_1_after_the_other_entries() {
    let w = world!("a_failed_deletion_exits_1_after_the_other_entries");
    w.populate_docker();
    w.on(&["container", "rm"])
        .stderr("Error response from daemon: driver failed to remove root filesystem\n")
        .exit(1);
    w.on(&["image", "rm"])
        .stderr("Error response from daemon: conflict: unable to delete, image is being used\n")
        .exit(1);
    let backup = w.backup();

    let (exit, stdout, stderr) = w.cli(&["--yes"]);
    assert_eq!(exit, Exit::Code(1), "{stdout}{stderr}");
    assert_eq!(backup.exists(), !cfg!(unix));
    assert_lines(
        &format!("{stdout}{stderr}"),
        &[
            "failed: awman-2-2",
            "driver failed to remove root filesystem",
            if cfg!(unix) {
                "deleted: awman.db.pre-migration"
            } else {
                "identity-bound filesystem cleanup is not supported"
            },
            // Docker refusing an image that came into use is no failure.
            "retained: awman-gone:latest",
            "failed 1",
        ],
    );
}

#[test]
fn without_input_or_yes_the_plan_is_shown_and_the_exit_code_is_2() {
    let w = world!("without_input_or_yes_the_plan_is_shown_and_the_exit_code_is_2");
    w.populate_docker();
    let backup = w.backup();
    let (exit, stdout, stderr) = w.cli(&[]);
    assert_eq!(exit, Exit::Code(2), "{stdout}{stderr}");
    assert_lines(&stdout, &["awman.db.pre-migration"]);
    assert_lines(&stderr, &["--yes"]);
    assert!(backup.exists());

    // Nothing to delete needs no answer.
    std::fs::remove_file(&backup).unwrap();
    w.store(&[], &[]);
    let (exit, stdout, stderr) = w.cli(&[]);
    assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
}

#[test]
fn apple_containers_are_reviewed_but_never_removed_by_name() {
    let mut w = world!("apple_containers_are_reviewed_but_never_removed_by_name");
    w.s.env_mut().set("AWMAN_TEST_APPLE_CONTAINER", "1");
    let apple = w.s.install_fake(support::fake_cli_exe(), "container");
    let row = |name: &str, status: &str| {
        json!({"status": status, "startedDate": 1,
            "configuration": {"id": name, "labels": {"awman": "true"}}})
    };
    let rows = json!([
        row("awman-1-1", "running"),
        row("awman-2-2", "stopped"),
        row("awman-web", "stopped")
    ]);
    apple.on(&["list"]).stdout(&rows.to_string());
    apple
        .on(&["image", "list"])
        .stdout(&json!([{"configuration": {"name": "awman-web:latest"}}]).to_string());
    apple.on(&["rm"]);

    let (exit, stdout, stderr) = w.cli(&["--yes"]);
    assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
    assert_lines(
        &format!("{stdout}{stderr}"),
        &[
            "awman-web [Apple Containers] size unknown: Apple Containers removes by name only",
            "awman-web:latest [Apple Containers] size unknown: Apple Containers removes images",
            "awman-2-2 [Apple Containers] size unknown: Apple Containers removes by name only",
        ],
    );
    let removed: Vec<_> = apple
        .calls()
        .into_iter()
        .filter(|c| {
            c.argv
                .iter()
                .any(|a| ["rm", "delete", "prune"].contains(&a.as_str()))
        })
        .map(|c| c.argv)
        .collect();
    assert!(removed.is_empty(), "{removed:?}");
}

#[tokio::test]
async fn declining_or_interrupting_the_confirmation_deletes_nothing() {
    let w = world!("declining_or_interrupting_the_confirmation_deletes_nothing");
    w.populate_docker();
    let backup = w.backup();

    let (frontend, _) = scripted(|_| Ok(false));
    let declined = w.command(CleanFlags::default()).run_with_frontend(frontend);
    let declined = declined.await.unwrap();
    assert_eq!((declined.deleted, declined.errors), (0, 0));
    assert_eq!(
        state_of(&declined, "pre-migration").0,
        CleanupState::Retained
    );
    assert_eq!(CommandOutcome::Clean(declined).exit_code(), 0);

    let cancel = CancellationToken::new();
    let fired = cancel.clone();
    let (frontend, _) = scripted(move |_| {
        fired.cancel();
        Ok(true)
    });
    let command = w.command(CleanFlags::default()).with_cancellation(cancel);
    let interrupted = command.run_with_frontend(frontend).await;
    assert!(matches!(interrupted, Err(CommandError::Aborted)));
    assert_eq!(CommandError::Aborted.exit_code(), 130);
    assert!(backup.exists() && w.removals().is_empty());
}

#[tokio::test]
async fn what_changed_or_vanished_during_the_confirmation_is_not_deleted() {
    let w = world!("what_changed_or_vanished_during_the_confirmation_is_not_deleted");
    let awman = json!({"awman": "true"});
    let keep = container('1', "awman-1-1", "running", awman.clone());
    let row = container('2', "awman-2-2", "exited", awman.clone());
    w.store(&[keep, row], &[]);
    w.on(&["container", "rm"]);
    let (changed, _) = w.run("changed", StepState::Succeeded);
    let backup = w.backup();

    // The container was started again; the state was written again; the
    // backup was removed by someone else.
    let restarted = format!("{}\n", container('2', "awman-2-2", "running", awman));
    let inspect = w.on(&[
        "container",
        "inspect",
        "--format",
        CONTAINER_FORMAT,
        &id('2'),
    ]);
    let inspect = Mutex::new(Some(inspect));
    let (state, gone) = (changed.clone(), backup.clone());
    let (frontend, _) = scripted(move |_| {
        drop(inspect.lock().unwrap().take().unwrap().stdout(&restarted));
        let text = std::fs::read_to_string(&state).unwrap();
        std::fs::write(&state, format!("{text}\n")).unwrap();
        std::fs::remove_file(&gone).unwrap();
        Ok(true)
    });
    let outcome = w.command(CleanFlags::default()).run_with_frontend(frontend);
    let outcome = outcome.await.unwrap();

    let (container, reason) = state_of(&outcome, "awman-2-2");
    assert_eq!(container, CleanupState::Retained, "{reason}");
    assert!(reason.contains("running"), "{reason}");
    let (state, reason) = state_of(&outcome, "changed (");
    assert_eq!(state, CleanupState::Retained, "{reason}");
    assert!(changed.exists());
    assert_eq!(
        state_of(&outcome, "pre-migration").0,
        if cfg!(unix) {
            CleanupState::AlreadyAbsent
        } else {
            CleanupState::Retained
        }
    );
    assert_eq!(outcome.errors, 0);
    assert!(w.removals().is_empty());
}

#[tokio::test]
async fn an_unreachable_or_remote_docker_is_skipped_and_the_rest_still_runs() {
    let w = world!("an_unreachable_or_remote_docker_is_skipped_and_the_rest_still_runs");
    w.on(&["ps"])
        .stderr("Cannot connect to the Docker daemon\n")
        .exit(1);
    let backup = w.backup();
    let (exit, stdout, stderr) = w.cli(&["--yes"]);
    assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
    assert_lines(
        &stdout,
        &["Skipped:", "Cannot connect to the Docker daemon"],
    );
    assert_eq!(backup.exists(), !cfg!(unix));

    let mark = w.docker.calls().len();
    w.docker
        .on(&["context", "inspect"])
        .stdout("tcp://192.0.2.1:2375\n");
    let (exit, stdout, stderr) = w.cli(&["--yes"]);
    assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
    assert_lines(&stdout, &["remote engines are not cleaned"]);
    let calls = w.docker.calls();
    assert!(calls[mark..].iter().all(|c| c.argv[0] == "context"));
}

/// The TUI, the web frontend and a relayed CLI all answer this one dialog.
#[tokio::test(flavor = "multi_thread")]
async fn the_instance_asks_the_same_plan_as_a_scrolling_review() {
    let w = world!("the_instance_asks_the_same_plan_as_a_scrolling_review");
    w.populate_docker();
    let backup = w.backup();
    for (answer, exists) in [
        (DialogResponse::Char('n'), true),
        (DialogResponse::Dismissed, true),
        (DialogResponse::Char('y'), false),
    ] {
        let parsed = parsed_input::parse("clean --squad-env", CommandCatalogue::get()).unwrap();
        assert_eq!(parsed.args.flag_bool("squad-env"), Some(true));
        let (requests, asked) = std::sync::mpsc::channel();
        let (responses, answers) = std::sync::mpsc::channel();
        let (stdout, _output) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let frontend = InstanceCommandFrontend::new(
            parsed,
            DialogChannels::new(requests, answers),
            AgentIo {
                stdout: stdout.clone(),
                stderr: stdout,
                stdin_tx,
                stdin_rx,
                resize: None,
                initial_size: None,
            },
            TabCommandFeeds::new(),
        );
        let user = std::thread::spawn(move || {
            let request = asked.recv_timeout(Duration::from_secs(30)).unwrap();
            responses.send(answer).unwrap();
            request
        });
        let command = w.command(CleanFlags::default());
        let outcome = command.run_with_frontend(Box::new(frontend)).await.unwrap();
        let DialogRequest::Review(review) = user.join().unwrap() else {
            panic!("not a review");
        };
        let ReviewBody::Exact(body) = &review.body else {
            panic!("{review:?}");
        };
        assert_lines(body, &["To remove:", "awman.db.pre-migration", "about "]);
        assert_eq!(backup.exists(), exists || !cfg!(unix));
        assert_eq!(w.removals().len(), if exists { 0 } else { 2 });
        // The wire outcome keeps its old fields and adds the report.
        let wire = serde_json::to_value(CommandOutcome::Clean(outcome)).unwrap();
        let text = wire.to_string();
        for field in ["nothing_to_clean", "deleted", "errors", "report", "items"] {
            assert!(text.contains(&format!("\"{field}\"")), "{field}: {text}");
        }
    }
}

#[tokio::test]
async fn an_image_retagged_during_confirmation_is_kept() {
    let w = world!("an_image_retagged_during_confirmation_is_kept");
    w.populate_docker();
    let inspect = Mutex::new(Some(w.on(&[
        "image",
        "inspect",
        "--format",
        IMAGE_FORMAT,
        &image_id('a'),
    ])));
    let (frontend, _) = scripted(move |_| {
        drop(inspect.lock().unwrap().take().unwrap().stdout(&image(
            'a',
            &["awman-other:latest"],
            GONE,
        )));
        Ok(true)
    });
    let outcome = w
        .command(CleanFlags::default())
        .run_with_frontend(frontend)
        .await
        .unwrap();
    assert_eq!(
        state_of(&outcome, "awman-gone:latest").0,
        CleanupState::Retained
    );
    assert_eq!(
        w.removals(),
        vec![vec!["container".to_owned(), "rm".to_owned(), id('2')]]
    );
}

#[tokio::test]
async fn preview_does_not_create_database_sidecars_or_migrate_tables() {
    let w = world!("preview_does_not_create_database_sidecars_or_migrate_tables");
    let payload = w.closed_session();
    let paths = DataPaths::from_env(&w.env()).unwrap();
    let command = || {
        w.command(CleanFlags {
            dry_run: true,
            ..Default::default()
        })
    };
    let before = tree(paths.root());
    let outcome = command()
        .run_with_frontend(scripted(never).0)
        .await
        .unwrap();
    assert_eq!(
        state_of(&outcome, payload.file_name().unwrap().to_str().unwrap()).0,
        if cfg!(unix) {
            CleanupState::Eligible
        } else {
            CleanupState::Retained
        }
    );
    if !cfg!(unix) {
        assert!(
            state_of(&outcome, payload.file_name().unwrap().to_str().unwrap())
                .1
                .contains("identity-bound")
        );
        assert!(outcome.report.as_ref().unwrap().nothing_eligible());
    }
    assert_eq!(before, tree(paths.root()));
    std::fs::write(paths.db_path(), []).unwrap();
    let before = tree(paths.root());
    let outcome = command()
        .run_with_frontend(scripted(never).0)
        .await
        .unwrap();
    assert!(outcome.report.unwrap().nothing_eligible());
    assert_eq!(before, tree(paths.root()));
    assert!(payload.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_cleaners_reviewing_one_backup_credit_one_removal() {
    let w = world!("two_cleaners_reviewing_one_backup_credit_one_removal");
    let backup = w.backup();
    if !cfg!(unix) {
        // Unsupported entries never ask for confirmation or earn deletion credit,
        // even when two cleaners encounter them at once.
        let first = w.command(CleanFlags::default());
        let second = w.command(CleanFlags {
            yes: true,
            ..Default::default()
        });
        let (first, second) = tokio::join!(
            first.run_with_frontend(scripted(never).0),
            second.run_with_frontend(scripted(never).0),
        );
        for outcome in [first.unwrap(), second.unwrap()] {
            assert!(outcome.nothing_to_clean);
            assert_eq!((outcome.deleted, outcome.errors), (0, 0));
            let (state, reason) = state_of(&outcome, "pre-migration");
            assert_eq!(state, CleanupState::Retained);
            assert!(reason.contains("identity-bound"), "{reason}");
        }
        assert!(backup.exists());
        return;
    }
    let (ready, wait) = tokio::sync::oneshot::channel();
    let (done, finished) = std::sync::mpsc::channel();
    let finished = Mutex::new(finished);
    let mut ready = Some(ready);
    let (frontend, _) = scripted(move |_| {
        ready.take().unwrap().send(()).unwrap();
        finished
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(15))
            .unwrap();
        Ok(true)
    });
    let second = w.command(CleanFlags {
        yes: true,
        ..Default::default()
    });
    let during = tokio::spawn(async move {
        wait.await.unwrap();
        let result = second.run_with_frontend(scripted(never).0).await.unwrap();
        done.send(()).unwrap();
        result
    });
    let after = w
        .command(CleanFlags::default())
        .run_with_frontend(frontend)
        .await
        .unwrap();
    assert_eq!(during.await.unwrap().deleted, 1);
    assert_eq!((after.deleted, after.errors), (0, 0));
    assert_eq!(
        state_of(&after, "pre-migration").0,
        CleanupState::AlreadyAbsent
    );
    assert!(!backup.exists());
}

#[test]
fn clean_flags_are_local_and_runtime_selection_does_not_gate_inventory() {
    use awman::command::dispatch::catalogue::{ApiAvailability, FrontendVisibility};
    let spec = CommandCatalogue::get().lookup(&["clean"]).unwrap();
    assert_eq!(spec.api_availability, ApiAvailability::Disabled);
    assert!(!spec.requires_runtime);
    for flag in ["yes", "dry-run", "squad-env"] {
        assert_eq!(
            spec.find_flag(flag).unwrap().frontends,
            FrontendVisibility::CliAndTui
        );
    }
    let w = world!("clean_flags_are_local_and_runtime_selection_does_not_gate_inventory");
    w.populate_docker();
    let backup = w.backup();
    let state = w.s.work().join("unused-state");
    for kind in ["apple", "builtin"] {
        ConfigTree::new().global(json!({"runtime":{"kind":kind,"builtin":{"stateDir":state}},"agents":{"auth":{"refresh":{"enabled":false}}}})).write(&w.s,None);
        let before = w.docker.calls().len();
        let (exit, stdout, stderr) = w.cli(&["--dry-run"]);
        assert_eq!(exit, Exit::Code(0), "{stdout}{stderr}");
        assert_lines(&stdout, &["awman.db.pre-migration"]);
        assert_lines(&format!("{stdout}{stderr}"), &["Dry run"]);
        assert!(w.docker.calls().len() > before);
        assert!(backup.exists() && !state.exists());
    }
}
