//! Raw-args projection: catalogue-driven parsing of a pre-tokenized argv.
//!
//! Frontends that receive already-tokenized argument vectors — chiefly the API
//! frontend, which takes an `args: [String]` array straight off an HTTP request
//! body — hand those strings to [`CommandCatalogue::parse_raw_args`] instead of
//! hand-rolling their own flag parser. Every decision (which flags exist, what
//! type each flag/positional carries, which positional is a greedy trailing
//! argument) is derived from the canonical [`CommandSpec`] data, so API-mode
//! parsing can never drift from the clap (CLI) or command-box (TUI) projections.
//!
//! This is also the TUI command box's parser. `parsed_input::parse` splits the
//! submitted string and resolves the command path, then hands the remaining
//! tokens here (WI 0114 F-26); it used to carry a second flag loop of its own,
//! which accepted bad enum values and non-numeric numbers the API rejected.
//! Values are coerced to their declared types (u16/usize/path/enum) with a
//! structured [`CommandError`] on mismatch — mirroring how clap rejects the
//! same input in CLI mode.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::command::dispatch::catalogue::{
    ArgumentKind, CommandCatalogue, CommandSpec, FlagDefault, FlagKind, FlagSpec, FrontendKind,
    FrontendVisibility,
};
use crate::command::error::CommandError;

/// A single parsed flag value, typed per the catalogue's declared [`FlagKind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedFlag {
    Bool(bool),
    Str(String),
    Strings(Vec<String>),
    Path(PathBuf),
    U16(u16),
    Usize(usize),
}

/// Typed result of [`CommandCatalogue::parse_raw_args`]. Frontends read values
/// out of it through the accessor methods, which map 1:1 onto the
/// `CommandFrontend` trait surface. This is the one parsed representation the
/// API and TUI dispatch from; nothing downstream re-validates its values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedArgs {
    flags: BTreeMap<String, ParsedFlag>,
    /// A `--` before the first positional makes the complete tail literal.
    literal_tail: bool,
    implicit_flags: BTreeSet<String>,
    /// Positional arguments, keyed by their catalogue name. Stored as a vector
    /// so a greedy trailing argument keeps every token; single-valued
    /// positionals hold a one-element vector.
    arguments: BTreeMap<String, Vec<String>>,
    /// Names of positional arguments whose declared kind is a path. These are
    /// also reachable via [`ParsedArgs::flag_path`] so a command that reads a
    /// path positional through `flag_path` (e.g. `exec workflow`) still works.
    path_arguments: BTreeSet<String>,
}

impl ParsedArgs {
    /// A parsed invocation a frontend raises itself: `bool_flags` set true and
    /// at most one positional. Callers check both against the command's spec.
    pub(crate) fn for_action(bool_flags: &[&str], argument: Option<(&str, &str)>) -> Self {
        Self {
            flags: bool_flags
                .iter()
                .map(|name| ((*name).to_string(), ParsedFlag::Bool(true)))
                .collect(),
            arguments: argument
                .map(|(name, value)| (name.to_string(), vec![value.to_string()]))
                .into_iter()
                .collect(),
            path_arguments: BTreeSet::new(),
            implicit_flags: BTreeSet::new(),
            literal_tail: false,
        }
    }

    pub fn literal_tail(&self) -> bool {
        self.literal_tail
    }

    /// Whether the invocation set `flag`, whatever its type.
    pub fn flag_is_explicit(&self, flag: &str) -> bool {
        self.flags.contains_key(flag) && !self.implicit_flags.contains(flag)
    }

    pub fn has_flag(&self, flag: &str) -> bool {
        self.flags.contains_key(flag)
    }

    pub fn flag_bool(&self, flag: &str) -> Option<bool> {
        match self.flags.get(flag) {
            Some(ParsedFlag::Bool(b)) => Some(*b),
            _ => None,
        }
    }

    pub fn flag_string(&self, flag: &str) -> Option<String> {
        match self.flags.get(flag) {
            Some(ParsedFlag::Str(s)) => Some(s.clone()),
            _ => None,
        }
    }

    pub fn flag_strings(&self, flag: &str) -> Vec<String> {
        match self.flags.get(flag) {
            Some(ParsedFlag::Strings(v)) => v.clone(),
            _ => Vec::new(),
        }
    }

    pub fn flag_path(&self, flag: &str) -> Option<PathBuf> {
        match self.flags.get(flag) {
            Some(ParsedFlag::Path(p)) => Some(p.clone()),
            // A path-typed positional is reachable via flag_path too, matching
            // the pre-refactor API behavior and Dispatch's flag_path-then-
            // argument fallback for `exec workflow` / `remote exec workflow`.
            _ if self.path_arguments.contains(flag) => {
                self.arguments.get(flag).map(|v| PathBuf::from(v.join(" ")))
            }
            _ => None,
        }
    }

    pub fn flag_enum(&self, flag: &str) -> Option<String> {
        // Enum values are stored as strings (as in the clap projection).
        self.flag_string(flag)
    }

    /// The accepted automation mode, projected from the catalogue-validated
    /// enum value. A bare `--automation` is already normalized to `auto` by
    /// its `OptionalEnum` declaration; absent remains `None`.
    pub fn automation_mode(&self) -> Option<crate::data::automation::AutomationMode> {
        self.flag_enum(crate::data::automation::AUTOMATION_FLAG)
            .as_deref()
            .and_then(crate::data::automation::AutomationMode::parse)
    }

    pub fn flag_u16(&self, flag: &str) -> Option<u16> {
        match self.flags.get(flag) {
            Some(ParsedFlag::U16(n)) => Some(*n),
            _ => None,
        }
    }

    pub fn flag_usize(&self, flag: &str) -> Option<usize> {
        match self.flags.get(flag) {
            Some(ParsedFlag::Usize(n)) => Some(*n),
            _ => None,
        }
    }

    /// A single positional argument. A greedy trailing argument collapses to
    /// its tokens joined by single spaces (preserving the historical
    /// `exec prompt` behavior spec-driven rather than special-cased).
    pub fn argument(&self, name: &str) -> Option<String> {
        self.arguments.get(name).map(|v| v.join(" "))
    }

    pub fn arguments(&self, name: &str) -> Vec<String> {
        self.arguments.get(name).cloned().unwrap_or_default()
    }

    /// The argv tokens (after the command path) that
    /// [`CommandCatalogue::parse_raw_args`] parses back into `self` for
    /// `spec`. A presenter whose engine runs elsewhere sends these
    /// (`SubmitInput::Argv`), so the engine re-parses through the same
    /// catalogue parser instead of trusting a parse it did not make (D3).
    ///
    /// Flags use the inline `--name=value` form, so a value starting with `-`
    /// stays a value. A literal trailing positional retains its `--` marker;
    /// ordinary greedy tails keep their original validation on relay.
    pub fn to_argv(&self, spec: &CommandSpec) -> Vec<String> {
        let mut argv = Vec::new();
        for (name, value) in &self.flags {
            if self.implicit_flags.contains(name) {
                continue;
            }
            match value {
                ParsedFlag::Bool(true) => argv.push(format!("--{name}")),
                ParsedFlag::Bool(false) => argv.push(format!("--{name}=false")),
                ParsedFlag::Str(text) => argv.push(format!("--{name}={text}")),
                ParsedFlag::Strings(items) => {
                    argv.extend(items.iter().map(|item| format!("--{name}={item}")))
                }
                ParsedFlag::Path(path) => argv.push(format!("--{name}={}", path.display())),
                ParsedFlag::U16(n) => argv.push(format!("--{name}={n}")),
                ParsedFlag::Usize(n) => argv.push(format!("--{name}={n}")),
            }
        }
        let positionals: Vec<String> = spec
            .arguments
            .iter()
            .flat_map(|argument| self.arguments(argument.name))
            .collect();
        if !positionals.is_empty() {
            if self.literal_tail
                || !spec
                    .arguments
                    .iter()
                    .any(|a| matches!(a.kind, ArgumentKind::TrailingVarArgs))
            {
                argv.push("--".into());
            }
            argv.extend(positionals);
        }
        argv
    }
}

// ─── Per-frontend flag-default policy (Finding D) ────────────────────────────

/// One declarative per-frontend flag default. `forced` distinguishes a policy
/// that overrides any request-supplied value from one that only fills a default
/// when the caller omitted the flag.
pub(crate) struct FrontendFlagDefault {
    pub(crate) flag: &'static str,
    pub(crate) value: FlagDefault,
    /// `true`: override even an explicit request value (technical requirement).
    /// `false`: apply only when the flag was not supplied (overridable default).
    pub(crate) forced: bool,
}

/// API-profile flag defaults.
///
/// `headless` is an overridable DEFAULT (WI 0141): it is
/// `daemon.features.worker.push.interaction`'s own default, `headless`.
/// It is no longer forced. Interaction is a per-feature setting resolved in
/// Layer 2 (`command::interaction::resolve_interaction`); push admission
/// always writes the resolved choice into the stored args as an explicit
/// `--headless` or `--interactive`, so this default only fills in for a
/// caller that parses daemon args without going through admission. An
/// explicit `--interactive` suppresses it (the two flags conflict). Whether
/// the agent then gets a PTY is decided by the `InteractionDecision` handed
/// to the frontend, not by sniffing args.
///
/// `yolo` is an overridable DEFAULT: it stays `true` for backward compatibility
/// (every historical API caller ran with auto-approval), but a request payload
/// that passes `--yolo`/`--plan` etc. can now change it. The policy lives here,
/// next to the profile, instead of being an unadvertised side effect buried in
/// the API frontend. See work item 0097, Finding D.
const API_FLAG_DEFAULTS: &[FrontendFlagDefault] = &[
    FrontendFlagDefault {
        flag: "headless",
        value: FlagDefault::Bool(true),
        forced: false,
    },
    FrontendFlagDefault {
        flag: "yolo",
        value: FlagDefault::Bool(true),
        forced: false,
    },
];

/// The flag defaults a frontend profile applies, as data.
///
/// `pub(crate)` so the API frontend can *report* its own profile rather than
/// hand-writing `{"yolo": true, "non_interactive": true}` into a response
/// body — the literal F-50 found in `api/routes.rs`.
pub(crate) fn frontend_flag_defaults(frontend: FrontendKind) -> &'static [FrontendFlagDefault] {
    match frontend {
        // An engine instance serves a person at a local frontend: no
        // unattended profile (parity with the TUI).
        FrontendKind::Daemon { .. } if frontend.is_engine_local() => &[],
        // The squad daemon runs unattended for the same reasons the API
        // server does, and applies the same profile.
        FrontendKind::Daemon { .. } => API_FLAG_DEFAULTS,
        // CLI and TUI resolve flag defaults through clap / the command layer;
        // no profile overrides apply, guaranteeing this mechanism cannot alter
        // their behavior.
        FrontendKind::Cli | FrontendKind::Tui | FrontendKind::Relayed { .. } => &[],
    }
}

/// A boolean flag's default under `frontend`'s profile, for a command built
/// without parsing (a queued project job), so it gets the same defaults the
/// same request would get through ordinary dispatch.
pub(crate) fn frontend_bool_default(frontend: FrontendKind, flag: &str) -> bool {
    frontend_flag_defaults(frontend)
        .iter()
        .find(|d| d.flag == flag)
        .is_some_and(|d| matches!(d.value, FlagDefault::Bool(true)))
}

fn flag_default_to_parsed(value: &FlagDefault) -> Option<ParsedFlag> {
    match value {
        FlagDefault::Bool(b) => Some(ParsedFlag::Bool(*b)),
        FlagDefault::Str(s) => Some(ParsedFlag::Str((*s).to_string())),
        FlagDefault::U16(n) => Some(ParsedFlag::U16(*n)),
        FlagDefault::None | FlagDefault::EmptyVec => None,
    }
}

/// Whether the caller asked for `name`, by the rule of
/// [`ResolvedFlags::supplied`](crate::command::dispatch::resolved::ResolvedFlags::supplied):
/// an explicit `--flag=false` asks for nothing, so it conflicts with nothing.
fn flag_is_active(flags: &BTreeMap<String, ParsedFlag>, name: &str) -> bool {
    flags
        .get(name)
        .is_some_and(|value| !matches!(value, ParsedFlag::Bool(false)))
}

/// Apply the frontend profile's flag defaults to an already-parsed argv. Only
/// flags the command actually declares are touched, so commands without the
/// flag are left untouched.
fn apply_frontend_defaults(parsed: &mut ParsedArgs, spec: &CommandSpec, frontend: FrontendKind) {
    for entry in frontend_flag_defaults(frontend) {
        let Some(flag_spec) = spec.find_flag(entry.flag) else {
            continue;
        };
        let Some(value) = flag_default_to_parsed(&entry.value) else {
            continue;
        };
        if entry.forced {
            parsed.implicit_flags.insert(entry.flag.to_string());
            parsed.flags.insert(entry.flag.to_string(), value);
            continue;
        }
        // Overridable default: fill only when absent. An explicitly supplied
        // value wins, and so does a mutually-exclusive flag the caller passed —
        // otherwise the fills-when-absent default would silently reintroduce a
        // conflict (e.g. `--plan` must genuinely suppress the `yolo` default
        // rather than leaving both set for dispatch to reject later).
        if parsed.flags.contains_key(entry.flag) {
            continue;
        }
        // Conflicts are symmetric but may be declared on one side only
        // (`--interactive` declares its conflict with the shared
        // `--headless` spec), so check both directions.
        let conflict_present = flag_spec
            .conflicts_with
            .iter()
            .any(|other| flag_is_active(&parsed.flags, other))
            || spec.flags.iter().any(|other| {
                other.conflicts_with.contains(&entry.flag)
                    && flag_is_active(&parsed.flags, other.long)
            });
        if conflict_present {
            continue;
        }
        parsed.implicit_flags.insert(entry.flag.to_string());
        parsed.flags.insert(entry.flag.to_string(), value);
    }
}

// ─── Parsing ─────────────────────────────────────────────────────────────────

impl CommandCatalogue {
    /// Parse a pre-tokenized argv against the command at `path`.
    ///
    /// `path` is the resolved command path (e.g. `["exec", "prompt"]`); `args`
    /// is the flag/positional token vector with the command path already
    /// stripped. Flags, positionals, types, and the greedy trailing positional
    /// are all derived from the [`CommandSpec`] — there are no per-command
    /// special cases.
    pub fn parse_raw_args(
        &self,
        path: &[&str],
        args: &[String],
    ) -> Result<ParsedArgs, CommandError> {
        let spec = self
            .lookup_with_aliases(path)
            .ok_or_else(|| CommandError::unknown_command(path))?;
        let canonical = self.canonical_path(path);
        parse_against_spec(spec, &canonical, args)
    }

    /// Like [`parse_raw_args`](Self::parse_raw_args) but additionally applies
    /// the declarative per-frontend flag defaults for `frontend` (Finding D).
    pub fn parse_raw_args_with_profile(
        &self,
        path: &[&str],
        args: &[String],
        frontend: FrontendKind,
    ) -> Result<ParsedArgs, CommandError> {
        let spec = self
            .lookup_with_aliases(path)
            .ok_or_else(|| CommandError::unknown_command(path))?;
        let canonical = self.canonical_path(path);
        let mut parsed = parse_against_spec(spec, &canonical, args)?;
        // Visibility is also an admission boundary. In particular, API and
        // squad workers must not accept local-only host-mount selectors.
        // Check parsed flags so greedy prompt tokens remain prompt text.
        for flag in spec.flags {
            if !parsed.flags.contains_key(flag.long) {
                continue;
            }
            let allowed = match flag.frontends {
                FrontendVisibility::All => true,
                // A relayed frontend sees the flags of the frontend relaying it.
                FrontendVisibility::CliOnly => frontend.presenting() == Some(FrontendKind::Cli),
                FrontendVisibility::TuiOnly => {
                    frontend.presenting() == Some(FrontendKind::Tui) || frontend.is_engine_local()
                }
                FrontendVisibility::CliAndTui => {
                    frontend.presenting().is_some() || frontend.is_engine_local()
                }
                FrontendVisibility::Hidden => false,
            };
            // A forced technical setting is applied even without an argv
            // token, and the client cannot override its value. Accepting its
            // spelling (e.g. a daemon's headless mode) grants nothing.
            let forced_by_profile = frontend_flag_defaults(frontend)
                .iter()
                .any(|entry| entry.flag == flag.long && entry.forced);
            if !allowed && !forced_by_profile {
                return Err(CommandError::InvalidFlagValue {
                    command: canonical.iter().map(|part| (*part).to_string()).collect(),
                    flag: flag.long.to_string(),
                    reason: format!("not available via the {} frontend", frontend.label()),
                });
            }
        }
        apply_frontend_defaults(&mut parsed, spec, frontend);
        Ok(parsed)
    }

    /// The flags a frontend profile forces or defaults for `path`, as
    /// `(flag name, value)` pairs — the profile's own account of itself.
    ///
    /// A frontend that reports its profile to a client reads it here rather
    /// than restating it: `api/routes.rs` used to answer `POST /v1/worker/commands`
    /// with a hand-written `{"yolo": true, "non_interactive": true}` that no
    /// test tied to `API_FLAG_DEFAULTS` (WI 0114 F-50). Flags the command
    /// does not declare are left out, so the report matches what was applied.
    pub fn frontend_profile(
        &self,
        frontend: FrontendKind,
        path: &[&str],
    ) -> Vec<(&'static str, FlagDefault)> {
        let Some(spec) = self.lookup_with_aliases(path) else {
            return Vec::new();
        };
        frontend_flag_defaults(frontend)
            .iter()
            .filter(|entry| spec.find_flag(entry.flag).is_some())
            .map(|entry| (entry.flag, entry.value))
            .collect()
    }
}

pub(crate) fn parse_against_spec(
    spec: &CommandSpec,
    path: &[&str],
    args: &[String],
) -> Result<ParsedArgs, CommandError> {
    let mut flags: BTreeMap<String, ParsedFlag> = BTreeMap::new();
    let mut positionals: Vec<String> = Vec::new();

    // Whether the command's last positional is a greedy trailing var-arg, and
    // how many fixed positionals precede it. Once positional collection reaches
    // the trailing argument, remaining tokens (including hyphen-prefixed ones)
    // are captured verbatim — matching clap's `trailing_var_arg` semantics.
    let trailing = spec
        .arguments
        .last()
        .is_some_and(|a| matches!(a.kind, ArgumentKind::TrailingVarArgs));
    let fixed_arg_count = spec
        .arguments
        .iter()
        .filter(|a| {
            !matches!(
                a.kind,
                ArgumentKind::TrailingVarArgs | ArgumentKind::VarArgs
            )
        })
        .count();

    let mut greedy = false;
    let mut after_double_dash = false;

    let mut cursor = RawArgCursor::new(args, path);
    while !cursor.done() {
        let arg = cursor.peek().expect("not done").clone();

        if greedy || after_double_dash {
            if greedy && !after_double_dash {
                refuse_misplaced_flags(spec, path, std::slice::from_ref(&arg))?;
            }
            positionals.push(arg);
            cursor.advance();
            continue;
        }

        if arg == "--" {
            after_double_dash = true;
            cursor.advance();
            continue;
        }

        if let Some(rest) = arg.strip_prefix("--") {
            let (name, inline) = match rest.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (rest, None),
            };
            let Some(flag_spec) = spec
                .find_flag(name)
                .or_else(|| CommandCatalogue::get().find_global_flag(name))
            else {
                return Err(replaced_or_unknown_flag(
                    path,
                    name,
                    inline,
                    cursor.next_token(),
                ));
            };
            cursor.apply_flag(flag_spec, inline, &mut flags)?;
        } else if arg != "-" && arg.starts_with('-') {
            let shorts = arg[1..].to_string();
            let mut chars = shorts.char_indices().peekable();
            while let Some((offset, ch)) = chars.next() {
                let flag_spec = applicable_flags(spec)
                    .find(|f| f.short == Some(ch))
                    .ok_or_else(|| CommandError::unknown_flag(path, format!("-{ch}")))?;
                if matches!(flag_spec.kind, FlagKind::Bool | FlagKind::PresenceBool)
                    && chars.peek().is_some()
                {
                    flags.insert(flag_spec.long.into(), ParsedFlag::Bool(true));
                    continue;
                }
                let rest = &shorts[offset + ch.len_utf8()..];
                let inline = (!rest.is_empty()).then(|| rest.trim_start_matches('=').to_string());
                cursor.apply_flag(flag_spec, inline, &mut flags)?;
                break;
            }
        } else {
            positionals.push(arg);
            // Begin greedy capture once we have started filling a trailing
            // var-arg (i.e. once positionals exceed the fixed leading ones).
            if trailing && positionals.len() > fixed_arg_count {
                greedy = true;
            }
            cursor.advance();
        }
    }

    // The clap projection enforces `FlagSpec::conflicts_with` automatically.
    // Raw/API parsing has no clap layer, so enforce the same declarative rule
    // before dispatch can observe a contradictory flag set.
    for flag in spec.flags {
        if !flag_is_active(&flags, flag.long) {
            continue;
        }
        if let Some(conflicting) = flag
            .conflicts_with
            .iter()
            .find(|conflicting| flag_is_active(&flags, conflicting))
        {
            return Err(CommandError::InvalidFlagValue {
                command: path.iter().map(|segment| (*segment).to_string()).collect(),
                flag: flag.long.to_string(),
                reason: format!("--{} conflicts with --{}", flag.long, conflicting),
            });
        }
    }

    // A declared flag whose behavior is not wired yet is refused here, so
    // the TUI command box and API admission reject it before anything is
    // queued or launched (WI 0070). Prompt tokens were never parsed as flags.
    CommandCatalogue::get().refuse_pending_flags(
        path,
        flags
            .keys()
            .map(String::as_str)
            .filter(|name| flag_is_active(&flags, name)),
    )?;

    // Map collected positionals onto the declared arguments in order.
    let mut arguments: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut path_arguments: BTreeSet<String> = BTreeSet::new();
    let mut pos_idx = 0;
    for arg_spec in spec.arguments {
        match arg_spec.kind {
            ArgumentKind::TrailingVarArgs | ArgumentKind::VarArgs => {
                let collected: Vec<String> = positionals[pos_idx..].to_vec();
                if !collected.is_empty() {
                    arguments.insert(arg_spec.name.to_string(), collected);
                }
                pos_idx = positionals.len();
            }
            ArgumentKind::Path | ArgumentKind::OptionalPath => {
                if let Some(v) = positionals.get(pos_idx) {
                    arguments.insert(arg_spec.name.to_string(), vec![v.clone()]);
                    path_arguments.insert(arg_spec.name.to_string());
                    pos_idx += 1;
                }
            }
            ArgumentKind::String | ArgumentKind::OptionalString => {
                if let Some(v) = positionals.get(pos_idx) {
                    arguments.insert(arg_spec.name.to_string(), vec![v.clone()]);
                    pos_idx += 1;
                }
            }
        }
    }

    // Positionals the command never declared are a usage error, exactly as
    // clap treats them on the CLI. Silently dropping them let a command like
    // `new skill --pull <slug> <name>` — which declares no positional at all —
    // look accepted through the API and TUI while the CLI rejected it.
    if let Some(extra) = positionals.get(pos_idx) {
        return Err(CommandError::unexpected_argument(path, extra.clone()));
    }

    Ok(ParsedArgs {
        implicit_flags: BTreeSet::new(),
        literal_tail: after_double_dash && trailing,
        flags,
        arguments,
        path_arguments,
    })
}

/// Applicable command options plus inherited global options, from the catalogue.
fn applicable_flags(spec: &CommandSpec) -> impl Iterator<Item = &FlagSpec> {
    let catalogue = CommandCatalogue::get();
    spec.flags.iter().chain(catalogue.global_flags())
}

/// Check whole argv tokens only. Prose containing option spellings is never scanned.
pub(crate) fn refuse_misplaced_flags(
    spec: &CommandSpec,
    path: &[&str],
    tokens: &[String],
) -> Result<(), CommandError> {
    for token in tokens {
        let known = if matches!(token.as_str(), "-h" | "--help" | "-V" | "--version") {
            true
        } else if let Some(long) = token.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            applicable_flags(spec).any(|flag| flag.long == name)
        } else if let Some(shorts) = token.strip_prefix('-') {
            let mut recognized = false;
            for (offset, ch) in shorts.char_indices() {
                let Some(flag) = applicable_flags(spec).find(|flag| flag.short == Some(ch)) else {
                    recognized = false;
                    break;
                };
                recognized = true;
                // A value-taking short option owns the rest of its token.
                if !matches!(flag.kind, FlagKind::Bool | FlagKind::PresenceBool) {
                    break;
                }
                if shorts[offset + ch.len_utf8()..].starts_with('=') {
                    break;
                }
            }
            recognized
        } else {
            false
        };
        if known {
            return Err(CommandError::InvalidArgumentValue {
                command: path.iter().map(|s| (*s).to_string()).collect(),
                argument: "prompt".into(),
                reason: format!("`{token}` appears after prompt text. Move awman flags before the prompt, or put `--` before the first prompt token to make the entire prompt literal."),
            });
        }
    }
    Ok(())
}

impl CommandCatalogue {
    /// Recover a trailing positional's token boundaries and literal delimiter from
    /// CLI argv. Path and prefix options use the same catalogue cursor.
    pub fn parse_cli_tail(&self, argv: &[String]) -> Result<Option<ParsedArgs>, CommandError> {
        let mut spec = self.root();
        let mut path = Vec::new();
        let mut cursor = RawArgCursor::new(argv.get(1..).unwrap_or_default(), &[]);
        let mut prefix = BTreeMap::new();
        while let Some(token) = cursor.peek() {
            if spec
                .arguments
                .iter()
                .any(|a| matches!(a.kind, ArgumentKind::TrailingVarArgs))
            {
                return self
                    .parse_raw_args(&path, &cursor.args[cursor.i..])
                    .map(Some);
            }
            if let Some(sub) = spec.find_subcommand(token) {
                path.push(sub.name);
                spec = sub;
                cursor.advance();
            } else if let Some(long) = token.strip_prefix("--") {
                let (name, inline) = long
                    .split_once('=')
                    .map_or((long, None), |(n, v)| (n, Some(v.to_string())));
                let Some(flag) = applicable_flags(spec).find(|f| f.long == name) else {
                    return Ok(None);
                };
                cursor.apply_flag(flag, inline, &mut prefix)?;
            } else if let Some(short) = token.strip_prefix('-') {
                let Some(_) = short.char_indices().next() else {
                    return Ok(None);
                };
                let mut chars = short.char_indices().peekable();
                while let Some((offset, ch)) = chars.next() {
                    let Some(flag) = applicable_flags(spec).find(|f| f.short == Some(ch)) else {
                        return Ok(None);
                    };
                    let rest_offset = offset + ch.len_utf8();
                    let rest = &short[rest_offset..];
                    if matches!(flag.kind, FlagKind::Bool | FlagKind::PresenceBool)
                        && chars.peek().is_some()
                        && !rest.starts_with('=')
                    {
                        prefix.insert(flag.long.to_string(), ParsedFlag::Bool(true));
                        continue;
                    }
                    {
                        let inline = (!rest.is_empty())
                            .then(|| rest.strip_prefix('=').unwrap_or(rest).to_string());
                        cursor.apply_flag(flag, inline, &mut prefix)?;
                        break;
                    }
                }
            } else {
                return Ok(None);
            }
        }
        if spec
            .arguments
            .iter()
            .any(|a| matches!(a.kind, ArgumentKind::TrailingVarArgs))
        {
            return self.parse_raw_args(&path, &[]).map(Some);
        }
        Ok(None)
    }
}

/// A position in an argument vector, and the command path errors are
/// reported against.
///
/// The three were passed separately to `apply_flag` and `read_value`, which
/// then returned the new index for the caller to assign back — an invitation
/// to forget (WI 0114 F-51). The cursor advances itself.
pub(super) struct RawArgCursor<'a> {
    args: &'a [String],
    /// Index of the next unconsumed token.
    i: usize,
    path: &'a [&'a str],
}

impl<'a> RawArgCursor<'a> {
    fn new(args: &'a [String], path: &'a [&'a str]) -> Self {
        Self { args, i: 0, path }
    }

    fn peek(&self) -> Option<&'a String> {
        self.args.get(self.i)
    }

    /// The token after the current one.
    fn next_token(&self) -> Option<&'a String> {
        self.args.get(self.i + 1)
    }

    fn advance(&mut self) {
        self.i += 1;
    }

    fn done(&self) -> bool {
        self.i >= self.args.len()
    }

    /// Apply a single flag to the flag map, consuming a value when the flag's kind
    /// requires one. Advances past everything it consumed.
    fn apply_flag(
        &mut self,
        flag_spec: &FlagSpec,
        inline: Option<String>,
        flags: &mut BTreeMap<String, ParsedFlag>,
    ) -> Result<(), CommandError> {
        let path = self.path;
        let key = flag_spec.long.to_string();
        match flag_spec.kind {
            FlagKind::PresenceBool => {
                if inline.is_some() {
                    return Err(CommandError::InvalidFlagValue {
                        command: path.iter().map(|s| (*s).to_string()).collect(),
                        flag: key,
                        reason: "this is a presence-only flag; omit its value".into(),
                    });
                }
                flags.insert(key, ParsedFlag::Bool(true));
                self.advance();
                Ok(())
            }
            FlagKind::Bool => {
                // clap `SetTrue`: presence implies true and no following value is
                // consumed. An inline `--flag=false` is honored for completeness.
                let value = !matches!(inline.as_deref(), Some("false"));
                flags.insert(key, ParsedFlag::Bool(value));
                self.advance();
                Ok(())
            }
            FlagKind::String | FlagKind::OptionalString => {
                let val = self.read_value(inline, flag_spec.long)?;
                flags.insert(key, ParsedFlag::Str(val));
                Ok(())
            }
            FlagKind::Enum(allowed) => {
                let val = self.read_value(inline, flag_spec.long)?;
                if !allowed.contains(&val.as_str()) {
                    return Err(CommandError::InvalidFlagValue {
                        command: path.iter().map(|s| s.to_string()).collect(),
                        flag: flag_spec.long.to_string(),
                        reason: format!("'{val}' is not one of {allowed:?}"),
                    });
                }
                flags.insert(key, ParsedFlag::Str(val));
                Ok(())
            }
            FlagKind::OptionalEnum { .. } => {
                // `=`-only: a bare flag takes its missing-value default and
                // the next token is never consumed as the value.
                let earlier = match flags.get(&key) {
                    Some(ParsedFlag::Str(value)) => Some(value.clone()),
                    _ => None,
                };
                let occurrences = earlier
                    .as_deref()
                    .map(Some)
                    .into_iter()
                    .chain(std::iter::once(inline.as_deref()));
                let value = flag_spec
                    .resolve_optional_enum(path, occurrences)?
                    .expect("at least one occurrence");
                flags.insert(key, ParsedFlag::Str(value));
                self.advance();
                Ok(())
            }
            FlagKind::VecString | FlagKind::AgentArg => {
                let val = self.read_value(inline, flag_spec.long)?;
                match flags.get_mut(&key) {
                    Some(ParsedFlag::Strings(items)) => items.push(val),
                    _ => {
                        flags.insert(key, ParsedFlag::Strings(vec![val]));
                    }
                }
                Ok(())
            }
            FlagKind::Path | FlagKind::OptionalPath => {
                let val = self.read_value(inline, flag_spec.long)?;
                flags.insert(key, ParsedFlag::Path(PathBuf::from(val)));
                Ok(())
            }
            FlagKind::U16 => {
                let val = self.read_value(inline, flag_spec.long)?;
                let n = val
                    .parse::<u16>()
                    .map_err(|_| CommandError::InvalidFlagValue {
                        command: path.iter().map(|s| s.to_string()).collect(),
                        flag: flag_spec.long.to_string(),
                        reason: format!("'{val}' is not a valid integer (0..=65535)"),
                    })?;
                flags.insert(key, ParsedFlag::U16(n));
                Ok(())
            }
            FlagKind::UsizeAtLeastOne => {
                let val = self.read_value(inline, flag_spec.long)?;
                let n = val
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| CommandError::InvalidFlagValue {
                        command: path.iter().map(|s| s.to_string()).collect(),
                        flag: flag_spec.long.to_string(),
                        reason: format!("'{val}' is not a positive integer (>= 1)"),
                    })?;
                flags.insert(key, ParsedFlag::Usize(n));
                Ok(())
            }
        }
    }

    /// Read a value for a value-taking flag: the inline `--flag=value` form
    /// if present, otherwise the following token. A following token that looks
    /// like a flag (or a missing token) is a structured error, matching clap's
    /// refusal to consume a `-`-prefixed token as a value by default.
    fn read_value(&mut self, inline: Option<String>, flag: &str) -> Result<String, CommandError> {
        if let Some(v) = inline {
            self.advance();
            return Ok(v);
        }
        match self.args.get(self.i + 1) {
            Some(v) if !v.starts_with('-') || self.hyphen_value_allowed(flag, v)? => {
                let v = v.clone();
                self.advance();
                self.advance();
                Ok(v)
            }
            _ => Err(CommandError::InvalidFlagValue {
                command: self.path.iter().map(|s| s.to_string()).collect(),
                flag: flag.to_string(),
                reason: "flag requires a value".to_string(),
            }),
        }
    }

    fn hyphen_value_allowed(&self, flag_name: &str, value: &str) -> Result<bool, CommandError> {
        let spec = CommandCatalogue::get()
            .lookup(self.path)
            .ok_or_else(|| CommandError::unknown_command(self.path))?;
        let Some(flag) = applicable_flags(spec).find(|flag| flag.long == flag_name) else {
            return Ok(false);
        };
        if !flag.allows_hyphen_value() {
            return Ok(false);
        }
        let collides = value == "--"
            || value == "-h"
            || value == "--help"
            || value == "-V"
            || value == "--version"
            || if let Some(long) = value.strip_prefix("--") {
                let name = long.split_once('=').map_or(long, |(name, _)| name);
                applicable_flags(spec).any(|known| known.long == name)
            } else if let Some(shorts) = value.strip_prefix('-') {
                let mut chars = shorts.chars();
                chars.next().is_some_and(|first| {
                    applicable_flags(spec).any(|known| known.short == Some(first))
                })
            } else {
                false
            };
        if collides {
            return Err(CommandError::InvalidArgumentValue {
                command: self.path.iter().map(|s| (*s).to_string()).collect(),
                argument: "prompt".into(),
                reason: format!("`{value}` is an awman option or delimiter; use `--{flag_name}={value}` to pass it literally to the agent"),
            });
        }
        Ok(true)
    }
}

/// The error for an undeclared long flag: a [replaced flag]'s migration
/// message when it is one, otherwise [`CommandError::UnknownFlag`]. The value
/// is the inline `--flag=value`, or the next token unless it is a flag.
///
/// [replaced flag]: crate::command::dispatch::catalogue::ReplacedFlagSpec
fn replaced_or_unknown_flag(
    path: &[&str],
    name: &str,
    inline: Option<String>,
    next: Option<&String>,
) -> CommandError {
    if let Some(message) = CommandCatalogue::get().removed_flag_message(name) {
        return CommandError::InvalidRequest(message);
    }
    let Some(replaced) = CommandCatalogue::get().replaced_flag(name) else {
        return CommandError::unknown_flag(path, name);
    };
    let value = inline.or_else(|| next.filter(|token| !token.starts_with('-')).cloned());
    CommandError::InvalidFlagValue {
        command: path.iter().map(|segment| (*segment).to_string()).collect(),
        flag: replaced.name.to_string(),
        reason: (replaced.message)(value.as_deref()),
    }
}

#[cfg(test)]
mod permission_provenance_tests {
    use super::*;
    #[test]
    fn api_and_worker_defaults_never_become_explicit_yolo_on_relay() {
        let catalogue = CommandCatalogue::get();
        let spec = catalogue.lookup_with_aliases(&["exec", "prompt"]).unwrap();
        for profile in [FrontendKind::WORKER_LOCAL, FrontendKind::SQUAD_LOCAL] {
            for opt in [None, Some("--yolo"), Some("--yolo=false")] {
                let mut args = vec!["--agent".into(), "cursor".into()];
                if let Some(opt) = opt {
                    args.push(opt.into());
                }
                args.push("review".into());
                let parsed = catalogue
                    .parse_raw_args_with_profile(&["exec", "prompt"], &args, profile)
                    .unwrap();
                assert_eq!(parsed.flag_is_explicit("yolo"), opt.is_some());
                assert_eq!(parsed.flag_bool("yolo"), Some(opt != Some("--yolo=false")));
                let forwarded = parsed.to_argv(spec);
                assert_eq!(
                    forwarded.iter().any(|a| a.starts_with("--yolo")),
                    opt.is_some()
                );
            }
        }
    }
}

#[cfg(test)]
mod misplaced_flag_tests {
    use super::*;
    const PATH: &[&str] = &["exec", "prompt"];
    fn args(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|s| (*s).into()).collect()
    }
    fn parse(tokens: &[&str]) -> Result<ParsedArgs, CommandError> {
        CommandCatalogue::get().parse_raw_args(PATH, &args(tokens))
    }

    #[test]
    fn catalogue_options_aliases_inline_values_and_clusters_are_refused() {
        for token in [
            "--agent",
            "--model=m",
            "--headless",
            "--work-item=70",
            "--branch=b",
            "--remote=host",
            "--set=agents.stuckTimeout=60s",
            "-n",
            "-nn",
            "-noenv(X)",
            "-w70",
        ] {
            let error = parse(&["review", token]).unwrap_err();
            assert_eq!(
                (error.exit_code(), error.http_status(), error.code()),
                (2, 400, "invalid_request"),
                "{token}: {error}"
            );
            assert!(error.to_string().contains("before the prompt"));
            assert!(error.to_string().contains("`--`"));
        }
    }

    #[test]
    fn literal_marker_round_trips_and_a_late_delimiter_does_not_disable_the_guard() {
        let spec = CommandCatalogue::get().lookup(PATH).unwrap();
        for tokens in [
            &["--", "--model"][..],
            &["--", "review", "--", "--model=m"][..],
            &["review", "--", "unknown-option"][..],
        ] {
            let parsed = parse(tokens).unwrap();
            assert_eq!(parsed.literal_tail(), tokens[0] == "--");
            assert_eq!(
                parse(
                    &parsed
                        .to_argv(spec)
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                )
                .unwrap(),
                parsed
            );
        }
        assert!(parse(&["review", "--", "--model=m"]).is_err());
    }

    #[test]
    fn prose_unknown_words_and_hyphenated_agent_flag_values_keep_their_tokens() {
        let parsed = parse(&[
            "--agent-flag",
            "--effort",
            "--agent-flag=unsupported",
            "Explain --model and --headless",
            "--unknown",
            "-xyz",
            "-",
        ])
        .unwrap();
        assert_eq!(
            parsed.flag_strings("agent-flag"),
            ["--effort", "unsupported"]
        );
        assert_eq!(
            parsed.arguments("prompt"),
            ["Explain --model and --headless", "--unknown", "-xyz", "-"]
        );
        let clustered = parse(&["-n", "-oenv(TEST)", "review"]).unwrap();
        assert_eq!(clustered.flag_bool("headless"), Some(true));
        assert_eq!(clustered.flag_strings("overlay"), ["env(TEST)"]);
    }

    #[test]
    fn agent_flag_does_not_consume_awman_options_or_delimiter() {
        for value in ["--headless", "--model", "--", "-n", "--help", "-V"] {
            let error = parse(&["--agent-flag", value, "task"]).unwrap_err();
            assert!(error.to_string().contains("use `--agent-flag="), "{error}");
        }
        let parsed = parse(&["--agent-flag=--headless", "task"]).unwrap();
        assert_eq!(parsed.flag_strings("agent-flag"), ["--headless"]);
    }

    #[test]
    fn help_and_version_after_prompt_text_are_misplaced_flags() {
        for token in ["-h", "--help", "-V", "--version"] {
            let error = parse(&["task", token]).unwrap_err();
            assert!(
                error.to_string().contains("appears after prompt text"),
                "{error}"
            );
        }
    }

    #[test]
    fn cli_tail_rejects_awman_flag_as_separate_agent_flag_value() {
        let argv = args(&[
            "awman",
            "exec",
            "prompt",
            "--agent-flag",
            "--headless",
            "task",
        ]);
        let error = CommandCatalogue::get().parse_cli_tail(&argv).unwrap_err();
        assert!(error.to_string().contains("use `--agent-flag="));
    }

    #[test]
    fn cli_tail_keeps_clusters_before_the_prompt_in_the_shared_raw_parser() {
        let argv = args(&["awman", "exec", "prompt", "-nn", "task"]);
        let parsed = CommandCatalogue::get()
            .parse_cli_tail(&argv)
            .unwrap()
            .unwrap();
        assert_eq!(parsed.flag_bool("headless"), Some(true));
        assert_eq!(parsed.arguments("prompt"), ["task"]);
    }

    #[test]
    fn cli_prefix_options_and_literal_tail_use_the_shared_parser() {
        for prefix in [
            &["awman"][..],
            &["awman", "--set", "agents.stuckTimeout=60s"][..],
        ] {
            let mut argv = args(prefix);
            argv.extend(args(&[
                "exec",
                "prompt",
                "--agent-flag",
                "--effort",
                "--",
                "--model",
            ]));
            let parsed = CommandCatalogue::get()
                .parse_cli_tail(&argv)
                .unwrap()
                .unwrap();
            assert!(parsed.literal_tail());
            assert_eq!(parsed.arguments("prompt"), ["--model"]);
            assert_eq!(parsed.flag_strings("agent-flag"), ["--effort"]);
        }
    }
}

#[cfg(test)]
mod frontend_bool_default_tests {
    use super::*;
    use crate::data::daemon_state::{CommandListener, FeatureName};

    #[test]
    fn a_queued_worker_job_gets_the_worker_yolo_default_and_local_frontends_do_not() {
        let worker = FrontendKind::Daemon {
            feature: FeatureName::Worker,
            listener: CommandListener::Local,
        };
        assert!(frontend_bool_default(worker, "yolo"));
        assert!(!frontend_bool_default(worker, "auto"));
        for local in [
            FrontendKind::Cli,
            FrontendKind::Tui,
            FrontendKind::ENGINE_LOCAL,
        ] {
            assert!(!frontend_bool_default(local, "yolo"));
        }
    }
}
