//! `awman new skill` — agent authoring and pulling skill libraries.
//!
//! Split out of `commands/new.rs` by WI 0114 F-51: `run_with_frontend` was
//! one 530-line `match` over three unrelated scaffolds.

use super::*;

/// Run `awman new skill`.
pub(super) async fn run(
    command: &NewCommand,
    f: NewSkillFlags,
    frontend: &mut dyn NewCommandFrontend,
) -> Result<NewOutcome, CommandError> {
    // Also keep typed command callers on the catalogue's conflict contract.
    if f.project {
        for (flag, supplied) in [
            ("global", f.global),
            ("pull", f.pull.is_some()),
            ("pull-all", f.pull_all),
            ("subdir", f.subdir.is_some()),
        ] {
            if supplied {
                return Err(CommandError::mutually_exclusive(
                    &["new", "skill"],
                    "project",
                    flag,
                ));
            }
        }
    }
    let project_scope = if f.project {
        Some(crate::command::project::authoring::require_project_skill_scope(&command.session)?)
    } else {
        None
    };
    Ok({
        if f.pull_all {
            let skill_dirs = match SkillDirs::from_env(command.session.env(), None) {
                Ok(dirs) => dirs,
                Err(error) => {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("new skill: failed to resolve skill dirs: {error}"),
                    });
                    return Err(CommandError::from(error));
                }
            };
            let slugs = skill_dirs.list_libraries();
            let results = pull_all_libraries(&command.engines.git_engine, &skill_dirs);
            let mut libraries = Vec::with_capacity(results.len());
            let mut successes = 0usize;
            let mut failures = 0usize;

            for (slug, result) in slugs.into_iter().zip(results) {
                match result {
                    Ok(outcome) => {
                        if let Some(warning) = &outcome.sparse_fallback_warning {
                            frontend.write_message(UserMessage {
                                level: MessageLevel::Warning,
                                text: warning.clone(),
                            });
                        }
                        frontend.write_message(pull_success_message(&outcome));
                        successes += 1;
                        libraries.push(pull_library_outcome(outcome));
                    }
                    Err(error) => {
                        frontend.write_message(UserMessage {
                            level: MessageLevel::Error,
                            text: format!("Failed to pull '{slug}': {error}"),
                        });
                        failures += 1;
                        let dir = skill_dirs.library_dir(&slug).display().to_string();
                        libraries.push(PullLibraryOutcome {
                            slug,
                            dir,
                            updated: false,
                            skills_found: Vec::new(),
                            error: Some(error.to_string()),
                        });
                    }
                }
            }

            if libraries.is_empty() {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Info,
                    text: "no skill libraries pulled yet".to_string(),
                });
            } else {
                frontend.write_message(UserMessage {
                    level: if failures == 0 {
                        MessageLevel::Info
                    } else {
                        MessageLevel::Error
                    },
                    text: format!(
                        "Skill library refresh complete: {successes} succeeded, {failures} failed."
                    ),
                });
            }

            NewOutcome::Skill(NewSkillOutcome {
                global: false,
                path: None,
                pull: true,
                libraries,
            })
        } else if let Some(target) = &f.pull {
            let skill_dirs = match SkillDirs::from_env(command.session.env(), None) {
                Ok(dirs) => dirs,
                Err(error) => {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("new skill: failed to resolve skill dirs: {error}"),
                    });
                    return Err(CommandError::from(error));
                }
            };
            let outcome = match resolve_pull_target(target)
                .map_err(CommandError::Other)
                .and_then(|target| {
                    pull_library(
                        &command.engines.git_engine,
                        &skill_dirs,
                        target,
                        f.subdir.as_deref(),
                    )
                }) {
                Ok(outcome) => outcome,
                Err(error) => {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("new skill: failed to pull skill library: {error}"),
                    });
                    return Err(error);
                }
            };
            if let Some(warning) = &outcome.sparse_fallback_warning {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: warning.clone(),
                });
            }
            frontend.write_message(pull_success_message(&outcome));
            let path = outcome.dir.display().to_string();
            NewOutcome::Skill(NewSkillOutcome {
                global: false,
                path: Some(path),
                pull: true,
                libraries: vec![pull_library_outcome(outcome)],
            })
        } else {
            require_authoring_runtime(&command.engines, "new skill", frontend)?;
            // Admit the launch before any question, and before the seed
            // exists (WI 0118): nothing it decides depends on the answers.
            let prepared = prepare_new(command, "new skill", f.global, frontend).await?;
            if let Some(scope) = &project_scope {
                // Admission re-reads the project under its use and writable
                // setup leases. Keep that admission through writing/authoring.
                if prepared.project.as_ref().map(|p| p.setup_root()) != Some(scope) {
                    return Err(CommandError::ProjectPlanMissing);
                }
            }
            let headless = command.modes.non_interactive;
            let title = f.input.title(headless, || frontend.ask_skill_name())?;
            // Refuse a name that is too long before asking anything else.
            let name = crate::command::work_item::spec_service::slugify(&title);
            if name.len() > 64 {
                return Err(CommandError::InvalidArgumentValue {
                    command: vec!["new".into(), "skill".into()],
                    argument: "title".into(),
                    reason: "the skill name must be at most 64 characters".into(),
                });
            }
            let summary = f.input.summary(headless, || frontend.ask_skill_summary())?;
            // Author into the same folder this agent selects for delivery.
            let setup = project_scope.unwrap_or_else(|| {
                crate::command::project::authoring::authoring_setup_root(&command.session)
            });
            let dirs = SkillDirs::from_setup_root(command.session.env(), &setup)?;
            let dir = if f.global {
                dirs.global_dir().into()
            } else if f.project {
                // An explicit assertion always targets this project-owned
                // root, even when it has no active skills for delivery yet.
                setup.skills_dir()
            } else if command.session.project().is_some() {
                crate::command::project::skills::selection(
                    &command.session,
                    &setup,
                    &prepared.definition(),
                )
                .authoring
            } else {
                SkillDirs::repo_dir_for(setup.path())
            }
            .join(&name);
            let path = dir.join("SKILL.md");
            let metadata =
                serde_yaml::to_string(&serde_json::json!({"name": name, "description": summary}))
                    .map_err(|e| CommandError::Other(e.to_string()))?;
            let seed = format!("---\n{metadata}---\n\n# {title}\n");
            let root = if f.global {
                crate::data::fs::data_paths::data_home(command.session.env())?.into()
            } else {
                setup.path().to_path_buf()
            };
            if f.project {
                prepared
                    .project
                    .as_ref()
                    .ok_or(CommandError::ProjectPlanMissing)?
                    .revalidate(&command.session)
                    .await?;
            }
            require_destination(&prepared, f.global, &path, "new skill", frontend)?;
            let created_dirs = missing_dirs(&dir);
            write_seed(&root, &path, &seed)?;
            author_artifact(
                command,
                crate::data::fs::edit_target::ArtifactKind::Skill,
                &path,
                f.global,
                summary,
                prepared,
                CreatedSeed {
                    files: vec![(path.clone(), seed.into_bytes())],
                    dirs: created_dirs,
                },
                frontend,
            )
            .await?;
            NewOutcome::Skill(NewSkillOutcome {
                global: f.global,
                path: Some(path.display().to_string()),
                pull: false,
                libraries: Vec::new(),
            })
        }
    })
}
