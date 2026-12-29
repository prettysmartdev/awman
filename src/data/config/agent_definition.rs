//! Schema, validation and loading of custom agent definitions.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::data::config::Env;
use crate::data::fs::agent_dirs::DefinitionScope;

pub const AGENT_DEFINITION_SCHEMA: u32 = 1;
/// Whole-file cap enforced before parsing.
pub const MAX_DEFINITION_BYTES: usize = 64 * 1024;
/// Every array in the file (argv, flags, install, apt, auth.env …) is capped here.
pub const MAX_ARRAY_LEN: usize = 64;
pub const MAX_ARGV_TOKEN_BYTES: usize = 1024;
pub const MAX_INSTALL_STEP_BYTES: usize = 4096;
pub const MAX_PING_TOKENS: usize = 16;

/// Reserved first-party names, shared by discovery and the built-in table.
pub const FIRST_PARTY_AGENT_NAMES: &[&str] = &[
    "claude",
    "codex",
    "opencode",
    "opencode-v2",
    "cursor",
    "copilot",
    "cline",
    "antigravity",
    "aw",
];

/// A name that used to be built in, with migration guidance shown only when
/// no custom definition of that name exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormerBuiltinAgent {
    pub name: &'static str,
    pub guidance: &'static str,
}

pub const FORMER_BUILTIN_AGENTS: &[FormerBuiltinAgent] = &[
    FormerBuiltinAgent {
        name: "crush",
        guidance: "'crush' is no longer built in — recreate it with: awman new agent crush --from crush",
    },
    FormerBuiltinAgent {
        name: "maki",
        guidance: "'maki' is no longer built in — recreate it with: awman new agent maki --from maki",
    },
    FormerBuiltinAgent {
        name: "gemini",
        guidance: "'gemini' is no longer a built-in agent, and awman has not changed your selection. Either switch to the built-in 'antigravity' agent (awman chat --agent antigravity, or set agents.default to \"antigravity\"), or define Gemini CLI as your own custom agent with: awman new agent gemini (custom agents go through the normal review and approval step). Google ended Gemini CLI access for consumer Google-login and AI-plan accounts on 2026-06-18; enterprise subscriptions and paid API keys still work, which is what a custom agent would use.",
    },
];

pub fn former_builtin_guidance(name: &str) -> Option<&'static str> {
    FORMER_BUILTIN_AGENTS
        .iter()
        .find(|agent| agent.name == name)
        .map(|agent| agent.guidance)
}

/// Host directories (relative to `$HOME`) a definition may never mount. Checked at parse
/// time here and again in `OverlayEngine` (defence in depth).
pub const HOST_DIR_DENY_LIST: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".config/gcloud",
    ".kube",
    ".docker",
    ".awman",
    ".netrc",
    ".git-credentials",
    ".config/gh",
    ".password-store",
    ".local/share/keyrings",
    "Library/Keychains",
];

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AgentDefinitionFile {
    #[serde(default)]
    pub workspace: WorkspaceTable,
    #[serde(default)]
    pub automation: Option<AutomationTable>,
    pub schema: u32,
    pub display_name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    pub run: RunTable,
    #[serde(default)]
    pub modes: ModesTable,
    #[serde(default)]
    pub tools: Option<ToolsTable>,
    #[serde(default)]
    pub system_prompt: Option<SystemPromptTable>,
    #[serde(default)]
    pub acp: Option<AcpTable>,
    #[serde(default)]
    pub ping: Option<PingTable>,
    #[serde(default)]
    pub settings: Option<SettingsTable>,
    #[serde(default)]
    pub auth: Option<AuthTable>,
    pub image: ImageTable,
    /// Reserved. Accepted by serde only so `validate()` can emit a dedicated
    /// message instead of the generic unknown-field error. Always a
    /// validation failure when `Some`; it never selects a runtime.
    #[serde(default)]
    pub sandbox: Option<toml::Value>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RunTable {
    pub command: Vec<String>,
    #[serde(default)]
    pub non_interactive: Option<String>,
    #[serde(default)]
    pub interactive_only_flags: Vec<String>,
    #[serde(default)]
    pub seed_prompt: SeedPromptSpec, // default Positional
    #[serde(default)]
    pub model: ModelFlagSpec, // default Space
    /// The structured output mode a headless run can print in
    /// (WI 0137 §4): `"text"` (default), `"claude_stream_json"` or
    /// `"codex_json"`. A structured format lets an API run produce
    /// `step_activity` events and a `final_message`.
    #[serde(default)]
    pub output_format: crate::data::agent_output_format::AgentOutputFormat,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
}

/// `seed_prompt = "positional"` or `seed_prompt = { flag = "--prompt" }`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged, deny_unknown_fields)]
pub enum SeedPromptSpec {
    Keyword(String),
    Flag { flag: String },
}
impl Default for SeedPromptSpec {
    fn default() -> Self {
        Self::Keyword("positional".into())
    }
}
// validate(): Keyword must be exactly "positional".

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ModelFlagSpec {
    #[default]
    Space,
    Equals,
    Unsupported,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct ModesTable {
    #[serde(default)]
    pub yolo: Vec<String>,
    #[serde(default)]
    pub auto: Vec<String>,
    #[serde(default)]
    pub plan: Vec<String>,
    /// Interactive plan argv. Omitted inherits `plan`; an explicitly empty
    /// array declares the interactive route unsupported.
    #[serde(default)]
    pub plan_interactive: Option<Vec<String>>,
    /// Headless plan argv, with the same inheritance as `plan_interactive`.
    #[serde(default)]
    pub plan_headless: Option<Vec<String>>,
    /// What the plan mapping selects; default `custom`.
    #[serde(default)]
    pub plan_kind: Option<crate::data::agent_policy::NativePlanKind>,
    /// ACP session mode selected (and acknowledged) before the first prompt.
    /// Never inferred from stdio argv.
    #[serde(default)]
    pub plan_acp_mode: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolsTable {
    #[serde(default)]
    pub allowed_flag: Option<String>,
    #[serde(default)]
    pub disallowed_flag: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum DeliveryKind {
    AppendFile,
    AppendInline,
    Replace,
    AgentsMd,
    EnvFile,
    AddDir,
    #[default]
    None,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SystemPromptTable {
    #[serde(default)]
    pub delivery: DeliveryKind,
    #[serde(default)]
    pub flag: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub env: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AcpTable {
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PingTable {
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SettingsTable {
    #[serde(default)]
    pub host_dir: Option<String>,
    /// Files and subtrees relative to `host_dir`. Omitted selects the whole
    /// directory; an empty list selects nothing.
    #[serde(default)]
    pub host_paths: Option<Vec<String>>,
    #[serde(default)]
    pub skills_dir: Option<String>,
    /// Repository-relative directories scanned by the agent CLI for skills.
    /// This is inventory metadata only; awman never masks these paths.
    #[serde(default)]
    pub repo_skill_discovery: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuthTable {
    #[serde(default)]
    pub env: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ImageTable {
    #[serde(default)]
    pub needs_node: bool,
    #[serde(default)]
    pub apt: Vec<String>,
    #[serde(default)]
    pub install: Vec<String>,
    #[serde(default)]
    pub binary: Option<String>,
    #[serde(default)]
    pub dockerfile: Option<String>,
}

pub fn is_first_party_name(name: &str) -> bool {
    FIRST_PARTY_AGENT_NAMES.contains(&name)
}

/// `^[a-z0-9][a-z0-9_-]{0,63}$`, hand-rolled. Err carries the human reason.
pub fn validate_agent_file_stem(stem: &str) -> Result<(), String> {
    let first_ok = stem
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !first_ok
        || stem.len() > 64
        || !stem
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err("agent file stem must match ^[a-z0-9][a-z0-9_-]{0,63}$".into());
    }
    Ok(())
}

/// Whether a relative path overlaps a protected directory, including ancestors.
/// Fold ASCII case on every host so definitions stay safe across operating systems.
pub fn is_deny_listed_host_dir(rel: &str) -> bool {
    let folded = rel.to_ascii_lowercase();
    let path = Path::new(&folded);
    HOST_DIR_DENY_LIST.iter().any(|denied| {
        let denied = denied.to_ascii_lowercase();
        path.starts_with(&denied) || Path::new(&denied).starts_with(path)
    })
}

/// Unicode bidirectional formatting and invisible joiner characters: they
/// can reorder or hide text in a terminal or TUI, so a reviewed argv would
/// not read as what runs.
pub fn is_bidi_or_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// Control (C0, DEL, C1) or bidi/invisible formatting characters: rejected in
/// every definition string.
pub fn has_unsafe_display_chars(value: &str) -> bool {
    value
        .chars()
        .any(|c| c.is_control() || is_bidi_or_invisible_format(c))
}

/// `s` with every control or bidi/invisible formatting character shown as a
/// visible escape (`\u{1b}`), except line breaks. For untrusted text at a
/// presentation boundary: diagnostics quote keys and paths from a definition
/// that may have been rejected precisely for containing them.
pub fn escape_for_display(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c != '\n' && (c.is_control() || is_bidi_or_invisible_format(c)) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// POSIX env name: `[A-Za-z_][A-Za-z0-9_]*`.
pub fn is_posix_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn check_token(field: &str, value: &str, problems: &mut Vec<String>) {
    if value.is_empty() {
        problems.push(format!("{field}: argv token must not be empty"));
    }
    if has_unsafe_display_chars(value) {
        problems.push(format!(
            "{field}: argv token must not contain control characters"
        ));
    }
    if value.len() > MAX_ARGV_TOKEN_BYTES {
        problems.push(format!(
            "{field}: argv token exceeds {MAX_ARGV_TOKEN_BYTES} bytes"
        ));
    }
}

fn check_array_len(field: &str, len: usize, problems: &mut Vec<String>) {
    if len > MAX_ARRAY_LEN {
        problems.push(format!("{field}: array exceeds {MAX_ARRAY_LEN} entries"));
    }
}

impl ModesTable {
    /// Whether any plan delivery is declared: a `plan` fallback, a non-empty
    /// route array or an ACP mode.
    pub fn declares_plan(&self) -> bool {
        !self.plan.is_empty()
            || self
                .plan_interactive
                .as_ref()
                .is_some_and(|v| !v.is_empty())
            || self.plan_headless.as_ref().is_some_and(|v| !v.is_empty())
            || self.plan_acp_mode.is_some()
    }

    /// Rules for the native plan keys (WI 0070).
    fn validate_plan(&self, has_acp: bool, problems: &mut Vec<String>) {
        for (field, argv) in [
            ("modes.plan_interactive", &self.plan_interactive),
            ("modes.plan_headless", &self.plan_headless),
        ] {
            if let Some(argv) = argv {
                check_argv(field, argv, false, problems);
            }
        }
        if let Some(mode) = &self.plan_acp_mode {
            if !has_acp {
                problems.push(
                    "modes.plan_acp_mode: requires an [acp] table; ACP support is never inferred \
                     from stdio argv"
                        .into(),
                );
            }
            if mode.is_empty()
                || mode.len() > 64
                || !mode
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
            {
                problems
                    .push("modes.plan_acp_mode: must be 1-64 characters of [A-Za-z0-9_.:-]".into());
            }
        }
        let route_keys = self.plan_kind.is_some()
            || self.plan_interactive.is_some()
            || self.plan_headless.is_some();
        if route_keys && !self.declares_plan() {
            problems.push(
                "modes: declares a plan kind or route but no plan delivery (set modes.plan, a \
                 non-empty plan_interactive/plan_headless, or plan_acp_mode)"
                    .into(),
            );
        }
    }
}

fn check_argv(field: &str, argv: &[String], command: bool, problems: &mut Vec<String>) {
    check_array_len(field, argv.len(), problems);
    if command && argv.is_empty() {
        problems.push(format!("{field}: command must not be empty"));
    }
    for (index, token) in argv.iter().enumerate() {
        check_token(&format!("{field}[{index}]"), token, problems);
    }
    if command {
        if let Some(binary) = argv.first() {
            if field == "ping.command" {
                check_host_binary(&format!("{field}[0]"), binary, problems);
            } else {
                check_binary(&format!("{field}[0]"), binary, problems);
            }
        }
    }
}

/// Whether `binary` is one plain file name for a host `PATH` lookup: no
/// separator of either kind, and no drive or root prefix (`C:pi.exe` is
/// drive-relative on Windows, not bare).
pub fn is_bare_host_binary(binary: &str) -> bool {
    !binary.contains(['/', '\\'])
        && matches!(
            Path::new(binary).components().collect::<Vec<_>>()[..],
            [std::path::Component::Normal(_)]
        )
}

/// The host side of `ping.command[0]`: a fully absolute host path or a bare
/// name. Rooted-but-relative (`\\tools\\pi.exe` on Windows) and
/// drive-relative (`C:pi.exe`) forms would resolve against an implicit
/// current drive or directory, so they are refused.
fn check_host_binary(field: &str, binary: &str, problems: &mut Vec<String>) {
    if !Path::new(binary).is_absolute() && !is_bare_host_binary(binary) {
        problems.push(format!(
            "{field}: must be a bare binary name or an absolute host path; relative, rooted and drive-relative paths are not allowed"
        ));
    }
}

fn check_binary(field: &str, binary: &str, problems: &mut Vec<String>) {
    // Container paths use '/' on every host. Relative paths must never resolve
    // against repository content, including when used by the optional host ping.
    if !binary.starts_with('/') && (binary.contains(['/', '\\']) || binary == "." || binary == "..")
    {
        problems.push(format!("{field}: must be a bare binary name or an absolute path; relative paths are not allowed"));
    }
}

fn normal_relative(value: &str) -> bool {
    !value.is_empty()
        && !value.contains(['\0', '\\'])
        // Keep definitions portable across hosts: on Unix, `C:/...` is not
        // considered absolute by Path, but it is a rooted Windows path.
        && !value.as_bytes().get(1).is_some_and(|colon| {
            *colon == b':' && value.as_bytes()[0].is_ascii_alphabetic()
        })
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && Path::new(value)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

impl AgentDefinitionFile {
    /// Return all semantic violations in field order. Filesystem checks live in the loader.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.workspace.additional_dirs == AdditionalDirectories::Flag {
            if !self
                .workspace
                .additional_dirs_flag
                .as_ref()
                .is_some_and(|f| {
                    f.starts_with("--")
                        && f.len() > 2
                        && f.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                })
            {
                problems.push("workspace.additional_dirs_flag must be a long CLI flag".into());
            }
        } else if self.workspace.additional_dirs_flag.is_some() {
            problems.push("workspace.additional_dirs_flag requires additional_dirs = flag".into());
        }
        for (field, value, cap) in [
            ("display_name", Some(&self.display_name), 256),
            ("description", self.description.as_ref(), 4096),
            ("homepage", self.homepage.as_ref(), 2048),
        ] {
            if let Some(value) = value {
                if has_unsafe_display_chars(value) || value.len() > cap {
                    problems.push(format!(
                        "{field}: must contain no control characters and be at most {cap} bytes"
                    ));
                }
            }
        }
        if self.schema > AGENT_DEFINITION_SCHEMA {
            problems.push(format!(
                "schema {} requires a newer awman (this build supports 1)",
                self.schema
            ));
        } else if self.schema != AGENT_DEFINITION_SCHEMA {
            problems.push("schema: must be 1".into());
        }
        check_argv("run.command", &self.run.command, true, &mut problems);
        if let Some(token) = &self.run.non_interactive {
            check_token("run.non_interactive", token, &mut problems);
        }
        check_argv(
            "run.interactive_only_flags",
            &self.run.interactive_only_flags,
            false,
            &mut problems,
        );
        match &self.run.seed_prompt {
            SeedPromptSpec::Keyword(keyword) if keyword != "positional" => problems
                .push("run.seed_prompt: must be \"positional\" or { flag = \"--prompt\" }".into()),
            SeedPromptSpec::Flag { flag } => {
                check_token("run.seed_prompt.flag", flag, &mut problems)
            }
            _ => {}
        }
        for (name, value) in &self.run.env {
            if has_unsafe_display_chars(value) {
                problems.push(format!(
                    "run.env.{name}: must not contain control characters"
                ));
            }
            if !is_posix_env_name(name) {
                problems.push(format!(
                    "run.env.{name}: must be a POSIX environment variable name"
                ));
            }
            if matches!(name.as_str(), "HOME" | "PATH" | "USER")
                || name.starts_with("AWMAN_")
                || name.starts_with("LD_")
            {
                problems.push(format!("run.env.{name}: reserved environment variable"));
            }
        }
        check_argv("modes.yolo", &self.modes.yolo, false, &mut problems);
        check_argv("modes.auto", &self.modes.auto, false, &mut problems);
        check_argv("modes.plan", &self.modes.plan, false, &mut problems);
        self.modes.validate_plan(self.acp.is_some(), &mut problems);
        if let Some(tools) = &self.tools {
            for (field, token) in [
                ("tools.allowed_flag", &tools.allowed_flag),
                ("tools.disallowed_flag", &tools.disallowed_flag),
            ] {
                if let Some(token) = token {
                    check_token(field, token, &mut problems);
                }
            }
        }
        if let Some(prompt) = &self.system_prompt {
            let flag_required = matches!(
                prompt.delivery,
                DeliveryKind::AppendFile
                    | DeliveryKind::AppendInline
                    | DeliveryKind::Replace
                    | DeliveryKind::AddDir
            );
            for (field, value, required) in [
                ("system_prompt.flag", &prompt.flag, flag_required),
                (
                    "system_prompt.key",
                    &prompt.key,
                    prompt.delivery == DeliveryKind::AppendInline,
                ),
                (
                    "system_prompt.env",
                    &prompt.env,
                    prompt.delivery == DeliveryKind::EnvFile,
                ),
            ] {
                match (value, required) {
                    (None, true) => problems.push(format!(
                        "{field}: required for delivery {:?}",
                        prompt.delivery
                    )),
                    (Some(_), false) => problems.push(format!(
                        "{field}: not allowed for delivery {:?}",
                        prompt.delivery
                    )),
                    _ => {}
                }
                if let Some(value) = value {
                    check_token(field, value, &mut problems);
                }
            }
            if let Some(env) = &prompt.env {
                if !is_posix_env_name(env) {
                    problems.push(
                        "system_prompt.env: must be a POSIX environment variable name".into(),
                    );
                }
            }
        }
        if let Some(acp) = &self.acp {
            check_argv("acp.command", &acp.command, true, &mut problems);
        }
        if let Some(ping) = &self.ping {
            check_argv("ping.command", &ping.command, true, &mut problems);
            if ping.command.len() > MAX_PING_TOKENS {
                problems.push(format!(
                    "ping.command: must have at most {MAX_PING_TOKENS} tokens"
                ));
            }
        }
        if let Some(settings) = &self.settings {
            if let Some(host_dir) = &settings.host_dir {
                check_token("settings.host_dir", host_dir, &mut problems);
                if !normal_relative(host_dir) {
                    problems.push("settings.host_dir: must be a non-empty, normalised relative path (no '.', '..' or leading '/')".into());
                }
                if is_deny_listed_host_dir(host_dir) {
                    problems.push(format!("settings.host_dir: '{host_dir}' is on or under the host directory deny-list"));
                }
            }
            if let Some(paths) = &settings.host_paths {
                if settings.host_dir.is_none() {
                    problems.push("settings.host_paths: requires settings.host_dir".into());
                }
                check_array_len("settings.host_paths", paths.len(), &mut problems);
                for (index, entry) in paths.iter().enumerate() {
                    let field = format!("settings.host_paths[{index}]");
                    check_token(&field, entry, &mut problems);
                    if !normal_relative(entry) {
                        problems.push(format!("{field}: must be a non-empty, normalised relative path (no '.', '..' or leading '/')"));
                    }
                    if settings
                        .host_dir
                        .as_ref()
                        .is_some_and(|dir| is_deny_listed_host_dir(&format!("{dir}/{entry}")))
                    {
                        problems.push(format!(
                            "{field}: '{entry}' is on or under the host directory deny-list"
                        ));
                    }
                    for (earlier, previous) in paths[..index].iter().enumerate() {
                        if entry == previous {
                            problems.push(format!(
                                "{field}: duplicates settings.host_paths[{earlier}]"
                            ));
                        } else if Path::new(entry).starts_with(previous)
                            || Path::new(previous).starts_with(entry)
                        {
                            problems.push(format!("{field}: overlaps settings.host_paths[{earlier}]; list the folder once"));
                        }
                    }
                }
            }
            if let Some(skills_dir) = &settings.skills_dir {
                check_token("settings.skills_dir", skills_dir, &mut problems);
                if !normal_relative(skills_dir) {
                    problems.push(
                        "settings.skills_dir: must be a non-empty, normalised relative path".into(),
                    );
                }
            }
            if let Some(discovery_dirs) = &settings.repo_skill_discovery {
                check_array_len(
                    "settings.repo_skill_discovery",
                    discovery_dirs.len(),
                    &mut problems,
                );
                for (index, path) in discovery_dirs.iter().enumerate() {
                    let field = format!("settings.repo_skill_discovery[{index}]");
                    check_token(&field, path, &mut problems);
                    if !normal_relative(path) {
                        problems.push(format!(
                            "{field}: must be a non-empty, normalised relative path (no '.', '..' or leading '/')"
                        ));
                    }
                }
            }
        }
        if let Some(auth) = &self.auth {
            check_array_len("auth.env", auth.env.len(), &mut problems);
            for (index, name) in auth.env.iter().enumerate() {
                if !is_posix_env_name(name) {
                    problems.push(format!(
                        "auth.env[{index}]: must be a POSIX environment variable name"
                    ));
                }
                if name.starts_with("AWMAN_") || name == "SSH_AUTH_SOCK" {
                    problems.push(format!(
                        "auth.env[{index}]: '{name}' is a reserved environment variable"
                    ));
                }
            }
        }
        check_array_len("image.apt", self.image.apt.len(), &mut problems);
        for (index, package) in self.image.apt.iter().enumerate() {
            let first_ok = package
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
            if !first_ok
                || !package.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'.' | b'-')
                })
            {
                problems.push(format!(
                    "image.apt[{index}]: package must match ^[a-z0-9][a-z0-9+.-]*$"
                ));
            }
        }
        check_array_len("image.install", self.image.install.len(), &mut problems);
        for (index, step) in self.image.install.iter().enumerate() {
            if step.trim().is_empty() {
                problems.push(format!(
                    "image.install[{index}]: install step must not be empty"
                ));
            }
            if has_unsafe_display_chars(step) {
                problems.push(format!(
                    "image.install[{index}]: install step must be single-line with no control characters"
                ));
            }
            if step.len() > MAX_INSTALL_STEP_BYTES {
                problems.push(format!(
                    "image.install[{index}]: install step exceeds {MAX_INSTALL_STEP_BYTES} bytes"
                ));
            }
        }
        if let Some(binary) = &self.image.binary {
            check_token("image.binary", binary, &mut problems);
            check_binary("image.binary", binary, &mut problems);
        }
        if let Some(dockerfile) = &self.image.dockerfile {
            check_token("image.dockerfile", dockerfile, &mut problems);
            if !normal_relative(dockerfile) {
                problems.push("image.dockerfile: must be a relative path inside the TOML directory with only normal components".into());
            }
            if self.image.needs_node || !self.image.apt.is_empty() || !self.image.install.is_empty()
            {
                problems.push(
                    "image.dockerfile: mutually exclusive with install, apt and needs_node".into(),
                );
            }
        } else if self.image.install.is_empty() {
            problems.push("image.install: required unless image.dockerfile is set".into());
        }
        if self.sandbox.is_some() {
            problems.push(
                "sandbox: the [sandbox] table is not supported; remove it (every runtime \
                 runs a custom agent from its [image] recipe)"
                    .into(),
            );
        }
        problems
    }

    pub fn smoke_binary(&self) -> String {
        self.image.binary.clone().unwrap_or_else(|| {
            self.run
                .command
                .first()
                .and_then(|command| Path::new(command).file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", render_problems(.path, .problems))]
pub struct AgentDefinitionInvalid {
    pub path: PathBuf,
    pub problems: Vec<String>,
}

fn render_problems(path: &Path, problems: &[String]) -> String {
    let path = escape_for_display(&path.display().to_string());
    problems
        .iter()
        .map(|problem| format!("{path}: {}", escape_for_display(problem)))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone)]
pub struct LoadedAgentDefinition {
    pub file: AgentDefinitionFile,
    pub path: PathBuf,
    pub toml_bytes: Vec<u8>,
    pub dockerfile: Option<(PathBuf, Vec<u8>)>,
    pub sha256: String,
}

#[derive(Deserialize)]
struct SchemaProbe {
    schema: Option<u64>,
}

pub fn content_hash(toml_bytes: &[u8], dockerfile_bytes: Option<&[u8]>) -> String {
    let mut hash = Sha256::new();
    hash.update(toml_bytes);
    if let Some(bytes) = dockerfile_bytes {
        hash.update(b"\n--awman-dockerfile--\n");
        hash.update(bytes);
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Load using the process's global data home to identify the scope for diagnostics.
/// Callers with an explicit environment/scope should use `load_agent_definition_with_scope`.
pub fn load_agent_definition(path: &Path) -> Result<LoadedAgentDefinition, AgentDefinitionInvalid> {
    let global = crate::data::fs::data_paths::data_home(&Env::from_process())
        .ok()
        .map(|home| home.join("agents"));
    let parent = path.parent().unwrap_or(Path::new("."));
    let scope = if global.is_some_and(|dir| {
        dir == parent
            || std::fs::canonicalize(&dir)
                .ok()
                .zip(std::fs::canonicalize(parent).ok())
                .is_some_and(|(a, b)| a == b)
    }) {
        DefinitionScope::Global
    } else {
        DefinitionScope::Repo
    };
    load_agent_definition_with_scope(path, scope)
}

/// Explicit scope avoids guessing when the caller uses an injected environment snapshot.
pub fn load_agent_definition_with_scope(
    path: &Path,
    scope: DefinitionScope,
) -> Result<LoadedAgentDefinition, AgentDefinitionInvalid> {
    let fail = |problem: String| AgentDefinitionInvalid {
        path: path.to_path_buf(),
        problems: vec![format!("{problem} [scope: {}]", scope.as_str())],
    };
    let meta = std::fs::metadata(path).map_err(|e| fail(format!("cannot read definition: {e}")))?;
    if !meta.is_file() {
        return Err(fail("not a regular file".into()));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| fail(format!("cannot read definition: {e}")))?;
    if !file.metadata().map_err(|e| fail(e.to_string()))?.is_file() {
        return Err(fail("not a regular file".into()));
    }
    let mut toml_bytes = Vec::new();
    file.take((MAX_DEFINITION_BYTES + 1) as u64)
        .read_to_end(&mut toml_bytes)
        .map_err(|e| fail(format!("cannot read definition: {e}")))?;
    if toml_bytes.len() > MAX_DEFINITION_BYTES {
        return Err(fail(format!(
            "definition exceeds {MAX_DEFINITION_BYTES} bytes (64 KiB)"
        )));
    }
    let source = std::str::from_utf8(&toml_bytes)
        .map_err(|e| fail(format!("definition is not UTF-8: {e}")))?;
    let parse_error = |error: toml::de::Error| {
        let location = error
            .span()
            .map(|span| source_location(source, span))
            .unwrap_or_else(|| "line 1, column 1".into());
        fail(format!("{error} [{location}]"))
    };
    let probe: SchemaProbe = toml::from_str(source).map_err(parse_error)?;
    if let Some(schema) = probe
        .schema
        .filter(|schema| *schema > u64::from(AGENT_DEFINITION_SCHEMA))
    {
        return Err(fail(format!(
            "schema {schema} requires a newer awman (this build supports 1) [{}]",
            field_location(source, "schema")
        )));
    }
    let file: AgentDefinitionFile = toml::from_str(source).map_err(parse_error)?;
    let mut problems = file.validate();
    // These fields have default values in the public schema. Inspect presence as
    // well: an explicit `needs_node = false` or `apt = []` is still excluded.
    let raw: toml::Table = toml::from_str(source).map_err(parse_error)?;
    if file.image.dockerfile.is_some() {
        if let Some(image) = raw.get("image").and_then(toml::Value::as_table) {
            if ["needs_node", "apt", "install"]
                .iter()
                .any(|key| image.contains_key(*key))
                && !problems
                    .iter()
                    .any(|p| p.starts_with("image.dockerfile: mutually exclusive"))
            {
                problems.push(
                    "image.dockerfile: mutually exclusive with install, apt and needs_node".into(),
                );
            }
        }
    }
    let dockerfile = file
        .image
        .dockerfile
        .as_ref()
        .filter(|rel| normal_relative(rel))
        .and_then(|rel| match read_dockerfile(path, rel) {
            Ok(value) => Some(value),
            Err(problem) => {
                problems.push(problem);
                None
            }
        });
    if !problems.is_empty() {
        let problems = problems
            .into_iter()
            .map(|problem| {
                let field = if problem.starts_with("schema ") {
                    "schema"
                } else {
                    problem.split(':').next().unwrap_or("")
                };
                format!(
                    "{problem} [scope: {}; {}]",
                    scope.as_str(),
                    field_location(source, field)
                )
            })
            .collect();
        return Err(AgentDefinitionInvalid {
            path: path.to_path_buf(),
            problems,
        });
    }
    let sha256 = content_hash(
        &toml_bytes,
        dockerfile.as_ref().map(|(_, bytes)| bytes.as_slice()),
    );
    Ok(LoadedAgentDefinition {
        file,
        path: path.to_path_buf(),
        toml_bytes,
        dockerfile,
        sha256,
    })
}

fn read_dockerfile(definition: &Path, relative: &str) -> Result<(PathBuf, Vec<u8>), String> {
    let dir = definition
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let path = dir.join(relative);
    let fail = |reason: String| format!("image.dockerfile: {}: {reason}", path.display());
    crate::data::fs::path_guard::ensure_not_symlinked(&path).map_err(|e| fail(e.to_string()))?;
    let meta = std::fs::symlink_metadata(&path).map_err(|e| fail(e.to_string()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(fail("must be a regular file, not a symlink".into()));
    }
    let canonical_dir = std::fs::canonicalize(dir).map_err(|e| fail(e.to_string()))?;
    let canonical = std::fs::canonicalize(&path).map_err(|e| fail(e.to_string()))?;
    if !canonical.starts_with(&canonical_dir) {
        return Err(fail(format!("resolves outside {}", dir.display())));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&canonical)
        .map_err(|e| fail(e.to_string()))?
        .take((MAX_DEFINITION_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| fail(e.to_string()))?;
    if bytes.len() > MAX_DEFINITION_BYTES {
        return Err(fail(format!(
            "exceeds {MAX_DEFINITION_BYTES} bytes (64 KiB)"
        )));
    }
    Ok((canonical, bytes))
}

fn source_location(source: &str, span: std::ops::Range<usize>) -> String {
    let position = |offset: usize| {
        let prefix = &source[..offset.min(source.len())];
        let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
        let column = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        (line, column)
    };
    let (line, column) = position(span.start);
    let (end_line, end_column) = position(span.end);
    format!("line {line}, column {column} to line {end_line}, column {end_column}")
}

// Use the TOML parser's own spanned syntax tree for semantic diagnostics.
fn field_location(source: &str, field: &str) -> String {
    let Ok(root) = toml::de::DeTable::parse(source) else {
        return "line 1, column 1".into();
    };
    let mut table = root.get_ref();
    let mut span = root.span();
    for segment in field.split('.') {
        let (key, index) = segment
            .split_once('[')
            .map_or((segment, None), |(key, rest)| {
                (
                    key,
                    rest.strip_suffix(']').and_then(|i| i.parse::<usize>().ok()),
                )
            });
        let Some(child) = table.get(key) else {
            break;
        };
        let mut node = child;
        if let Some(index) = index {
            if let toml::de::DeValue::Array(values) = node.get_ref() {
                if let Some(child) = values.get(index) {
                    node = child;
                }
            }
        }
        span = node.span();
        let Some(child_table) = node.get_ref().as_table() else {
            break;
        };
        table = child_table;
    }
    source_location(source, span)
}

#[cfg(test)]
mod native_plan_tests {
    use super::*;
    use crate::data::agent_policy::NativePlanKind;

    const BASE: &str = "schema = 1\ndisplay_name = \"Custom\"\n[run]\ncommand = [\"custom\"]\n\
                        [image]\ninstall = [\"echo i\"]\n";

    fn parse(extra: &str) -> Result<AgentDefinitionFile, String> {
        toml::from_str(&format!("{BASE}{extra}")).map_err(|e| e.to_string())
    }

    fn plan_problems(file: &AgentDefinitionFile) -> Vec<String> {
        file.validate()
            .into_iter()
            .filter(|p| p.starts_with("modes"))
            .collect()
    }

    #[test]
    fn a_sandbox_table_is_refused_on_its_own_field_and_never_selects_a_runtime() {
        let file = parse("[sandbox]\nkit = \"x\"\n").unwrap();
        let problems = file.validate();
        assert_eq!(
            problems
                .iter()
                .filter(|p| p.starts_with("sandbox: "))
                .count(),
            1,
            "{problems:?}"
        );
    }

    #[test]
    fn the_four_route_keys_parse_and_default() {
        let file = parse(
            "[modes]\nplan = [\"--plan\"]\nplan_interactive = [\"--mode\", \"plan\"]\n\
             plan_headless = []\nplan_kind = \"read_only\"\n",
        )
        .unwrap();
        assert_eq!(file.modes.plan, vec!["--plan"]);
        assert_eq!(
            file.modes.plan_interactive,
            Some(vec!["--mode".to_string(), "plan".to_string()])
        );
        assert_eq!(file.modes.plan_headless, Some(Vec::new()));
        assert_eq!(file.modes.plan_kind, Some(NativePlanKind::ReadOnly));
        assert!(plan_problems(&file).is_empty(), "{:?}", file.validate());

        let omitted = parse("[modes]\nplan = [\"--plan\"]\n").unwrap();
        assert_eq!(omitted.modes.plan_interactive, None);
        assert_eq!(omitted.modes.plan_headless, None);
        assert_eq!(omitted.modes.plan_kind, None, "kind defaults at conversion");
        assert_eq!(omitted.modes.plan_acp_mode, None);
    }

    #[test]
    fn an_unknown_modes_key_and_kind_are_still_rejected() {
        assert!(parse("[modes]\nplan_tui = [\"--plan\"]\n").is_err());
        assert!(parse("[modes]\nplan = [\"--plan\"]\nplan_kind = \"planning\"\n").is_err());
    }

    #[test]
    fn plan_acp_mode_requires_acp_and_a_safe_id() {
        let without_acp = parse("[modes]\nplan_acp_mode = \"plan\"\n").unwrap();
        let problems = plan_problems(&without_acp);
        assert!(
            problems
                .iter()
                .any(|p| p.contains("requires an [acp] table")),
            "{problems:?}"
        );
        let with_acp =
            parse("[modes]\nplan_acp_mode = \"plan\"\n[acp]\ncommand = [\"custom\", \"--acp\"]\n")
                .unwrap();
        assert!(
            plan_problems(&with_acp).is_empty(),
            "{:?}",
            with_acp.validate()
        );
        for bad in ["", "has space", "x/y", &"a".repeat(65)] {
            let file = parse(&format!(
                "[modes]\nplan_acp_mode = \"{bad}\"\n[acp]\ncommand = [\"custom\"]\n"
            ))
            .unwrap();
            assert!(
                plan_problems(&file)
                    .iter()
                    .any(|p| p.contains("1-64 characters")),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_kind_or_route_without_any_delivery_is_a_problem() {
        for extra in [
            "[modes]\nplan_kind = \"plan\"\n",
            "[modes]\nplan_interactive = []\nplan_headless = []\n",
        ] {
            let file = parse(extra).unwrap();
            assert!(
                plan_problems(&file)
                    .iter()
                    .any(|p| p.contains("no plan delivery")),
                "{extra}"
            );
        }
        // An explicitly empty route beside a fallback is a declared refusal.
        let file = parse("[modes]\nplan = [\"--plan\"]\nplan_headless = []\n").unwrap();
        assert!(file.modes.declares_plan());
        assert!(plan_problems(&file).is_empty());
        // No plan keys at all: nothing to check.
        assert!(plan_problems(&parse("").unwrap()).is_empty());
    }

    #[test]
    fn route_argv_tokens_are_checked_like_plan() {
        let file = parse("[modes]\nplan_interactive = [\"\"]\n").unwrap();
        assert!(
            plan_problems(&file)
                .iter()
                .any(|p| p.starts_with("modes.plan_interactive[0]")),
            "{:?}",
            file.validate()
        );
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AutomationTable {
    pub adapter: crate::data::automation::AutomationAdapterKind,
}

/// The `[workspace]` table of a custom definition (schema 1).
///
/// `projects` is the one named-project switch: omitted (or the whole table
/// omitted) it is `true`, and only an explicit `projects = false` opts the
/// agent out of every named-project launch. `additional_dirs` only describes
/// how the CLI is *told* about the other mounted directories; it is never a
/// second opt-out. With projects enabled, a missing or legacy
/// `"unsupported"` value means the agent reads the mounted directories
/// without any extra argument (awman never guesses a flag).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceTable {
    /// Named-project eligibility. Serde and [`Default`] agree on `true`.
    #[serde(default = "projects_default")]
    pub projects: bool,
    #[serde(default)]
    pub additional_dirs: AdditionalDirectories,
    #[serde(default)]
    pub additional_dirs_flag: Option<String>,
}

/// The value of an omitted `workspace.projects`.
const fn projects_default() -> bool {
    true
}

impl Default for WorkspaceTable {
    /// What an omitted `[workspace]` table means: projects enabled, no
    /// directory argument declared. Kept equal to the serde defaults so a
    /// generated or test-built definition matches a parsed one.
    fn default() -> Self {
        Self {
            projects: projects_default(),
            additional_dirs: AdditionalDirectories::default(),
            additional_dirs_flag: None,
        }
    }
}

/// How a custom CLI is told about additional mounted directories.
/// `Unsupported` is the legacy spelling of "no directory argument": it does
/// not disable named projects (`workspace.projects = false` does).
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AdditionalDirectories {
    Flag,
    Unrestricted,
    #[default]
    Unsupported,
}

#[cfg(test)]
mod workspace_projects_tests {
    //! WI 0142 §3a: `workspace.projects` parses to `true` unless it is the
    //! explicit boolean `false`, for serde and `Default` alike.
    use super::*;

    const BASE: &str = "schema = 1\ndisplay_name = \"Pi\"\n[run]\ncommand = [\"pi\"]\n\
                        [image]\ninstall = [\"true\"]\n";

    fn parse(extra: &str) -> Result<AgentDefinitionFile, String> {
        toml::from_str(&format!("{BASE}{extra}")).map_err(|e| e.to_string())
    }

    #[test]
    fn projects_defaults_to_true_and_only_explicit_false_disables() {
        for (source, expected) in [
            ("", true),
            ("[workspace]\n", true),
            ("[workspace]\nprojects = true\n", true),
            ("[workspace]\nprojects = false\n", false),
            ("[workspace]\nadditional_dirs = \"unsupported\"\n", true),
            ("[workspace]\nadditional_dirs = \"unrestricted\"\n", true),
            (
                "[workspace]\nadditional_dirs = \"flag\"\nadditional_dirs_flag = \"--add-dir\"\n",
                true,
            ),
        ] {
            let file = parse(source).unwrap_or_else(|e| panic!("{source:?}: {e}"));
            assert_eq!(file.workspace.projects, expected, "{source:?}");
            assert!(
                file.validate().is_empty(),
                "{source:?}: {:?}",
                file.validate()
            );
        }
        // The omitted table is the programmatic default, field for field.
        assert_eq!(parse("").unwrap().workspace, WorkspaceTable::default());
        assert_eq!(
            parse("[workspace]\n").unwrap().workspace,
            WorkspaceTable::default()
        );
        assert!(WorkspaceTable::default().projects);
    }

    #[test]
    fn projects_must_be_a_boolean_and_unknown_keys_stay_rejected() {
        for value in ["\"false\"", "\"true\"", "0", "1", "[]", "{}", "\"no\""] {
            let error = parse(&format!("[workspace]\nprojects = {value}\n")).unwrap_err();
            assert!(error.contains("boolean"), "{value}: {error}");
        }
        for unknown in ["project = true\n", "projects = true\nextra = 1\n"] {
            let error = parse(&format!("[workspace]\n{unknown}")).unwrap_err();
            assert!(error.contains("unknown field"), "{unknown}: {error}");
        }
    }

    #[test]
    fn a_flag_declaration_is_validated_whatever_projects_says() {
        for projects in ["", "projects = true\n", "projects = false\n"] {
            let problems = |rest: &str| {
                parse(&format!("[workspace]\n{projects}{rest}"))
                    .unwrap()
                    .validate()
            };
            assert!(problems("additional_dirs = \"flag\"\n")
                .iter()
                .any(|p| p.contains("additional_dirs_flag must be a long CLI flag")));
            assert!(
                !problems("additional_dirs = \"flag\"\nadditional_dirs_flag = \"-d\"\n").is_empty()
            );
            assert!(problems("additional_dirs_flag = \"--add-dir\"\n")
                .iter()
                .any(|p| p.contains("requires additional_dirs = flag")));
        }
    }
}

#[cfg(test)]
mod repo_skill_discovery_tests {
    use super::*;

    const BASE: &str = "schema = 1\ndisplay_name = \"Pi\"\n[run]\ncommand = [\"pi\"]\n\
                        [image]\ninstall = [\"true\"]\n";

    fn parse(extra: &str) -> AgentDefinitionFile {
        toml::from_str(&format!("{BASE}{extra}")).unwrap()
    }

    #[test]
    fn repository_skill_discovery_is_optional_and_parsed_in_settings() {
        let absent = parse("");
        assert_eq!(absent.settings, None);

        let declared =
            parse("[settings]\nrepo_skill_discovery = [\".pi/skills\", \".agents/skills\"]\n");
        assert!(declared.validate().is_empty(), "{:?}", declared.validate());
        let settings = declared.settings.as_ref().unwrap();
        assert_eq!(
            settings.repo_skill_discovery,
            Some(vec![".pi/skills".into(), ".agents/skills".into()])
        );
    }

    #[test]
    fn repository_skill_discovery_rejects_unsafe_paths_and_oversized_lists() {
        for path in [
            "",
            ".",
            "../skills",
            "/tmp/skills",
            "C:/skills",
            "C:skills",
            "a//skills",
            "a\\skills",
        ] {
            let definition = parse(&format!("[settings]\nrepo_skill_discovery = [{path:?}]\n"));
            assert!(
                definition
                    .validate()
                    .iter()
                    .any(|problem| problem.starts_with("settings.repo_skill_discovery[0]:")),
                "accepted {path:?}"
            );
        }
        let paths = (0..=MAX_ARRAY_LEN)
            .map(|index| format!("\"skills/{index}\""))
            .collect::<Vec<_>>()
            .join(",");
        let definition = parse(&format!("[settings]\nrepo_skill_discovery = [{paths}]\n"));
        assert!(definition
            .validate()
            .iter()
            .any(|problem| problem.contains("settings.repo_skill_discovery")
                && problem.contains("array exceeds 64 entries")));
    }

    #[test]
    fn shipped_pi_example_parses_and_validates() {
        let definition: AgentDefinitionFile = toml::from_str(include_str!(
            "../../../skills/create-custom-agent/examples/pi.toml"
        ))
        .unwrap();
        assert!(
            definition.validate().is_empty(),
            "{:?}",
            definition.validate()
        );
        assert_eq!(
            definition.settings.unwrap().repo_skill_discovery,
            Some(vec![".pi/skills".into(), ".agents/skills".into()])
        );
    }
}

#[cfg(test)]
mod host_paths_tests {
    use super::*;

    fn definition(dir: Option<&str>, paths: Vec<String>) -> AgentDefinitionFile {
        let mut file: AgentDefinitionFile = toml::from_str("schema = 1\ndisplay_name = 'Pi'\n[run]\ncommand = ['pi']\n[image]\ninstall = ['true']\n[settings]\nhost_paths = []\n").unwrap();
        let settings = file.settings.as_mut().unwrap();
        settings.host_dir = dir.map(str::to_owned);
        settings.host_paths = Some(paths);
        file
    }

    #[test]
    fn selection_paths_are_literal_bounded_and_non_overlapping() {
        for paths in [
            vec![],
            vec![
                "settings.json".into(),
                "extensions/nested/config.json".into(),
            ],
            vec!["config".into(), "config-old".into(), "Config".into()],
            vec!["x".repeat(1024)],
            (0..64).map(|i| format!("config/{i}")).collect(),
        ] {
            assert!(definition(Some(".pi/agent"), paths).validate().is_empty());
        }
        assert!(definition(None, vec![])
            .validate()
            .contains(&"settings.host_paths: requires settings.host_dir".into()));
        for path in [
            "",
            ".",
            "..",
            "../escape",
            "a/../b",
            "/absolute",
            "C:/absolute",
            "C:drive",
            "a\\b",
            "a//b",
            "a/",
            "./a",
        ] {
            assert!(definition(Some(".pi/agent"), vec![path.into()]).validate().iter().any(|p| p == "settings.host_paths[0]: must be a non-empty, normalised relative path (no '.', '..' or leading '/')"), "{path}");
        }
        for path in ["\u{1b}".into(), "\u{202e}".into(), "x".repeat(1025)] {
            assert!(definition(Some(".pi/agent"), vec![path])
                .validate()
                .iter()
                .any(|p| p.starts_with("settings.host_paths[0]: argv token")));
        }
        assert!(definition(Some(".config"), vec!["gh/config".into()])
            .validate()
            .iter()
            .any(|p| p.contains(
                "settings.host_paths[0]: 'gh/config' is on or under the host directory deny-list"
            )));
        for (paths, expected) in [
            (vec!["a", "a"], "duplicates settings.host_paths[0]"),
            (
                vec!["a", "a/b"],
                "overlaps settings.host_paths[0]; list the folder once",
            ),
            (
                vec!["a/b", "a"],
                "overlaps settings.host_paths[0]; list the folder once",
            ),
        ] {
            assert!(definition(
                Some(".pi/agent"),
                paths.into_iter().map(str::to_owned).collect()
            )
            .validate()
            .contains(&format!("settings.host_paths[1]: {expected}")));
        }
        assert!(
            definition(Some(".pi/agent"), (0..65).map(|i| format!("{i}")).collect())
                .validate()
                .contains(&"settings.host_paths: array exceeds 64 entries".into())
        );
    }
}
