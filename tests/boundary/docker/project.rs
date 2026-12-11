//! WI 0045 backend acceptance on the real Docker Engine: a named project's
//! two sibling repositories and its project-owned setup mount, proved from
//! inside real containers (reads and writes, the primary working directory,
//! read-only rejection, linked-worktree Git usability, persistent setup edits
//! and the absence of parent, global and other-project files).

use super::engine::Engine;
use crate::support;
use awman::engine::container::ContainerRuntime;
use awman_test_support::fixtures::RepoBuilder;
use std::sync::Arc;

#[test]
fn a_two_repository_project_and_its_setup_mount_are_isolated_persistent_and_git_usable() {
    let mut sandbox = support::sandbox(
        "docker::project::a_two_repository_project_and_its_setup_mount_are_isolated_persistent_and_git_usable",
    );
    let engine = Engine::grant(&mut sandbox);
    // The image carries Git so the worktree proof commits from the container.
    let git_image = super::git_image(&engine);
    let image = engine.unique_tag("awman-boundary-project-git-shell");
    let images = super::engine::Cleanup::new(&engine);
    let (dockerfile, context) = engine.write_context(
        "project-git-shell",
        &format!("FROM {git_image}\nENTRYPOINT []\n"),
    );
    images.build_image(&image, &dockerfile, &context);
    let repo = |name: &str| {
        RepoBuilder::new(engine.sandbox, name)
            .file("marker.txt", format!("{name}-marker\n"))
            .file("src/lib.rs", "// source\n")
            .init()
    };
    let (api, web) = (repo("api"), repo("web"));
    let api_worktree = api.worktree("api-run", "run-api");
    let web_worktree = web.worktree("web-run", "run-web");
    support::project_mounts::prove(&support::project_mounts::Proof {
        runtime: Arc::new(ContainerRuntime::docker_in(engine.snapshot())),
        env: engine.snapshot(),
        image: &image,
        api: api.path(),
        web: web.path(),
        worktrees: [&api_worktree, &web_worktree],
        git_in_image: true,
        builtin: false,
    });
    drop((api, web));
    drop(images);
    sandbox.finish();
}

/// Real image builds of a project-owned setup: the context is the project
/// folder only, its ignore rules apply, relative inputs resolve inside it and
/// no bound repository file reaches either image.
#[test]
fn project_base_and_agent_images_build_from_the_project_folder_only() {
    use awman::data::config::env::EnvSnapshot;
    use awman::data::project::{ProjectDirName, ProjectId, ProjectName, SetupRoot};
    use awman::engine::container::BuildRequest;
    let mut sandbox = support::sandbox(
        "docker::project::project_base_and_agent_images_build_from_the_project_folder_only",
    );
    let engine = Engine::grant(&mut sandbox);
    let base_image = engine.base_image();
    let env: EnvSnapshot = engine.snapshot();
    let projects = awman::data::fs::data_paths::config_home(&env)
        .unwrap()
        .join("projects");
    let id = ProjectId::new();
    let dir = ProjectDirName::derive(&ProjectName::parse("Boundary").unwrap(), id, &[]);
    let root = projects.join(dir.as_str());
    std::fs::create_dir_all(root.join(".awman")).unwrap();
    let repo = RepoBuilder::new(engine.sandbox, "api")
        .file("repo-source.txt", "repository\n")
        .init();
    std::fs::write(root.join("relative-input.txt"), "from-the-project\n").unwrap();
    std::fs::write(root.join("ignored.txt"), "ignored\n").unwrap();
    std::fs::write(root.join(".dockerignore"), "ignored.txt\n").unwrap();
    std::fs::write(
        root.join("Dockerfile.dev"),
        format!("FROM {base_image}\nCOPY . /context\n"),
    )
    .unwrap();
    let setup = SetupRoot::Project {
        root: root.clone(),
        project_id: id,
        dir_name: dir,
    };
    let tag = awman::data::image_tags::setup_project_image_tag(&setup);
    let agent_tag = awman::data::image_tags::setup_agent_image_tag(&setup, "codex");
    std::fs::write(
        root.join(".awman/Dockerfile.codex"),
        format!("FROM {tag}\nCOPY relative-input.txt /agent-input.txt\n"),
    )
    .unwrap();
    let cleanup = super::engine::Cleanup::new(&engine);
    cleanup.image(&agent_tag);
    cleanup.image(&tag);
    let runtime = ContainerRuntime::docker_in(env);
    for (reference, dockerfile) in [
        (&tag, root.join("Dockerfile.dev")),
        (&agent_tag, root.join(".awman/Dockerfile.codex")),
    ] {
        let mut request =
            BuildRequest::for_setup_root(reference, &dockerfile, &setup, false).unwrap();
        request
            .labels
            .insert("awman.test.owner".into(), cleanup.owner_token().into());
        runtime
            .build_image(&request, &mut |_| {})
            .unwrap_or_else(|e| panic!("building {reference}: {e}"));
        cleanup.created_image(reference);
    }
    let listing = engine.run_ok(&[
        "run",
        "--rm",
        &agent_tag,
        "sh",
        "-c",
        "cat /agent-input.txt; ls -A /context",
    ]);
    assert!(listing.contains("from-the-project"), "{listing}");
    assert!(listing.contains("Dockerfile.dev"), "{listing}");
    assert!(!listing.contains("ignored.txt"), "{listing}");
    assert!(!listing.contains("repo-source.txt"), "{listing}");
    drop(cleanup);
    drop(repo);
    sandbox.finish();
}

/// WI 0119: a workflow entry with `repos = ["web"]` launches a real container
/// in which the omitted primary (source root, run checkout and Git metadata)
/// does not exist and the selected worktree's Git metadata works.
#[test]
fn a_step_that_omits_a_repository_cannot_see_it_or_its_git_metadata() {
    let mut sandbox = support::sandbox(
        "docker::project::a_step_that_omits_a_repository_cannot_see_it_or_its_git_metadata",
    );
    let engine = Engine::grant(&mut sandbox);
    let image = engine.base_image();
    let repo = |name: &str| {
        RepoBuilder::new(engine.sandbox, name)
            .file("marker.txt", format!("{name}-marker\n"))
            .file("src/lib.rs", "// source\n")
            .init()
    };
    let (api, web) = (repo("api"), repo("web"));
    let api_worktree = api.worktree("api-run", "run-api");
    let web_worktree = web.worktree("web-run", "run-web");
    support::project_mounts::prove_omitted_repository(&support::project_mounts::Proof {
        runtime: Arc::new(ContainerRuntime::docker_in(engine.snapshot())),
        env: engine.snapshot(),
        image: &image,
        api: api.path(),
        web: web.path(),
        worktrees: [&api_worktree, &web_worktree],
        git_in_image: false,
        builtin: false,
    });
    drop((api, web));
    sandbox.finish();
}

/// WI 0142 §3a: a custom definition that declares nothing about projects
/// launches in a named project on the real Docker Engine. The owned synthetic
/// CLI runs inside the container (never on the host), reads the primary and
/// the secondary repository's marker files and checks that the project
/// context arrived once, in front of its task, with no guessed argument.
#[test]
fn a_custom_agent_without_project_declarations_reads_both_repositories_and_its_context() {
    let mut sandbox = support::sandbox(
        "docker::project::a_custom_agent_without_project_declarations_reads_both_repositories_and_its_context",
    );
    let engine = Engine::grant(&mut sandbox);
    let image = engine.base_image();
    let repo = |name: &str| {
        RepoBuilder::new(engine.sandbox, name)
            .file("marker.txt", format!("{name}-marker\n"))
            .file("src/lib.rs", "// source\n")
            .init()
    };
    let (api, web) = (repo("api"), repo("web"));
    let api_worktree = api.worktree("api-run", "run-api");
    let web_worktree = web.worktree("web-run", "run-web");
    support::project_mounts::prove_custom_agent(&support::project_mounts::Proof {
        runtime: Arc::new(ContainerRuntime::docker_in(engine.snapshot())),
        env: engine.snapshot(),
        image: &image,
        api: api.path(),
        web: web.path(),
        worktrees: [&api_worktree, &web_worktree],
        git_in_image: false,
        builtin: false,
    });
    drop((api, web));
    sandbox.finish();
}
