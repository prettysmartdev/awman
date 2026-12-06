//! Yes/no confirmations: browser-link approval, `clean`, and the squad
//! interview's and `squad remove`'s questions.
//!
//! Every one is a `Prompt<bool>` rendered by each frontend's one keyed
//! renderer, so the words, the keys and what a dismissal means are stated
//! once, here.

use std::collections::BTreeMap;
use std::path::Path;

use crate::command::commands::clean::CleanSummary;
use crate::command::commands::link::BrowserLinkRequest;
use crate::data::prompt::{Choice, Prompt};

/// Approve a browser asking to link to this engine. The body is every fact
/// the decision rests on. `default_on_dismiss` is `false`: only the approve
/// key grants access; walking away (or input ending) denies.
pub fn browser_link_approval(link: &BrowserLinkRequest) -> Prompt<bool> {
    let reconnect = if link.reconnect {
        "\nThis browser may reconnect without another approval until this authorization \
         expires, for up to 12 hours."
    } else {
        ""
    };
    Prompt::new(
        "Approve this browser?",
        format!(
            "Browser link request {code}\n  origin:   {origin}\n  listener: {listener} \
             ({listen}, {transport})\n  scope:    engine\n  expires:  in {minutes}m{seconds}s\
             {reconnect}",
            code = link.code,
            origin = link.origin,
            listener = link.listener,
            listen = link.listen,
            transport = link.transport,
            minutes = link.expires_in_secs / 60,
            seconds = link.expires_in_secs % 60,
        ),
        vec![
            Choice::new('y', "Approve this browser", true),
            Choice::new('n', "Deny", false),
        ],
        Some(false),
    )
}

/// `awman clean`: delete what the summary lists. `default_on_dismiss` is
/// `false`: walking away deletes nothing.
pub fn clean_confirm(summary: &CleanSummary) -> Prompt<bool> {
    Prompt::new(
        "Confirm clean",
        summary.render(),
        vec![
            Choice::new('y', "Delete them", true),
            Choice::new('n', "Keep everything", false),
        ],
        Some(false),
    )
}

/// `squad remove`: also delete the task's persistent directory.
/// `default_on_dismiss` is `false`: walking away keeps the directory.
pub fn delete_task_dir(name: &str, path: &Path) -> Prompt<bool> {
    Prompt::new(
        format!("Delete {name} directory?"),
        format!(
            "Also delete the persistent task directory {}?",
            path.display()
        ),
        vec![
            Choice::new('y', "Delete the directory", true),
            Choice::new('n', "Keep it", false),
        ],
        Some(false),
    )
}

/// A squad interview yes/no step. `default_on_dismiss` is `None`: "no" is an
/// answer that changes what is asked next, and nobody may give it on the
/// user's behalf, so a dismissal abandons the interview and nothing is
/// persisted.
fn interview(title: &str, body: String, yes: &str, no: &str) -> Prompt<bool> {
    Prompt::new(
        title,
        body,
        vec![Choice::new('y', yes, true), Choice::new('n', no, false)],
        None,
    )
}

/// The chosen squad workspace is not the root of a Git repository.
pub fn squad_non_git_workspace(path: &Path) -> Prompt<bool> {
    interview(
        "Not a Git repository",
        format!(
            "{} is not the root of a Git repository. Keep this path?",
            path.display()
        ),
        "Keep this path",
        "Choose a different one",
    )
}

/// The chosen squad workspace is a parent of the current directory.
pub fn squad_parent_directory_workspace(path: &Path, current_dir: &Path) -> Prompt<bool> {
    interview(
        "Mount a parent directory?",
        format!(
            "{} is a parent of {}. Mount it anyway?",
            path.display(),
            current_dir.display()
        ),
        "Mount it",
        "Choose a different one",
    )
}

/// A global squad configuration exists: use it for this task?
pub fn squad_use_global_config() -> Prompt<bool> {
    interview(
        "Agents and models",
        "A global squad configuration exists. Use those settings for this task?".into(),
        "Use the global settings",
        "Give this task its own agents and models",
    )
}

/// `squad edit`: replace the task's overlays?
pub fn squad_replace_overlays(current: &[String]) -> Prompt<bool> {
    let shown = if current.is_empty() {
        "(none)".to_string()
    } else {
        current.join(", ")
    };
    interview(
        "Overlays",
        format!("Current overlays: {shown}\n\nReplace them?"),
        "Replace them",
        "Leave them alone",
    )
}

/// `squad edit`: replace the task's agents and models?
pub fn squad_replace_agent_pool(current: &BTreeMap<String, Vec<String>>) -> Prompt<bool> {
    let shown = if current.is_empty() {
        "(inherits the global squad settings)".to_string()
    } else {
        current
            .iter()
            .map(|(agent, models)| format!("{agent} = {}", models.join(", ")))
            .collect::<Vec<_>>()
            .join("\n")
    };
    interview(
        "Agents and models",
        format!("Current agents:\n{shown}\n\nReplace them?"),
        "Replace them",
        "Leave them alone",
    )
}
