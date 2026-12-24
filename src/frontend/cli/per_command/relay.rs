//! CLI rendering of an engine's dialog requests. Dispatch owns the socket,
//! submission, cancellation and backend policy.

use crate::command::error::CommandError;
use crate::data::dialog::{DialogRequest, DialogResponse};
use crate::frontend::cli::command_frontend::CliFrontend;
use crate::frontend::render_helpers::{
    terminal_safe_line as safe_line, terminal_safe_text as safe_text,
};
use tokio_util::sync::CancellationToken;

/// Answer one relayed dialog on this terminal. Every question reads through
/// the CLI's one input path (`helpers`), so a key means what it means to a
/// local run, and an interrupt (Ctrl-C, or the daemon closing the dialog) is
/// `Interrupted`, never an answer.
pub(crate) fn render_dialog(
    frontend: &mut CliFrontend,
    request: DialogRequest,
    interrupted: &CancellationToken,
) -> DialogResponse {
    if interrupted.is_cancelled() {
        frontend.naming_editor = None;
        return DialogResponse::Interrupted;
    }
    if !matches!(&request, DialogRequest::NamingEditor(_)) {
        frontend.naming_editor = None;
    }
    let _input = super::helpers::InputInterruptGuard::new(interrupted);
    let response = render(frontend, request).unwrap_or(DialogResponse::Interrupted);
    if interrupted.is_cancelled() || matches!(response, DialogResponse::Interrupted) {
        frontend.naming_editor = None;
        return DialogResponse::Interrupted;
    }
    response
}

fn render(
    frontend: &mut CliFrontend,
    request: DialogRequest,
) -> Result<DialogResponse, CommandError> {
    use super::helpers;
    use DialogResponse as R;
    Ok(match request {
        // Answered with the prompt's own decision; a headless run gives the
        // CLI profile's answer, as a local one does.
        DialogRequest::MountScope(state) => R::MountScope(if frontend.non_interactive {
            frontend.headless.mount_scope()
        } else {
            frontend.pick_from_prompt(&safe_prompt(&state.prompt))?
        }),
        DialogRequest::TerminalRestore => R::Dismissed,
        DialogRequest::TerminalRelease { .. } => R::Yes,
        DialogRequest::NamingEditor(_) if frontend.non_interactive => R::Interrupted,
        // Headless answers are resolved by Layer 2 from the CLI profile.
        // A generic dialog renderer never invents an affirmative answer.
        _ if frontend.non_interactive => R::Dismissed,
        DialogRequest::YesNo { body, .. } => match helpers::yes_no_required(&safe_text(&body))? {
            Some(true) => R::Yes,
            Some(false) => R::No,
            None => R::Dismissed,
        },
        // Rendered as the local CLI renders a text prompt: the title, the
        // body, the default an empty line takes and the dismissal key.
        DialogRequest::TextInput {
            title,
            prompt,
            default_text,
        } => helpers::read_text_prompt(&title, &prompt, default_text.as_deref())?
            .map(R::Text)
            .unwrap_or(R::Dismissed),
        DialogRequest::MultilineInput {
            prompt,
            default_text,
            ..
        } => helpers::read_multiline(&prompt)?
            .map(|text| {
                R::Text(if text.is_empty() {
                    default_text.unwrap_or_default()
                } else {
                    text
                })
            })
            .unwrap_or(R::Dismissed),
        DialogRequest::SecretInput { title, prompt } => {
            helpers::read_secret_line(&format!("{title}: {prompt}"))?
                .map(R::Secret)
                .unwrap_or(R::Dismissed)
        }
        // A list's rows are data with no keys of their own: a number picks
        // one, a typo asks again, and an empty line or Esc dismisses —
        // nothing is picked on the person's behalf.
        DialogRequest::ListPicker { title, items } => {
            let shown: Vec<String> = items.iter().map(|item| safe_line(item)).collect();
            let shown: Vec<&str> = shown.iter().map(String::as_str).collect();
            helpers::pick_numbered(&safe_line(&title), &shown)?
                .map(R::Index)
                .unwrap_or(R::Dismissed)
        }
        DialogRequest::Custom {
            title,
            body,
            keys,
            dismiss_label,
        } => {
            eprintln!("awman: {}", safe_line(&title));
            keyed(&safe_text(&body), &keys, &dismiss_label)?
        }
        DialogRequest::Review(review) if review.auto_close => {
            // The relay interrupts the read on DialogClosed.
            super::host_settings_recovery::progress(&review, || false)?;
            R::Dismissed
        }
        DialogRequest::Review(review) => {
            use crate::data::dialog::ReviewBody;
            let body = match &review.body {
                ReviewBody::Exact(text) | ReviewBody::Prose(text) => text.clone(),
                ReviewBody::Prerequisites(report) => report.render_lines().join("\n"),
            };
            if !matches!(review.body, ReviewBody::Prerequisites(_))
                && body.lines().next() != Some(&review.title)
            {
                eprintln!("awman: {}", safe_line(&review.title));
            }
            eprintln!("{}", safe_text(&body));
            if !review.note.is_empty() {
                eprintln!("{}", safe_text(&review.note));
            }
            let keys = review
                .keys
                .iter()
                .map(|(key, label)| (*key, safe_line(label)))
                .collect::<Vec<_>>();
            match helpers::press_key_choice(&keys, &safe_line(&review.dismiss_label))? {
                helpers::KeyAnswer::Key(key) => R::Char(key),
                helpers::KeyAnswer::Dismissed => R::Dismissed,
                helpers::KeyAnswer::Eof => R::Interrupted,
            }
        }
        DialogRequest::WorkflowStepConfirm(state) => {
            eprintln!("awman: {}", safe_line(&state.question));
            super::workflow_frontend_marker::read_workflow_choice(
                &state.choices,
                &state.dismiss_label,
            )?
            .0
        }
        DialogRequest::WorkflowControlBoard(state) => {
            eprintln!(
                "awman: {}",
                safe_line(&format!("{}: {}", state.title, state.step_name))
            );
            super::workflow_frontend_marker::read_workflow_choice(
                &state.choices,
                &state.dismiss_label,
            )?
            .0
        }
        DialogRequest::ConfigShow { .. } => R::Dismissed,
        DialogRequest::NamingEditor(request) => R::NamingEditor(
            super::workflow_prerequisites::naming_editor::edit(frontend, &request)?,
        ),
        DialogRequest::HostSettingsSizes(view) => {
            R::HostSettingsSizes(super::host_settings_recovery::sizes(&view)?)
        }
        DialogRequest::SquadTaskEditor(_) => R::Dismissed,
        DialogRequest::HostSettingsExclusions(view) => {
            R::HostSettingsExclusions(super::host_settings_recovery::exclusions(&view)?)
        }
    })
}

/// A relayed prompt with its text made safe for the terminal.
pub(crate) fn safe_prompt<D: Clone>(
    prompt: &crate::data::prompt::Prompt<D>,
) -> crate::data::prompt::Prompt<D> {
    let mut safe = prompt.clone();
    safe.title = safe_line(&prompt.title);
    safe.body = safe_text(&prompt.body);
    for choice in &mut safe.choices {
        choice.label = safe_line(&choice.label);
    }
    safe
}

/// Ask a keyed question the way a local prompt is asked, and answer the key
/// typed, `Dismissed` otherwise.
fn keyed(
    body: &str,
    keys: &[(char, String)],
    dismiss_label: &str,
) -> Result<DialogResponse, CommandError> {
    use super::helpers::{dismissal_answers, read_key_choice, KeyAnswer};
    eprintln!("awman: {body}");
    let keys: Vec<(char, String)> = keys
        .iter()
        .map(|(key, label)| (*key, safe_line(label)))
        .collect();
    let dismiss_label = safe_line(dismiss_label);
    let empty_dismisses = dismissal_answers(&keys, &dismiss_label);
    Ok(
        match read_key_choice(&keys, &dismiss_label, empty_dismisses)? {
            KeyAnswer::Key(key) => DialogResponse::Char(key),
            KeyAnswer::Dismissed | KeyAnswer::Eof => DialogResponse::Dismissed,
        },
    )
}

/// Render the wire completion using the same outcome renderers as a builtin
/// command. The wire exit code remains authoritative, including aggregate
/// failures and successful commands whose agent exited nonzero.
pub(crate) fn render_result(
    result: crate::data::frontend_protocol::CommandResultWire,
    json: bool,
) -> std::process::ExitCode {
    if let Some(error) = result.error {
        let message = super::super::format_error_text(&error.code, &error.message);
        if json {
            println!(
                "{}",
                super::super::error_json(&message, &error.code, error.details.as_ref())
            );
        } else {
            eprintln!("{message}");
            if let Some(observed) =
                crate::frontend::host_settings::observations(&error.code, error.details.as_ref())
            {
                eprintln!("{observed}");
            }
        }
    } else if let Some(outcome) = result.outcome {
        match decode_outcome(outcome, json) {
            Ok(outcome) => {
                if let Some(text) = super::render::render(&outcome, json) {
                    println!("{text}");
                }
            }
            Err(error) => {
                eprintln!("awman: invalid command outcome from the engine: {error}");
                return std::process::ExitCode::from(1);
            }
        }
    }
    std::process::ExitCode::from(u8::try_from(result.exit_code).unwrap_or(1))
}

fn field<T: serde::de::DeserializeOwned>(
    value: &serde_json::Value,
    name: &str,
) -> Result<T, serde_json::Error> {
    serde_json::from_value(value.get(name).cloned().unwrap_or(serde_json::Value::Null))
}

/// Decode just the relayable command outcomes. This translation is kept
/// beside their CLI renderers; no wire payload is treated as display text.
pub(crate) fn decode_outcome(
    value: serde_json::Value,
    json: bool,
) -> Result<crate::command::CommandOutcome, serde_json::Error> {
    use crate::command::commands::{
        chat::ChatOutcome, exec_prompt::ExecPromptOutcome, exec_workflow::ExecWorkflowOutcome,
        new::*, ready::ReadyOutcome,
    };
    use crate::command::CommandOutcome as O;
    let payload = &value["payload"];
    Ok(match value["kind"].as_str() {
        Some("Empty" | "Init") => O::Empty,
        Some("Chat") => O::Chat(ChatOutcome {
            automation: field(payload, "automation")?,
            automation_final_message: None,
            agent: field(payload, "agent")?,
            exit_code: field(payload, "exit_code")?,
        }),
        Some("ExecPrompt") => O::ExecPrompt(ExecPromptOutcome {
            automation: field(payload, "automation")?,
            automation_final_message: None,
            agent: field(payload, "agent")?,
            exit_code: field(payload, "exit_code")?,
        }),
        Some("ExecWorkflow") => O::ExecWorkflow(ExecWorkflowOutcome {
            leader_verdict: field(payload, "leader_verdict")?,
            workflow: field(payload, "workflow")?,
            exit_code: field(payload, "exit_code")?,
            worktree_used: field(payload, "worktree_used")?,
            prerequisites: field(payload, "prerequisites")?,
        }),
        Some("Ready") => O::Ready(ReadyOutcome {
            runtime: field(payload, "runtime")?,
            dockerfile: field(payload, "dockerfile")?,
            base_image: field(payload, "base_image")?,
            agent_image: field(payload, "agent_image")?,
            image_source: field(payload, "image_source")?,
            agent_definition: field(payload, "agent_definition")?,
            local_agent: field(payload, "local_agent")?,
            agent_auth: field::<Option<_>>(payload, "agent_auth")?.unwrap_or_default(),
            audit: field(payload, "audit")?,
            image_rebuild: field(payload, "image_rebuild")?,
            agent_credentials: field(payload, "agent_credentials")?,
            non_default_agent_images: field(payload, "non_default_agent_images")?,
            image_results: field::<Option<_>>(payload, "image_results")?.unwrap_or_default(),
            base_image_results: field::<Option<_>>(payload, "base_image_results")?
                .unwrap_or_default(),
            ready: field(payload, "ready")?,
            // Older workers omit the preparation fields: they ran the full policy.
            preparation_policy: field::<Option<_>>(payload, "preparation_policy")?
                .unwrap_or_default(),
            images_ready: field::<Option<_>>(payload, "images_ready")?
                .unwrap_or_else(|| payload["ready"].as_bool().unwrap_or(false)),
            authentication: field::<Option<_>>(payload, "authentication")?.unwrap_or_default(),
            json_requested: json,
            refresh_requested: payload["refresh_requested"].as_bool().unwrap_or(false),
        }),
        Some("New") => {
            let body = &payload["payload"];
            O::New(match payload["kind"].as_str() {
                Some("Spec") => NewOutcome::Spec(NewSpecOutcome {
                    path: field(body, "path")?,
                    url: field(body, "url")?,
                    number: field(body, "number")?,
                }),
                Some("Workflow") => NewOutcome::Workflow(NewWorkflowOutcome {
                    global: field(body, "global")?,
                    format: field(body, "format")?,
                    path: field(body, "path")?,
                }),
                Some("Skill") => NewOutcome::Skill(NewSkillOutcome {
                    global: field(body, "global")?,
                    path: field(body, "path")?,
                    pull: field(body, "pull")?,
                    libraries: body["libraries"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|library| {
                            Ok(PullLibraryOutcome {
                                slug: field(library, "slug")?,
                                dir: field(library, "dir")?,
                                updated: field(library, "updated")?,
                                skills_found: field(library, "skills_found")?,
                                error: field(library, "error")?,
                            })
                        })
                        .collect::<Result<_, serde_json::Error>>()?,
                }),
                Some("Agent") => NewOutcome::Agent(NewAgentOutcome {
                    name: field(body, "name")?,
                    path: field(body, "path")?,
                    scope: field(body, "scope")?,
                    files_written: field(body, "files_written")?,
                    next_step: field(body, "next_step")?,
                }),
                _ => {
                    return Err(<serde_json::Error as serde::de::Error>::custom(
                        "unsupported new outcome",
                    ))
                }
            })
        }
        Some("Edit") => O::Edit(field(payload, "payload")?),
        _ => {
            return Err(<serde_json::Error as serde::de::Error>::custom(
                "unsupported relayed outcome",
            ))
        }
    })
}
