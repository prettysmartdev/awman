//! The initial review's branch/worktree names (WI 0172), through the
//! production `exec workflow` command and the TUI/relay dialog frontend.
//!
//! A scripted dialog answerer plays the user. Every step before Enter is
//! checked to have created, owned, prepared and launched nothing; the
//! failing runtime then records which checkouts the accepted names became.
use super::*;
use awman::command::{
    dispatch::{catalogue::CommandCatalogue, parsed_input},
    instance::{
        feeds::TabCommandFeeds,
        frontend::{DialogChannels, InstanceCommandFrontend},
    },
};
use awman::data::{
    dialog::{DialogRequest, DialogResponse, ReviewBody},
    naming_review::{
        NamingEdit, NamingEditorAction, NamingEditorCursor, NamingEditorRequest, NamingFieldKind,
        NamingFieldOrigin, NamingReview,
    },
};
use awman::engine::agent_runtime::frontend::AgentIo;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

/// One scripted answer.
type Step = Box<dyn FnMut(&DialogRequest) -> DialogResponse + Send>;

/// What the scripted user saw, in order.
#[derive(Debug)]
#[allow(dead_code)] // fields are read through Debug in failure messages
enum Seen {
    Review(Option<NamingReview>, Vec<char>),
    Editor(NamingEditorRequest),
    Other(String),
}

/// Nothing a launch owns or changes exists yet: no linked worktree, no
/// allocation record, no container.
fn assert_untouched(f: &Fixture, runtime: &FailingRuntime, stage: &str) {
    let git = GitEngine::with_env(f.env.clone());
    for binding in [0, 1] {
        assert_eq!(linked(&git, f, binding), 0, "{stage}: a worktree exists");
        assert_eq!(
            branches(&git, f, binding).len(),
            1,
            "{stage}: a branch exists"
        );
    }
    let records =
        awman::data::checkout_allocation::CheckoutAllocationStore::from_env(&f.env).unwrap();
    for binding in &f.pin.bindings {
        let dir = records.repo_dir(&binding.host_root);
        assert!(
            !dir.exists()
                || std::fs::read_dir(&dir).unwrap().all(|e| e
                    .unwrap()
                    .path()
                    .extension()
                    .is_none_or(|x| x != "json")),
            "{stage}: an allocation record exists"
        );
    }
    assert_eq!(
        runtime.builds.load(Ordering::SeqCst),
        0,
        "{stage}: a launch"
    );
}

fn frontend(
    command: &str,
) -> (
    InstanceCommandFrontend,
    Receiver<DialogRequest>,
    Sender<DialogResponse>,
) {
    let (requests, requests_rx) = std::sync::mpsc::channel();
    let (responses, responses_rx) = std::sync::mpsc::channel();
    let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let frontend = InstanceCommandFrontend::new(
        parsed_input::parse(command, CommandCatalogue::get()).unwrap(),
        DialogChannels::new(requests, responses_rx),
        AgentIo {
            stdout: stdout.clone(),
            stderr: stdout,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        },
        TabCommandFeeds::new(),
    );
    (frontend, requests_rx, responses)
}

fn interactive_flags(workflow: &Path) -> ExecWorkflowCommandFlags {
    ExecWorkflowCommandFlags {
        non_interactive: false,
        ..workflow_flags(workflow)
    }
}

fn row<'a>(
    review: &'a NamingReview,
    slug: &str,
) -> &'a awman::data::naming_review::NamingReviewRow {
    review
        .rows
        .iter()
        .find(|r| r.repository == slug)
        .unwrap_or_else(|| panic!("no {slug} row in {review:?}"))
}

fn commit(
    review: &NamingReview,
    slug: &str,
    field: NamingFieldKind,
    value: &str,
    cursor: NamingEditorCursor,
) -> DialogResponse {
    DialogResponse::NamingEditor(NamingEditorAction::Commit {
        edit: NamingEdit {
            row: row(review, slug).id.clone(),
            field,
            value: value.into(),
        },
        cursor,
    })
}

/// Answer the run's dialogs with `script` until the command ends. Each
/// script step sees the request and returns the answer; once the script is
/// exhausted every review is continued and every other question dismissed.
fn answer(
    requests: Receiver<DialogRequest>,
    responses: Sender<DialogResponse>,
    mut script: Vec<Step>,
) -> std::thread::JoinHandle<Vec<Seen>> {
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        script.reverse();
        while let Ok(request) = requests.recv_timeout(Duration::from_secs(30)) {
            seen.push(match &request {
                DialogRequest::Review(review) => Seen::Review(
                    match &review.body {
                        ReviewBody::Prerequisites(report) => report.naming.clone(),
                        _ => None,
                    },
                    review.keys.iter().map(|(k, _)| *k).collect(),
                ),
                DialogRequest::NamingEditor(editor) => Seen::Editor(editor.clone()),
                other => Seen::Other(other.kind_name().into()),
            });
            let response = match script.pop() {
                Some(mut step) => step(&request),
                None => match request {
                    DialogRequest::Review(_) => DialogResponse::Char('\n'),
                    DialogRequest::WorkflowControlBoard(board)
                        if board.offers(awman::data::dialog::WorkflowChoice::Abort) =>
                    {
                        DialogResponse::Workflow(awman::data::dialog::WorkflowChoice::Abort)
                    }
                    _ => DialogResponse::Dismissed,
                },
            };
            if responses.send(response).is_err() {
                break;
            }
        }
        seen
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn review_shows_every_repository_and_accepted_edits_reach_allocation() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::naming_review::review_shows_every_repository_and_accepted_edits_reach_allocation",
    );
    let f = Arc::new(project(&s));
    let branches_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let runtime = Arc::new({
        let (branches_seen, env) = (branches_seen.clone(), f.env.clone());
        FailingRuntime::with_fault(move |checkouts| {
            for path in [&checkouts.api, &checkouts.web] {
                let branch = GitEngine::with_env(env.clone()).current_branch(path);
                branches_seen
                    .lock()
                    .unwrap()
                    .push(branch.unwrap_or_default());
            }
        })
    });
    let workflow = write_workflow(&s);
    let (front, requests, responses) = frontend("exec workflow two-repos.toml --worktree");
    let checked = Arc::new(Mutex::new(Vec::<String>::new()));
    let step = |f: Step| f;
    let (fx, rx) = (f.clone(), runtime.clone());
    let untouched = move |stage: &str| assert_untouched(&fx, &rx, stage);
    let untouched = Arc::new(untouched);
    let script: Vec<Step> = vec![
        // 1. The review: both repositories' names, `n` beside Enter.
        step(Box::new({
            let (untouched, checked) = (untouched.clone(), checked.clone());
            move |request| {
                untouched("initial review");
                let DialogRequest::Review(review) = request else {
                    panic!("{request:?}")
                };
                let ReviewBody::Prerequisites(report) = &review.body else {
                    panic!("{review:?}")
                };
                let naming = report.naming.as_ref().expect("names in the review");
                assert_eq!(naming.rows.len(), 2);
                assert!(row(naming, "api").is_primary);
                assert_eq!(
                    row(naming, "api").branch.value,
                    row(naming, "web").branch.value
                );
                assert!(!row(naming, "api").branch.value.contains("project"));
                assert!(review.keys.iter().any(|(k, _)| *k == 'n'));
                assert!(review.keys.iter().any(|(k, _)| *k == '\n'));
                assert!(review.note.contains("n to edit branch/worktree names"));
                checked.lock().unwrap().push("review".into());
                DialogResponse::Char('n')
            }
        })),
        // 2. The editor: change only web's branch.
        step(Box::new({
            let untouched = untouched.clone();
            move |request| {
                untouched("editor");
                let DialogRequest::NamingEditor(editor) = request else {
                    panic!("{request:?}")
                };
                assert_eq!(editor.cursor, NamingEditorCursor::default());
                commit(
                    &editor.review,
                    "web",
                    NamingFieldKind::Branch,
                    "feature/web-only",
                    NamingEditorCursor {
                        row: 1,
                        field: NamingFieldKind::Branch,
                        scroll: 2,
                        inspecting: false,
                    },
                )
            }
        })),
        // 3. Re-issued with the echoed cursor; web's worktree follows its
        //    branch, api is unchanged. Now change only api's worktree.
        step(Box::new(move |request| {
            let DialogRequest::NamingEditor(editor) = request else {
                panic!("{request:?}")
            };
            assert_eq!(
                editor.cursor,
                NamingEditorCursor {
                    row: 1,
                    field: NamingFieldKind::Branch,
                    scroll: 2,
                    inspecting: false,
                }
            );
            let web = row(&editor.review, "web");
            assert_eq!(web.branch.value, "feature/web-only");
            assert_eq!(web.branch.origin, NamingFieldOrigin::Edited);
            assert_eq!(web.worktree.origin, NamingFieldOrigin::Generated);
            assert_ne!(
                web.worktree.value,
                row(&editor.review, "api").worktree.value
            );
            assert!(!web.worktree.value.contains('/'));
            assert_eq!(
                row(&editor.review, "api").branch.origin,
                NamingFieldOrigin::Generated
            );
            commit(
                &editor.review,
                "api",
                NamingFieldKind::Worktree,
                "api-custom",
                NamingEditorCursor {
                    row: 0,
                    field: NamingFieldKind::Worktree,
                    scroll: 0,
                    inspecting: false,
                },
            )
        })),
        // 4. An invalid edit keeps the whole draft and names the field.
        step(Box::new(move |request| {
            let DialogRequest::NamingEditor(editor) = request else {
                panic!("{request:?}")
            };
            assert_eq!(row(&editor.review, "api").worktree.value, "api-custom");
            commit(
                &editor.review,
                "web",
                NamingFieldKind::Branch,
                "bad..name",
                NamingEditorCursor {
                    row: 1,
                    field: NamingFieldKind::Branch,
                    scroll: 0,
                    inspecting: false,
                },
            )
        })),
        // 5. The error is on web's branch; api keeps its edit. Correct it.
        step(Box::new(move |request| {
            let DialogRequest::NamingEditor(editor) = request else {
                panic!("{request:?}")
            };
            let web = row(&editor.review, "web");
            assert!(
                web.branch
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("web")),
                "{web:?}"
            );
            assert!(editor.review.has_errors);
            assert_eq!(row(&editor.review, "api").worktree.value, "api-custom");
            commit(
                &editor.review,
                "web",
                NamingFieldKind::Branch,
                "feature/web-only",
                NamingEditorCursor {
                    row: 1,
                    field: NamingFieldKind::Branch,
                    scroll: 0,
                    inspecting: false,
                },
            )
        })),
        // 6. Esc outside a field edit: back to the review.
        step(Box::new(|request| {
            let DialogRequest::NamingEditor(editor) = request else {
                panic!("{request:?}")
            };
            assert!(!editor.review.has_errors);
            DialogResponse::Dismissed
        })),
        // 7. The refreshed review shows the draft; reopen the editor.
        step(Box::new({
            let untouched = untouched.clone();
            move |request| {
                untouched("review after editing");
                let DialogRequest::Review(review) = request else {
                    panic!("{request:?}")
                };
                let ReviewBody::Prerequisites(report) = &review.body else {
                    panic!("{review:?}")
                };
                let naming = report.naming.as_ref().unwrap();
                assert_eq!(row(naming, "api").worktree.value, "api-custom");
                assert_eq!(row(naming, "web").branch.value, "feature/web-only");
                DialogResponse::Char('n')
            }
        })),
        // 8. Reopened with values and cursor retained; Done.
        step(Box::new(|request| {
            let DialogRequest::NamingEditor(editor) = request else {
                panic!("{request:?}")
            };
            assert_eq!(
                editor.cursor,
                NamingEditorCursor {
                    row: 1,
                    field: NamingFieldKind::Branch,
                    scroll: 0,
                    inspecting: false,
                }
            );
            assert_eq!(row(&editor.review, "api").worktree.value, "api-custom");
            DialogResponse::NamingEditor(NamingEditorAction::Done {
                cursor: editor.cursor.clone(),
            })
        })),
        // 9. Enter accepts; still nothing was created before this answer.
        step(Box::new({
            let untouched = untouched.clone();
            move |request| {
                untouched("final review");
                assert!(matches!(request, DialogRequest::Review(_)), "{request:?}");
                DialogResponse::Char('\n')
            }
        })),
    ];
    let answerer = answer(requests, responses, script);
    let result = ExecWorkflowCommand::new(
        interactive_flags(&workflow),
        engines(&s, &f, runtime.clone()),
        f.session.clone(),
    )
    .run_with_frontend(Box::new(front))
    .await;
    let seen = answerer.join().unwrap();
    assert!(
        result.is_err() || result.as_ref().unwrap().exit_code != Some(0),
        "{result:?}"
    );
    assert_eq!(checked.lock().unwrap().len(), 1, "{seen:?}");
    let editors = seen.iter().filter(|s| matches!(s, Seen::Editor(_))).count();
    assert_eq!(editors, 6, "{seen:?}");
    // The accepted per-binding values, not a shared default, were created.
    let mounted = runtime.seen();
    assert_eq!(mounted.api.file_name().unwrap(), "api-custom");
    assert_ne!(mounted.web.file_name().unwrap(), "api-custom");
    let branches_seen = branches_seen.lock().unwrap().clone();
    assert_eq!(branches_seen.len(), 2, "{seen:?}");
    assert_eq!(branches_seen[1], "feature/web-only");
    assert_ne!(branches_seen[0], "feature/web-only");
}

#[tokio::test(flavor = "multi_thread")]
async fn enter_accepts_every_suggestion_without_the_editor() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::naming_review::enter_accepts_every_suggestion_without_the_editor",
    );
    let f = project(&s);
    let runtime = Arc::new(FailingRuntime::new());
    let workflow = write_workflow(&s);
    let (front, requests, responses) = frontend("exec workflow two-repos.toml --worktree");
    let answerer = answer(requests, responses, vec![]);
    let _ = ExecWorkflowCommand::new(
        interactive_flags(&workflow),
        engines(&s, &f, runtime.clone()),
        f.session.clone(),
    )
    .run_with_frontend(Box::new(front))
    .await;
    let seen = answerer.join().unwrap();
    // The review appeared with zero unmet checks, carrying both names.
    let Some(Seen::Review(Some(naming), keys)) = seen.first() else {
        panic!("the names review must come first: {seen:?}")
    };
    assert_eq!(naming.rows.len(), 2);
    assert!(keys.contains(&'n') && keys.contains(&'\n'));
    assert!(
        !seen.iter().any(|s| matches!(s, Seen::Editor(_))),
        "{seen:?}"
    );
    let mounted = runtime.seen();
    assert_eq!(
        mounted.api.file_name().unwrap().to_string_lossy(),
        row(naming, "api").worktree.value
    );
    assert_eq!(
        mounted.web.file_name().unwrap().to_string_lossy(),
        row(naming, "web").worktree.value
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_the_review_or_the_editor_changes_nothing() {
    for (case, script) in [
        (
            "review q",
            vec![Box::new(|_: &DialogRequest| DialogResponse::Char('q')) as Step],
        ),
        (
            "review Esc",
            vec![Box::new(|_: &DialogRequest| DialogResponse::Dismissed) as Box<_>],
        ),
        (
            "Ctrl-C in the editor",
            vec![
                Box::new(|_: &DialogRequest| DialogResponse::Char('n')) as Box<_>,
                Box::new(|_: &DialogRequest| DialogResponse::Interrupted) as Box<_>,
            ],
        ),
    ] {
        let s = crate::support::sandbox(
            "command::project::prelaunch_worktrees::naming_review::cancelling_the_review_or_the_editor_changes_nothing",
        );
        let f = project(&s);
        let runtime = Arc::new(FailingRuntime::new());
        let workflow = write_workflow(&s);
        let (front, requests, responses) = frontend("exec workflow two-repos.toml --worktree");
        let answerer = answer(requests, responses, script);
        let result = ExecWorkflowCommand::new(
            interactive_flags(&workflow),
            engines(&s, &f, runtime.clone()),
            f.session.clone(),
        )
        .run_with_frontend(Box::new(front))
        .await;
        let seen = answerer.join().unwrap();
        assert!(
            matches!(result, Err(CommandError::Aborted)),
            "{case}: {result:?} {seen:?}"
        );
        assert_untouched(&f, &runtime, case);
    }
}

/// A name claimed after the review was accepted (here: while images are
/// prepared) returns to the same review with the draft, an error on that
/// repository's field and an available alternative; nothing is replaced
/// silently and remediation is not repeated.
#[tokio::test(flavor = "multi_thread")]
async fn a_name_claimed_after_acceptance_returns_to_the_review_for_correction() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::naming_review::a_name_claimed_after_acceptance_returns_to_the_review_for_correction",
    );
    let f = Arc::new(project(&s));
    let branches_seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let runtime = Arc::new({
        let (branches_seen, env) = (branches_seen.clone(), f.env.clone());
        FailingRuntime::with_fault(move |checkouts| {
            for path in [&checkouts.api, &checkouts.web] {
                let branch = GitEngine::with_env(env.clone()).current_branch(path);
                branches_seen
                    .lock()
                    .unwrap()
                    .push(branch.unwrap_or_default());
            }
        })
    });
    let workflow = write_workflow(&s);
    let (front, requests, responses) = frontend("exec workflow two-repos.toml --worktree");
    let accepted = Arc::new(Mutex::new(String::new()));
    let suggestion = Arc::new(Mutex::new(String::new()));
    let web_root = root(&f, 1);
    let other = s.work().join("other-writer");
    let env = f.env.clone();
    let script: Vec<Step> = vec![
        // Accept the suggestions; arm a writer that claims web's branch
        // during image preparation, after acceptance and before allocation.
        Box::new({
            let (runtime, accepted) = (runtime.clone(), accepted.clone());
            move |request| {
                let DialogRequest::Review(review) = request else {
                    panic!("{request:?}")
                };
                let ReviewBody::Prerequisites(report) = &review.body else {
                    panic!("{review:?}")
                };
                let branch = row(report.naming.as_ref().unwrap(), "web")
                    .branch
                    .value
                    .clone();
                *accepted.lock().unwrap() = branch.clone();
                let (web_root, other, env) = (web_root.clone(), other.clone(), env.clone());
                *runtime.image_fault.lock().unwrap() = Some(Box::new(move || {
                    // Another writer takes the branch with its own worktree.
                    let mut sink = RecordingMessageSink::default();
                    GitEngine::with_env(env)
                        .create_worktree_logged(&web_root, &other, &branch, &mut sink)
                        .unwrap();
                }));
                DialogResponse::Char('\n')
            }
        }),
        // Back at the review: the conflict is on web's branch only.
        Box::new({
            let (accepted, suggestion) = (accepted.clone(), suggestion.clone());
            move |request| {
                let DialogRequest::Review(review) = request else {
                    panic!("the conflict must return to the review: {request:?}")
                };
                let ReviewBody::Prerequisites(report) = &review.body else {
                    panic!("{review:?}")
                };
                let naming = report.naming.as_ref().unwrap();
                let web = row(naming, "web");
                assert_eq!(
                    web.branch.value,
                    *accepted.lock().unwrap(),
                    "not replaced silently"
                );
                assert!(
                    web.branch
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("web")),
                    "{web:?}"
                );
                let alternative = web
                    .branch
                    .suggestion
                    .clone()
                    .expect("an available alternative");
                assert_ne!(alternative, web.branch.value);
                assert!(row(naming, "api").branch.error.is_none());
                *suggestion.lock().unwrap() = alternative;
                DialogResponse::Char('n')
            }
        }),
        // The editor opens on the conflicting field; take the alternative.
        Box::new({
            let suggestion = suggestion.clone();
            move |request| {
                let DialogRequest::NamingEditor(editor) = request else {
                    panic!("{request:?}")
                };
                assert_eq!(editor.cursor.row, 1);
                assert_eq!(editor.cursor.field, NamingFieldKind::Branch);
                commit(
                    &editor.review,
                    "web",
                    NamingFieldKind::Branch,
                    &suggestion.lock().unwrap(),
                    editor.cursor.clone(),
                )
            }
        }),
        Box::new(|request| {
            let DialogRequest::NamingEditor(editor) = request else {
                panic!("{request:?}")
            };
            assert!(!editor.review.has_errors, "{editor:?}");
            DialogResponse::Dismissed
        }),
        Box::new(|request| {
            assert!(matches!(request, DialogRequest::Review(_)), "{request:?}");
            DialogResponse::Char('\n')
        }),
    ];
    let answerer = answer(requests, responses, script);
    let _ = ExecWorkflowCommand::new(
        interactive_flags(&workflow),
        engines(&s, &f, runtime.clone()),
        f.session.clone(),
    )
    .run_with_frontend(Box::new(front))
    .await;
    let seen = answerer.join().unwrap();
    let branches_seen = branches_seen.lock().unwrap().clone();
    assert_eq!(branches_seen.len(), 2, "{seen:?}");
    assert_eq!(branches_seen[1], *suggestion.lock().unwrap(), "{seen:?}");
    // The other party's branch was never taken over.
    let git = GitEngine::with_env(f.env.clone());
    assert!(git.branch_exists(&root(&f, 1), &accepted.lock().unwrap()));
}

#[tokio::test(flavor = "multi_thread")]
async fn session_review_protects_explicit_branch_and_combines_project_edits_before_launch() {
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::naming_review::session_review_protects_explicit_branch_and_combines_project_edits_before_launch",
    );
    let f = Arc::new(project(&s));
    let runtime = Arc::new(FailingRuntime::new());
    let (front, requests, responses) = frontend("chat --branch topic");
    let (fixture, recorder) = (f.clone(), runtime.clone());
    let script: Vec<Step> = vec![
        Box::new(|request| {
            let DialogRequest::Review(review) = request else {
                panic!("{request:?}")
            };
            assert!(review.keys.iter().any(|(k, _)| *k == 'n'));
            DialogResponse::Char('n')
        }),
        Box::new(|request| {
            let DialogRequest::NamingEditor(editor) = request else {
                panic!("{request:?}")
            };
            let primary = row(&editor.review, "api");
            assert_eq!(primary.branch.value, "topic");
            assert!(!primary.branch.editable);
            assert!(primary.worktree.editable);
            commit(
                &editor.review,
                "api",
                NamingFieldKind::Worktree,
                "my-folder",
                editor.cursor.clone(),
            )
        }),
        Box::new(|request| {
            let DialogRequest::NamingEditor(editor) = request else {
                panic!("{request:?}")
            };
            assert_eq!(row(&editor.review, "api").worktree.value, "my-folder");
            commit(
                &editor.review,
                "web",
                NamingFieldKind::Branch,
                "web-only",
                editor.cursor.clone(),
            )
        }),
        Box::new(|request| {
            let DialogRequest::NamingEditor(editor) = request else {
                panic!("{request:?}")
            };
            assert_eq!(row(&editor.review, "web").branch.value, "web-only");
            DialogResponse::NamingEditor(NamingEditorAction::Done {
                cursor: editor.cursor.clone(),
            })
        }),
        Box::new(move |request| {
            assert_untouched(&fixture, &recorder, "session review");
            let DialogRequest::Review(review) = request else {
                panic!("{request:?}")
            };
            let ReviewBody::Prose(body) = &review.body else {
                panic!("{review:?}")
            };
            assert!(
                body.contains("my-folder") && body.contains("web-only"),
                "{body}"
            );
            DialogResponse::Dismissed
        }),
    ];
    let answerer = answer(requests, responses, script);
    let mut flags = chat_exec::flags();
    flags.overlay.clear();
    flags.session_worktree = Some(topic());
    flags.non_interactive = false;
    let result = ChatCommand::new(flags, engines(&s, &f, runtime.clone()), f.session.clone())
        .run_with_frontend(Box::new(front))
        .await;
    let seen = answerer.join().unwrap();
    assert_eq!(seen.len(), 5, "{seen:?}");
    assert!(matches!(result, Err(CommandError::Aborted)), "{result:?}");
    assert_untouched(&f, &runtime, "cancelled session");
}

#[tokio::test(flavor = "multi_thread")]
async fn name_cancellation_precedes_custom_agent_trust_approval() {
    use awman::command::commands::agent_trust::{check_agent_trust, TrustCheck};
    let s=crate::support::sandbox("command::project::prelaunch_worktrees::naming_review::name_cancellation_precedes_custom_agent_trust_approval");
    let f = project(&s);
    let path = f.pin.setup_root.path().join(".awman/agents/reviewer.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        r#"schema = 1
display_name = "Reviewer"
[run]
command = ["reviewer"]
non_interactive = "--print"
[image]
install = ["true"]
"#,
    )
    .unwrap();
    let agent = awman::data::session::AgentName::new("reviewer").unwrap();
    let pending = || {
        matches!(
            check_agent_trust(&f.session, &agent).unwrap(),
            TrustCheck::Pending(_)
        )
    };
    assert!(pending());
    let mut flags = interactive_flags(&write_workflow(&s));
    flags.agent = Some("reviewer".into());
    let (front, requests, responses) = frontend("exec workflow two-repos.toml --worktree");
    let answerer = answer(
        requests,
        responses,
        vec![Box::new(|_| DialogResponse::Dismissed)],
    );
    let runtime = Arc::new(FailingRuntime::new());
    let result =
        ExecWorkflowCommand::new(flags, engines(&s, &f, runtime.clone()), f.session.clone())
            .run_with_frontend(Box::new(front))
            .await;
    let seen = answerer.join().unwrap();
    assert!(matches!(&seen[..], [Seen::Review(Some(_), _)]), "{seen:?}");
    assert!(matches!(result, Err(CommandError::Aborted)), "{result:?}");
    assert!(pending());
    assert_untouched(&f, &runtime, "custom agent");
}

/// An existing primary can have completed saved state while a secondary still
/// needs a new checkout. Cancelling naming must preserve that saved state too.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_new_secondary_names_preserves_primary_saved_state() {
    use awman::command::commands::{
        checkout_naming::{allocate_checkouts, AllocationMode, CheckoutNameInputs, CheckoutStarts},
        worktree_lifecycle::ProjectWorktreePlan,
    };
    use awman::data::{
        checkout_paths::NamingPolicy,
        workflow_definition::Workflow,
        workflow_state::{StepState, WorkflowState},
        workflow_state_store::WorkflowStateStore,
        workspace::WorkspaceAccess,
    };
    let s = crate::support::sandbox(
        "command::project::prelaunch_worktrees::naming_review::cancelling_new_secondary_names_preserves_primary_saved_state",
    );
    let f = project(&s);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let workflow_path = write_workflow(&s);
    let workflow = Workflow::load(&workflow_path).unwrap();
    let name = awman::engine::workflow::workflow_name_for(&workflow);
    let inputs = CheckoutNameInputs::workflow(None, &workflow_path, NamingPolicy::default());
    let plan = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &inputs,
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let mut primary_only = plan.naming_plan().unwrap();
    primary_only.rows.retain(|row| row.repository.is_primary);
    let allocated = allocate_checkouts(
        &git,
        &f.env,
        primary_only.accept().unwrap(),
        &CheckoutStarts::default(),
        AllocationMode::Unattended,
        &mut RecordingMessageSink::new(),
    )
    .unwrap();
    let state_root = awman::data::workflow_state_store::project_state_root(
        &f.env,
        &f.pin,
        &allocated[0].worktree_path,
    )
    .unwrap();
    let store = WorkflowStateStore::at_git_root(state_root);
    let mut state = WorkflowState::new(name, &workflow.steps, String::new(), None);
    for status in state.step_states.values_mut() {
        *status = StepState::Succeeded;
    }
    let saved = store.save(&state).unwrap();
    let before = std::fs::read(&saved).unwrap();
    let runtime = Arc::new(FailingRuntime::new());
    let (front, requests, responses) = frontend("exec workflow two-repos.toml --worktree");
    let saved_at_review = saved.clone();
    let bytes_at_review = before.clone();
    let answerer = answer(
        requests,
        responses,
        vec![Box::new(move |request| {
            let DialogRequest::Review(review) = request else {
                panic!("{request:?}")
            };
            let ReviewBody::Prerequisites(report) = &review.body else {
                panic!("{review:?}")
            };
            let naming = report
                .naming
                .as_ref()
                .expect("new secondary requires naming review");
            assert_eq!(naming.rows.len(), 2);
            assert_eq!(
                row(naming, "api").branch.origin,
                NamingFieldOrigin::Existing
            );
            assert!(row(naming, "web").branch.editable);
            assert_eq!(std::fs::read(&saved_at_review).unwrap(), bytes_at_review);
            DialogResponse::Char('q')
        })],
    );
    let result = ExecWorkflowCommand::new(
        interactive_flags(&workflow_path),
        engines(&s, &f, runtime.clone()),
        f.session.clone(),
    )
    .run_with_frontend(Box::new(front))
    .await;
    let seen = answerer.join().unwrap();
    assert!(
        matches!(result, Err(CommandError::Aborted)),
        "{result:?}; {seen:?}"
    );
    assert_eq!(std::fs::read(saved).unwrap(), before);
    assert_eq!(linked(&git, &f, 0), 1);
    assert_eq!(linked(&git, &f, 1), 0);
    assert_eq!(runtime.builds.load(Ordering::SeqCst), 0);
}
