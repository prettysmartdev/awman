//! The project setup mount is an agent-writable folder (WI 0045 §3a). These
//! journeys prove that what an agent can leave in it never widens a later
//! launch, that no launch exposes other projects or awman state, and that a
//! runtime without the multi-mount capability is refused outright.

use crate::command::project::journeys::{shared, World};
use awman::data::project::SetupSource;
use std::path::Path;

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn links_planted_in_the_setup_folder_refuse_instead_of_exposing_global_state() {
    use std::os::unix::fs::symlink;
    let w = World::new(
        "security::project::setup_mount::links_planted_in_the_setup_folder_refuse_instead_of_exposing_global_state",
    );
    let record = w.create("Linked", SetupSource::Project);
    let session = shared(w.tab(record.metadata.id, None, None));
    let config_home = awman::data::fs::data_paths::config_home(&w.env).unwrap();
    let secret = w.s.home().join("secret-notes");
    std::fs::create_dir_all(&secret).unwrap();
    std::fs::write(secret.join("Dockerfile"), "FROM secret-marker-image\n").unwrap();

    // Each planted link replaces one real entry, is refused, and is restored.
    for (entry, target) in [
        ("config.json", config_home.join("config.json")),
        (".awman", secret.clone()),
    ] {
        let path = record.dir.join(entry);
        let saved = w.s.work().join("saved-entry");
        std::fs::rename(&path, &saved).unwrap();
        symlink(&target, &path).unwrap();
        for (command, args) in [
            ("exec prompt", vec!["--agent", "codex", "go"]),
            ("chat", vec!["--agent", "codex", "--headless"]),
            ("project setup", vec!["--agent", "codex", "--build"]),
        ] {
            let ran = w.run(&session, command, &args).await;
            assert!(
                !matches!(ran.result, Ok(0)),
                "{command} accepted a linked {entry}: {}",
                ran.output
            );
            assert!(ran.launches.is_empty(), "{command} {entry}");
            assert!(ran.builds.is_empty(), "{command} {entry}");
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&saved, &path).unwrap();
    }

    // A linked Dockerfile is never built or read through.
    let dockerfile = record.dir.join("Dockerfile.dev");
    std::fs::remove_file(&dockerfile).unwrap();
    symlink(secret.join("Dockerfile"), &dockerfile).unwrap();
    let ran = w
        .run(&session, "project setup", &["--agent", "codex", "--build"])
        .await;
    assert!(
        ran.builds
            .iter()
            .all(|b| !b.iter().any(|a| a.contains("secret-notes"))),
        "{:?}",
        ran.builds
    );
    assert!(!matches!(ran.result, Ok(0)), "{}", ran.output);
    assert!(ran.launches.is_empty());

    // The whole project folder swapped for the config home is refused.
    let saved = w.s.work().join("saved-project");
    std::fs::rename(&record.dir, &saved).unwrap();
    symlink(&config_home, &record.dir).unwrap();
    let ran = w
        .run(&session, "exec prompt", &["--agent", "codex", "go"])
        .await;
    assert!(ran.result.is_err(), "{}", ran.output);
    assert!(ran.launches.is_empty() && ran.builds.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_launch_exposes_only_its_own_folder_and_refuses_borrowed_grants() {
    let w = World::new(
        "security::project::setup_mount::a_project_launch_exposes_only_its_own_folder_and_refuses_borrowed_grants",
    );
    let mine = w.create("Mine", SetupSource::Project);
    let other = w.create("Other", SetupSource::Project);
    let session = shared(w.tab(mine.metadata.id, None, None));
    let config_home = awman::data::fs::data_paths::config_home(&w.env).unwrap();
    let overlaps = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    let ran = w
        .run(
            &session,
            "exec prompt",
            &[
                "--agent",
                "codex",
                "--overlay",
                "context(project),context(repo),context(global)",
                "go",
            ],
        )
        .await;
    ran.succeeded();
    let launch = ran.only();
    assert_eq!(launch.host("/awman/project"), mine.dir);
    for (guest, (host, _)) in &launch.mounts {
        assert!(
            !overlaps(host, &other.dir),
            "{guest} exposes another project"
        );
        assert!(
            !config_home.starts_with(host),
            "{guest} exposes the awman home"
        );
        assert_ne!(*host, config_home.join("projects"), "{guest}");
        assert_ne!(*host, config_home.join("config.json"), "{guest}");
    }
    // The agent-visible prompt names guest paths only.
    assert!(!launch
        .argv
        .iter()
        .any(|a| a.contains("/awman/project/config.json")
            && a.contains(config_home.to_str().unwrap())));

    // General directory overlays cannot borrow the setup or context grants,
    // nor cover a repository or the setup destination.
    for overlay in [
        format!("dir({}:/mnt/home)", config_home.display()),
        format!("dir({}:/mnt/other)", other.dir.display()),
        format!("dir({}:/mnt/mine)", mine.dir.display()),
        format!("dir({}:/awman/project)", w.web.display()),
        format!("dir({}:/workspace/repos/web)", w.api.display()),
    ] {
        let ran = w
            .run(
                &session,
                "exec prompt",
                &["--agent", "codex", "--overlay", &overlay, "go"],
            )
            .await;
        assert!(!matches!(ran.result, Ok(0)), "{overlay}: {}", ran.output);
        assert!(ran.launches.is_empty(), "{overlay}");
    }
}

// The runtime can be constructed only on its qualified hosts; elsewhere the
// capability refusal is proven by `command::project::launch_plan` with the same
// declared capabilities, and the platform refusal by `engine::sandbox`.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
#[tokio::test(flavor = "multi_thread")]
async fn the_sandbox_runtime_refuses_a_named_project_before_any_sandbox_exists() {
    let mut w = World::new(
        "security::project::setup_mount::the_sandbox_runtime_refuses_a_named_project_before_any_sandbox_exists",
    );
    let record = w.create("Sandboxed", SetupSource::Project);
    let sbx = w.s.install_fake(crate::support::fake_cli_exe(), "sbx");
    sbx.on(&["--version"]).stdout("sbx version: v0.54.0\n");
    sbx.on(&["--no-input", "ls", "--json"]).stdout("[]");
    w.s.env_mut().set("AWMAN_TEST_SBX", "1");
    w.env = crate::support::env_snapshot(&w.s);
    awman_test_support::fixtures::ConfigTree::new()
        .global(serde_json::json!({"runtime":{"kind":"sbx"},"agents":{"auth":{"refresh":{"enabled":false}}}}))
        .write(&w.s, None);
    let session = shared(w.tab(record.metadata.id, None, None));
    for (command, args) in [
        ("chat", vec!["--agent", "codex", "--headless"]),
        ("exec prompt", vec!["--agent", "codex", "go"]),
        ("project setup", vec!["--agent", "codex", "--audit"]),
    ] {
        let ran = w.run(&session, command, &args).await;
        let error = ran.result.expect_err(command);
        assert_eq!(
            error.code(),
            "project_runtime_unsupported",
            "{command}: {error}"
        );
        assert!(ran.launches.is_empty() && ran.builds.is_empty());
    }
    assert!(
        sbx.calls().iter().all(|c| !c
            .argv
            .iter()
            .any(|a| a == "create" || a == "run" || a == "exec")),
        "{:?}",
        sbx.calls().iter().map(|c| &c.argv).collect::<Vec<_>>()
    );
}
