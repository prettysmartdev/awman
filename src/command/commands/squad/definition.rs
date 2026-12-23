//! Whole-candidate resolution and task definition review.
use std::collections::BTreeMap;
use std::path::Path;

use super::gateway::{CreateTask, UpdateTask, MAX_INTERVAL_SECS, MIN_INTERVAL_SECS};
use crate::command::error::CommandError;
use crate::data::config::{
    file::{ConfigFile, FileKind},
    SquadConfig,
};
use crate::data::fs::task_store::{MountScope, TaskWorkspace};
use crate::data::squad_task_editor::*;
use crate::engine::container::naming::validate_task_slug;

pub(crate) struct ResolvedDefinition {
    pub create: Option<CreateTask>,
    pub update: UpdateTask,
    pub pool: Option<BTreeMap<String, Vec<String>>>,
}

pub(super) fn issue(
    code: TaskEditorIssueCode,
    field: TaskEditorField,
    message: impl ToString,
) -> TaskEditorIssue {
    TaskEditorIssue {
        code,
        field,
        message: message.to_string(),
    }
}

fn changed<T: Clone + PartialEq>(edit: &Change<T>, own: &T) -> Option<T> {
    match edit {
        Change::Set(value) if value != own => Some(value.clone()),
        _ => None,
    }
}

fn override_change<T: Clone + PartialEq>(
    edit: &OverrideEdit<T>,
    own: &Option<T>,
) -> Option<Option<T>> {
    match edit {
        OverrideEdit::Keep => None,
        OverrideEdit::Set(value) if own.as_ref() != Some(value) => Some(Some(value.clone())),
        OverrideEdit::Inherit if own.is_some() => Some(None),
        _ => None,
    }
}

pub(super) fn pool_entries(
    map: impl IntoIterator<Item = (String, Vec<String>)>,
) -> Vec<TaskPoolAgent> {
    let sorted: BTreeMap<_, _> = map.into_iter().collect();
    sorted
        .into_iter()
        .map(|(agent, models)| TaskPoolAgent { agent, models })
        .collect()
}

pub(crate) fn resolve_candidate(
    baseline: &TaskEditorBaseline,
    candidate: &TaskEditorCandidate,
) -> (Option<ResolvedDefinition>, Vec<TaskEditorIssue>) {
    use TaskEditorField as F;
    use TaskEditorIssueCode as C;
    let mut issues = Vec::new();
    let mut invalid = |field, message: String| issues.push(issue(C::Invalid, field, message));
    let interval = match &candidate.interval {
        Change::Keep => {
            if !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&baseline.interval_secs) {
                invalid(F::Interval, format!("Interval must be between {MIN_INTERVAL_SECS} and {MAX_INTERVAL_SECS} seconds"));
            }
            None
        }
        Change::Set(raw) => {
            match crate::command::dispatch::parse_squad_interval(&["squad", "edit"], raw) {
                Ok(value) if (MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&value) => {
                    Some(value)
                }
                Ok(_) => {
                    invalid(F::Interval, format!("Interval must be between {MIN_INTERVAL_SECS} and {MAX_INTERVAL_SECS} seconds"));
                    None
                }
                Err(_) => {
                    // The parser words its error for the scripted flag.
                    invalid(
                        F::Interval,
                        "Type a duration in seconds, minutes or hours, such as 90s, 30m or 6h"
                            .into(),
                    );
                    None
                }
            }
        }
    };
    let overlays = match &candidate.overlays {
        Change::Keep => &baseline.overlays,
        Change::Set(overlays) => overlays,
    };
    for (index, overlay) in overlays.iter().enumerate() {
        if let Err(error) = crate::command::commands::parse_overlay_list(overlay) {
            invalid(F::Overlay(index), error.to_string());
        }
    }
    if let OverrideEdit::Set(agent) = &candidate.agent {
        if let Err(error) = crate::data::session::AgentName::new(agent) {
            invalid(F::Agent, error.to_string());
        }
    }
    if let OverrideEdit::Set(model) = &candidate.model {
        if model.trim().is_empty() || model.chars().any(char::is_control) {
            invalid(F::Model, "Enter a model name, or clear the override".into());
        }
    }
    let mut pool = BTreeMap::new();
    if let OverrideEdit::Set(entries) = &candidate.pool {
        for (index, entry) in entries.iter().enumerate() {
            if entries[..index]
                .iter()
                .any(|prior| prior.agent.eq_ignore_ascii_case(&entry.agent))
            {
                invalid(F::Pool(index), "Agent appears more than once".into());
            }
            if let Err(error) = crate::data::session::AgentName::new(&entry.agent) {
                invalid(F::Pool(index), error.to_string());
            }
            let one = SquadConfig {
                agents_to_models: Some(
                    [(entry.agent.clone(), entry.models.clone())]
                        .into_iter()
                        .collect(),
                ),
                ..Default::default()
            };
            if let Err(error) = one.validate() {
                invalid(F::Pool(index), error.to_string());
            }
            pool.insert(entry.agent.clone(), entry.models.clone());
        }
    }
    let stored_pool = baseline.pool.own.as_ref().map(|entries| {
        entries
            .iter()
            .map(|entry| (entry.agent.clone(), entry.models.clone()))
            .collect::<BTreeMap<_, _>>()
    });
    let pool = match &candidate.pool {
        OverrideEdit::Keep => None,
        _ if pool.is_empty() && stored_pool.is_none() => None,
        _ if !pool.is_empty() && stored_pool.as_ref() == Some(&pool) => None,
        _ => Some(pool),
    };
    if !matches!(candidate.pool, OverrideEdit::Keep) {
        if let Some(error) = &baseline.config_error {
            issues.push(issue(C::ConfigFileInvalid, F::PoolList, error));
        }
    }
    let description = changed(&candidate.description, &baseline.description);
    let prerequisites = match &candidate.prerequisites {
        Change::Set(value) if baseline.prerequisites.as_ref() != Some(value) => Some(value.clone()),
        _ => None,
    };
    let update = UpdateTask {
        description,
        interval_secs: interval.filter(|value| *value != baseline.interval_secs),
        agent: override_change(&candidate.agent, &baseline.agent.own),
        model: override_change(&candidate.model, &baseline.model.own),
        overlays: changed(&candidate.overlays, &baseline.overlays),
        agents_to_models: pool.clone(),
        prerequisites,
        ..Default::default()
    };
    let create = match (&candidate.target, &candidate.create) {
        (TaskEditorTarget::New, Some(create)) => {
            if let Err(error) = validate_task_slug(&create.name) {
                issues.push(issue(
                    if create.name.is_empty() {
                        C::Required
                    } else {
                        C::Invalid
                    },
                    F::Name,
                    error,
                ));
            }
            let description = update.description.clone().unwrap_or_default();
            if description.trim().is_empty() {
                issues.push(issue(
                    C::Required,
                    F::Description,
                    "Enter a task description",
                ));
            }
            Some(CreateTask {
                name: create.name.clone(),
                workspace: create.workspace.clone(),
                mount_scope: create.mount_scope,
                description,
                interval_secs: interval.unwrap_or(baseline.interval_secs),
                agent: update.agent.clone().flatten(),
                model: update.model.clone().flatten(),
                overlays: update.overlays.clone().unwrap_or_default(),
                agents_to_models: pool.clone().unwrap_or_default(),
                prerequisites: update.prerequisites.clone(),
            })
        }
        (TaskEditorTarget::New, None) => {
            issues.push(issue(C::Required, F::Name, "Creation identity is required"));
            None
        }
        (TaskEditorTarget::Existing { .. }, Some(_)) => {
            issues.push(issue(
                C::Immutable,
                F::Workspace,
                "Task name, workspace and mount scope are captured at creation",
            ));
            None
        }
        _ => {
            // A task may not lose the description creation required.
            if update
                .description
                .as_deref()
                .is_some_and(|text| text.trim().is_empty())
            {
                issues.push(issue(
                    C::Required,
                    F::Description,
                    "Enter a task description",
                ));
            }
            if update.is_empty() && issues.is_empty() {
                issues.push(issue(
                    C::NoChanges,
                    F::General,
                    "There are no pending changes",
                ));
            }
            None
        }
    };
    (
        issues.is_empty().then_some(ResolvedDefinition {
            create,
            update,
            pool,
        }),
        issues,
    )
}

fn list_text(values: &[String]) -> String {
    values.join("\n")
}

fn pool_text(pool: &[TaskPoolAgent]) -> String {
    pool.iter()
        .map(|entry| format!("{}: {}", entry.agent, entry.models.join(", ")))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn prerequisite_lines(
    policy: &crate::data::config::workflows::PrerequisitePolicy,
) -> Vec<String> {
    let mut lines = crate::command::commands::workflow_prerequisites::policy_lines(policy);
    lines.push(format!(
        "Preflight: {:?}; unresolved: {:?}",
        policy.preflight, policy.unresolved
    ));
    lines.push(format!(
        "Policy sources: identity {:?}, SSH {:?}, token {:?}",
        policy.git_identity.source, policy.ssh.source, policy.github_token.source
    ));
    lines.push(format!(
        "Token verification: {}; acquisition: {}; client grants: {}",
        policy.github_token.verify,
        policy.github_token.acquire.is_some(),
        policy.allow_api_client_grants
    ));
    lines.push(format!(
        "Git identity scope: {:?}",
        policy.git_identity.scope
    ));
    if let Some(acquire) = &policy.github_token.acquire {
        lines.push(format!(
            "Token command scope: {:?}; refresh: {:?}; timeout: {}s",
            acquire.scope, acquire.refresh, acquire.timeout_secs
        ));
    }
    lines
}

pub(crate) fn pending_changes(
    baseline: &TaskEditorBaseline,
    candidate: &TaskEditorCandidate,
) -> Vec<TaskPendingChange> {
    use TaskEditorField as F;
    let mut changes = Vec::new();
    let mut add = |field, label: &str, from: Option<String>, to: Option<String>| {
        if from != to {
            changes.push(TaskPendingChange {
                field,
                label: label.into(),
                from,
                to,
            });
        }
    };
    let inherited =
        |value: Option<String>| format!("Inherited: {}", value.unwrap_or_else(|| "default".into()));
    if let Some(create) = &candidate.create {
        add(F::Name, "Name", None, Some(create.name.clone()));
        add(
            F::Workspace,
            "Workspace",
            None,
            Some(match &create.workspace {
                TaskWorkspace::Default => "Default task workspace".into(),
                TaskWorkspace::Custom(path) => path.display().to_string(),
            }),
        );
        // Only a custom repository has a scope to choose; anything else is
        // mounted as a plain folder.
        if matches!(create.workspace, TaskWorkspace::Custom(_))
            && !create
                .approvals
                .iter()
                .any(|approval| approval.kind == WorkspaceApprovalKind::NonGitRoot)
        {
            add(
                F::MountScope,
                "Mount scope",
                None,
                Some(
                    match create.mount_scope {
                        MountScope::GitRoot => "Whole repository",
                        MountScope::Cwd => "Selected folder only",
                        MountScope::Directory => "Plain folder, mounted directly",
                    }
                    .into(),
                ),
            );
        }
    }
    if let Change::Set(value) = &candidate.description {
        add(
            F::Description,
            "Description",
            Some(baseline.description.clone()),
            Some(value.clone()),
        );
    }
    if let Change::Set(value) = &candidate.interval {
        if crate::command::dispatch::parse_squad_interval(&["squad", "edit"], value).ok()
            != Some(baseline.interval_secs)
            || candidate.create.is_some()
        {
            add(
                F::Interval,
                "Interval",
                baseline
                    .identity
                    .as_ref()
                    .map(|_| baseline.interval_text.clone()),
                Some(value.clone()),
            );
        }
    }
    for (field, label, edit, view) in [
        (F::Agent, "Leader agent", &candidate.agent, &baseline.agent),
        (F::Model, "Leader model", &candidate.model, &baseline.model),
    ] {
        if let Some(after) = override_change(edit, &view.own) {
            let display = |own: Option<String>| {
                own.map(|v| format!("Own: {v}"))
                    .unwrap_or_else(|| inherited(view.inherited.clone()))
            };
            add(
                field,
                label,
                Some(display(view.own.clone())),
                Some(display(after)),
            );
        }
    }
    if let Change::Set(value) = &candidate.overlays {
        add(
            F::Overlays,
            "Task overlays",
            Some(list_text(&baseline.overlays)),
            Some(list_text(value)),
        );
    }
    if !matches!(candidate.pool, OverrideEdit::Keep) {
        let display = |own: Option<&[TaskPoolAgent]>| {
            own.map(|v| format!("Own pool:\n{}", pool_text(v)))
                .unwrap_or_else(|| match baseline.pool.inherited.as_deref() {
                    Some(pool) if !pool.is_empty() => {
                        format!("Inherited pool:\n{}", pool_text(pool))
                    }
                    _ => inherited(None),
                })
        };
        let sorted = match &candidate.pool {
            OverrideEdit::Set(entries) if !entries.is_empty() => Some(pool_entries(
                entries.iter().map(|e| (e.agent.clone(), e.models.clone())),
            )),
            _ => None,
        };
        add(
            F::PoolList,
            "Agent/model pool",
            Some(display(baseline.pool.own.as_deref())),
            Some(display(sorted.as_deref())),
        );
    }
    if let Change::Set(policy) = &candidate.prerequisites {
        if baseline.prerequisites.as_ref() != Some(policy) {
            let from = list_text(&baseline.prerequisite_summary);
            let mut to = list_text(&prerequisite_lines(policy));
            if from == to {
                to.push_str("\nReviewed policy metadata changed");
            }
            add(
                F::Prerequisites,
                "Prerequisite policy",
                Some(from),
                Some(to),
            );
        }
    }
    changes
}

/// Replace just the agent pool in the existing validated task document.
pub(crate) fn apply_pool_to_task_file(
    existing: Option<&str>,
    pool: &BTreeMap<String, Vec<String>>,
) -> Result<Option<String>, CommandError> {
    let path = Path::new("task config.json");
    let mut document = match existing {
        Some(text) => ConfigFile::parse(text, FileKind::Task, path)?,
        None => ConfigFile::default(),
    };
    if pool.is_empty() {
        if let Some(workflows) = &mut document.workflows {
            if let Some(dynamic) = &mut workflows.dynamic {
                dynamic.agents_to_models = None;
                if dynamic.default_leader.is_none() && dynamic.guidance.is_none() {
                    workflows.dynamic = None;
                }
            }
            if workflows == &Default::default() {
                document.workflows = None;
            }
        }
    } else {
        document
            .workflows
            .get_or_insert_with(Default::default)
            .dynamic
            .get_or_insert_with(Default::default)
            .agents_to_models = Some(pool.clone());
    }
    let value = document.to_value();
    if value.as_object().is_some_and(|object| object.is_empty()) {
        return Ok(None);
    }
    let body =
        serde_json::to_string_pretty(&value).map_err(|e| CommandError::Other(e.to_string()))?;
    ConfigFile::parse(&body, FileKind::Task, path)?;
    Ok(Some(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{fs::task_store::MountScope, ids::TaskId};

    fn baseline() -> TaskEditorBaseline {
        let task_id = TaskId::new();
        TaskEditorBaseline {
            target: TaskEditorTarget::Existing {
                task_id: task_id.clone(),
            },
            revision: Some(serde_json::from_value(serde_json::json!("v1-fixture")).unwrap()),
            identity: Some(TaskIdentityView {
                task_id,
                name: "test".into(),
                repo_scope: "/workspace".into(),
                mount_scope: MountScope::Directory,
                uses_worktree: false,
                durable_workspace: "/workspace".into(),
                read_only_reason: "captured".into(),
            }),
            description: "original".into(),
            interval_secs: 21600,
            interval_text: "6h".into(),
            agent: OverrideView {
                own: None,
                inherited: Some("claude".into()),
                inherited_from: "global".into(),
            },
            model: OverrideView {
                own: Some("old-model".into()),
                inherited: Some("new-model".into()),
                inherited_from: "global".into(),
            },
            overlays: vec!["env(ONE)".into(), "env(TWO)".into()],
            inherited_overlays: vec![],
            pool: OverrideView {
                own: None,
                inherited: Some(vec![TaskPoolAgent {
                    agent: "claude".into(),
                    models: vec!["new-model".into()],
                }]),
                inherited_from: "global".into(),
            },
            prerequisites: None,
            prerequisite_summary: vec![],
            config_error: None,
            running: false,
        }
    }

    #[test]
    fn keep_does_not_materialize_inherited_values_and_clear_is_distinct() {
        let baseline = baseline();
        let mut candidate = candidate_from_baseline(&baseline);
        assert!(pending_changes(&baseline, &candidate).is_empty());
        assert_eq!(
            resolve_candidate(&baseline, &candidate).1[0].code,
            TaskEditorIssueCode::NoChanges
        );
        candidate.description = Change::Set(" \n".into());
        assert_eq!(
            resolve_candidate(&baseline, &candidate).1[0].code,
            TaskEditorIssueCode::Required
        );
        candidate.description = Change::Set("updated".into());
        let resolved = resolve_candidate(&baseline, &candidate).0.unwrap();
        assert_eq!(resolved.update.description.as_deref(), Some("updated"));
        assert_eq!(resolved.update.agent, None);
        assert_eq!(resolved.update.model, None);
        assert_eq!(resolved.pool, None);
        candidate.agent = OverrideEdit::Set("claude".into());
        candidate.model = OverrideEdit::Inherit;
        candidate.pool = OverrideEdit::Set(baseline.pool.inherited.clone().unwrap());
        let resolved = resolve_candidate(&baseline, &candidate).0.unwrap();
        assert_eq!(resolved.update.agent, Some(Some("claude".into())));
        assert_eq!(resolved.update.model, Some(None));
        assert!(resolved.pool.is_some());
        assert_eq!(pending_changes(&baseline, &candidate).len(), 4);
    }

    #[test]
    fn pool_order_and_clear_preserve_other_config_keys() {
        let mut baseline = baseline();
        let own = vec![
            TaskPoolAgent {
                agent: "claude".into(),
                models: vec!["one".into(), "two".into()],
            },
            TaskPoolAgent {
                agent: "codex".into(),
                models: vec!["three".into()],
            },
        ];
        baseline.pool.own = Some(own.clone());
        let mut candidate = candidate_from_baseline(&baseline);
        candidate.pool = OverrideEdit::Set(own.into_iter().rev().collect());
        assert!(pending_changes(&baseline, &candidate).is_empty());
        assert_eq!(
            resolve_candidate(&baseline, &candidate).1[0].code,
            TaskEditorIssueCode::NoChanges
        );
        candidate.pool = OverrideEdit::Set(vec![]);
        let resolved = resolve_candidate(&baseline, &candidate).0.unwrap();
        assert_eq!(resolved.pool, Some(BTreeMap::new()));
        let original = r#"{"workflows":{"dynamic":{"defaultLeader":"claude::one","guidance":["keep"],"agentsToModels":{"claude":["one","two"]}}}}"#;
        let result = apply_pool_to_task_file(Some(original), &BTreeMap::new())
            .unwrap()
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(
            value["workflows"]["dynamic"],
            serde_json::json!({"defaultLeader":"claude::one","guidance":["keep"]})
        );
    }

    #[test]
    fn the_review_names_a_mount_scope_only_where_one_is_chosen() {
        let mut baseline = baseline();
        baseline.target = TaskEditorTarget::New;
        baseline.identity = None;
        baseline.revision = None;
        let mut candidate = candidate_from_baseline(&baseline);
        let scope = |candidate: &TaskEditorCandidate| {
            pending_changes(&baseline, candidate)
                .into_iter()
                .find(|change| change.field == TaskEditorField::MountScope)
                .and_then(|change| change.to)
        };
        assert_eq!(scope(&candidate), None);
        candidate.create.as_mut().unwrap().workspace = TaskWorkspace::Custom("/repo".into());
        assert_eq!(scope(&candidate).as_deref(), Some("Whole repository"));
        candidate
            .create
            .as_mut()
            .unwrap()
            .approvals
            .push(WorkspaceApproval {
                kind: WorkspaceApprovalKind::NonGitRoot,
                path: "/repo".into(),
            });
        assert_eq!(scope(&candidate), None);
    }

    #[test]
    fn invalid_fields_and_rebase_preserve_the_draft() {
        let baseline = baseline();
        let mut candidate = candidate_from_baseline(&baseline);
        candidate.interval = Change::Set("2s".into());
        candidate.overlays = Change::Set(vec!["invalid".into()]);
        candidate.pool = OverrideEdit::Set(vec![TaskPoolAgent {
            agent: "claude".into(),
            models: vec![],
        }]);
        let (_, issues) = resolve_candidate(&baseline, &candidate);
        candidate.interval = Change::Set("soon".into());
        let (_, unparsed) = resolve_candidate(&baseline, &candidate);
        assert!(unparsed.iter().any(|issue| {
            issue.field == TaskEditorField::Interval && !issue.message.contains("--interval")
        }));
        for field in [
            TaskEditorField::Interval,
            TaskEditorField::Overlay(0),
            TaskEditorField::Pool(0),
        ] {
            assert!(
                issues.iter().any(|issue| issue.field == field),
                "{issues:?}"
            );
        }
        let mut refreshed = baseline.clone();
        refreshed.revision = Some(serde_json::from_value(serde_json::json!("v1-latest")).unwrap());
        let original = candidate.clone();
        rebase(&mut candidate, &refreshed);
        assert_eq!(candidate.opening_revision, refreshed.revision);
        candidate.opening_revision = original.opening_revision.clone();
        assert_eq!(candidate, original);
    }
}
