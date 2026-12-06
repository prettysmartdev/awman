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
    for name in &names {
        let agent = AgentName::new(name.as_str()).map_err(|e| invalid(e.to_string()))?;
        crate::engine::agent::AgentRegistry::resolve_for_session(session, &agent)
            .map_err(|e| invalid(e.to_string()))?;
    }
    let builder = if super::images::supported(engines.runtime.as_ref()) {
        Some(
            super::images::LeaseImageBuilder::new(
                engines.runtime.clone(),
                session,
                db.clone(),
                lease,
            )
            .map_err(|e| invalid(e.to_string()))?,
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
            .map_err(|e| invalid(e.to_string()))?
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
                .map_err(|e| invalid(e.to_string()))?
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
                    .map_err(|e| invalid(e.to_string()))?;
            }
            // Repositories with no recipe share awman's default project
            // image, built from the written template.
            None => {
                let base_repo =
                    crate::data::image_inputs::RepoKey::from_label("awman/default-base");
                let hash = {
                    let inputs = inputs.clone();
                    builder
                        .blocking(move || inputs.default_project_inputs())
                        .await
                        .map_err(|e| invalid(e.to_string()))?
                };
                binding.project =
                    crate::data::image_tags::lease_project_image_tag(&base_repo, &hash);
                let path = private_dir.join("Dockerfile.project");
                crate::data::fs::config_file::write_config_file_within(
                    private_dir,
                    &path,
                    crate::data::templates::project_dockerfile_dev(),
                )
                .map_err(|e| invalid(e.to_string()))?;
                let template = crate::engine::agent::image_freshness::StagedBuild::template(
                    crate::engine::container::BuildRequest::runtime(
                        &binding.project,
                        &path,
                        session.git_root(),
                        false,
                    ),
                    hash,
                );
                project_id = builder
                    .prepare(
                        &template,
                        base_repo,
                        crate::data::worker::lease_images::LeaseImageKind::Project,
                    )
                    .await
                    .map_err(|e| invalid(e.to_string()))?;
            }
        }
    }
    let mut generated = Vec::new();
    for name in &names {
        let agent = AgentName::new(name.as_str()).map_err(|e| invalid(e.to_string()))?;
        if paths.agent_dockerfile(name).exists() {
            continue;
        }
        if !crate::engine::agent::first_party::is_first_party(name) {
            return Err(invalid(format!("agent '{name}' has no Dockerfile; run `awman init --agent {name}` in the repository")));
        }
        let definition = engines
            .agent_engine
            .resolve_definition(session, &agent)
            .map_err(|e| invalid(e.to_string()))?;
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
        .map_err(|e| invalid(e.to_string()))?;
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
                .map_err(|e| invalid(e.to_string()))?;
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
                .map_err(|e| invalid(e.to_string()))?;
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
        let common = engines
            .git_engine
            .git_common_dir(session.git_root())
            .map_err(|e| invalid(e.to_string()))?;
        let exclude = common.join("info/exclude");
        let mut content = std::fs::read_to_string(&exclude).unwrap_or_default();
        content.push('\n');
        content.push_str(&generated.join("\n"));
        content.push('\n');
        crate::data::fs::config_file::write_config_file_within(&common, &exclude, &content)
            .map_err(|e| invalid(e.to_string()))?;
    }
    Ok(())
}
