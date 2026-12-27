//! Project-owned image identity (WI 0045 D13): project base/agent images are
//! named and labelled from the pinned typed project identity, never from the
//! folder name, so they are distinct from repository images and from other
//! projects even when folder names or bound repositories coincide; and a
//! project build's context is exactly its project folder.
use awman::data::image_inputs::RepoKey;
use awman::data::image_tags::{
    agent_image_tag, project_image_tag, setup_agent_image_tag, setup_project_image_tag,
};
use awman::data::message::{UserMessage, UserMessageSink};
use awman::data::project::{ProjectDirName, ProjectId, ProjectName, SetupRoot};
use awman::data::session::{AgentHandle, Session};
use awman::data::setup_step::SetupStep;
use awman::data::step_status::StepStatus;
use awman::engine::agent::image_freshness::{
    prepare_session_images, MissingImages, SessionImageInputs,
};
use awman::engine::agent_runtime::{
    AgentInstance, AgentRuntimeEngine, AgentStats, Capabilities, ImageAcquisition,
};
use awman::engine::container::runtime::ImageMetadata;
use awman::engine::container::BuildRequest;
use awman::engine::error::EngineError;
use awman::engine::image_prep::ImagePreparationSink;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn project_root(projects: &Path, name: &str) -> SetupRoot {
    let id = ProjectId::new();
    let dir = ProjectDirName::derive(&ProjectName::parse(name).unwrap(), id, &[]);
    let root = projects.join(dir.as_str());
    std::fs::create_dir_all(&root).unwrap();
    SetupRoot::Project {
        root,
        project_id: id,
        dir_name: dir,
    }
}

#[test]
fn project_images_never_share_a_family_with_repos_or_other_projects() {
    let s = crate::support::sandbox(
        "engine::project::image_identity::project_images_never_share_a_family_with_repos_or_other_projects",
    );
    let projects = s.root().join("awman-home/projects");
    // A repository folder named like the project folder.
    let repo = s.root().join("api");
    std::fs::create_dir_all(&repo).unwrap();
    let a = project_root(&projects, "api");
    let b = project_root(&s.root().join("other-home/projects"), "api");
    assert_eq!(a.path().file_name(), repo.file_name(), "same folder name");

    let repo_root = SetupRoot::Repo { root: repo.clone() };
    assert_eq!(
        setup_project_image_tag(&repo_root),
        project_image_tag(&repo)
    );
    assert_eq!(
        setup_agent_image_tag(&repo_root, "codex"),
        agent_image_tag(&repo, "codex")
    );

    for (x, y) in [(&a, &repo_root), (&a, &b), (&b, &repo_root)] {
        assert_ne!(setup_project_image_tag(x), setup_project_image_tag(y));
        assert_ne!(
            setup_agent_image_tag(x, "codex"),
            setup_agent_image_tag(y, "codex")
        );
    }
    let SetupRoot::Project {
        project_id,
        dir_name,
        ..
    } = &a
    else {
        unreachable!()
    };
    let id8 = &project_id.to_string()[..8];
    assert_eq!(
        setup_project_image_tag(&a),
        format!("awman-project-{dir_name}-{id8}:latest")
    );
    assert_eq!(
        setup_agent_image_tag(&a, "codex"),
        format!("awman-project-{dir_name}-{id8}-codex:latest")
    );

    // The repo label is the project UUID, never the folder or a repo origin.
    let key = RepoKey::for_setup_root(&a, |_| panic!("project roots never consult a repository"));
    assert_eq!(key.as_str(), format!("project-{project_id}"));
    assert_ne!(key, RepoKey::for_setup_root(&b, |_| unreachable!()));
    assert_ne!(key, RepoKey::local(&repo));
}

#[test]
fn project_build_context_is_exactly_the_project_folder() {
    let s = crate::support::sandbox(
        "engine::project::image_identity::project_build_context_is_exactly_the_project_folder",
    );
    let projects = s.root().join("awman-home/projects");
    let root = project_root(&projects, "Payments");
    std::fs::write(root.path().join("Dockerfile.dev"), "FROM scratch\n").unwrap();
    let tag = setup_project_image_tag(&root);

    let request =
        BuildRequest::for_setup_root(&tag, &root.path().join("Dockerfile.dev"), &root, false)
            .unwrap();
    assert_eq!(request.context, root.path());
    assert_eq!(request.base_image_tag(), tag);
    request.require_runtime_build().unwrap();

    // A Dockerfile outside the project folder (e.g. in a bound repo) is refused.
    let repo = s.root().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
    let error =
        BuildRequest::for_setup_root(&tag, &repo.join("Dockerfile.dev"), &root, false).unwrap_err();
    assert!(
        error.to_string().contains("outside the project folder"),
        "{error}"
    );

    // A widened context (the projects directory or awman home) is refused,
    // also when a request is assembled by hand and reaches a backend.
    for wide in [projects.clone(), s.root().join("awman-home")] {
        let mut request =
            BuildRequest::runtime(&tag, &root.path().join("Dockerfile.dev"), &wide, false);
        request.setup_root = Some(root.clone());
        assert!(
            request.require_runtime_build().is_err(),
            "{}",
            wide.display()
        );
    }

    // A symlinked project folder is not a project folder.
    #[cfg(unix)]
    {
        let real = s.root().join("elsewhere");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        let SetupRoot::Project { project_id, .. } = &root else {
            unreachable!()
        };
        let linked_dir = ProjectDirName::parse("linked").unwrap();
        let linked = projects.join(linked_dir.as_str());
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        let linked_root = SetupRoot::Project {
            root: linked.clone(),
            project_id: *project_id,
            dir_name: linked_dir,
        };
        assert!(BuildRequest::for_setup_root(
            &tag,
            &linked.join("Dockerfile.dev"),
            &linked_root,
            false
        )
        .is_err());
    }

    // Repository builds keep their existing behaviour.
    let repo_root = SetupRoot::Repo { root: repo.clone() };
    let request = BuildRequest::for_setup_root(
        "awman-repo:latest",
        &repo.join("Dockerfile.dev"),
        &repo_root,
        false,
    )
    .unwrap();
    assert!(request.setup_root.is_none());
    assert_eq!(request.base_image_tag(), project_image_tag(&repo));
}

/// A runtime that installs whatever it is asked to build, applying the same
/// admission the Docker and Apple backends apply to every request.
#[derive(Default)]
struct Builder {
    /// (tag, context, Dockerfile text) per build.
    builds: Mutex<Vec<(String, PathBuf, String)>>,
    installed: Mutex<HashMap<String, ImageMetadata>>,
    /// The `<recipe>.dockerignore` beside each built recipe.
    ignores: Mutex<Vec<Option<String>>>,
    /// The recipe path each build read.
    recipes: Mutex<Vec<PathBuf>>,
}

impl AgentRuntimeEngine for Builder {
    fn protected_git_view(&self) -> bool {
        true
    }
    fn probe_agent_cli_version(
        &self,
        _: &str,
        _: &awman::engine::agent::definition::CliMajorRequirement,
    ) -> awman::engine::container::agent_version::CliVersionStatus {
        awman::engine::container::agent_version::CliVersionStatus::Unknown {
            reason: "test runtime".into(),
        }
    }
    fn remove_agent_checked(
        &self,
        handle: &awman::data::session::AgentHandle,
        execution: &str,
    ) -> Result<(), awman::engine::error::EngineError> {
        let _ = (handle, execution);
        Err(awman::engine::error::EngineError::NotImplemented(
            "identity-checked agent removal",
        ))
    }
    fn import_image_in(
        &self,
        request: &awman::engine::agent_runtime::ImageImportRequest,
        env: &awman::data::config::env::EnvSnapshot,
        sink: &mut dyn awman::data::message::UserMessageSink,
        cancel: &awman::engine::oci::CancelToken,
    ) -> Result<awman::engine::agent_runtime::ImportedImage, awman::engine::error::EngineError>
    {
        let _ = env;
        self.import_image_cancellable(request, sink, cancel)
    }
    fn runtime_name(&self) -> &'static str {
        "docker"
    }
    fn display_name(&self) -> &'static str {
        "recording builder"
    }
    fn capabilities(&self) -> &Capabilities {
        &Capabilities {
            image_acquisition: ImageAcquisition::Build,
            per_launch_vm_settings: false,
        }
    }
    fn is_available(&self) -> bool {
        true
    }
    fn build_image(
        &self,
        request: &BuildRequest,
        _: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        request.require_runtime_build()?;
        self.recipes
            .lock()
            .unwrap()
            .push(request.dockerfile.clone());
        let mut ignore = request.dockerfile.clone().into_os_string();
        ignore.push(".dockerignore");
        self.ignores
            .lock()
            .unwrap()
            .push(std::fs::read_to_string(ignore).ok());
        self.builds.lock().unwrap().push((
            request.reference.clone(),
            request.context.clone(),
            std::fs::read_to_string(&request.dockerfile).unwrap(),
        ));
        self.installed.lock().unwrap().insert(
            request.reference.clone(),
            ImageMetadata {
                id: format!("sha256:{}", "c".repeat(64)),
                manifest_digest: None,
                tags: vec![request.reference.clone()],
                labels: request.labels.clone(),
                size_bytes: 1,
            },
        );
        Ok(())
    }
    fn inspect_image(&self, tag: &str) -> Result<Option<ImageMetadata>, EngineError> {
        Ok(self.installed.lock().unwrap().get(tag).cloned())
    }
    fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
        Ok(self.installed.lock().unwrap().contains_key(tag))
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(None)
    }
    fn build(
        &self,
        _: awman::engine::container::options::ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        unreachable!("image preparation launches nothing")
    }
    fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        unreachable!()
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        unreachable!()
    }
    fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        unreachable!()
    }
    fn list_all_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        unreachable!()
    }
    fn list_all_with_label(&self, _: &str, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        unreachable!()
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        unreachable!()
    }
    fn stop(
        &self,
        _: &AgentHandle,
        _: &awman::engine::agent_runtime::StopRequest,
    ) -> Result<awman::engine::agent_runtime::StopOutcome, EngineError> {
        unreachable!()
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        unreachable!()
    }
}

#[derive(Default)]
struct Quiet;
impl UserMessageSink for Quiet {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl ImagePreparationSink for Quiet {
    fn report_step(&mut self, _: &SetupStep, _: StepStatus) {}
}

/// The launch path binds the parent tag into a private staged copy of the
/// agent recipe. A project-owned build must accept exactly that copy, keep
/// the project folder as context, and never stage what a planted link names.
#[tokio::test(flavor = "multi_thread")]
async fn missing_project_images_build_from_the_project_folder_and_never_through_a_link() {
    let s = crate::support::sandbox(
        "engine::project::image_identity::missing_project_images_build_from_the_project_folder_and_never_through_a_link",
    );
    let env = crate::support::env_snapshot(&s);
    let projects = awman::data::fs::data_paths::config_home(&env)
        .unwrap()
        .join("projects");
    let root = project_root(&projects, "Payments");
    let base = setup_project_image_tag(&root);
    let agent = setup_agent_image_tag(&root, "codex");
    std::fs::write(root.path().join("Dockerfile.dev"), "FROM scratch\n").unwrap();
    std::fs::create_dir_all(root.path().join(".awman")).unwrap();
    let recipe = root.path().join(".awman/Dockerfile.codex");
    std::fs::write(&recipe, format!("FROM {base}\nRUN echo agent\n")).unwrap();
    let mut inputs =
        SessionImageInputs::at(root.path(), &root.path().join("Dockerfile.dev"), &env).unwrap();
    inputs.setup_root = Some(root.clone());

    let runtime = Arc::new(Builder::default());
    prepare_session_images(
        runtime.clone(),
        &inputs,
        &["codex".into()],
        MissingImages::Build,
        &mut Quiet,
    )
    .await
    .unwrap();
    let builds = runtime.builds.lock().unwrap().clone();
    assert_eq!(
        builds.iter().map(|b| b.0.clone()).collect::<Vec<_>>(),
        [base.clone(), agent.clone()]
    );
    assert!(builds.iter().all(|b| b.1 == root.path()), "{builds:?}");
    assert!(builds[1].2.contains("RUN echo agent"), "{}", builds[1].2);

    // The agent can write its own recipe: replacing it with a link to a host
    // file must refuse, not copy that file into a build.
    #[cfg(unix)]
    {
        let secret = s.home().join("secret-recipe");
        std::fs::write(&secret, format!("FROM {base}\nRUN echo secret-marker\n")).unwrap();
        std::fs::remove_file(&recipe).unwrap();
        std::os::unix::fs::symlink(&secret, &recipe).unwrap();
        runtime.installed.lock().unwrap().remove(&agent);
        let error = prepare_session_images(
            runtime.clone(),
            &inputs,
            &["codex".into()],
            MissingImages::Build,
            &mut Quiet,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("regular file"), "{error}");
        assert!(runtime
            .builds
            .lock()
            .unwrap()
            .iter()
            .all(|b| !b.2.contains("secret-marker")));
    }
}

/// The agent recipe's own ignore file travels with the staged copy, so a
/// project build excludes what the project folder says to exclude.
#[tokio::test(flavor = "multi_thread")]
async fn a_staged_agent_recipe_keeps_its_ignore_rules_beside_it() {
    let s = crate::support::sandbox(
        "engine::project::image_identity::a_staged_agent_recipe_keeps_its_ignore_rules_beside_it",
    );
    let env = crate::support::env_snapshot(&s);
    let projects = awman::data::fs::data_paths::config_home(&env)
        .unwrap()
        .join("projects");
    let root = project_root(&projects, "Ignored");
    let base = setup_project_image_tag(&root);
    std::fs::write(root.path().join("Dockerfile.dev"), "FROM scratch\n").unwrap();
    std::fs::create_dir_all(root.path().join(".awman")).unwrap();
    std::fs::write(
        root.path().join(".awman/Dockerfile.codex"),
        format!("FROM {base}\n"),
    )
    .unwrap();
    std::fs::write(
        root.path().join(".awman/Dockerfile.codex.dockerignore"),
        "private-notes\n",
    )
    .unwrap();
    let mut inputs =
        SessionImageInputs::at(root.path(), &root.path().join("Dockerfile.dev"), &env).unwrap();
    inputs.setup_root = Some(root.clone());
    let runtime = Arc::new(Builder::default());
    prepare_session_images(
        runtime.clone(),
        &inputs,
        &["codex".into()],
        MissingImages::Build,
        &mut Quiet,
    )
    .await
    .unwrap();
    let builds = runtime.builds.lock().unwrap().clone();
    assert_eq!(builds.len(), 2, "{builds:?}");
    assert_eq!(builds[1].1, root.path());
    // Every staged build carries its effective policy (empty for a base
    // without one), so the builder never reads a live ignore file.
    assert_eq!(
        *runtime.ignores.lock().unwrap(),
        [Some(String::new()), Some("private-notes\n".to_string())]
    );
}

/// Security review M8/M9: the project base recipe is read once, hashed and
/// built from a private copy of exactly those bytes (never re-read from the
/// agent-writable folder), and a linked or special `Dockerfile.dev` is
/// refused instead of followed.
#[tokio::test(flavor = "multi_thread")]
async fn the_project_base_recipe_is_built_from_the_bytes_that_were_hashed() {
    let s = crate::support::sandbox(
        "engine::project::image_identity::the_project_base_recipe_is_built_from_the_bytes_that_were_hashed",
    );
    let env = crate::support::env_snapshot(&s);
    let projects = awman::data::fs::data_paths::config_home(&env)
        .unwrap()
        .join("projects");
    let root = project_root(&projects, "Payments");
    let base = setup_project_image_tag(&root);
    let live = root.path().join("Dockerfile.dev");
    std::fs::write(&live, "FROM scratch\nRUN echo hashed\n").unwrap();
    let mut inputs = SessionImageInputs::at(root.path(), &live, &env).unwrap();
    inputs.setup_root = Some(root.clone());
    let runtime = Arc::new(Builder::default());
    prepare_session_images(
        runtime.clone(),
        &inputs,
        &[],
        MissingImages::Build,
        &mut Quiet,
    )
    .await
    .unwrap();
    let builds = runtime.builds.lock().unwrap().clone();
    assert_eq!(builds.len(), 1, "{builds:?}");
    assert_eq!(builds[0].0, base);
    assert!(builds[0].2.contains("RUN echo hashed"));
    let recipe = runtime.recipes.lock().unwrap()[0].clone();
    assert_ne!(recipe, live, "built from a private copy, not the live path");
    assert!(!recipe.starts_with(root.path()));
    assert_eq!(
        builds[0].1,
        root.path(),
        "the context stays the project folder"
    );

    #[cfg(unix)]
    {
        let secret = s.home().join("secret-dockerfile");
        std::fs::write(&secret, "FROM scratch\nRUN echo secret-marker\n").unwrap();
        std::fs::remove_file(&live).unwrap();
        std::os::unix::fs::symlink(&secret, &live).unwrap();
        runtime.installed.lock().unwrap().clear();
        let error = prepare_session_images(
            runtime.clone(),
            &inputs,
            &[],
            MissingImages::Build,
            &mut Quiet,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("regular file") || error.to_string().contains("symbolic"),
            "{error}"
        );
        assert!(runtime
            .builds
            .lock()
            .unwrap()
            .iter()
            .all(|b| !b.2.contains("secret-marker")));
    }
}
