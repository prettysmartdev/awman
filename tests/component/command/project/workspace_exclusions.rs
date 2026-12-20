//! Real config loading, checked project views and the final container option.
use super::launch_plan::{fixture, plan, Fixture};
use crate::support;
use awman::data::config::Layer;
use awman::data::project::{ProjectLaunchView, ProjectStore};
use awman::data::workspace::{
    resolve_workspace_exclusions, WorkspaceAccess, WorkspaceExclusionRequest,
};
use awman::engine::container::options::{project_workspace_options, ResolvedContainerOptions};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

fn write_config(root: &Path, value: serde_json::Value) {
    std::fs::create_dir_all(root.join(".awman")).unwrap();
    std::fs::write(root.join(".awman/config.json"), value.to_string()).unwrap();
}

fn repin(f: &mut Fixture) {
    let record = ProjectStore::from_env(&f.env)
        .unwrap()
        .find(f.pin.project_id)
        .unwrap();
    f.pin.config_revision = record.revision.clone();
    let root = f.pin.primary_binding().host_root.clone();
    if f.pin.setup_source == awman::data::project::SetupSource::PrimaryRepo {
        f.pin.setup_root = awman::data::project::SetupRoot::Repo { root: root.clone() };
    }
    f.session = awman::data::session::Session::open_at_git_root(
        root.clone(),
        root,
        awman::data::session::SessionOpenOptions {
            env: Some(f.env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    f.session.pin_project(f.pin.clone(), &record).unwrap();
}

fn resolve(f: &Fixture, selected: Option<&str>) -> ResolvedContainerOptions {
    let full = plan(f, WorkspaceAccess::ReadWrite);
    let selected = match selected {
        Some(slug) => Arc::new(
            full.step_view(
                Some(slug),
                Some(&[slug.to_owned()]),
                WorkspaceAccess::ReadWrite,
            )
            .unwrap()
            .0,
        ),
        None => full,
    };
    let view = ProjectLaunchView::new(
        selected.clone(),
        "codex",
        selected.primary_cwd(),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let declarations = f.session.workspace_exclusion_declarations().unwrap();
    let resolution = resolve_workspace_exclusions(WorkspaceExclusionRequest {
        declarations: &declarations,
        mounts: &view.exclusion_mounts(),
        overlays: &[],
        invoking_cwd: f.session.working_dir(),
    })
    .unwrap();
    assert!(resolution.warnings().is_empty());
    let view = view
        .with_workspace_exclusions(resolution.into_plans())
        .unwrap();
    ResolvedContainerOptions::resolve_in(project_workspace_options(&view), &f.env).unwrap()
}

#[test]
fn both_setup_modes_primary_choices_and_secondary_only_steps_keep_each_repos_rules() {
    for owned in [false, true] {
        for files in [false, true] {
            let s = support::sandbox("command::project::workspace_exclusions::both_setup_modes_primary_choices_and_secondary_only_steps_keep_each_repos_rules");
            let mut f = fixture(&s, owned, false);
            let key = if files {
                "excludedFiles"
            } else {
                "excludedDirs"
            };
            awman_test_support::fixtures::ConfigTree::new()
                .global(json!({"workspace":{key:["node_modules","node_modules"]}}))
                .write(&s, None);
            for (i, binding) in f.pin.bindings.iter().enumerate() {
                for path in ["node_modules", "vendor", ".next", "dist"] {
                    let path = binding.host_root.join(path);
                    if files {
                        std::fs::write(path, "host").unwrap();
                    } else {
                        std::fs::create_dir(path).unwrap();
                    }
                }
                let rules = if i == 0 {
                    vec!["vendor"]
                } else {
                    vec!["node_modules", ".next", ".next"]
                };
                write_config(&binding.host_root, json!({"workspace":{key:rules}}));
            }
            let store = ProjectStore::from_env(&f.env).unwrap();
            let r = store.find(f.pin.project_id).unwrap();
            store
                .update_settings(r.metadata.id, &r.revision, &mut |doc| {
                    doc["workspace"] = json!({key:["node_modules","dist","dist"]});
                    Ok(())
                })
                .unwrap();
            for primary in [0, 1] {
                f.pin.primary = f.pin.bindings[primary].id;
                repin(&mut f);
                let all = resolve(&f, None);
                assert_eq!(all.workspace_exclusions.len(), 2);
                for (i, binding) in f.pin.bindings.iter().enumerate() {
                    let plan = all
                        .workspace_exclusions
                        .iter()
                        .find(|p| p.binding() == Some(binding.id))
                        .unwrap();
                    let names: Vec<_> = plan
                        .targets()
                        .iter()
                        .map(|t| t.relative().as_str())
                        .collect();
                    assert_eq!(
                        names,
                        if i == 0 {
                            vec!["node_modules", "vendor", "dist"]
                        } else {
                            vec!["node_modules", ".next", "dist"]
                        }
                    );
                    for target in plan.targets() {
                        assert_eq!(
                            target.guest_target(),
                            plan.guest_root().join(target.relative().as_str())
                        );
                    }
                    let sources: Vec<_> = plan.targets()[0]
                        .sources()
                        .iter()
                        .map(|s| s.layer)
                        .collect();
                    assert_eq!(
                        sources,
                        if i == 0 {
                            vec![Layer::Global, Layer::Project]
                        } else {
                            vec![Layer::Global, Layer::Repo, Layer::Project]
                        }
                    );
                }
                let secondary = &f.pin.bindings[1 - primary];
                let narrowed = resolve(&f, Some(secondary.slug.as_str()));
                assert_eq!(narrowed.workspace_exclusions.len(), 1);
                assert_eq!(
                    narrowed.workspace_exclusions[0].binding(),
                    Some(secondary.id)
                );
                assert_eq!(
                    narrowed.workspace_exclusions[0].targets(),
                    all.workspace_exclusions
                        .iter()
                        .find(|p| p.binding() == Some(secondary.id))
                        .unwrap()
                        .targets()
                );
            }
            // Removing duplicates at two sources cannot erase the global rule.
            for b in &f.pin.bindings {
                write_config(&b.host_root, json!({"workspace":{key:[]}}));
            }
            let r = store.find(f.pin.project_id).unwrap();
            store
                .update_settings(r.metadata.id, &r.revision, &mut |doc| {
                    doc["workspace"] = json!({key:[]});
                    Ok(())
                })
                .unwrap();
            repin(&mut f);
            for p in resolve(&f, None).workspace_exclusions {
                assert_eq!(p.targets().len(), 1);
                assert_eq!(p.targets()[0].sources()[0].layer, Layer::Global);
            }
            s.finish();
        }
    }
}

#[test]
fn global_misses_are_checked_per_selected_mount_again_on_the_next_launch() {
    for owned in [false, true] {
        let s = support::sandbox("command::project::workspace_exclusions::global_misses_are_checked_per_selected_mount_again_on_the_next_launch");
        let mut f = fixture(&s, owned, true);
        awman_test_support::fixtures::ConfigTree::new()
            .global(json!({"workspace":{"excludedDirs":["app/node_modules"],"excludedFiles":["app/host-only"]}}))
            .write(&s, None);
        let api = f.pin.bindings[0].host_root.clone();
        let web = f.pin.bindings[1].host_root.clone();
        std::fs::create_dir_all(web.join("app/node_modules")).unwrap();
        std::fs::write(web.join("app/host-only"), "host").unwrap();
        repin(&mut f);
        let all = resolve(&f, None);
        assert_eq!(all.workspace_exclusions.len(), 1);
        assert_eq!(all.workspace_exclusions[0].host_root(), web);
        assert_eq!(all.workspace_exclusions[0].targets().len(), 2);
        assert!(resolve(&f, Some("api")).workspace_exclusions.is_empty());
        assert!(!api.join("app").exists());
        std::fs::create_dir_all(api.join("app/node_modules")).unwrap();
        std::fs::write(api.join("app/host-only"), "host").unwrap();
        let next = resolve(&f, Some("api"));
        assert_eq!(next.workspace_exclusions.len(), 1);
        assert_eq!(next.workspace_exclusions[0].targets().len(), 2);
        s.finish();
    }
}
