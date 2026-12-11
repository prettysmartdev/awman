//! Skills are copied from held no-follow handles, never from host aliases.
#[cfg(unix)]
mod unix {
    use awman::data::{
        fs::SkillDirs,
        project::{ProjectDirName, ProjectId, ProjectName, SetupRoot},
    };
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn native_masks_revalidate_directory_identity_and_exact_mount_pairs() {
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
                agent::AgentRunOptions,
                container::options::{OverlayPermission, ResolvedContainerOptions},
            },
        };
        let w = World::new("security::project::skills::unix::native_masks_revalidate_directory_identity_and_exact_mount_pairs");
        let project = w.create("Masks", SetupSource::Project);
        let mut session = w.tab(project.metadata.id, None, None);
        ProjectSessionBinder::new(&w.store(), &w.git())
            .with_env(&w.env)
            .pin_for_invocation(&mut session, &BindingAuthorizer::LocalOwner)
            .unwrap();
        let source = w.web.join(".agents/skills");
        fs::create_dir_all(source.join("unselected")).unwrap();
        fs::write(source.join("unselected/SKILL.md"), "unselected").unwrap();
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
        let options = engines
            .agent_engine
            .build_options(
                &session,
                &agent,
                &AgentRunOptions {
                    workspace_plan: plan.clone(),
                    ..Default::default()
                },
            )
            .unwrap();
        let error = engines
            .agent_engine
            .build_options(
                &session,
                &agent,
                &AgentRunOptions {
                    workspace_plan: plan,
                    working_dir_override: Some("/workspace/repos/web/.agents/skills".into()),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("skill_delivery_unsupported") && error.contains("working directory"),
            "{error}"
        );
        let launch = ResolvedContainerOptions::resolve_in(options, &w.env).unwrap();
        let validate = |options: &ResolvedContainerOptions| {
            options.validate_project_workspace(options.project_workspace.as_ref().unwrap())
        };
        validate(&launch).unwrap();
        // An absent discovery location needs a final check too: another
        // process can create it while image/build preparation is in flight.
        let late = w.api.join(".agents/skills");
        fs::create_dir_all(late.join("injected")).unwrap();
        fs::write(late.join("injected/SKILL.md"), "not selected").unwrap();
        let late_refused = validate(&launch).is_err();
        fs::remove_dir_all(&late).unwrap();
        assert!(late_refused, "new secondary native discovery directory");
        let index = launch
            .overlays
            .iter()
            .position(|m| {
                m.container_path == std::path::Path::new("/workspace/repos/web/.agents/skills")
            })
            .unwrap();
        for mutation in 0..7 {
            let mut forged = launch.clone();
            match mutation {
                0 => forged.overlays[index].permission = OverlayPermission::ReadWrite,
                1 => forged.overlays[index].container_path.push("other"),
                2 => {
                    let mount = forged.overlays[index].clone();
                    forged.overlays.push(mount);
                }
                3 => {
                    forged.overlays.remove(index);
                }
                4 => forged.overlays[index].host_path = source.clone(),
                5 => forged.project_skill_discovery = None,
                _ => {
                    forged.project_skill_masks.clear();
                    forged.overlays.remove(index);
                }
            }
            assert!(validate(&forged).is_err(), "mask mutation {mutation}");
        }
        // Replacement by a real empty directory is a source change too; it
        // must not pass merely because no symlink or extra file is present.
        let carrier = &launch.overlays[index].host_path;
        fs::write(carrier.join("injected"), "not empty").unwrap();
        assert!(validate(&launch).is_err(), "nonempty mask carrier");
        fs::remove_file(carrier.join("injected")).unwrap();
        let saved_carrier = carrier.with_extension("saved");
        fs::rename(carrier, &saved_carrier).unwrap();
        fs::create_dir(carrier).unwrap();
        let carrier_refused = validate(&launch).is_err();
        fs::remove_dir(carrier).unwrap();
        symlink(&saved_carrier, carrier).unwrap();
        let carrier_link_refused = validate(&launch).is_err();
        fs::remove_file(carrier).unwrap();
        fs::rename(&saved_carrier, carrier).unwrap();
        let ancestor = w.web.join(".agents");
        for destination in [&source, &ancestor] {
            let saved = destination.with_extension("saved");
            fs::rename(destination, &saved).unwrap();
            fs::create_dir_all(&source).unwrap();
            let refused = validate(&launch).is_err();
            fs::remove_dir_all(destination).unwrap();
            fs::rename(&saved, destination).unwrap();
            assert!(
                refused,
                "replaced native directory {}",
                destination.display()
            );
        }
        validate(&launch).unwrap();
        assert!(carrier_refused, "replaced private empty mask carrier");
        assert!(carrier_link_refused, "symlinked private empty mask carrier");
        assert_eq!(
            fs::read_to_string(source.join("unselected/SKILL.md")).unwrap(),
            "unselected"
        );
    }

    #[test]
    fn late_discovery_is_refused_for_empty_selection_and_unknown_adapters() {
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
        let w = World::new("security::project::skills::unix::late_discovery_is_refused_for_empty_selection_and_unknown_adapters");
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
            assert!(launch.project_skill_masks.is_empty());
            let validate =
                || launch.validate_project_workspace(launch.project_workspace.as_ref().unwrap());
            validate().unwrap();
            for root in [&w.api, &w.web, &w.api.join("src")] {
                let late = root.join(".agents/skills");
                fs::create_dir_all(late.join("injected")).unwrap();
                fs::write(late.join("injected/SKILL.md"), "unselected").unwrap();
                let refused = validate().is_err();
                fs::remove_dir_all(&late).unwrap();
                assert!(refused, "{agent}: newly created {}", late.display());
                // No-follow still applies to newly appearing paths.
                symlink(w.s.home(), &late).unwrap();
                let link_refused = validate().is_err();
                fs::remove_file(&late).unwrap();
                assert!(link_refused, "{agent}: symlink {}", late.display());
                validate().unwrap();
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
