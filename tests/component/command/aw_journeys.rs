//! aw through the real `awman` binary and the production Docker backend. A
//! fake `docker` records each launch and answers for the aw inside it.
use crate::support::{
    self,
    backend::{Backend, BackendKind},
};
use awman::{
    data::session::{Session, SessionOpenOptions},
    engine::agent::AgentRunOptions,
};
use awman_test_support::{
    fakes::FakeCli,
    fixtures::{ConfigTree, RepoBuilder},
    process::Output,
    Exit, TestSandbox,
};
use serde_json::json;
use std::path::{Path, PathBuf};

const MINIMAL: &str = include_str!("../../fixtures/aw/manifests/init-minimal/aw.toml");

struct World {
    s: TestSandbox,
    docker: FakeCli,
    host_aw: FakeCli,
    backend: Backend,
    repo: PathBuf,
}

impl World {
    async fn new(id: &'static str) -> Self {
        let s = support::sandbox(id);
        ConfigTree::new()
            .global(json!({"runtime":{"kind":"docker"},
                "agents":{"auth":{"refresh":{"enabled":false}}}}))
            .write(&s, None);
        let docker = s.install_fake(support::fake_cli_exe(), "docker");
        awman_test_support::fakes::docker_cli_baseline(&docker);
        docker.on(&["image", "inspect"]).exit(0);
        docker
            .on(&["image", "inspect", "--format", "{{.Id}}"])
            .stdout("sha256:fixture\n");
        let host_aw = s.install_fake(support::fake_cli_exe(), "aw");
        let backend = Backend::start(BackendKind::Builtin, &s).await;
        let repo = RepoBuilder::new(&s, "aw-journey")
            .file("README.md", "fixture\n")
            .file("Dockerfile.dev", "FROM scratch\n")
            .init()
            .path()
            .to_path_buf();
        Self {
            s,
            docker,
            host_aw,
            backend,
            repo,
        }
    }

    fn awman(&self, args: &[&str]) -> Output {
        support::awman(&self.s)
            .envs(&self.backend.env())
            .env("AWMAN_TEST_DOCKER", "1")
            .env("ANTHROPIC_API_KEY", "test-secret-aw-key")
            .current_dir(&self.repo)
            .args(args.iter().copied())
            .run()
    }

    /// The argv of every agent launch, from the image on.
    fn launches(&self) -> Vec<Vec<String>> {
        self.docker
            .calls()
            .into_iter()
            .filter(|c| c.argv.first().is_some_and(|a| a == "run"))
            .filter_map(|c| {
                let at = c.argv.iter().position(|a| a == "aw")?;
                Some(c.argv[at..].to_vec())
            })
            .collect()
    }

    /// Approve the repository's manifest as its owner.
    fn approve(&self) {
        let session = Session::open_at_git_root(
            self.repo.clone(),
            self.repo.clone(),
            SessionOpenOptions {
                env: Some(support::env_snapshot(&self.s)),
                ..Default::default()
            },
        )
        .unwrap();
        super::aw_manifest::approve(
            &super::aw_manifest::engine(&self.s),
            &session,
            &mut AgentRunOptions::default(),
        );
    }

    async fn finish(self) {
        assert!(self.host_aw.calls().is_empty(), "aw ran on the host");
        self.backend.shutdown().await;
        self.s.finish();
    }
}

fn host_manifest(s: &TestSandbox) {
    let path = s.home().join(".aw/manifests/default.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, MINIMAL).unwrap();
}

/// awman adds no meaning to what aw prints: the answer, its diagnostics and
/// its exit code reach the caller as they were, and no version is probed.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn one_shot_output_errors_and_exit_codes_are_forwarded_unchanged() {
    let w = World::new(
        "command::aw_journeys::one_shot_output_errors_and_exit_codes_are_forwarded_unchanged",
    )
    .await;
    host_manifest(&w.s);
    let errors = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/aw/errors"
    );
    let error = |file: &str| std::fs::read_to_string(Path::new(errors).join(file)).unwrap();
    for (stdout, stderr, code) in [
        ("the answer\n".to_string(), "✓ read_file\n".to_string(), 0),
        // A flag whose hook the manifest removed is aw's to refuse; awman
        // neither drops the flag nor retries without it.
        (String::new(), error("AW0500-unknown-flag.txt"), 2),
        (String::new(), error("AW0114-missing-secret.txt"), 2),
        ("partial\n".into(), "interrupted\n".into(), 130),
    ] {
        w.docker
            .on(&["run"])
            .stdout(&stdout)
            .stderr(&stderr)
            .exit(code);
        let before = w.launches().len();
        let out = w.awman(&[
            "exec", "prompt", "-n", "--yolo", "--agent", "aw", "--model", "m-1", "/plan it",
        ]);
        assert_eq!(out.exit, Exit::Code(code), "{out:?}");
        assert!(out.stdout_text().contains(&stdout), "{out:?}");
        assert!(out.stderr_text().contains(&stderr), "{out:?}");
        assert!(!out.stdout_text().contains("error[AW"), "{out:?}");
        let launched = w.launches().split_off(before);
        assert_eq!(launched.len(), 1, "no retry or probe: {launched:?}");
        let argv = &launched[0];
        for pair in [
            ["--model", "m-1"],
            ["--approval", "allow-all"],
            ["-p", "/plan it"],
        ] {
            assert!(argv.windows(2).any(|w| w == pair), "{pair:?}: {argv:?}");
        }
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "-m" && w[1].ends_with("/manifests/default.toml")),
            "{argv:?}"
        );
        assert!(!argv.iter().any(|a| a == "--stdio" || a == "-s"));
    }
    w.finish().await;
}

/// Every step is checked against the tree as the step before left it: a lock
/// that appears after the review stops the next step, which never starts.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_step_that_changes_the_reviewed_setup_stops_the_next_step() {
    let w = World::new(
        "command::aw_journeys::a_step_that_changes_the_reviewed_setup_stops_the_next_step",
    )
    .await;
    std::fs::write(w.repo.join("aw.toml"), MINIMAL).unwrap();
    std::fs::write(
        w.repo.join("two.toml"),
        "title='two'\nagent='aw'\n[[step]]\nname='first'\nprompt='FIRST'\n[[step]]\nname='second'\nprompt='SECOND'\ndepends_on=['first']\n",
    )
    .unwrap();
    w.approve();
    // Control: an untouched setup needs no second approval for later steps.
    w.docker.on(&["run"]).stdout("done\n");
    let workflow = ["exec", "workflow", "two.toml", "-n"];
    let out = w.awman(&workflow);
    out.assert_success();
    assert_eq!(w.launches().len(), 2, "{out:?}");
    // The run's own check warns, once, not each step.
    let text = format!("{}{}", out.stdout_text(), out.stderr_text());
    let warning = "aw hook \"anthropic\" needs ANTHROPIC_API_KEY, which this launch does not pass.";
    assert_eq!(text.matches(warning).count(), 1, "{text}");

    w.docker
        .on(&["run"])
        .touch(&w.repo.join("aw.lock"))
        .stdout("done\n");
    let out = w.awman(&workflow);
    assert!(!out.exit.success(), "{out:?}");
    let text = format!("{}{}", out.stdout_text(), out.stderr_text());
    assert!(text.contains("awman ready --agent aw"), "{text}");
    let launched = w.launches().split_off(2);
    assert_eq!(launched.len(), 1, "{launched:?}");
    assert!(launched[0].iter().any(|a| a.contains("FIRST")));

    // Restoring the reviewed files is enough: nothing about the refusal stays.
    std::fs::remove_file(w.repo.join("aw.lock")).unwrap();
    w.docker.on(&["run"]).stdout("done\n");
    w.awman(&workflow).assert_success();
    w.finish().await;
}

/// `--dynamic` implies yolo, which aw takes as every agent does. Its setup is
/// reviewed in the run's own worktree, before an image is built for it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_dynamic_run_reviews_aw_before_its_images_and_needs_no_explicit_yolo() {
    let w = World::new(
        "command::aw_journeys::a_dynamic_run_reviews_aw_before_its_images_and_needs_no_explicit_yolo",
    )
    .await;
    for (path, text) in [
        ("aw.toml", MINIMAL),
        (".awman/Dockerfile.aw", "FROM scratch\n"),
        ("aspec/work-items/0001-first.md", "# First\n"),
    ] {
        let path = w.repo.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    for args in [&["add", "-A"][..], &["commit", "-m", "setup"]] {
        w.s.command("git")
            .current_dir(&w.repo)
            .args(args.iter().copied())
            .run()
            .assert_success();
    }
    // The images carry no inputs label, so a run rebuilds them.
    w.docker
        .on(&["image", "inspect"])
        .stdout(r#"[{"Id":"sha256:fixture","Config":{"Labels":{}},"Size":1}]"#);
    w.docker.on(&["build"]).exit(0);
    w.docker.on(&["run"]).exit(0);
    let dynamic = [
        "exec",
        "workflow",
        "--dynamic",
        "--work-item",
        "1",
        "--agent",
        "aw",
        "--headless",
    ];
    let builds = || {
        w.docker
            .calls()
            .iter()
            .filter(|c| c.argv.first().is_some_and(|a| a == "build"))
            .count()
    };
    let out = w.awman(&dynamic);
    let text = format!("{}{}", out.stdout_text(), out.stderr_text());
    assert!(!out.exit.success(), "{text}");
    assert!(text.contains("awman ready --agent aw"), "{text}");
    assert_eq!(builds(), 0, "{text}");

    w.approve();
    let out = w.awman(&dynamic);
    let text = format!("{}{}", out.stdout_text(), out.stderr_text());
    assert!(!out.exit.success(), "no workflow was written: {text}");
    assert!(builds() > 0, "{text}");
    let launched = w.launches();
    assert!(!launched.is_empty(), "{text}");
    assert!(launched
        .iter()
        .all(|argv| argv.windows(2).any(|a| a == ["--approval", "allow-all"])));
    w.finish().await;
}

/// `ready` says that a definition named `aw` is not used, and leaves it alone.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ready_warns_about_a_custom_definition_named_aw_and_uses_the_built_in() {
    let w = World::new(
        "command::aw_journeys::ready_warns_about_a_custom_definition_named_aw_and_uses_the_built_in",
    )
    .await;
    let custom = "schema = 1\ndisplay_name = \"mine\"\n[run]\ncommand = [\"my-aw\"]\n[image]\ninstall = [\"true\"]\n";
    let path = w.repo.join(".awman/agents/aw.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, custom).unwrap();
    host_manifest(&w.s);
    w.docker.on(&["build"]).exit(0);
    let out = w.awman(&["ready", "--agent", "aw", "--headless"]);
    let text = format!("{}{}", out.stdout_text(), out.stderr_text());
    assert!(
        text.contains("'aw' is a first-party agent; custom definitions cannot replace it"),
        "{text}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
    w.docker.on(&["run"]).stdout("ok\n");
    w.awman(&["exec", "prompt", "-n", "--agent", "aw", "hello"])
        .assert_success();
    let launched = w.launches();
    assert_eq!(launched.len(), 1, "{launched:?}");
    assert_eq!(launched[0][0], "aw");
    // The ready ping is the one authorized host use, of the installed fake.
    let pings = w.host_aw.calls();
    assert!(pings
        .iter()
        .all(|c| c.argv.first().is_some_and(|a| a == "-p")));
    w.backend.shutdown().await;
    w.s.finish();
}

/// `ready` checks what a launch with the same selectors refused: its flags,
/// overlays and worktree. No other agent takes them.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ready_checks_the_manifest_a_launch_with_the_same_selectors_uses() {
    let w = World::new(
        "command::aw_journeys::ready_checks_the_manifest_a_launch_with_the_same_selectors_uses",
    )
    .await;
    host_manifest(&w.s);
    w.docker.on(&["build"]).exit(0);
    let worktree = w.s.work().join("side");
    w.s.command("git")
        .current_dir(&w.repo)
        .args(["worktree", "add", "-b", "side", worktree.to_str().unwrap()])
        .run()
        .assert_success();
    std::fs::write(worktree.join("side.toml"), MINIMAL).unwrap();
    let selectors = [
        "--agent",
        "aw",
        "--agent-flag=-m",
        "--agent-flag=side.toml",
        "--overlay",
        "env(ANTHROPIC_API_KEY)",
        "--worktree",
        worktree.to_str().unwrap(),
    ];
    let run = |command: &[&str]| {
        let args: Vec<_> = command.iter().chain(&selectors).copied().collect();
        let out = w.awman(&args);
        (format!("{}{}", out.stdout_text(), out.stderr_text()), out)
    };
    for command in [&["ready", "-n"][..], &["chat", "-n"]] {
        let (text, out) = run(command);
        assert_eq!(out.exit, Exit::Code(2), "{text}");
        assert!(
            text.contains("aw manifest \"/workspace/side.toml\" is not approved"),
            "{text}"
        );
        assert!(!text.contains("needs ANTHROPIC_API_KEY"), "{text}");
    }
    w.awman(&["ready", "-n", "--agent", "aw"]).assert_success();
    for (flag, args) in [
        ("--agent-flag", &["--agent-flag=-v"][..]),
        ("--worktree", &["--worktree", "side"]),
        ("--overlay", &["--overlay", "env(X)"]),
    ] {
        for before in [
            &["ready", "-n", "--agent", "claude"][..],
            &["ready", "--prepare-only", "--agent", "aw"],
        ] {
            let args: Vec<_> = before.iter().chain(args).copied().collect();
            let out = w.awman(&args);
            assert_eq!(out.exit, Exit::Code(2), "{out:?}");
            let text = out.stderr_text();
            assert!(text.contains(flag.trim_start_matches('-')), "{text}");
        }
    }

    let options = || SessionOpenOptions {
        env: Some(support::env_snapshot(&w.s)),
        ..Default::default()
    };
    let invoker = Session::open_at_git_root(w.repo.clone(), w.repo.clone(), options()).unwrap();
    let session =
        Session::open_worktree_with_invoker_config(worktree.clone(), worktree.clone(), &invoker)
            .unwrap();
    super::aw_manifest::approve(
        &super::aw_manifest::engine(&w.s),
        &session,
        &mut AgentRunOptions {
            agent_flags: Some(vec!["-m".into(), "side.toml".into()]),
            ..Default::default()
        },
    );
    let (text, out) = run(&["ready", "-n"]);
    assert!(out.exit.success(), "{text}");
    w.backend.shutdown().await;
    w.s.finish();
}

/// A launch whose aw leaves a fork in its private home, as fork mode does:
/// the fake runtime holds the container while the test writes the pair.
#[cfg(unix)]
fn run_leaving_a_fork(w: &World, args: &[&str]) -> Output {
    std::thread::scope(|scope| {
        let run = scope.spawn(|| w.awman(args));
        let mut released = std::collections::BTreeSet::new();
        let mut left = false;
        let limit = std::time::Duration::from_secs(120);
        awman_test_support::wait::wait_for("the launch to end", limit, || {
            for call in w.docker.calls() {
                if !call.held || call.exit.is_some() || !released.insert(call.dir.clone()) {
                    continue;
                }
                let home = call.argv.iter().find_map(|arg| {
                    let (host, guest) = arg.split_once(':')?;
                    guest.ends_with("/.aw").then(|| PathBuf::from(host))
                });
                if let Some(home) = home.filter(|_| !std::mem::replace(&mut left, true)) {
                    for extension in ["toml", "lock"] {
                        let name = format!("manifests/default-fork-1.{extension}");
                        std::fs::write(home.join(name), MINIMAL).unwrap();
                    }
                }
                w.docker.release_call(&call);
            }
            run.is_finished().then_some(())
        });
        run.join().unwrap()
    })
}

/// A fork is kept and announced on every route, and the printed flags lead
/// back to the worktree the launch chose.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_is_kept_and_announced_on_every_route() {
    let w = World::new("command::aw_journeys::a_fork_is_kept_and_announced_on_every_route").await;
    host_manifest(&w.s);
    for (path, text) in [
        (".awman/Dockerfile.aw", "FROM scratch\n"),
        ("aspec/work-items/0001-first.md", "# First\n"),
        (
            "one.toml",
            "title='one'\nagent='aw'\n[[step]]\nname='only'\nprompt='ONLY'\n",
        ),
    ] {
        let path = w.repo.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let side = w.s.root().join("side tree");
    for args in [
        &["add", "-A"][..],
        &["commit", "-m", "setup"],
        &["worktree", "add", "-b", "side", side.to_str().unwrap()],
    ] {
        w.s.command("git")
            .current_dir(&w.repo)
            .args(args.iter().copied())
            .run()
            .assert_success();
    }
    w.approve();
    w.docker
        .on(&["image", "inspect"])
        .stdout(r#"[{"Id":"sha256:fixture","Config":{"Labels":{}},"Size":1}]"#);
    w.docker.on(&["build"]).exit(0);
    w.docker.on(&["run"]).hold_until_released();
    let kept = |n: u32, worktree: &str| {
        format!(
            "aw: kept fork default-fork-{n} for this worktree. Run it with \
             {worktree}--agent-flag=--manifest=/opt/awman/aw-forks/default-fork-{n}.toml"
        )
    };
    let prompt = ["exec", "prompt", "-n", "--yolo", "--agent", "aw", "hello"];
    let dynamic = [
        "exec",
        "workflow",
        "--dynamic",
        "--work-item",
        "1",
        "--agent",
        "aw",
        "--headless",
    ];
    // A dynamic run has a worktree of its own, and so its own forks.
    for (n, route) in [
        (1, &prompt[..]),
        (2, &["exec", "workflow", "one.toml", "-n"]),
        (1, &dynamic),
    ] {
        let out = run_leaving_a_fork(&w, route);
        let text = format!("{}{}", out.stdout_text(), out.stderr_text());
        assert!(text.contains(&kept(n, "")), "{route:?}: {text}");
    }
    // Another worktree has its own forks, and its line says how to get there.
    let mut chosen = prompt.to_vec();
    chosen.splice(2..2, ["--worktree", side.to_str().unwrap()]);
    let out = run_leaving_a_fork(&w, &chosen);
    let text = format!("{}{}", out.stdout_text(), out.stderr_text());
    let flag = format!("--worktree '{}' ", side.display());
    assert!(text.contains(&kept(1, &flag)), "{text}");
    w.finish().await;
}
