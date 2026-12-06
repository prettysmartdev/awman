//! `CliFrontend` — the single Layer 3 struct that implements every
//! per-command frontend trait for the CLI execution mode.
//!
//! The CLI frontend is intentionally small: it pulls flag values from a
//! parsed `clap::ArgMatches`, queues `UserMessage`s while a container PTY
//! owns the terminal, and prompts on stdin for the small number of
//! interactive decisions that the catalogue requires.
//!
//! The full per-command rendering (dialog widgets, progress UIs, etc.) is
//! handled by the TUI; the CLI uses safe headless defaults for any
//! interactive Q&A when stdin is not a TTY.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicI32;
use std::sync::Arc;

use clap::ArgMatches;

use crate::command::commands::{
    config::ConfigCommandFrontend, edit::EditCommandFrontend, new::NewCommandFrontend,
    remote::RemoteCommandFrontend,
};
use crate::command::work_item::spec_service::{NewSpecFrontend, WorkItemKind};

impl EditCommandFrontend for CliFrontend {}
use crate::command::dispatch::catalogue::{ArgumentKind, CommandCatalogue, FlagKind};
use crate::command::dispatch::resolved::ResolvedFlags;
use crate::command::dispatch::CommandFrontend;
use crate::command::error::CommandError;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::prompt::{Prompt, TextPrompt};

use super::user_message::CliUserMessageQueue;
use crate::command::headless::HeadlessDefaults;

/// Single CLI frontend struct. Implements every per-command frontend trait
/// in `src/frontend/cli/per_command/`.
pub struct CliFrontend {
    pub(crate) worker_json: bool,
    pub(crate) agent_stuck_timeout: std::time::Duration,
    pub(crate) worker_events: Option<crate::command::worker::events::ForegroundRecorder>,
    pub(crate) matches: ArgMatches,
    parsed_tail: Option<crate::command::dispatch::projections::raw_args::ParsedArgs>,
    /// Cached canonical command path (resolved via `command_path_from_matches`).
    pub(crate) command_path: Vec<String>,
    pub(crate) messages: CliUserMessageQueue,
    /// Effective headless mode: true when explicitly requested via
    /// `--headless` OR when stdin is not a TTY.
    pub(crate) non_interactive: bool,
    /// Every answer the CLI gives when it reaches a question it cannot ask —
    /// stdin is not a TTY, or `--headless` was passed. See
    /// `src/command/headless.rs` for the table and why the CLI's row differs
    /// from the API's and squad's.
    pub(crate) headless: HeadlessDefaults,
    /// Receiver end of the background stdin-reader thread spawned for yolo
    /// countdown input. `None` until the first `yolo_countdown_tick` call on a
    /// TTY; consumed lines are mapped to `YoloTickOutcome` by the
    /// `WorkflowFrontend` impl. Wrapped in `Mutex` to satisfy the `Sync` bound
    /// on frontend traits (access is single-threaded in practice).
    pub(crate) yolo_stdin_rx: Option<std::sync::Mutex<std::sync::mpsc::Receiver<String>>>,
    /// Throttle: last time a yolo countdown message was emitted to stderr.
    pub(crate) last_sink_message_time: Option<std::time::Instant>,
    /// One agent-status line per state change (OSC 7501), whichever path
    /// (workflow engine report or `chat`/`exec prompt` stuck channel) sees it.
    pub(crate) status_gate: crate::frontend::program_status_text::StatusLineGate,
    /// Why the running countdown exists, for its wording.
    pub(crate) countdown_kind: crate::engine::workflow::actions::CountdownKind,
    /// RAII guard that restores cooked mode when dropped. Present while a
    /// full-screen interactive container owns the terminal.
    pub(crate) raw_mode_guard: Option<RawModeGuard>,
    /// Output consumers must finish before an audit restores cooked mode
    /// and prints the rebuild/summary that follows it.
    pub(crate) output_drains: Vec<tokio::task::JoinHandle<()>>,
    /// Shutdown flag for the interactive `/dev/stdin` reader thread. Set
    /// by `report_step_status` on a terminal status so the thread exits
    /// without waiting for a final keystroke; the thread polls this on
    /// every iteration of its `poll(2)` loop.
    pub(crate) stdin_reader_shutdown: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// JoinHandle of the interactive `/dev/stdin` reader thread. Joining it
    /// after setting `stdin_reader_shutdown` guarantees the host stdin lock
    /// is released before any subsequent cooked-mode `read_line` call (e.g.
    /// the workflow control board, worktree finalize prompts).
    pub(crate) stdin_reader_handle: Option<std::thread::JoinHandle<()>>,
    /// Clone of the channel sender the stdin reader thread uses to forward
    /// bytes into the currently-active container's PTY. Retained so the
    /// workflow control board can temporarily unbind stdio for an
    /// interactive prompt and rebind by spawning a fresh reader thread that
    /// shares the same channel. Cleared when the active step ends.
    pub(crate) container_stdin_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    pub(crate) agents_attach_cancel: tokio_util::sync::CancellationToken,
    pub(crate) agents_watch: Option<super::per_command::agents::WatchScreen>,
    pub(crate) attach_cancel: Option<tokio_util::sync::CancellationToken>,
    pub(crate) attach_hangup: tokio_util::sync::CancellationToken,
    pub(crate) host_output_policy: crate::data::terminal::HostOutputPolicy,
    pub(crate) acp_output_filter: Option<crate::frontend::terminal_output_filter::HostOutputFilter>,
    pub(crate) attach_exit_code: Arc<AtomicI32>,
    /// The invocation's two-stage Ctrl-C (see `frontend::cli::interrupt`).
    pub(crate) interrupt: super::interrupt::CliInterrupt,
}

#[async_trait::async_trait]
impl crate::command::commands::squad::commands::SquadCommandFrontend for CliFrontend {
    fn ask_task_name(&mut self) -> Result<String, CommandError> {
        require_named_input("task name (slug)?")
    }

    /// The same multi-line stdin read `new spec` uses, so the CLI
    /// interview collects the same freeform description the TUI's multiline
    /// dialog does.
    fn ask_task_description(&mut self) -> Result<String, CommandError> {
        require_multiline_input(
            "describe the new squad task including its triggering conditions and how squad \
             should handle the task each time it is triggered?",
        )
    }

    /// The title, the options and their order are `prompt`'s (F-19); this
    /// renders them and maps the index back. The old body numbered its own
    /// two labels and answered `DefaultTaskWorkspace` for anything it did not
    /// recognise, including the empty line a piped stdin gives.
    fn ask_task_workspace_choice(
        &mut self,
        prompt: &Prompt<crate::command::commands::squad::commands::TaskWorkspaceChoice>,
    ) -> Result<crate::command::commands::squad::commands::TaskWorkspaceChoice, CommandError> {
        self.pick_from_prompt(prompt)
    }

    fn ask_task_overlay(&mut self, existing: &[String]) -> Result<Option<String>, CommandError> {
        let prompt = format!(
            "add an overlay ({} so far)? [dir()/ssh()/env()/skill() syntax, blank to finish]",
            existing.len()
        );
        match super::per_command::helpers::read_line(&prompt) {
            Some(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
            _ => Ok(None),
        }
    }

    fn confirm_non_git_workspace(&mut self, path: &Path) -> Result<bool, CommandError> {
        self.interview_yes_no(&format!(
            "{} is not the root of a Git repository. Keep this path? \
             (no = choose a different one)",
            path.display()
        ))
    }

    fn confirm_parent_directory_workspace(
        &mut self,
        path: &Path,
        current_dir: &Path,
    ) -> Result<bool, CommandError> {
        self.interview_yes_no(&format!(
            "{} is a parent directory of {}. Mount it anyway? \
             (no = choose a different one)",
            path.display(),
            current_dir.display()
        ))
    }

    /// The wording and the default are `prompt`'s (F-19); this only reads a
    /// line and hands it back for resolution. A value is parsed and validated
    /// in Layer 1/2, never here.
    fn ask_task_interval(&mut self, prompt: &TextPrompt) -> Result<String, CommandError> {
        let hint = match &prompt.default {
            Some(default) => format!("{} [{default}]?", prompt.title.to_lowercase()),
            None => format!("{}?", prompt.title.to_lowercase()),
        };
        let unavailable = || CommandError::InteractiveInputUnavailable {
            prompt: prompt.title.clone(),
        };
        match super::per_command::helpers::read_line(&hint) {
            Some(typed) => prompt.resolve(&typed).ok_or_else(unavailable),
            None => Err(unavailable()),
        }
    }

    fn ask_task_repo(&mut self, current_dir: Option<&Path>) -> Result<PathBuf, CommandError> {
        match super::per_command::helpers::read_line("repository directory [current dir]?") {
            Some(s) if !s.trim().is_empty() => Ok(PathBuf::from(s.trim())),
            Some(_) => current_dir
                .map(Path::to_path_buf)
                .ok_or_else(|| CommandError::Other("cannot resolve current dir".into())),
            None => Err(CommandError::InteractiveInputUnavailable {
                prompt: "repository directory".into(),
            }),
        }
    }

    fn ask_task_agent(&mut self) -> Result<Option<String>, CommandError> {
        match super::per_command::helpers::read_line("leader agent (optional, Enter to skip)?") {
            Some(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
            _ => Ok(None),
        }
    }

    fn ask_task_model(&mut self) -> Result<Option<String>, CommandError> {
        match super::per_command::helpers::read_line("leader model (optional, Enter to skip)?") {
            Some(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
            _ => Ok(None),
        }
    }

    // ── Task agent pool (WI 0110) ──────────────────────────────────────

    fn ask_use_global_squad_config(&mut self) -> Result<bool, CommandError> {
        self.interview_yes_no(
            "use the global squad agent/model settings for this task? \
             (no = choose this task's own agents and models)",
        )
    }

    fn ask_agent_model(
        &mut self,
        agent: &str,
        existing: &[String],
    ) -> Result<Option<String>, CommandError> {
        let prompt = format!(
            "add a model for {agent} ({} so far)? [blank to finish]",
            existing.len()
        );
        match super::per_command::helpers::read_line(&prompt) {
            Some(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
            _ => Ok(None),
        }
    }

    fn ask_additional_agent(
        &mut self,
        existing: &[String],
    ) -> Result<Option<String>, CommandError> {
        let prompt = format!(
            "add another agent this task may use ({} so far)? [blank to finish]",
            existing.len()
        );
        match super::per_command::helpers::read_line(&prompt) {
            Some(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
            _ => Ok(None),
        }
    }

    // ── Task edit (WI 0110) ────────────────────────────────────────────

    fn ask_edited_description(&mut self, current: &str) -> Result<String, CommandError> {
        eprintln!("awman: current description:\n{current}");
        require_multiline_input("new task description? (blank line then Ctrl-D keeps the current)")
            .map(|edited| {
                if edited.trim().is_empty() {
                    current.to_string()
                } else {
                    edited
                }
            })
    }

    fn ask_edited_interval(&mut self, current: &str) -> Result<String, CommandError> {
        match super::per_command::helpers::read_line(&format!("evaluation interval [{current}]?")) {
            Some(s) if !s.trim().is_empty() => Ok(s.trim().to_string()),
            Some(_) => Ok(current.to_string()),
            None => Err(CommandError::InteractiveInputUnavailable {
                prompt: "evaluation interval".into(),
            }),
        }
    }

    fn ask_edited_agent(&mut self, current: Option<&str>) -> Result<Option<String>, CommandError> {
        Ok(edited_optional(
            "leader agent",
            current,
            super::per_command::helpers::read_line,
        ))
    }

    fn ask_edited_model(&mut self, current: Option<&str>) -> Result<Option<String>, CommandError> {
        Ok(edited_optional(
            "leader model",
            current,
            super::per_command::helpers::read_line,
        ))
    }

    fn ask_replace_overlays(&mut self, current: &[String]) -> Result<bool, CommandError> {
        let shown = if current.is_empty() {
            "(none)".to_string()
        } else {
            current.join(", ")
        };
        self.interview_yes_no(&format!("replace the task's overlays? current: {shown}"))
    }

    fn ask_replace_agent_pool(
        &mut self,
        current: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<bool, CommandError> {
        let shown = if current.is_empty() {
            "(inherits the global squad settings)".to_string()
        } else {
            current
                .iter()
                .map(|(agent, models)| format!("{agent}={}", models.join(",")))
                .collect::<Vec<_>>()
                .join(" ")
        };
        self.interview_yes_no(&format!(
            "replace the task's agents and models? current: {shown}"
        ))
    }

    /// The choices are `prompt`'s (F-19). The old body read `"cwd"` and
    /// mapped *every other string* — a typo included — to `GitRoot`, building
    /// a `MountScope` from a string in Layer 3.
    fn ask_task_mount_scope(
        &mut self,
        prompt: &Prompt<crate::data::fs::task_store::MountScope>,
    ) -> Result<crate::data::fs::task_store::MountScope, CommandError> {
        self.pick_from_prompt(prompt)
    }

    fn ask_delete_task_dir(
        &mut self,
        _name: &str,
        path: &std::path::Path,
    ) -> Result<bool, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.delete_task_dir());
        }
        eprintln!(
            "awman: also delete the task directory {}? [y/N]",
            path.display()
        );
        match super::per_command::helpers::read_line("choice [y/N]:") {
            Some(s) => Ok(matches!(s.trim().to_lowercase().as_str(), "y" | "yes")),
            None => Ok(false),
        }
    }
}

/// RAII guard: enables raw mode on creation, disables it on drop.
pub(crate) struct RawModeGuard;

impl RawModeGuard {
    pub fn enable() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

impl CliFrontend {
    /// Track an output consumer for `wait_output_drained`. Finished ones are
    /// dropped first, so steps that are never drained (workflow and parallel
    /// steps) cannot grow the list without bound.
    pub(crate) fn track_output_drain(&mut self, drain: tokio::task::JoinHandle<()>) {
        self.output_drains.retain(|drain| !drain.is_finished());
        self.output_drains.push(drain);
    }

    pub fn with_argv(mut self, argv: &[String]) -> Result<Self, CommandError> {
        self.parsed_tail = CommandCatalogue::get().parse_cli_tail(argv)?;
        if self.parsed_tail.is_none() && self.command_path.as_slice() == ["exec", "prompt"] {
            return Err(CommandError::InvalidArgumentValue {
                command: self.command_path.iter().map(|part| (*part).to_string()).collect(),
                argument: "prompt".into(),
                reason: "could not safely reconstruct the prompt arguments from argv; place awman flags before the prompt and use `--` before literal prompt text".into(),
            });
        }
        Ok(self)
    }

    /// Render a completion returned by `Dispatch::run_relayed` using the
    /// builtin CLI outcome renderers and the engine's process exit code.
    pub fn render_relay_result(
        result: crate::data::frontend_protocol::CommandResultWire,
        json: bool,
    ) -> std::process::ExitCode {
        super::per_command::relay::render_result(result, json)
    }

    /// Whether this invocation is `agents attach`, as the catalogue names it.
    pub(crate) fn is_agent_attach(&self) -> bool {
        self.command_path.as_slice() == ["attach"]
    }

    /// A yes/no interview step that no profile answers.
    ///
    /// The squad interview's confirmations — keep a non-git path, mount a
    /// parent directory, replace a task's overlays or its agent pool — have
    /// no `HeadlessDefaults` row, because there is no answer that is right
    /// for an absent user. A run that cannot ask says so, the way
    /// `ask_task_name` already does, instead of answering on their behalf
    /// (F-19; F-50 step 1 removes the per-prompt `stdin_is_tty()` test that
    /// used to make the literal `false` here look like a policy).
    ///
    /// There is no Enter-default either: `yes_no_required` re-asks until the
    /// answer is `y` or `n`, matching the TUI's `DialogRequest::YesNo`, whose
    /// only non-answer is a dismissal.
    /// Render a `Prompt<D>`'s choices and read the user's pick.
    ///
    /// The one place the CLI turns a prompt into terminal lines: hotkey and
    /// label per choice, then a typed key or a 1-based index. Nothing here is
    /// copy — every word comes from `command::prompts` — and no answer is
    /// invented: a run that cannot ask, or a stdin that ends, falls back to
    /// `default_on_dismiss` and otherwise aborts (F-19).
    pub(crate) fn pick_from_prompt<D: Clone>(&self, prompt: &Prompt<D>) -> Result<D, CommandError> {
        let dismissed = || match prompt.default_on_dismiss.clone() {
            Some(value) => Ok(value),
            None => Err(CommandError::InteractiveInputUnavailable {
                prompt: prompt.title.clone(),
            }),
        };
        if self.non_interactive {
            return dismissed();
        }
        eprintln!("awman: {}", prompt.title);
        if !prompt.body.is_empty() {
            eprintln!("awman: {}", prompt.body);
        }
        for choice in &prompt.choices {
            eprintln!("  [{}] {}", choice.key, choice.label);
        }
        let keys: String = prompt
            .keys()
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>()
            .join("/");
        let Some(typed) = super::per_command::helpers::read_line(&format!("choice [{keys}]:"))
        else {
            return dismissed();
        };
        let trimmed = typed.trim();
        let by_key = trimmed
            .chars()
            .next()
            .filter(|_| trimmed.chars().count() == 1)
            .and_then(|key| prompt.answer_for_key(key));
        match by_key.or_else(|| {
            trimmed
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| prompt.answer_at(i))
        }) {
            Some(answer) => Ok(answer),
            None => dismissed(),
        }
    }

    fn interview_yes_no(&self, prompt: &str) -> Result<bool, CommandError> {
        let unavailable = || CommandError::InteractiveInputUnavailable {
            prompt: prompt.to_string(),
        };
        if self.non_interactive {
            return Err(unavailable());
        }
        super::per_command::helpers::yes_no_required(prompt).ok_or_else(unavailable)
    }

    pub fn new(matches: ArgMatches) -> Self {
        let command_path = command_path_from_matches(&matches);
        let explicit_flag = Self::explicit_non_interactive(&matches, &command_path);
        // The same rule the command's own `ResolvedFlags` will apply, from
        // the same Layer 2 function — not a second formula (F-50). Caching it
        // here is what lets the `ask_*` bodies below be one-liners.
        let non_interactive =
            ResolvedFlags::is_headless(explicit_flag, super::output::stdin_is_tty());
        Self {
            matches,
            parsed_tail: None,
            command_path,
            worker_events: None,
            worker_json: false,
            agent_stuck_timeout: crate::engine::container::timing::DEFAULT_STUCK_TIMEOUT,
            messages: CliUserMessageQueue::new(),
            non_interactive,
            headless: HeadlessDefaults::cli(),
            yolo_stdin_rx: None,
            last_sink_message_time: None,
            status_gate: Default::default(),
            countdown_kind: Default::default(),
            raw_mode_guard: None,
            output_drains: Vec::new(),
            stdin_reader_shutdown: None,
            stdin_reader_handle: None,
            container_stdin_tx: None,
            agents_watch: None,
            agents_attach_cancel: tokio_util::sync::CancellationToken::new(),
            attach_cancel: None,
            attach_hangup: tokio_util::sync::CancellationToken::new(),
            host_output_policy: crate::data::terminal::HostOutputPolicy::default(),
            acp_output_filter: None,
            attach_exit_code: Arc::new(AtomicI32::new(0)),
            interrupt: super::interrupt::CliInterrupt::new(),
        }
    }

    /// The raw, TTY-independent half of the cached `non_interactive` mode:
    /// `true` if either `--headless` was passed explicitly, or
    /// `--json` was — `--json` implies `--headless` (one of the
    /// catalogue's documented `implies` edges, see `ResolvedFlags`/F-10).
    /// The built command's own flags always see this implication via
    /// catalogue resolution; this cache must agree, or a `--json` caller on
    /// a TTY gets a frontend that still thinks it is interactive while the
    /// command it built believes it is headless JSON. Callers pass
    /// this into [`ResolvedFlags::is_headless`] to fold in the
    /// no-input fallback.
    pub(crate) fn explicit_non_interactive(matches: &ArgMatches, command_path: &[String]) -> bool {
        let mut m = matches;
        for seg in command_path {
            match m.subcommand_matches(seg) {
                Some(sub) => m = sub,
                None => break,
            }
        }
        let flag = |name: &str| {
            m.try_get_one::<bool>(name)
                .ok()
                .flatten()
                .copied()
                .unwrap_or(false)
        };
        flag("headless") || flag("json")
    }

    /// Returns `true` when the `--json` flag is active for the current
    /// command. Used by per-command frontends to suppress human-readable
    /// output (e.g. the ready summary box) when structured JSON is requested.
    pub(crate) fn is_json_mode(&self) -> bool {
        if self.worker_json {
            return true;
        }
        let path_strs: Vec<&str> = self.command_path.iter().map(|s| s.as_str()).collect();
        self.matches_for(&path_strs)
            .and_then(|m| m.try_get_one::<bool>("json").ok().flatten().copied())
            .unwrap_or(false)
    }

    /// Resolve the [`ArgMatches`] sub-tree corresponding to `command_path`.
    fn matches_for(&self, command_path: &[&str]) -> Option<&ArgMatches> {
        let mut current = &self.matches;
        for seg in command_path {
            current = current.subcommand_matches(seg)?;
        }
        Some(current)
    }
}

impl crate::command::dispatch::CliRelayFrontend for CliFrontend {
    fn relay_bytes(&mut self, stream: crate::data::frontend_protocol::OutputStream, bytes: &[u8]) {
        use std::io::Write;
        match stream {
            crate::data::frontend_protocol::OutputStream::Stdout => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }
            crate::data::frontend_protocol::OutputStream::Stderr => {
                let mut out = std::io::stderr().lock();
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }
        }
    }
    fn relay_facts(&self) -> crate::command::dispatch::CliRelayFacts {
        use std::io::IsTerminal;
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        crate::command::dispatch::CliRelayFacts {
            stdin_is_tty: std::io::stdin().is_terminal(),
            stdout_is_tty: std::io::stdout().is_terminal(),
            term_size: crate::data::frontend_protocol::TermSize { cols, rows },
        }
    }

    fn relay_notice(&mut self, text: &str) {
        eprintln!("{text}");
    }

    fn relay_output(
        &mut self,
        stream: crate::data::frontend_protocol::OutputStream,
        message: UserMessage,
    ) {
        use crate::data::frontend_protocol::OutputStream;
        use std::io::Write;
        match stream {
            OutputStream::Stdout => {
                let _ = writeln!(std::io::stdout().lock(), "{}", message.text);
            }
            OutputStream::Stderr => self.write_message(message),
        }
    }

    fn relay_dialog(
        &mut self,
        request: crate::data::dialog::DialogRequest,
        interrupted: &tokio_util::sync::CancellationToken,
    ) -> crate::data::dialog::DialogResponse {
        let _input = super::per_command::helpers::RelayInputGuard::new(interrupted);
        let response = super::per_command::relay::render_dialog(self, request, interrupted);
        if interrupted.is_cancelled() {
            crate::data::dialog::DialogResponse::Interrupted
        } else {
            response
        }
    }
}

// Returns true if the given command path declares a Bool-kind flag with
// the given long name. Used by `flag_bool` to differentiate "flag not in
// catalogue at all" (return `None`) from "flag absent on argv" (return
// `Some(false)` so the catalogue's default takes over).
fn command_has_bool_flag(command_path: &[&str], flag: &str) -> bool {
    let cat = CommandCatalogue::get();
    cat.lookup(command_path)
        .and_then(|spec| spec.find_flag(flag))
        .map(|f| matches!(f.kind, FlagKind::Bool))
        .unwrap_or(false)
}

// ─── command path extraction ───────────────────────────────────────────────

/// Extract the canonical command path from a parsed `clap::ArgMatches`.
///
/// `clap` records subcommands recursively via `subcommand_name`; the CLI
/// frontend translates that chain into the catalogue path that
/// [`Dispatch::run_command`] consumes.
pub fn command_path_from_matches(matches: &ArgMatches) -> Vec<String> {
    let mut path = Vec::new();
    let mut current = matches;
    while let Some((name, sub)) = current.subcommand() {
        path.push(name.to_string());
        current = sub;
    }
    path
}

// ─── UserMessageSink (delegates to the queue) ──────────────────────────────

/// F-45: takes the default `command_started`, so the `$ git …` echo line
/// is byte-identical to the one `run_git_logged` composed before.
impl crate::engine::git::GitFrontend for CliFrontend {}

impl UserMessageSink for CliFrontend {
    fn write_message(&mut self, msg: UserMessage) {
        self.messages.write_message(msg);
    }

    fn replay_queued(&mut self) {
        self.messages.replay_queued();
    }
}

// ─── CommandFrontend ───────────────────────────────────────────────────────

impl CommandFrontend for CliFrontend {
    fn set_agent_stuck_timeout(&mut self, timeout: std::time::Duration) {
        self.agent_stuck_timeout = timeout;
    }
    fn pick_queue_item(
        &mut self,
        items: &[crate::command::daemon_api::worker_pull::QueueRow],
    ) -> Result<Option<String>, CommandError> {
        super::per_command::queue::picker(items)
            .map(|row| Some(row.id))
            .map_err(CommandError::Other)
    }
    fn confirm_queue_checkout(
        &mut self,
        prompt: &crate::data::prompt::Prompt<crate::command::worker::queue_source::CheckoutChoice>,
    ) -> crate::command::worker::queue_source::CheckoutChoice {
        use crate::command::worker::queue_source::CheckoutChoice;
        if self.non_interactive {
            return CheckoutChoice::FreshClone;
        }
        eprintln!("{}\n{}", prompt.title, prompt.body);
        for choice in &prompt.choices {
            eprintln!("[{}] {}", choice.key, choice.label);
        }
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            return CheckoutChoice::FreshClone;
        }
        answer
            .trim()
            .chars()
            .next()
            .and_then(|key| prompt.answer_for_key(key))
            .unwrap_or(CheckoutChoice::FreshClone)
    }
    fn bind_worker_run(
        &mut self,
        input: crate::command::dispatch::ParsedCommandBoxInput,
        events: crate::command::commands::api_server::event_bus::EventBusSender,
        writer: crate::data::fs::api_command_log::CommandStateWriter,
    ) -> Result<(), CommandError> {
        self.worker_json = self.is_json_mode();
        if self.worker_json {
            self.non_interactive = true;
        }
        let catalogue = crate::command::dispatch::catalogue::CommandCatalogue::get();
        let path: Vec<_> = input.path.iter().map(String::as_str).collect();
        let spec = catalogue
            .lookup(&path)
            .ok_or_else(|| CommandError::unknown_command(&path))?;
        let args = std::iter::once("awman".to_string())
            .chain(input.path.clone())
            .chain(input.args.to_argv(spec));
        self.matches = catalogue
            .build_clap_command()
            .try_get_matches_from(args)
            .map_err(|e| CommandError::Other(e.to_string()))?;
        self.command_path = input.path;
        self.worker_events = Some(crate::command::worker::events::ForegroundRecorder::new(
            events,
            writer,
            self.command_path == ["exec", "prompt"],
        ));
        Ok(())
    }
    fn read_stdin_secret(&mut self) -> Result<String, CommandError> {
        let mut token = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut token).map_err(|error| {
            CommandError::Other(format!("cannot read token from stdin: {error}"))
        })?;
        Ok(token.trim_end_matches(['\r', '\n']).to_string())
    }
    fn kind(&self) -> crate::command::dispatch::catalogue::FrontendKind {
        crate::command::dispatch::catalogue::FrontendKind::Cli
    }

    fn set_host_output_policy(&mut self, policy: crate::data::terminal::HostOutputPolicy) {
        self.host_output_policy = policy;
    }

    /// The CLI is the one frontend whose answer is not a property of its kind:
    /// it can ask a human only when stdin is a terminal.
    fn confirm_browser_link(&mut self) -> Result<bool, CommandError> {
        super::per_command::link::confirm()
    }
    fn read_link_token(&mut self) -> Result<String, CommandError> {
        super::per_command::link::read_token()
    }
    fn input_available(&self) -> bool {
        super::output::stdin_is_tty()
    }
    fn flag_bool(&self, command_path: &[&str], flag: &str) -> Result<Option<bool>, CommandError> {
        let Some(m) = self.matches_for(command_path) else {
            return Ok(None);
        };
        // ArgAction::SetTrue stores `false` when the flag is absent from
        // argv. Surface that verbatim — the catalogue's `default` field
        // already encodes the desired absent-value semantics.
        if m.try_get_one::<bool>(flag).ok().flatten().is_none()
            && !command_has_bool_flag(command_path, flag)
        {
            return Ok(None);
        }
        Ok(Some(m.get_flag(flag)))
    }

    fn flag_string(
        &self,
        command_path: &[&str],
        flag: &str,
    ) -> Result<Option<String>, CommandError> {
        let Some(m) = self.matches_for(command_path) else {
            return Ok(None);
        };
        Ok(m.get_one::<String>(flag).cloned())
    }

    fn flag_strings(&self, command_path: &[&str], flag: &str) -> Result<Vec<String>, CommandError> {
        let Some(m) = self.matches_for(command_path) else {
            return Ok(Vec::new());
        };
        Ok(m.get_many::<String>(flag)
            .map(|vals| vals.cloned().collect())
            .unwrap_or_default())
    }

    fn flag_path(
        &self,
        command_path: &[&str],
        flag: &str,
    ) -> Result<Option<PathBuf>, CommandError> {
        let Some(m) = self.matches_for(command_path) else {
            return Ok(None);
        };
        Ok(m.get_one::<String>(flag).map(PathBuf::from))
    }

    fn flag_enum(&self, command_path: &[&str], flag: &str) -> Result<Option<String>, CommandError> {
        // Enum flags are stored as strings in our clap projection. An
        // optional-valued enum may repeat; the catalogue folds its
        // occurrences (clap has already applied the missing-value default),
        // so the rule is the same one the raw-args projection applies.
        let Some(m) = self.matches_for(command_path) else {
            return Ok(None);
        };
        let occurrences: Vec<&str> = m
            .get_many::<String>(flag)
            .map(|values| values.map(String::as_str).collect())
            .unwrap_or_default();
        match CommandCatalogue::get()
            .lookup(command_path)
            .and_then(|spec| spec.find_flag(flag))
        {
            Some(spec) => {
                spec.resolve_optional_enum(command_path, occurrences.into_iter().map(Some))
            }
            None => Ok(occurrences.first().map(|value| (*value).to_string())),
        }
    }

    fn flag_u16(&self, command_path: &[&str], flag: &str) -> Result<Option<u16>, CommandError> {
        let Some(m) = self.matches_for(command_path) else {
            return Ok(None);
        };
        Ok(m.get_one::<u16>(flag).copied())
    }

    fn flag_usize(&self, command_path: &[&str], flag: &str) -> Result<Option<usize>, CommandError> {
        let Some(m) = self.matches_for(command_path) else {
            return Ok(None);
        };
        Ok(m.get_one::<usize>(flag).copied())
    }

    fn argument(&self, command_path: &[&str], name: &str) -> Result<Option<String>, CommandError> {
        let Some(m) = self.matches_for(command_path) else {
            return Ok(None);
        };
        if let Some(parsed) = &self.parsed_tail {
            return Ok(parsed.argument(name));
        }
        // For trailing-var-args arguments, take the joined string when only
        // a single positional value was provided. For typed positionals,
        // clap stores the single value as a String.
        if let Some(spec) = CommandCatalogue::get().lookup(command_path) {
            if let Some(arg) = spec.arguments.iter().find(|a| a.name == name) {
                if matches!(
                    arg.kind,
                    ArgumentKind::TrailingVarArgs | ArgumentKind::VarArgs
                ) {
                    let collected: Vec<String> = m
                        .get_many::<String>(name)
                        .map(|v| v.cloned().collect())
                        .unwrap_or_default();
                    return Ok(if collected.is_empty() {
                        None
                    } else {
                        Some(collected.join(" "))
                    });
                }
            }
        }
        Ok(m.get_one::<String>(name).cloned())
    }

    fn literal_tail(&self) -> bool {
        self.parsed_tail.as_ref().is_some_and(|p| p.literal_tail())
    }

    fn arguments(&self, command_path: &[&str], name: &str) -> Result<Vec<String>, CommandError> {
        if let Some(parsed) = &self.parsed_tail {
            return Ok(parsed.arguments(name));
        }
        let Some(m) = self.matches_for(command_path) else {
            return Ok(Vec::new());
        };
        Ok(m.get_many::<String>(name)
            .map(|v| v.cloned().collect())
            .unwrap_or_default())
    }
}

// ─── Per-command frontend trait impls ──────────────────────────────────────
//
// Each `*CommandFrontend` trait that has no extra methods (e.g. `Auth`,
// `Specs`, `Config`, `Download`, `New`, `Remote`, `Status`) is satisfied by
// the supertrait `UserMessageSink + Send + Sync` impls already in scope —
// just declare the marker impl here.
//
// The richer per-command traits (`Init`, `Ready`, `Chat`, `ExecPrompt`,
// `ExecWorkflow`, `Api`) gain method bodies in the per-command
// modules under `src/frontend/cli/per_command/`.

impl ConfigCommandFrontend for CliFrontend {
    fn present_config_table(
        &mut self,
        _rows: &[crate::command::commands::config::ConfigFieldRow],
        _rejected: Option<&crate::command::commands::config::ConfigEditRejection>,
    ) -> Result<
        Option<crate::command::commands::config::ConfigEditRequest>,
        crate::command::error::CommandError,
    > {
        Ok(None)
    }
}
impl NewCommandFrontend for CliFrontend {
    fn ask_agent_summary(&mut self) -> Result<String, CommandError> {
        require_multiline_input("agent summary?")
    }

    fn ask_workflow_title(&mut self) -> Result<String, CommandError> {
        require_named_input("workflow title (human-readable)?")
    }
    fn ask_workflow_summary(&mut self) -> Result<String, CommandError> {
        require_multiline_input("workflow description?")
    }

    fn ask_skill_name(&mut self) -> Result<String, CommandError> {
        require_named_input("skill name?")
    }
    fn ask_skill_summary(&mut self) -> Result<String, CommandError> {
        require_multiline_input("skill description?")
    }
}
impl RemoteCommandFrontend for CliFrontend {
    /// The same box `ready` draws, so a remote session's summary and a local
    /// one are indistinguishable.
    fn report_ready_summary(&mut self, summary: &crate::data::ready_summary::ReadySummary) {
        self.write_message(UserMessage {
            level: MessageLevel::Info,
            text: crate::frontend::render_helpers::render_ready_summary_with_width(
                summary,
                crate::frontend::render_helpers::stderr_render_width(),
            ),
        });
    }
}
impl NewSpecFrontend for CliFrontend {
    /// Prints `prompt`'s own choices and maps the answer back through it —
    /// the labels and hotkeys are Layer 2's (F-19). The CLI used to print its
    /// own list and accept word aliases (`feature`, `bug`) the TUI did not,
    /// which is the drift the shared prompt removes.
    fn ask_spec_kind(
        &mut self,
        prompt: &crate::data::prompt::Prompt<WorkItemKind>,
    ) -> Result<WorkItemKind, CommandError> {
        if self.non_interactive {
            return Ok(self.headless.spec_kind());
        }
        eprintln!("awman: {}?", prompt.title.to_lowercase());
        for choice in &prompt.choices {
            eprintln!("  [{}] {}", choice.key, choice.label);
        }
        let keys: String = prompt.keys().into_iter().collect();
        let typed = super::per_command::helpers::read_line(&format!("choice [{keys}]:"));
        let answer = typed
            .as_deref()
            .and_then(|s| s.trim().chars().next())
            .and_then(|key| prompt.answer_for_key(key));
        match answer.or(prompt.default_on_dismiss) {
            Some(kind) => Ok(kind),
            None => Err(CommandError::Aborted),
        }
    }

    fn ask_spec_title(&mut self) -> Result<String, CommandError> {
        require_named_input("spec title?")
    }

    fn ask_spec_summary(&mut self) -> Result<String, CommandError> {
        require_multiline_input("spec description?")
    }
}

/// Read a non-empty line from stdin, or surface
/// `CommandError::InteractiveInputUnavailable` when stdin is not a TTY (or
/// the user submitted an empty value). Used for prompts where there is no
/// safe default — callers expect *something* to come back.
fn require_named_input(prompt: &str) -> Result<String, CommandError> {
    match super::per_command::helpers::read_line(prompt) {
        Some(s) if !s.is_empty() => Ok(s),
        _ => Err(CommandError::InteractiveInputUnavailable {
            prompt: prompt.to_string(),
        }),
    }
}

/// Read multi-line input from stdin (until a blank line or EOF), but require a
/// TTY so callers don't silently get `""` from a piped invocation.
fn require_multiline_input(prompt: &str) -> Result<String, CommandError> {
    match super::per_command::helpers::read_multiline(prompt) {
        Some(s) => Ok(s),
        None => Err(CommandError::InteractiveInputUnavailable {
            prompt: prompt.to_string(),
        }),
    }
}
// ApiServerCommandFrontend for CliFrontend is in per_command/api_server.rs

/// One optional-field edit prompt (WI 0110): show the current value, accept a
/// replacement, keep the current value on a blank submission, and accept the
/// literal `-` as "clear this back to the squad default".
///
/// The explicit clear token is what makes `Option<Option<_>>` answerable from a
/// line-oriented prompt: blank already means "keep", so clearing needs a token
/// of its own rather than a second question. The TUI needs no such token — its
/// box arrives prefilled, so emptying it says the same thing.
fn edited_optional(
    label: &str,
    current: Option<&str>,
    read_line: fn(&str) -> Option<String>,
) -> Option<String> {
    let shown = current.unwrap_or("default");
    match read_line(&format!("{label} [{shown}] ('-' to clear)?")) {
        Some(value) if value.trim() == "-" => None,
        Some(value) if !value.trim().is_empty() => Some(value.trim().to_string()),
        _ => current.map(str::to_string),
    }
}

// `ApiServerStartCommandFrontend` requires a `serve_until_shutdown` method
// — provided in `per_command::api_server`.

// Check that flag_bool returns sensible values for SetTrue actions:
// when not present, clap fills `false`; we surface that as `Some(false)`
// so the catalogue's default field carries through.
