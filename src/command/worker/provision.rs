//! Prepare missing first-party recipes in a disposable pulled checkout.
use crate::command::dispatch::Engines;
use crate::data::{
    config::leader_spec::LeaderSpec,
    session::{AgentName, Session},
    RepoDockerfilePaths,
};
use crate::engine::worker::error::WorkerEngineError;
use std::collections::BTreeSet;

pub(super) async fn agents_for_lease(
    engines: &Engines,
    session: &mut Session,
    item: &awman_wsp::WorkItem,
    private_dir: &std::path::Path,
    db: std::sync::Arc<crate::data::fs::api_db::SqliteSessionStore>,
    lease: &crate::data::worker::LeaseRecord,
) -> Result<(), WorkerEngineError> {
    let invalid = |e: String| WorkerEngineError::Invalid(e);
    let paths = RepoDockerfilePaths::new(session.git_root());
    let mut names = BTreeSet::new();
    if item.exec.dynamic {
        let dynamic = session
            .effective_config()
            .dynamic_workflows()
            .map_err(|e| invalid(e.to_string()))?;
        let leader = item
            .exec
            .leader
            .as_deref()
            .or_else(|| dynamic.default_leader.as_ref().map(|v| v.value.as_str()));
        names.insert(match leader {
            Some(leader) => {
                LeaderSpec::parse(leader)
                    .map_err(|_| invalid("invalid lease leader".into()))?
                    .agent
            }
            None => session.configured_agent().to_string(),
        });
        if let Some(mapping) = dynamic.agents_to_models {
            names.extend(mapping.value.into_keys());
        }
    } else if let Some(toml) = &item.exec.workflow_toml {
        let workflow = crate::data::workflow_definition::Workflow::parse(
            toml,
            crate::data::workflow_definition::WorkflowFormat::Toml,
        )
        .map_err(|e| invalid(e.to_string()))?;
        for step in &workflow.steps {
            names.insert(
                step.agent
                    .clone()
                    .or_else(|| workflow.agent.clone())
                    .or_else(|| item.exec.agent.clone())
                    .unwrap_or_else(|| session.configured_agent().to_string()),
            );
        }
    } else {
        names.insert(
            item.exec
                .agent
                .clone()
                .unwrap_or_else(|| session.configured_agent().to_string()),
        );
    }
    // Resolve every requested agent before creating a lease image builder or
    // building the project image. A stale former-built-in name must fail here
    // even when a matching Dockerfile or agent image remains on disk.
    {
        let engines = engines.clone();
        let (session, names) = (session.clone(), names.clone());
        off_executor(move || {
            for name in &names {
                let agent = AgentName::new(name.as_str())
                    .map_err(|e| WorkerEngineError::Invalid(e.to_string()))?;
                if name == "aw" {
                    use crate::command::commands::aw_manifest_trust;
                    let mut run = aw_manifest_trust::base(&engines, &session, &agent)
                        .map_err(crate::engine::error::EngineError::from)?;
                    aw_manifest_trust::unattended(
                        &engines.agent_engine,
                        &session,
                        &agent,
                        &mut run,
                    )?;
                }
                crate::engine::agent::AgentRegistry::resolve_for_session(&session, &agent)
                    .map_err(WorkerEngineError::from)?;
            }
            Ok(())
        })
        .await?;
    }
    let builder = if super::images::supported(engines.runtime.as_ref()) {
        Some(
            super::images::LeaseImageBuilder::new(
                engines.runtime.clone(),
                session,
                db.clone(),
                lease,
            )
            .map_err(WorkerEngineError::from)?,
        )
    } else {
        None
    };
    let repo = crate::data::image_inputs::RepoKey::for_lease(&item.repo.url, session.git_root());
    let mut binding = crate::data::worker::lease_images::LeaseImageBinding::default();
    let mut project_id = String::new();
    // The checkout's recipes are read once, as agent-writable setup
    // (bounded, regular files, never through a link), hashed, and built
    // from private staged copies of exactly those bytes.
    let image_inputs = match &builder {
        Some(_) => Some(
            crate::engine::agent::image_freshness::SessionImageInputs::at(
                session.git_root(),
                &session
                    .effective_config()
                    .dockerfile_path(session.git_root()),
                session.env(),
            )
            .map_err(WorkerEngineError::from)?
            .confined(),
        ),
        None => None,
    };
    if let (Some(builder), Some(inputs)) = (&builder, &image_inputs) {
        if inputs
            .project_dockerfile
            .strip_prefix(&inputs.git_root)
            .is_err()
        {
            return Err(invalid(
                "lease Dockerfile must be inside the repository".into(),
            ));
        }
        // Stage under a placeholder tag: the lease tag is keyed on the
        // staged bytes' hash. Each staged copy lives until its build ends.
        let staged = {
            let inputs = inputs.clone();
            builder
                .blocking(move || inputs.stage_project("", false))
                .await
                .and_then(|staged| staged)
                .map_err(WorkerEngineError::from)?
        };
        match staged {
            Some(mut staged) => {
                for source in &staged.unresolved {
                    tracing::warn!(source = %source.source, reason = ?source.reason, "lease image input cannot be resolved; run `awman ready --build` to refresh fetched or unresolved content");
                }
                if !staged.unresolved.is_empty() {
                    staged.inputs = staged.inputs.scoped_to_lease(lease.id.as_str());
                }
                binding.project =
                    crate::data::image_tags::lease_project_image_tag(&repo, &staged.inputs);
                staged.request.reference = binding.project.clone();
                project_id = builder
                    .prepare(
                        &staged,
                        repo.clone(),
                        crate::data::worker::lease_images::LeaseImageKind::Project,
                    )
                    .await
                    .map_err(WorkerEngineError::from)?;
            }
            // Repositories with no recipe share awman's default project
            // image, built from a staged copy of the template as the
            // checkout's reader hashes it (its ignore policy beside it).
            None => {
                let base_repo =
                    crate::data::image_inputs::RepoKey::from_label("awman/default-base");
                let mut template = {
                    let inputs = inputs.clone();
                    builder
                        .blocking(move || inputs.stage_default_project("", false))
                        .await
                        .and_then(|staged| staged)
                        .map_err(WorkerEngineError::from)?
                };
                binding.project =
                    crate::data::image_tags::lease_project_image_tag(&base_repo, &template.inputs);
                template.request.reference = binding.project.clone();
                project_id = builder
                    .prepare(
                        &template,
                        base_repo,
                        crate::data::worker::lease_images::LeaseImageKind::Project,
                    )
                    .await
                    .map_err(WorkerEngineError::from)?;
            }
        }
    }
    let mut generated = Vec::new();
    for name in &names {
        let agent = AgentName::new(name.as_str()).map_err(|e| invalid(e.to_string()))?;
        // Anything at the path, a link included, is the checkout's own
        // recipe: never followed here, and the confined reader refuses a
        // link when it reads it.
        if tokio::fs::symlink_metadata(paths.agent_dockerfile(name))
            .await
            .is_ok()
        {
            continue;
        }
        if !crate::engine::agent::first_party::is_first_party(name) {
            return Err(invalid(format!("agent '{name}' has no Dockerfile; run `awman init --agent {name}` in the repository")));
        }
        let definition = {
            let (engine, session, agent) =
                (engines.agent_engine.clone(), session.clone(), agent.clone());
            off_executor(move || {
                engine
                    .resolve_definition(&session, &agent)
                    .map_err(WorkerEngineError::from)
            })
            .await?
        };
        crate::engine::agent::provision_agent_dockerfile(
            &definition,
            &crate::engine::agent::image_freshness::RecipeReader::confined(session.git_root()),
            &if builder.is_some() {
                binding.project.clone()
            } else {
                crate::data::image_tags::project_image_tag(session.git_root())
            },
        )
        .await
        .map_err(WorkerEngineError::from)?;
        generated.push(format!("/.awman/Dockerfile.{name}"));
    }
    if let (Some(builder), Some(inputs)) = (&builder, &image_inputs) {
        for name in &names {
            let (inputs, agent, base, lease_id, agent_repo) = (
                inputs.clone(),
                name.clone(),
                project_id.clone(),
                lease.id.as_str().to_string(),
                repo.clone(),
            );
            // Read the recipe once through the checkout's confined reader,
            // hash those bytes and stage exactly them, with the recipe's own
            // ignore policy beside the copy and its `FROM` bound to the
            // lease's project image.
            let staged = builder
                .blocking(move || {
                    let recipe = inputs.read_agent_recipe(&agent)?.ok_or_else(|| {
                        crate::engine::error::EngineError::AgentDockerfileMissing {
                            path: inputs.agent_dockerfile(&agent),
                            agent: agent.clone(),
                        }
                    })?;
                    let mut hash = inputs.agent_inputs(&agent, &recipe, &base);
                    if !crate::data::image_inputs::resolve_copy_sources(&String::from_utf8_lossy(
                        &recipe.bytes,
                    ))
                    .is_empty()
                    {
                        tracing::warn!(agent = %agent, "agent recipe copies build context; image reuse is limited to this lease");
                        hash = hash.scoped_to_lease(&lease_id);
                    }
                    let tag = crate::data::image_tags::lease_agent_image_tag(&agent_repo, &hash, &agent);
                    inputs.stage_agent(&agent, &tag, &recipe, &base, hash, false)
                })
                .await
                .and_then(|staged| staged)
                .map_err(WorkerEngineError::from)?;
            let tag = staged.request.reference.clone();
            builder
                .prepare(
                    &staged,
                    repo.clone(),
                    crate::data::worker::lease_images::LeaseImageKind::Agent {
                        agent: name.clone(),
                    },
                )
                .await
                .map_err(WorkerEngineError::from)?;
            binding.agents.insert(name.clone(), tag);
        }
        session.set_lease_images(binding);
        let _ = super::images::schedule_cleanup(
            engines.runtime.clone(),
            session.env().clone(),
            db,
            super::images::budgets(&session.effective_config().daemon().worker),
        )
        .await;
    }
    if !generated.is_empty() {
        let (git, root, private_dir) = (
            engines.git_engine.clone(),
            session.git_root().to_path_buf(),
            private_dir.to_path_buf(),
        );
        off_executor(move || record_generated_recipes(&git, &root, &private_dir, &generated))
            .await?;
    }
    Ok(())
}

/// Run blocking filesystem or Git work on the blocking pool with owned
/// inputs. A dropped caller does not abort it: the work finishes on its own
/// and reports to nobody, so a half-written file is never left behind.
pub(super) async fn off_executor<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, WorkerEngineError> + Send + 'static,
) -> Result<T, WorkerEngineError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| WorkerEngineError::Io(format!("lease preparation failed: {e}")))?
}

/// Remember the recipes generated for this lease (the private list the push
/// step carries into its isolated Git metadata) and keep them out of ordinary
/// commits through the checkout's `info/exclude`.
fn record_generated_recipes(
    git: &crate::engine::git::GitEngine,
    root: &std::path::Path,
    private_dir: &std::path::Path,
    generated: &[String],
) -> Result<(), WorkerEngineError> {
    let invalid = |e: String| WorkerEngineError::Invalid(e);
    let path = private_dir.join("generated-recipes");
    let mut recipes: Vec<String> = crate::data::fs::private_files::read_private_json(&path)
        .map_err(|e| invalid(e.to_string()))?
        .unwrap_or_default();
    recipes.extend(generated.iter().cloned());
    recipes.sort();
    recipes.dedup();
    crate::data::fs::private_files::write_private_json_atomic(&path, &recipes, || Ok(()))
        .map_err(|e| invalid(e.to_string()))?;
    // Generated recipes are host preparation. A deliberate git add -f can
    // still publish one, but committing ordinary agent leftovers cannot.
    let common = git.git_common_dir(root).map_err(WorkerEngineError::from)?;
    let exclude = common.join("info/exclude");
    let mut content = std::fs::read_to_string(&exclude).unwrap_or_default();
    content.push('\n');
    content.push_str(&generated.join("\n"));
    content.push('\n');
    crate::data::fs::config_file::write_config_file_within(&common, &exclude, &content)
        .map_err(|e| invalid(e.to_string()))?;
    Ok(())
}

/// WI 0142 responsiveness: definition resolution, existence checks and the
/// info/exclude edit run off the executor. Barriers order every step.
#[cfg(test)]
mod responsiveness_tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    /// A held filesystem job leaves the one executor thread free; the work
    /// owns its inputs, so a dropped (cancelled) caller lets it finish.
    #[tokio::test(flavor = "current_thread")]
    async fn held_lease_io_leaves_the_executor_free_and_survives_cancellation() {
        let held = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (done, done_rx) = std::sync::mpsc::channel::<()>();
        let job = {
            let (held, release) = (held.clone(), release.clone());
            tokio::spawn(async move {
                off_executor(move || {
                    held.wait();
                    release.wait();
                    done.send(()).unwrap();
                    Ok(())
                })
                .await
            })
        };
        let at_barrier = held.clone();
        tokio::task::spawn_blocking(move || at_barrier.wait())
            .await
            .unwrap();
        // Another request still progresses while the I/O is held.
        assert_eq!(tokio::spawn(async { 3 }).await.unwrap(), 3);
        job.abort();
        assert!(job.await.unwrap_err().is_cancelled());
        let release_job = release.clone();
        tokio::task::spawn_blocking(move || release_job.wait())
            .await
            .unwrap();
        tokio::task::spawn_blocking(move || done_rx.recv().unwrap())
            .await
            .unwrap();
    }

    /// A panic in the work is a typed I/O error, not a hang or an unwind.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_job_is_reported_as_a_typed_io_error() {
        let error = off_executor::<()>(|| panic!("disk gone"))
            .await
            .unwrap_err();
        assert!(matches!(error, WorkerEngineError::Io(_)), "{error:?}");
    }

    /// The exclude edit keeps the generated list and appends once per recipe.
    #[tokio::test(flavor = "current_thread")]
    async fn generated_recipes_are_excluded_without_the_executor() {
        let sandbox = awman_test_support::TestSandbox::for_test(
            awman_test_support::TestCase::component(
                "command::worker::provision::responsiveness_tests::generated_recipes_are_excluded_without_the_executor",
            ),
        );
        let repo = awman_test_support::fixtures::RepoBuilder::new(&sandbox, "repo")
            .file("README.md", "x")
            .init();
        let private = sandbox.work().join("private");
        std::fs::create_dir_all(&private).unwrap();
        let values: std::collections::BTreeMap<String, String> = sandbox
            .env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        // Match the binary's native Git containment setup; without it
        // Windows correctly refuses to spawn Git.
        #[cfg(windows)]
        crate::engine::git::transport::install_windows_spawn(awman_host_shims::spawn_git);
        let git = Arc::new(crate::engine::git::GitEngine::with_env(
            crate::data::config::env::EnvSnapshot::from_full_env(values),
        ));
        let (root, private_dir) = (repo.path().to_path_buf(), private.clone());
        let generated = vec!["/.awman/Dockerfile.claude".to_string()];
        off_executor(move || record_generated_recipes(&git, &root, &private_dir, &generated))
            .await
            .unwrap();
        let list: Vec<String> =
            serde_json::from_slice(&std::fs::read(private.join("generated-recipes")).unwrap())
                .unwrap();
        assert_eq!(list, ["/.awman/Dockerfile.claude"]);
        let exclude = std::fs::read_to_string(repo.path().join(".git/info/exclude")).unwrap();
        assert!(exclude.contains("/.awman/Dockerfile.claude"), "{exclude}");
        sandbox.finish();
    }
}
