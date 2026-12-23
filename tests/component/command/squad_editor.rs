use crate::support;
use awman::command::{
    commands::{
        squad::{
            commands::{
                SquadAddRequest, SquadCommand, SquadCommandFrontend, SquadOutcome, SquadSubcommand,
            },
            gateway::{CreateTask, DaemonStatus, LocalTaskGateway, TaskGateway, UpdateTask},
        },
        workflow_prerequisites::{
            IdentityChoice, PrerequisiteReportNext, WorkflowPrerequisiteFrontend,
        },
        Command,
    },
    dispatch::Engines,
    error::CommandError,
};
use awman::data::{
    fs::{DataPaths, Run, SquadPaths, Task, TaskStatus, TaskStore, TaskWorkspace},
    message::{UserMessage, UserMessageSink},
    naming_review::PrerequisiteReviewDecision,
    prompt::{Prompt, TextPrompt},
    squad_task_editor::*,
};
use awman::engine::squad::{env_state::DaemonEnvState, SchedulerStatus};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

/// Forward the actual editor operations, losing the first save response and
/// first reconcile response after the transaction committed.
struct LostResponse {
    gateway: Arc<LocalTaskGateway>,
    first_probe: AtomicBool,
}

#[async_trait::async_trait]
impl TaskGateway for LostResponse {
    async fn editor_open(
        &self,
        target: &TaskEditorTarget,
    ) -> Result<TaskEditorBaseline, CommandError> {
        self.gateway.editor_open(target).await
    }
    async fn editor_preview(
        &self,
        candidate: &TaskEditorCandidate,
    ) -> Result<TaskEditorPreview, CommandError> {
        self.gateway.editor_preview(candidate).await
    }
    async fn editor_save(&self, save: &TaskEditorSave) -> Result<TaskSaveOutcome, CommandError> {
        assert!(matches!(
            self.gateway.editor_save(save).await?,
            TaskSaveOutcome::Saved { .. }
        ));
        Err(CommandError::Other("lost save response".into()))
    }
    async fn editor_reconcile(
        &self,
        probe: &TaskSaveProbe,
    ) -> Result<TaskSaveReconciliation, CommandError> {
        if self.first_probe.swap(false, Ordering::SeqCst) {
            return Err(CommandError::Other("connection still unavailable".into()));
        }
        self.gateway.editor_reconcile(probe).await
    }
    async fn create(&self, _: CreateTask) -> Result<Task, CommandError> {
        panic!("editor used scripted create")
    }
    async fn update(&self, _: &str, _: UpdateTask) -> Result<Task, CommandError> {
        panic!("editor used scripted edit")
    }
    async fn list(&self) -> Result<Vec<Task>, CommandError> {
        self.gateway.list().await
    }
    async fn get(&self, name: &str) -> Result<Task, CommandError> {
        self.gateway.get(name).await
    }
    async fn runs(&self, _: &str, _: usize) -> Result<Vec<Run>, CommandError> {
        unreachable!()
    }
    async fn set_status(&self, _: &str, _: TaskStatus) -> Result<(), CommandError> {
        unreachable!()
    }
    async fn trigger(&self, _: &str) -> Result<(), CommandError> {
        unreachable!()
    }
    async fn cancel(&self, _: &str) -> Result<(), CommandError> {
        unreachable!()
    }
    async fn delete(&self, _: &str) -> Result<(), CommandError> {
        unreachable!()
    }
    async fn status(&self) -> Result<DaemonStatus, CommandError> {
        unreachable!()
    }
}

struct EditorDriver {
    round: usize,
    parent: PathBuf,
    alternative: PathBuf,
    prerequisites_shown: usize,
    identity_questions: usize,
    identity_text_dismissed: bool,
}

impl UserMessageSink for EditorDriver {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl WorkflowPrerequisiteFrontend for EditorDriver {
    fn can_ask_prerequisites(&self) -> bool {
        true
    }
    /// First cancel the summary; subsequently cancel from within a question.
    fn show_workflow_prerequisites(
        &mut self,
        _: &awman::data::workflow_prerequisites::WorkflowPrerequisiteReport,
        _: PrerequisiteReportNext,
    ) -> Result<PrerequisiteReviewDecision, CommandError> {
        self.prerequisites_shown += 1;
        Ok(if self.prerequisites_shown == 1 {
            PrerequisiteReviewDecision::Cancel
        } else {
            PrerequisiteReviewDecision::Continue
        })
    }
    fn ask_prerequisite_identity(
        &mut self,
        prompt: &Prompt<IdentityChoice>,
    ) -> Result<IdentityChoice, CommandError> {
        self.identity_questions += 1;
        assert_eq!(
            prompt.default_on_dismiss, None,
            "Esc must cancel the draft review"
        );
        if self.identity_questions == 1 {
            Err(CommandError::Aborted)
        } else {
            Ok(IdentityChoice::Enter)
        }
    }
    fn ask_prerequisite_identity_text(
        &mut self,
        _: &TextPrompt,
    ) -> Result<Option<String>, CommandError> {
        self.identity_text_dismissed = true;
        Ok(None)
    }
}
impl SquadCommandFrontend for EditorDriver {
    fn supports_task_editor(&self) -> bool {
        true
    }
    fn task_editor(&mut self, view: &TaskEditorView) -> Result<TaskEditorAction, CommandError> {
        self.round += 1;
        let mut draft = view.draft.clone();
        let focus = TaskEditorFocus {
            section: TaskEditorSection::Review,
            row: 0,
        };
        match self.round {
            1 => {
                let create = draft.create.as_mut().unwrap();
                create.name = "reviewed".into();
                create.workspace = TaskWorkspace::Custom(self.parent.clone());
                draft.description = Change::Set("retained text\nsecond line".into());
            }
            2 => {
                let required = &view.preview.as_ref().unwrap().required_approvals;
                assert!(required
                    .iter()
                    .any(|approval| approval.kind == WorkspaceApprovalKind::ParentDirectory));
                assert!(required
                    .iter()
                    .any(|approval| approval.kind == WorkspaceApprovalKind::NonGitRoot));
                let create = draft.create.as_mut().unwrap();
                create.approvals = required
                    .iter()
                    .map(|approval| WorkspaceApproval {
                        kind: approval.kind.clone(),
                        path: approval.path.clone(),
                    })
                    .collect();
                create.workspace = TaskWorkspace::Custom(self.alternative.clone());
            }
            3 => {
                let required = &view.preview.as_ref().unwrap().required_approvals;
                assert_eq!(required.len(), 1);
                assert_eq!(required[0].kind, WorkspaceApprovalKind::NonGitRoot);
                assert_eq!(required[0].path, self.alternative);
                draft
                    .create
                    .as_mut()
                    .unwrap()
                    .approvals
                    .push(WorkspaceApproval {
                        kind: required[0].kind.clone(),
                        path: required[0].path.clone(),
                    });
                return Ok(TaskEditorAction::DecidePrerequisites {
                    candidate: draft,
                    focus,
                });
            }
            4 => {
                assert_eq!(self.prerequisites_shown, 1);
                assert_eq!(self.identity_questions, 0);
                assert_eq!(draft.prerequisites, Change::Keep);
                assert!(view.issues.is_empty(), "{:?}", view.issues);
                return Ok(TaskEditorAction::DecidePrerequisites {
                    candidate: draft,
                    focus,
                });
            }
            5 => {
                assert_eq!(self.identity_questions, 1);
                assert_eq!(draft.prerequisites, Change::Keep);
                assert!(view.issues.is_empty(), "{:?}", view.issues);
                return Ok(TaskEditorAction::DecidePrerequisites {
                    candidate: draft,
                    focus,
                });
            }
            6 => {
                assert_eq!(self.identity_questions, 2);
                assert!(self.identity_text_dismissed);
                assert_eq!(draft.prerequisites, Change::Keep);
                assert!(view.issues.is_empty(), "{:?}", view.issues);
            }
            7 => {
                assert!(view.preview.as_ref().unwrap().ok, "{:?}", view.issues);
                return Ok(TaskEditorAction::Save { candidate: draft });
            }
            8 => {
                assert!(matches!(view.state, TaskEditorState::Uncertain { .. }));
                assert_eq!(
                    draft.description,
                    Change::Set("retained text\nsecond line".into())
                );
                return Ok(TaskEditorAction::Reconcile { candidate: draft });
            }
            _ => panic!("editor did not reconcile the committed save"),
        }
        Ok(TaskEditorAction::Preview {
            candidate: draft,
            focus,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn editor_rechecks_workspace_approvals_and_reconciles_a_lost_create_response() {
    let sandbox = support::sandbox("command::squad_editor::editor_rechecks_workspace_approvals_and_reconciles_a_lost_create_response");
    let parent = sandbox.work().join("parent");
    let cwd = parent.join("child");
    let alternative = sandbox.work().join("alternative");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&alternative).unwrap();
    let env =
        crate::squad::task_editor::configure(&sandbox).with_invocation(cwd, vec!["awman".into()]);
    let docker = sandbox.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    let engines = Engines::for_env(env.clone()).unwrap();
    let paths = SquadPaths::from_env(&env).unwrap();
    let store = Arc::new(TaskStore::open(&DataPaths::from_env(&env).unwrap().db_path()).unwrap());
    store.migrate().unwrap();
    let gateway = Arc::new(
        LocalTaskGateway::new(
            store,
            engines.clone(),
            Arc::new(Mutex::new(SchedulerStatus::default())),
            paths,
            Arc::new(DaemonEnvState::without_store()),
        )
        .with_env(env.clone()),
    );
    let expected = std::fs::canonicalize(&alternative).unwrap();
    let outcome = SquadCommand::new(
        SquadSubcommand::Add(SquadAddRequest {
            interview: true,
            non_interactive: false,
            prefilled: None,
        }),
        Some(Box::new(LostResponse {
            gateway: gateway.clone(),
            first_probe: AtomicBool::new(true),
        })),
        engines,
    )
    .with_env(env)
    .run_with_frontend(Box::new(EditorDriver {
        round: 0,
        parent,
        alternative: expected.clone(),
        prerequisites_shown: 0,
        identity_questions: 0,
        identity_text_dismissed: false,
    }))
    .await
    .unwrap();
    let SquadOutcome::Task(task) = outcome else {
        panic!("expected a committed create");
    };
    assert_eq!(task.repo_scope, expected);
    assert_eq!(gateway.list().await.unwrap().len(), 1);
    assert_eq!(task.description, "retained text\nsecond line");
    drop(gateway);
    sandbox.finish();
}
