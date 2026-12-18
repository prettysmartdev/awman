//! Skills are copied from held no-follow handles, never from host aliases.
//! Repository skill folders are inventoried for warnings and never masked.
#[cfg(unix)]
mod unix {
    use awman::data::{
        fs::SkillDirs,
        project::{ProjectDirName, ProjectId, ProjectName, SetupRoot},
    };
    use std::{fs, os::unix::fs::symlink};

    /// Every mount beneath `/workspace/repos` is one of the plan's own
    /// repository roots or exact protected Git mounts, and no skill mask
    /// carrier exists: awman never hides a skill folder in a repository.
    fn assert_no_repository_masks(
        launch: &awman::engine::container::options::ResolvedContainerOptions,
        context: &str,
    ) {
        let view = launch.project_workspace.as_ref().expect("project launch");
        let roots: Vec<_> = view
            .plan()
            .repos()
            .iter()
            .map(|repo| repo.guest_path.clone())
            .collect();
        for mount in &launch.overlays {
            if mount.container_path.starts_with("/workspace/repos") {
                assert!(
                    roots.contains(&mount.container_path)
                        || view.plan().git_plans().iter().any(|plan| {
                            plan.is_plan_mount(awman::data::git_layout::MountRef {
                                host: &mount.host_path,
                                guest: &mount.container_path,
                                permission: mount.permission,
                            })
                        }),
                    "{context}: extra mount inside a repository: {mount:?}"
                );
            }
            assert!(
                !mount
                    .host_path
                    .to_string_lossy()
                    .contains("awman-skill-mask"),
                "{context}: mask carrier {mount:?}"
            );
        }
    }

    /// A skill folder in a sibling repository is visible to the agent and
    /// reported when it shares a delivered name, never masked; the working
    /// directory may even be inside it.
    /// Only the plan's own mounts may sit beneath `/workspace/repos`, so a
    /// forged extra mount there is still refused.
    #[test]
    fn repository_skill_folders_are_reported_never_masked_and_extra_repo_mounts_stay_refused() {
        use crate::command::project::journeys::World;
        use awman::{
            command::{
                dispatch::Engines,
                project::{
                    launch_plan::{resolve_launch_plan, LaunchPlanRequest},
                    session::{BindingAuthorizer, ProjectSessionBinder},
                },
            },
            data::{
                project::SetupSource,
                session::AgentName,
                skill_warning::{SkillOutcome, SkillSourceKind, SkillWarningKind},
                workspace::WorkspaceAccess,
            },
            engine::{
                agent::AgentRunOptions,
                container::options::{OverlayPermission, OverlaySpec, ResolvedContainerOptions},
            },
        };
        let w = World::new("security::project::skills::unix::repository_skill_folders_are_reported_never_masked_and_extra_repo_mounts_stay_refused");
        let project = w.create("Visible", SetupSource::Project);
        let mut session = w.tab(project.metadata.id, None, None);
        ProjectSessionBinder::new(&w.store(), &w.git())
            .with_env(&w.env)
            .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
            .unwrap();
        let source = w.web.join(".agents/skills");
        fs::create_dir_all(source.join("unselected")).unwrap();
        fs::write(source.join("unselected/SKILL.md"), "SENTINEL-BODY-0160").unwrap();
        // A delivered project skill with the same name makes the folder a
        // genuine collision; presence alone would not be reported.
        let delivered = project.dir.join(".awman/skills/unselected");
        fs::create_dir_all(&delivered).unwrap();
        fs::write(delivered.join("SKILL.md"), "project skill").unwrap();
        let engines = Engines::for_env(w.env.clone()).unwrap();
        let agent = AgentName::new("codex").unwrap();
        let plan = resolve_launch_plan(
            &session,
            engines.agent_engine.runtime().as_ref(),
            &w.git(),
            LaunchPlanRequest {
                access: WorkspaceAccess::ReadWrite,
                agent: Some(&agent),
                other_guest_paths: vec![],
                checkouts: &[],
            },
        )
        .unwrap();
        for cwd in [None, Some("/workspace/repos/web/.agents/skills")] {
            let options = engines
                .agent_engine
                .build_options(
                    &session,
                    &agent,
                    &AgentRunOptions {
                        workspace_plan: plan.clone(),
                        working_dir_override: cwd.map(Into::into),
                        ..Default::default()
                    },
                )
                .unwrap_or_else(|e| panic!("{cwd:?}: {e}"));
            let launch = ResolvedContainerOptions::resolve_in(options, &w.env).unwrap();
            let validate = |options: &ResolvedContainerOptions| {
                options.validate_project_workspace(options.project_workspace.as_ref().unwrap())
            };
            validate(&launch).unwrap();
            assert_no_repository_masks(&launch, &format!("{cwd:?}"));
            let warning = launch
                .skill_warnings
                .iter()
                .find(|w| {
                    w.kind == SkillWarningKind::RepositoryDiscovery
                        && w.other.as_ref().is_some_and(|o| o.path == source)
                })
                .unwrap_or_else(|| panic!("{cwd:?}: {:?}", launch.skill_warnings));
            assert_eq!(warning.outcome, SkillOutcome::AgentDecides);
            assert!(
                matches!(
                    &warning.other.as_ref().unwrap().source,
                    SkillSourceKind::RepositoryDiscovery { repository, declared: true }
                        if repository == "web"
                ),
                "{warning:?}"
            );
            let text = warning.text();
            assert!(
                text.contains("the agent's own precedence decides"),
                "{text}"
            );
            assert!(text.contains(&source.display().to_string()), "{text}");
            assert!(text.contains("To resolve:"), "{text}");
            assert!(!text.contains("SENTINEL-BODY-0160"), "{text}");
            let mut forged = launch.clone();
            forged.overlays.push(OverlaySpec {
                host_path: w.s.work().to_path_buf(),
                container_path: "/workspace/repos/web/.agents/skills".into(),
                permission: OverlayPermission::ReadOnly,
            });
            assert!(
                validate(&forged).is_err(),
                "{cwd:?}: forged repository mount"
            );
        }
        assert_eq!(
            fs::read_to_string(source.join("unselected/SKILL.md")).unwrap(),
            "SENTINEL-BODY-0160"
        );
    }

    /// A discovery folder (or a link) created after the options were built
    /// never fails the final validation, for a known or an undeclared
    /// adapter: the inventory is advisory and nothing was sealed.
    #[test]
    fn late_discovery_never_refuses_a_launch_for_known_or_undeclared_adapters() {
        use crate::command::project::journeys::World;
        use awman::{
            command::{
                dispatch::Engines,
                project::{
                    launch_plan::{resolve_launch_plan, LaunchPlanRequest},
                    session::{BindingAuthorizer, ProjectSessionBinder},
                },
            },
            data::{project::SetupSource, session::AgentName, workspace::WorkspaceAccess},
            engine::{
                agent::{registry::AgentRegistry, AgentRunOptions},
                container::options::ResolvedContainerOptions,
            },
        };
        let w = World::new("security::project::skills::unix::late_discovery_never_refuses_a_launch_for_known_or_undeclared_adapters");
        let project = w.create("Empty", SetupSource::Project);
        let path = project.dir.join(".awman/agents/reviewer.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "schema = 1\ndisplay_name = \"Reviewer\"\n[run]\ncommand = [\"reviewer\"]\n[image]\ninstall = [\"true\"]\n").unwrap();
        let reviewer = AgentName::new("reviewer").unwrap();
        let untrusted =
            AgentRegistry::load_untrusted(&w.env, &reviewer, Some(&project.dir)).unwrap();
        AgentRegistry::record_approval(&w.env, untrusted.definition(), Some(&project.dir)).unwrap();
        let mut session = w.tab(project.metadata.id, None, Some("src"));
        ProjectSessionBinder::new(&w.store(), &w.git())
            .with_env(&w.env)
            .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
            .unwrap();
        let engines = Engines::for_env(w.env.clone()).unwrap();
        for agent in [AgentName::new("codex").unwrap(), reviewer] {
            let plan = resolve_launch_plan(
                &session,
                engines.agent_engine.runtime().as_ref(),
                &w.git(),
                LaunchPlanRequest {
                    access: WorkspaceAccess::ReadWrite,
                    agent: Some(&agent),
                    other_guest_paths: vec![],
                    checkouts: &[],
                },
            )
            .unwrap();
            let options = engines
                .agent_engine
                .build_options(
                    &session,
                    &agent,
                    &AgentRunOptions {
                        workspace_plan: plan,
                        ..Default::default()
                    },
                )
                .unwrap();
            let launch = ResolvedContainerOptions::resolve_in(options, &w.env).unwrap();
            assert_no_repository_masks(&launch, agent.as_str());
            let validate =
                || launch.validate_project_workspace(launch.project_workspace.as_ref().unwrap());
            validate().unwrap();
            for root in [&w.api, &w.web, &w.api.join("src")] {
                let late = root.join(".agents/skills");
                fs::create_dir_all(late.join("injected")).unwrap();
                fs::write(late.join("injected/SKILL.md"), "unselected").unwrap();
                let created = validate();
                fs::remove_dir_all(&late).unwrap();
                created
                    .unwrap_or_else(|e| panic!("{agent}: newly created {}: {e}", late.display()));
                // Links are never followed, and never refuse either.
                symlink(w.s.home(), &late).unwrap();
                let linked = validate();
                fs::remove_file(&late).unwrap();
                linked.unwrap_or_else(|e| panic!("{agent}: symlink {}: {e}", late.display()));
            }
        }
    }

    #[test]
    fn selected_skill_symlink_escapes_and_hardlink_aliases_are_refused() {
        let s = crate::support::sandbox("security::project::skills::unix::selected_skill_symlink_escapes_and_hardlink_aliases_are_refused");
        let env = crate::support::env_snapshot(&s);
        let root = s.work().join("project");
        let id = ProjectId::new();
        let setup = SetupRoot::Project {
            root: root.clone(),
            project_id: id,
            dir_name: ProjectDirName::derive(&ProjectName::parse("Example").unwrap(), id, &[]),
        };
        let dirs = SkillDirs::from_setup_root(&env, &setup).unwrap();
        let skills = dirs.repo_dir().unwrap();
        fs::create_dir_all(root.join(".awman")).unwrap();
        let outside = s.work().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("SKILL.md"), "outside").unwrap();
        symlink(&outside, &skills).unwrap();
        assert!(dirs.resolve(false, &[]).is_err(), "root link");
        fs::remove_file(&skills).unwrap();
        fs::create_dir_all(&skills).unwrap();
        symlink(&outside, skills.join(".library")).unwrap();
        assert!(
            dirs.resolve(false, &[]).is_err(),
            "unsafe helper-only setup"
        );
        fs::remove_file(skills.join(".library")).unwrap();
        fs::create_dir_all(skills.join("guide")).unwrap();
        symlink(outside.join("SKILL.md"), skills.join("guide/SKILL.md")).unwrap();
        assert!(dirs.resolve(false, &[]).is_err(), "marker link");
        fs::remove_file(skills.join("guide/SKILL.md")).unwrap();
        fs::write(skills.join("guide/SKILL.md"), "safe marker").unwrap();
        symlink(&outside, skills.join("guide/support")).unwrap();
        assert!(dirs.resolve(false, &[]).is_err(), "support directory link");
        fs::remove_file(skills.join("guide/support")).unwrap();
        fs::hard_link(outside.join("SKILL.md"), skills.join("guide/support.txt")).unwrap();
        assert!(
            dirs.resolve(false, &[]).is_err(),
            "multiply linked support file"
        );
        fs::remove_file(skills.join("guide/support.txt")).unwrap();
        fs::remove_dir_all(&skills).unwrap();
        fs::remove_dir(root.join(".awman")).unwrap();
        symlink(&outside, root.join(".awman")).unwrap();
        assert!(
            dirs.resolve(false, &[]).is_err(),
            "ancestor link, even with missing skills"
        );
    }

    #[test]
    fn traversal_names_and_library_metadata_symlinks_are_refused() {
        let s = crate::support::sandbox("security::project::skills::unix::traversal_names_and_library_metadata_symlinks_are_refused");
        let dirs = SkillDirs::from_env(&crate::support::env_snapshot(&s), None).unwrap();
        for name in ["../outside", "library/../outside", "/absolute", "library/."] {
            assert!(dirs.resolve(false, &[name.into()]).is_err(), "{name}");
        }
        let library = dirs.library_dir("library");
        fs::create_dir_all(library.join("skills/guide")).unwrap();
        fs::write(library.join("skills/guide/SKILL.md"), "guide").unwrap();
        let metadata = s.work().join("metadata");
        fs::write(
            &metadata,
            r#"{"source":"fixture","owner":"fixture","repo":"library","subdir":"skills"}"#,
        )
        .unwrap();
        symlink(&metadata, library.join(".awman.json")).unwrap();
        assert!(dirs.resolve(false, &["library/guide".into()]).is_err());
    }

    /// The global skill library is host-owned: reads open files directly, so
    /// nothing is created beside or inside it, and concurrent readers never
    /// see one another's pins as hard links.
    #[test]
    fn host_owned_skill_library_reads_create_nothing_and_run_concurrently() {
        let s = crate::support::sandbox("security::project::skills::unix::host_owned_skill_library_reads_create_nothing_and_run_concurrently");
        let dirs = SkillDirs::from_env(&crate::support::env_snapshot(&s), None).unwrap();
        let global = dirs.global_dir();
        fs::create_dir_all(global.join("guide")).unwrap();
        fs::write(global.join("guide/SKILL.md"), "guide").unwrap();
        let library = dirs.library_dir("library");
        fs::create_dir_all(library.join("skills/review")).unwrap();
        fs::write(library.join("skills/review/SKILL.md"), "review").unwrap();
        fs::write(
            library.join(".awman.json"),
            r#"{"source":"fixture","owner":"fixture","repo":"library","subdir":"skills"}"#,
        )
        .unwrap();
        let tree = |root: &std::path::Path| {
            let mut names: Vec<_> = walkdir(root);
            names.sort();
            names
        };
        let data_home = global.parent().unwrap().to_path_buf();
        let before = tree(&data_home);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        for _ in 0..25 {
                            let resolved = dirs.resolve(true, &[]).unwrap();
                            assert_eq!(resolved.names().len(), 2, "{:?}", resolved.names());
                        }
                    })
                })
                .collect();
            for reader in readers {
                reader.join().unwrap();
            }
        });
        assert_eq!(tree(&data_home), before);
    }

    fn walkdir(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if fs::symlink_metadata(&path).unwrap().is_dir() {
                    pending.push(path.clone());
                }
                out.push(path);
            }
        }
        out
    }
}
