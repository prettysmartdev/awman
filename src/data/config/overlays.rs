//! Layer 0 — the overlay grammar, its parsed types, and the merge of every
//! overlay source into one `CollectedOverlays`.
//!
//! Overlays name host directories, skills, environment variables and context
//! directories that a higher layer will mount into an agent. Deciding *which*
//! of them a run gets is config resolution: the six sources (global config,
//! repo config, `AWMAN_OVERLAYS`, CLI flags, workflow-level and per-step
//! values) merge here, beside every other config merge, so the grammar has one
//! definition and `overlays` is no longer an opaque `Vec<String>`
//! that only Layer 2 could read.
//!
//! `OverlayPermission`, `DirectorySpec` and `ContextScope` live here rather
//! than in the engine because the parser constructs them and a Layer 0 parser
//! cannot name a Layer 1 type. `engine::container::options` and
//! `engine::overlay` re-export all three for one release, so existing paths
//! still compile.

use crate::data::config::EffectiveConfig;
use crate::data::error::DataError;
use crate::data::project::RepoBindingId;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Read-only or read-write, as a mount is granted to an agent.
///
/// Moved here from `engine::container::options` by WI 0114 F-27: it is the
/// permission half of every parsed overlay spec, so the Layer 0 grammar has
/// to be able to name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverlayPermission {
    ReadOnly,
    ReadWrite,
}

impl OverlayPermission {
    pub fn as_str(&self) -> &'static str {
        match self {
            OverlayPermission::ReadOnly => "ro",
            OverlayPermission::ReadWrite => "rw",
        }
    }
}

/// An unresolved directory overlay: the host path exactly as the user wrote
/// it (tilde already expanded), the container path, and the permission.
///
/// Moved here from `engine::overlay` by WI 0114 F-27. Resolution — canonical
/// host paths, existence checks — stays in the engine on `DirectoryOverlay`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorySpec {
    pub host: String,
    pub container: String,
    pub permission: OverlayPermission,
}

/// Scope for a context overlay. Moved here from `engine::overlay` by WI 0114
/// F-27 so the Layer 0 grammar can construct it; the engine re-exports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextScope {
    Global,
    /// Knowledge shared by one named project's repositories and sessions.
    Project,
    Repo,
    Workflow,
}

impl ContextScope {
    /// Position in the context union and in the combined system prompt:
    /// global → project → repo → workflow.
    pub fn prompt_rank(self) -> u8 {
        match self {
            ContextScope::Global => 0,
            ContextScope::Project => 1,
            ContextScope::Repo => 2,
            ContextScope::Workflow => 3,
        }
    }
}

/// Specification for a skill overlay: all skills or a named one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillSpec {
    All,
    Named(String),
}

/// A parsed context overlay specification (scope + permission).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextOverlaySpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<crate::data::context::ContextKey>,
    pub scope: ContextScope,
    pub permission: OverlayPermission,
}

/// A parsed overlay expression. `ssh()` keeps its credential provenance
/// separate from a general directory mount through collection and launch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TypedOverlay {
    Directory(DirectorySpec),
    Docker,
    /// The narrowly typed, read-only `ssh()` credential grant.
    Ssh(DirectorySpec),
    Skill(SkillSpec),
    Env(String),
    Context(ContextOverlaySpec),
}

/// Aggregated overlay information after collecting from all sources.
#[derive(Debug, Clone, Default)]
pub struct CollectedOverlays {
    pub declarations: Vec<SourcedOverlay>,
    pub directories: Vec<DirectorySpec>,
    pub docker: DockerOverlay,
    pub ssh_directories: Vec<DirectorySpec>,
    pub include_all_skills: bool,
    pub named_skills: Vec<String>,
    pub env_passthrough: Vec<String>,
    pub context_overlays: Vec<ContextOverlaySpec>,
}

/// The origin of a Docker declaration. Untrusted sources are requests only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlaySource {
    Cli,
    SetFlag,
    Environment,
    GlobalConfig,
    RepoConfig,
    ProjectConfig,
    TaskConfig,
    WorkflowFile,
    WorkflowEntry,
    SquadTask,
    Lease,
    Unknown,
}
/// Origin established by collection, never deserialized from a caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayOrigin {
    pub source: OverlaySource,
    pub binding: Option<RepoBindingId>,
    pub file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SourcedOverlay {
    pub overlay: TypedOverlay,
    pub sources: Vec<OverlayOrigin>,
}

impl OverlayOrigin {
    fn new(source: OverlaySource) -> Self {
        Self {
            source,
            binding: None,
            file: None,
        }
    }
}
impl OverlaySource {
    pub fn may_grant_host_control(self) -> bool {
        matches!(
            self,
            Self::Cli | Self::SetFlag | Self::Environment | Self::GlobalConfig
        )
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Cli => "command line",
            Self::SetFlag => "--set",
            Self::Environment => "AWMAN_OVERLAYS",
            Self::GlobalConfig => "global config",
            Self::RepoConfig => "repository config",
            Self::ProjectConfig => "project config",
            Self::TaskConfig => "task config",
            Self::WorkflowFile => "workflow file",
            Self::WorkflowEntry => "workflow entry",
            Self::SquadTask => "squad task",
            Self::Lease => "lease",
            Self::Unknown => "configuration",
        }
    }
}
#[derive(Debug, Clone, Default)]
pub struct DockerOverlay {
    pub granted_by: Option<OverlaySource>,
    pub requested_by: Vec<OverlaySource>,
}
impl DockerOverlay {
    pub fn effective(&self) -> bool {
        self.granted_by.is_some()
    }
    fn record(&mut self, source: OverlaySource) {
        if source.may_grant_host_control() {
            self.granted_by.get_or_insert(source);
        } else if !self.requested_by.contains(&source) {
            self.requested_by.push(source);
        }
    }
}
pub const DOCKER_OVERLAY_WARNING: &str = "docker() gives the agent access to the host Docker daemon. It can start containers with additional host mounts and modify files outside this workspace, including other worktrees' Git metadata. Worktree mount protection does not cover this access.";

/// Parse a user-supplied overlay spec string in the form
/// `host:container` or `host:container:perm` (where perm is `ro` or `rw`).
///
/// Returns the parsed `DirectorySpec` or a descriptive error string on failure.
pub fn parse_overlay_spec(spec: &str) -> Result<DirectorySpec, String> {
    let parts: Vec<&str> = spec.splitn(3, ':').collect();
    if parts.len() < 2 {
        return Err(format!(
            "expected 'host:container' or 'host:container:perm', got '{spec}'"
        ));
    }
    let host = parts[0].to_string();
    if host.is_empty() {
        return Err("host path must not be empty".to_string());
    }
    let container = parts[1].to_string();
    if container.is_empty() {
        return Err("container path must not be empty".to_string());
    }
    if !container.starts_with('/') {
        return Err(format!("container path '{container}' must be absolute"));
    }
    let permission = match parts.get(2).copied() {
        None | Some("rw") | Some("") => OverlayPermission::ReadWrite,
        Some("ro") => OverlayPermission::ReadOnly,
        Some(other) => {
            return Err(format!(
                "unknown permission '{other}'; expected 'ro' or 'rw'"
            ));
        }
    };
    Ok(DirectorySpec {
        host,
        container,
        permission,
    })
}

/// Parse a comma-separated list of typed overlay expressions from the
/// `AWMAN_OVERLAYS` env var or config arrays.
///
/// Grammar: `dir(host:container[:perm])` or `skill()` expressions separated
/// by commas. Bare `host:container[:perm]` strings (no type tag) are accepted
/// as legacy shorthand for `dir(...)`. Commas inside parentheses are ignored
/// (paren-aware splitting).
pub fn parse_overlay_list(input: &str) -> Result<Vec<TypedOverlay>, String> {
    parse_overlay_list_at_home(input, dirs::home_dir().as_deref())
}

/// Parse host-home overlays using the invoking session, including daemon runs.
pub fn parse_overlay_list_with_env(
    input: &str,
    env: &crate::data::config::env::EnvSnapshot,
) -> Result<Vec<TypedOverlay>, String> {
    parse_overlay_list_at_home(input, env.home_dir().as_deref())
}

fn parse_overlay_list_at_home(
    input: &str,
    home: Option<&std::path::Path>,
) -> Result<Vec<TypedOverlay>, String> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(vec![]);
    }
    let mut results = Vec::new();
    for expr in split_top_level_commas(input) {
        let expr = expr.trim();
        if expr.is_empty() {
            continue;
        }
        results.push(parse_single_typed_overlay(expr, home)?);
    }
    Ok(results)
}

/// Split on commas not inside parentheses.
fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut results = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, ch) in input.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                results.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    results.push(&input[start..]);
    results
}

/// Parse a single typed overlay expression like `dir(/host:/container:ro)`
/// or `skill()`. If the input has no parentheses, it is treated as a legacy
/// bare path spec (`host:container[:perm]`).
fn parse_single_typed_overlay(
    expr: &str,
    home: Option<&std::path::Path>,
) -> Result<TypedOverlay, String> {
    if !expr.contains('(') {
        return parse_overlay_spec(expr).map(TypedOverlay::Directory);
    }
    let open = expr
        .find('(')
        .ok_or_else(|| format!("malformed overlay expression (missing '('): '{expr}'"))?;
    let close = expr
        .rfind(')')
        .ok_or_else(|| format!("malformed overlay expression (missing ')'): '{expr}'"))?;
    if close <= open {
        return Err(format!(
            "malformed overlay expression (parentheses out of order): '{expr}'"
        ));
    }
    if !expr[close + 1..].trim().is_empty() {
        return Err(format!("malformed overlay expression: '{expr}'"));
    }
    let tag = expr[..open].trim();
    let args = expr[open + 1..close].trim();
    match tag {
        "docker" => {
            if !args.is_empty() { return Err("docker() takes no arguments".into()); }
            Ok(TypedOverlay::Docker)
        }
        "dir" => parse_dir_overlay_args(args, expr).map(TypedOverlay::Directory),
        "skill" => {
            if args.is_empty() {
                return Err("skill() requires an argument; use skill(*) to mount all skills or skill(name) for a specific named skill".to_string());
            }
            if args.contains(',') {
                return Err("skill() takes one argument; use separate skill() calls for multiple named skills".to_string());
            }
            if args == "*" {
                Ok(TypedOverlay::Skill(SkillSpec::All))
            } else {
                if args.matches('/').count() > 1 {
                    return Err(format!(
                        "skill(name) supports at most one '/' (library/skill); got '{args}'"
                    ));
                }
                // Each segment must be a single, contained path component:
                // an empty, '.' or '..' segment is joined onto a host skills
                // path at mount time and would resolve somewhere the reference
                // never named (e.g. `skill(lib/..)` = the whole clone).
                if args
                    .split('/')
                    .any(|segment| segment.is_empty() || segment == "." || segment == "..")
                {
                    return Err(format!(
                        "skill(name) segments must not be empty, '.' or '..'; got '{args}'"
                    ));
                }
                Ok(TypedOverlay::Skill(SkillSpec::Named(args.to_string())))
            }
        }
        "skills" => {
            Err("skills() has been removed; use skill(*) to mount all skills or skill(name) for a specific named skill".to_string())
        }
        "ssh" => {
            if !args.is_empty() {
                return Err("ssh() takes no arguments".to_string());
            }
            let home = home.ok_or_else(|| "ssh(): home directory is unavailable in this session".to_string())?;
            let ssh_host = home.join(".ssh").to_string_lossy().into_owned();
            Ok(TypedOverlay::Ssh(DirectorySpec {
                host: ssh_host,
                container: "~/.ssh".to_string(),
                permission: OverlayPermission::ReadOnly,
            }))
        }
        "env" => {
            if args.is_empty() {
                return Err("env() requires an argument".to_string());
            }
            if args.contains(',') {
                return Err("env() takes one argument; use separate env() calls for multiple vars".to_string());
            }
            // The argument becomes an environment variable *name*: it is emitted
            // as `-e NAME` and, for a squad daemon, set on the spawned container
            // CLI's own environment via `Command::env`. A name containing `=`
            // would produce a malformed entry there rather than a passthrough,
            // and one containing a NUL would fail the spawn. Refusing it at the
            // front door means a bad task is rejected when it is created rather
            // than discovered at its first scheduled run, hours later.
            let name = args;
            let valid = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid {
                return Err(format!(
                    "env() argument {name:?} is not a valid environment variable name \
                     (letters, digits and underscore, not starting with a digit)"
                ));
            }
            Ok(TypedOverlay::Env(name.to_string()))
        }
        "context" => {
            if args.is_empty() {
                return Err("context() requires a scope argument: context(global), context(project), context(repo), or context(workflow)".to_string());
            }
            let parts: Vec<&str> = args.splitn(2, ':').collect();
            let (scope_str, raw_key) = parts[0].trim().split_once('@').map_or((parts[0].trim(), None), |(scope, key)| (scope, Some(key)));
            let scope = match scope_str {
                "global" => ContextScope::Global,
                "project" => ContextScope::Project,
                "repo" => ContextScope::Repo,
                "workflow" => ContextScope::Workflow,
                other => {
                    return Err(format!(
                        "unknown context scope '{other}' in '{expr}'; \
                         supported scopes: global, project, repo, workflow"
                    ));
                }
            };
            let key = match raw_key {
                Some(_) if scope != ContextScope::Repo => return Err("a context key is allowed only with repo scope".into()),
                Some(raw) => Some(crate::data::context::ContextKey::parse(raw).map_err(|e| e.to_string())?),
                None => None,
            };
            let permission = if let Some(perm_str) = parts.get(1).map(|s| s.trim()) {
                match perm_str {
                    "ro" => OverlayPermission::ReadOnly,
                    "rw" => OverlayPermission::ReadWrite,
                    other => {
                        return Err(format!(
                            "unknown permission '{other}' in '{expr}'; expected 'ro' or 'rw'"
                        ));
                    }
                }
            } else {
                OverlayPermission::ReadWrite
            };
            Ok(TypedOverlay::Context(ContextOverlaySpec { scope, permission, key }))
        }
        _ => Err(format!(
            "unknown overlay type '{tag}' in '{expr}'; supported types: dir, skill, ssh, docker, env, context"
        )),
    }
}

/// Split a Windows drive (`C:` or `\\?\C:` before `\` or `/`) from `args`.
/// Other platforms have no drives, so their parsing is unchanged.
fn split_windows_drive(args: &str) -> (&str, &str) {
    if cfg!(windows) {
        let bytes = args.as_bytes();
        let offset = if args.starts_with(r"\\?\") { 4 } else { 0 };
        if bytes.len() > offset + 2
            && bytes[offset].is_ascii_alphabetic()
            && bytes[offset + 1] == b':'
            && matches!(bytes[offset + 2], b'\\' | b'/')
        {
            return args.split_at(offset + 2);
        }
    }
    ("", args)
}

fn parse_dir_overlay_args(args: &str, full_expr: &str) -> Result<DirectorySpec, String> {
    if args.is_empty() {
        return Err(format!(
            "empty arguments in overlay expression: '{full_expr}'"
        ));
    }
    // A Windows host path starts with a drive (`C:\` or `C:/`) whose colon is
    // not the host/container separator.
    let (drive, rest) = split_windows_drive(args);
    let mut parts: Vec<&str> = rest.splitn(3, ':').collect();
    let with_drive;
    if !drive.is_empty() {
        with_drive = format!("{drive}{}", parts[0]);
        parts[0] = &with_drive;
    }
    let (host_str, container_str, perm_str) = match parts.len() {
        2 => (parts[0], parts[1], None),
        3 => {
            let candidate = parts[2].trim();
            if candidate == "ro" || candidate == "rw" {
                (parts[0], parts[1], Some(candidate))
            } else {
                return Err(format!(
                    "invalid permission '{candidate}' in '{full_expr}'; expected 'ro' or 'rw'"
                ));
            }
        }
        _ => {
            return Err(format!("expected 'host:container[:perm]' in '{full_expr}'"));
        }
    };
    let host = host_str.trim();
    let container = container_str.trim();
    if host.is_empty() {
        return Err(format!("empty host path in '{full_expr}'"));
    }
    if container.is_empty() {
        return Err(format!("empty container path in '{full_expr}'"));
    }
    let permission = match perm_str {
        Some("ro") => OverlayPermission::ReadOnly,
        _ => OverlayPermission::ReadWrite,
    };
    let host_expanded = crate::data::fs::OverlayPathResolver::expand_tilde(host)
        .to_string_lossy()
        .into_owned();
    Ok(DirectorySpec {
        host: host_expanded,
        container: container.to_string(),
        permission,
    })
}

/// Where a merged `overlays` entry came from, for error messages: the
/// override channel names itself (`--set overlays=…`, `AWMAN_OVERLAYS`);
/// anything else is a config file.
fn overlay_source(ec: &EffectiveConfig, spec: &str) -> &'static str {
    let names = |pairs: &crate::data::config::overrides::ConfigOverrides| {
        pairs.iter().any(|(path, value)| {
            path == "overlays"
                && value
                    .as_array()
                    .is_some_and(|items| items.iter().any(|v| v.as_str() == Some(spec)))
        })
    };
    let layers = ec.layers();
    if names(&layers.set) {
        "--set overlays"
    } else if names(&layers.env) {
        crate::data::config::env::AWMAN_OVERLAYS
    } else {
        "the `overlays` config key"
    }
}

// Mirror the ordinary additive merge, including override resets. Only the
// primary repository's ordinary config contributes overlays.
fn config_origins(
    ec: &EffectiveConfig,
    root: Option<&Path>,
    primary: Option<RepoBindingId>,
) -> Vec<(String, Vec<OverlayOrigin>)> {
    fn add(
        entries: &mut Vec<(String, Vec<OverlayOrigin>)>,
        values: &[String],
        origin: OverlayOrigin,
    ) {
        for value in values {
            if let Some((_, origins)) = entries.iter_mut().find(|(s, _)| s.trim() == value.trim()) {
                if !origins.contains(&origin) {
                    origins.push(origin.clone());
                }
            } else {
                entries.push((value.clone(), vec![origin.clone()]));
            }
        }
    }
    let layers = ec.layers();
    let mut entries = Vec::new();
    if let Some(values) = &layers.global.overlays {
        add(
            &mut entries,
            values,
            OverlayOrigin {
                source: OverlaySource::GlobalConfig,
                binding: None,
                file: crate::data::config::file::global_config_path(ec.env()).ok(),
            },
        );
    }
    if let Some(project) = &layers.project {
        if let Some(values) = &project.file.overlays {
            add(
                &mut entries,
                values,
                OverlayOrigin {
                    source: OverlaySource::ProjectConfig,
                    binding: None,
                    file: Some(project.path.clone()),
                },
            );
        }
    }
    if !layers
        .project
        .as_ref()
        .is_some_and(|p| p.setup_source == crate::data::project::SetupSource::Project)
    {
        if let Some(values) = &layers.repo.overlays {
            let repo_root = primary
                .and_then(|id| {
                    layers
                        .mounted_repos
                        .iter()
                        .find(|p| p.binding == id)
                        .map(|p| p.root.as_path())
                })
                .or(root);
            add(
                &mut entries,
                values,
                OverlayOrigin {
                    source: OverlaySource::RepoConfig,
                    binding: primary,
                    file: repo_root.map(crate::data::config::file::repo_config_path),
                },
            );
        }
    }
    if let Some(values) = layers.task.as_ref().and_then(|f| f.overlays.as_ref()) {
        add(
            &mut entries,
            values,
            OverlayOrigin::new(OverlaySource::TaskConfig),
        );
    }
    for (overrides, source) in [
        (&layers.env, OverlaySource::Environment),
        (&layers.set, OverlaySource::SetFlag),
    ] {
        for (_, value) in overrides.iter().filter(|(path, _)| path == "overlays") {
            if value.is_null() {
                entries.clear();
            } else if let Some(values) = value.as_array() {
                let values: Vec<String> = values
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                add(&mut entries, &values, OverlayOrigin::new(source));
            }
        }
    }
    entries
}

fn record_declaration(
    declarations: &mut Vec<SourcedOverlay>,
    overlay: &TypedOverlay,
    origin: OverlayOrigin,
) {
    if let Some(existing) = declarations
        .iter_mut()
        .find(|entry| entry.overlay == *overlay)
    {
        if !existing.sources.contains(&origin) {
            existing.sources.push(origin);
        }
    } else {
        declarations.push(SourcedOverlay {
            overlay: overlay.clone(),
            sources: vec![origin],
        });
    }
}

impl EffectiveConfig {
    /// Collect every overlay source into one `CollectedOverlays`.
    ///
    /// Precedence, lowest first: global config, repo config, `AWMAN_OVERLAYS`,
    /// `cli_typed_overlays`, workflow-level overlays, per-step overlays.
    /// Directory mounts accumulate in that order; skills, env passthroughs and
    /// context scopes de-duplicate, so the first source to name one wins.
    ///
    /// Replaces the Layer 2 free function `collect_all_overlay_specs`
    /// (WI 0114 F-27). Callers holding a `Session` pass
    /// `session.effective_config()`.
    pub fn collected_overlays(
        &self,
        cli_typed_overlays: Vec<TypedOverlay>,
        workflow_overlays: Option<&[String]>,
        step_overlays: Option<&[String]>,
    ) -> Result<CollectedOverlays, DataError> {
        self.collected_overlays_from(
            cli_typed_overlays,
            OverlaySource::Cli,
            workflow_overlays,
            step_overlays,
        )
    }

    /// Collect a programmatic caller's overlays without promoting stored
    /// task or lease declarations to command-line host-control grants.
    pub fn collected_overlays_from(
        &self,
        cli_typed_overlays: Vec<TypedOverlay>,
        caller_source: OverlaySource,
        workflow_overlays: Option<&[String]>,
        step_overlays: Option<&[String]>,
    ) -> Result<CollectedOverlays, DataError> {
        self.collected_overlays_with_context(
            cli_typed_overlays,
            caller_source,
            workflow_overlays,
            step_overlays,
            None,
            None,
        )
    }

    /// Collect with the invoking session's original repository identity.
    pub fn collected_overlays_with_context(
        &self,
        cli_typed_overlays: Vec<TypedOverlay>,
        caller_source: OverlaySource,
        workflow_overlays: Option<&[String]>,
        step_overlays: Option<&[String]>,
        root: Option<&Path>,
        primary: Option<RepoBindingId>,
    ) -> Result<CollectedOverlays, DataError> {
        let ec = self;
        let config_origins = config_origins(ec, root, primary);
        let mut declarations = Vec::new();
        let mut docker = DockerOverlay::default();
        let mut dirs = Vec::new();
        let mut ssh_directories = Vec::new();
        let mut include_all_skills = false;
        let mut named_skills: Vec<String> = Vec::new();
        let mut env_passthrough: Vec<String> = Vec::new();
        let mut context_overlays: Vec<ContextOverlaySpec> = Vec::new();

        let mut process_typed = |typed: TypedOverlay, source: OverlaySource| match typed {
            TypedOverlay::Docker => docker.record(source),
            TypedOverlay::Directory(spec) => dirs.push(spec),
            TypedOverlay::Ssh(spec) => {
                if !ssh_directories.contains(&spec) {
                    ssh_directories.push(spec);
                }
            }
            TypedOverlay::Skill(SkillSpec::All) => include_all_skills = true,
            TypedOverlay::Skill(SkillSpec::Named(name)) => {
                if !named_skills.contains(&name) {
                    named_skills.push(name);
                }
            }
            TypedOverlay::Env(var) => {
                if !env_passthrough.contains(&var) {
                    env_passthrough.push(var);
                }
            }
            TypedOverlay::Context(spec) => {
                if !context_overlays.iter().any(|c| c.scope == spec.scope) {
                    context_overlays.push(spec);
                }
            }
        };

        // 1-3. Config overlays: global, repo, task, env, `--set` — additive
        // across layers, already merged and de-duplicated by `EffectiveConfig`.
        for s in ec.config().overlays.iter().flatten() {
            let parsed = parse_overlay_list_with_env(s, ec.env()).map_err(|reason| {
                DataError::InvalidOverlaySpec {
                    spec: s.clone(),
                    reason: format!("{reason} (from {})", overlay_source(ec, s)),
                }
            })?;
            for typed in parsed {
                if let Some((_, origins)) = config_origins
                    .iter()
                    .find(|(value, _)| value.trim() == s.trim())
                {
                    for origin in origins {
                        record_declaration(&mut declarations, &typed, origin.clone());
                    }
                } else {
                    record_declaration(
                        &mut declarations,
                        &typed,
                        OverlayOrigin::new(OverlaySource::Unknown),
                    );
                }
                if !matches!(typed, TypedOverlay::Docker) {
                    let source = config_origins
                        .iter()
                        .find(|(value, _)| value.trim() == s.trim())
                        .and_then(|(_, origins)| origins.first())
                        .map_or(OverlaySource::Unknown, |origin| origin.source);
                    process_typed(typed, source);
                    continue;
                }
                let layers = ec.layers();
                let has = |file: &crate::data::config::ConfigFile| {
                    file.overlays.as_ref().is_some_and(|v| v.contains(s))
                };
                let override_has = |pairs: &crate::data::config::overrides::ConfigOverrides| {
                    pairs.iter().any(|(path, value)| {
                        path == "overlays"
                            && value
                                .as_array()
                                .is_some_and(|v| v.iter().any(|x| x.as_str() == Some(s)))
                    })
                };
                let mut found = false;
                for (present, source) in [
                    (has(&layers.global), OverlaySource::GlobalConfig),
                    (
                        has(&layers.repo) || layers.mounted_repos.iter().any(|p| has(&p.file)),
                        OverlaySource::RepoConfig,
                    ),
                    (
                        layers.project.as_ref().is_some_and(|p| has(&p.file)),
                        OverlaySource::ProjectConfig,
                    ),
                    (
                        layers.task.as_ref().is_some_and(has),
                        OverlaySource::TaskConfig,
                    ),
                    (override_has(&layers.env), OverlaySource::Environment),
                    (override_has(&layers.set), OverlaySource::SetFlag),
                ] {
                    if present {
                        process_typed(typed.clone(), source);
                        found = true;
                    }
                }
                if !found {
                    process_typed(typed, OverlaySource::Unknown);
                }
            }
        }

        // 4. CLI flag overlays (highest priority).
        for typed in cli_typed_overlays {
            record_declaration(&mut declarations, &typed, OverlayOrigin::new(caller_source));
            process_typed(typed, caller_source);
        }

        // 5. Workflow-level overlays (between CLI and step).
        if let Some(wf_strs) = workflow_overlays {
            for s in wf_strs {
                let parsed = parse_overlay_list_with_env(s, ec.env()).map_err(|reason| {
                    DataError::InvalidOverlaySpec {
                        spec: s.clone(),
                        reason,
                    }
                })?;
                for typed in parsed {
                    record_declaration(
                        &mut declarations,
                        &typed,
                        OverlayOrigin::new(OverlaySource::WorkflowFile),
                    );
                    process_typed(typed, OverlaySource::WorkflowFile);
                }
            }
        }

        // 6. Per-step overlays (highest priority).
        if let Some(step_strs) = step_overlays {
            for s in step_strs {
                let parsed = parse_overlay_list_with_env(s, ec.env()).map_err(|reason| {
                    DataError::InvalidOverlaySpec {
                        spec: s.clone(),
                        reason,
                    }
                })?;
                for typed in parsed {
                    record_declaration(
                        &mut declarations,
                        &typed,
                        OverlayOrigin::new(OverlaySource::WorkflowEntry),
                    );
                    process_typed(typed, OverlaySource::WorkflowEntry);
                }
            }
        }

        Ok(CollectedOverlays {
            declarations,
            directories: dirs,
            docker,
            ssh_directories,
            include_all_skills,
            named_skills,
            env_passthrough,
            context_overlays,
        })
    }
}

impl crate::data::session::Session {
    /// Collect using the invoking session's pinned configuration identity.
    pub fn collected_overlays_from(
        &self,
        overlays: Vec<TypedOverlay>,
        source: OverlaySource,
        workflow: Option<&[String]>,
        step: Option<&[String]>,
    ) -> Result<CollectedOverlays, DataError> {
        self.effective_config().collected_overlays_with_context(
            overlays,
            source,
            workflow,
            step,
            Some(self.definition_root()),
            self.project_membership()
                .map(|membership| membership.primary),
        )
    }

    pub fn collected_overlays(
        &self,
        overlays: Vec<TypedOverlay>,
        workflow: Option<&[String]>,
        step: Option<&[String]>,
    ) -> Result<CollectedOverlays, DataError> {
        self.collected_overlays_from(overlays, OverlaySource::Cli, workflow, step)
    }
}

// ─── WI-0087: context() overlay parsing ──────────────────────────────────────

// ─── WI-0087: EffectiveConfig::collected_overlays with context overlays ─────────────────

#[cfg(test)]
mod context_key_tests {
    use super::*;
    #[test]
    fn keyed_repo_overlay_uses_the_shared_grammar() {
        let parsed = parse_overlay_list("context(repo@my-key:ro)").unwrap();
        let TypedOverlay::Context(spec) = &parsed[0] else {
            panic!("expected context");
        };
        assert_eq!(spec.scope, ContextScope::Repo);
        assert_eq!(spec.permission, OverlayPermission::ReadOnly);
        assert_eq!(spec.key.as_ref().unwrap().as_str(), "my-key");
        for raw in [
            "context(global@key)",
            "context(workflow@key)",
            "context(repo@)",
            "context(repo@BAD)",
        ] {
            assert!(parse_overlay_list(raw).is_err(), "{raw}");
        }
    }
}

#[cfg(test)]
mod project_context_scope_tests {
    use super::*;

    fn context(raw: &str) -> ContextOverlaySpec {
        match parse_overlay_list(raw).unwrap().remove(0) {
            TypedOverlay::Context(spec) => spec,
            other => panic!("expected context, got {other:?}"),
        }
    }

    #[test]
    fn project_scope_parses_with_default_and_explicit_permissions() {
        for (raw, permission) in [
            ("context(project)", OverlayPermission::ReadWrite),
            ("context(project:ro)", OverlayPermission::ReadOnly),
            ("context(project:rw)", OverlayPermission::ReadWrite),
            (" context( project : ro ) ", OverlayPermission::ReadOnly),
        ] {
            let spec = context(raw);
            assert_eq!(spec.scope, ContextScope::Project, "{raw}");
            assert_eq!(spec.permission, permission, "{raw}");
            assert!(spec.key.is_none(), "{raw}");
        }
        let list = parse_overlay_list("context(project),context(repo:ro)").unwrap();
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn malformed_project_scopes_are_refused() {
        for raw in [
            "context(project@key)",
            "context(project:rwx)",
            "context(project:)",
            "context(project:ro:rw)",
            "context(Project)",
            "context(projects)",
        ] {
            assert!(parse_overlay_list(raw).is_err(), "{raw}");
        }
        for raw in ["context()", "context(team)"] {
            let error = parse_overlay_list(raw).unwrap_err();
            assert!(error.contains("project"), "{raw}: {error}");
        }
    }

    #[test]
    fn union_order_is_global_project_repo_workflow() {
        let mut scopes = [
            ContextScope::Workflow,
            ContextScope::Repo,
            ContextScope::Project,
            ContextScope::Global,
        ];
        scopes.sort_by_key(|scope| scope.prompt_rank());
        assert_eq!(
            scopes,
            [
                ContextScope::Global,
                ContextScope::Project,
                ContextScope::Repo,
                ContextScope::Workflow,
            ]
        );
    }

    #[test]
    fn the_first_source_of_each_scope_selects_its_permission() {
        let config = EffectiveConfig::resolve(
            crate::data::config::ConfigLayers::default(),
            Default::default(),
            crate::data::config::EnvSnapshot::empty(),
        )
        .unwrap();
        let flags = parse_overlay_list("context(project:ro),context(repo)").unwrap();
        let workflow = ["context(project:rw)".to_string()];
        let step = [
            "context(repo:ro)".to_string(),
            "context(global:ro)".to_string(),
        ];
        let collected = config
            .collected_overlays(flags, Some(&workflow), Some(&step))
            .unwrap();
        let mut got: Vec<_> = collected
            .context_overlays
            .iter()
            .map(|spec| (spec.scope, spec.permission))
            .collect();
        got.sort_by_key(|(scope, _)| scope.prompt_rank());
        assert_eq!(
            got,
            [
                (ContextScope::Global, OverlayPermission::ReadOnly),
                (ContextScope::Project, OverlayPermission::ReadOnly),
                (ContextScope::Repo, OverlayPermission::ReadWrite),
            ]
        );
    }
}

#[cfg(all(test, windows))]
mod windows_drive_tests {
    use super::*;
    #[test]
    fn a_drive_letter_is_part_of_the_host_path() {
        for (raw, host) in [
            (
                r"dir(C:\work\payload.json:/workspace/x.json:ro)",
                r"C:\work\payload.json",
            ),
            ("dir(d:/work:/work)", "d:/work"),
            (r"dir(\\?\D:\work:/work:ro)", r"\\?\D:\work"),
        ] {
            let parsed = parse_overlay_list(raw).unwrap();
            let TypedOverlay::Directory(spec) = &parsed[0] else {
                panic!("expected dir");
            };
            assert_eq!(spec.host, host, "{raw}");
            assert!(spec.container.starts_with('/'), "{raw}");
        }
        assert!(parse_overlay_list(r"dir(C:\work:/x:bad)").is_err());
    }
}

#[cfg(test)]
mod docker_overlay_tests {
    use super::*;

    #[test]
    fn docker_is_a_zero_argument_typed_grant() {
        assert_eq!(
            parse_overlay_list("docker()").unwrap(),
            vec![TypedOverlay::Docker]
        );
        for value in [
            "docker(/var/run/docker.sock)",
            "docker(ro)",
            "docker(,)",
            "docker()suffix",
        ] {
            assert!(parse_overlay_list(value).is_err(), "{value}");
        }
    }

    #[test]
    fn collection_distinguishes_global_repo_and_workflow_sources() {
        let mut layers = crate::data::config::ConfigLayers::default();
        layers.repo.overlays = Some(vec!["docker()".into()]);
        let config = EffectiveConfig::resolve(
            layers.clone(),
            Default::default(),
            crate::data::config::EnvSnapshot::empty(),
        )
        .unwrap();
        let wf = vec!["docker()".into()];
        let untrusted = config
            .collected_overlays(vec![], Some(&wf), Some(&wf))
            .unwrap();
        assert!(!untrusted.docker.effective());
        assert!(untrusted
            .docker
            .requested_by
            .contains(&OverlaySource::RepoConfig));
        assert!(untrusted
            .docker
            .requested_by
            .contains(&OverlaySource::WorkflowFile));
        let explicit = config
            .collected_overlays(
                parse_overlay_list("docker(),docker()").unwrap(),
                Some(&wf),
                None,
            )
            .unwrap();
        assert_eq!(explicit.docker.granted_by, Some(OverlaySource::Cli));
        layers.global.overlays = Some(vec!["docker()".into()]);
        let config = EffectiveConfig::resolve(
            layers,
            Default::default(),
            crate::data::config::EnvSnapshot::empty(),
        )
        .unwrap();
        let collected = config.collected_overlays(vec![], None, None).unwrap();
        assert_eq!(
            collected.docker.granted_by,
            Some(OverlaySource::GlobalConfig)
        );
        assert!(collected
            .docker
            .requested_by
            .contains(&OverlaySource::RepoConfig));
    }

    #[test]
    fn docker_grants_are_deduplicated_and_requests_do_not_grant() {
        let mut grant = DockerOverlay::default();
        grant.record(OverlaySource::RepoConfig);
        grant.record(OverlaySource::RepoConfig);
        grant.record(OverlaySource::WorkflowEntry);
        assert!(!grant.effective());
        assert_eq!(
            grant.requested_by,
            vec![OverlaySource::RepoConfig, OverlaySource::WorkflowEntry]
        );
        grant.record(OverlaySource::Cli);
        grant.record(OverlaySource::GlobalConfig);
        assert!(grant.effective());
        assert_eq!(grant.granted_by, Some(OverlaySource::Cli));
    }
    use crate::data::config::{ConfigLayers, EnvSnapshot};

    #[test]
    fn duplicates_keep_explicit_and_config_origins_without_changing_projection() {
        let mut layers = ConfigLayers::default();
        layers.global.overlays = Some(vec!["dir(/host:/guest:ro)".into()]);
        layers.repo.overlays = layers.global.overlays.clone();
        let binding = RepoBindingId::new();
        let config =
            EffectiveConfig::resolve(layers, Default::default(), EnvSnapshot::empty()).unwrap();
        let flags = parse_overlay_list("dir(/host:/guest:ro)").unwrap();
        let collected = config
            .collected_overlays_with_context(
                flags,
                OverlaySource::Cli,
                None,
                None,
                Some(Path::new("/repo")),
                Some(binding),
            )
            .unwrap();
        assert_eq!(collected.directories.len(), 2);
        assert_eq!(collected.declarations.len(), 1);
        let sources = &collected.declarations[0].sources;
        assert_eq!(
            sources.iter().map(|s| s.source).collect::<Vec<_>>(),
            vec![
                OverlaySource::GlobalConfig,
                OverlaySource::RepoConfig,
                OverlaySource::Cli
            ]
        );
        assert_eq!(sources[1].binding, Some(binding));
        assert_eq!(
            sources[1].file.as_deref(),
            Some(Path::new("/repo/.awman/config.json"))
        );
        assert_eq!(
            collected.directories[0].permission,
            OverlayPermission::ReadOnly
        );
    }

    #[test]
    fn reset_discards_earlier_origins_and_workflow_is_not_explicit() {
        let mut layers = ConfigLayers::default();
        layers.global.overlays = Some(vec!["dir(/host:/guest)".into()]);
        layers
            .env
            .0
            .push(("overlays".into(), serde_json::Value::Null));
        layers
            .set
            .0
            .push(("overlays".into(), serde_json::json!(["dir(/host:/guest)"])));
        let config =
            EffectiveConfig::resolve(layers, Default::default(), EnvSnapshot::empty()).unwrap();
        let workflow = vec!["dir(/host:/guest)".into()];
        let collected = config
            .collected_overlays_from(
                parse_overlay_list("dir(/host:/guest)").unwrap(),
                OverlaySource::Lease,
                Some(&workflow),
                Some(&workflow),
            )
            .unwrap();
        assert_eq!(
            collected.declarations[0]
                .sources
                .iter()
                .map(|s| s.source)
                .collect::<Vec<_>>(),
            vec![
                OverlaySource::SetFlag,
                OverlaySource::Lease,
                OverlaySource::WorkflowFile,
                OverlaySource::WorkflowEntry
            ]
        );
    }

    #[test]
    fn project_setup_controls_primary_and_secondary_overlays_are_ignored() {
        use crate::data::config::effective::{MountedRepoPolicy, ProjectLayer};
        use crate::data::project::{ProjectId, ProjectRevision, RepoSlug, SetupSource};
        let primary = RepoBindingId::new();
        let secondary = RepoBindingId::new();
        for setup_source in [SetupSource::PrimaryRepo, SetupSource::Project] {
            let mut layers = ConfigLayers::default();
            layers.repo.overlays = Some(vec!["dir(/same:/guest)".into()]);
            let project_file = crate::data::config::ConfigFile {
                overlays: layers.repo.overlays.clone(),
                ..Default::default()
            };
            layers.project = Some(ProjectLayer {
                file: project_file,
                path: "/project/config.json".into(),
                root: "/project".into(),
                project_id: ProjectId::new(),
                revision: ProjectRevision::of_bytes(b"test"),
                setup_source,
            });
            layers.mounted_repos = vec![MountedRepoPolicy {
                binding: secondary,
                slug: RepoSlug::parse("secondary").unwrap(),
                root: "/secondary".into(),
                file: layers.repo.clone(),
            }];
            let config =
                EffectiveConfig::resolve(layers, Default::default(), EnvSnapshot::empty()).unwrap();
            let collected = config
                .collected_overlays_with_context(
                    vec![],
                    OverlaySource::Cli,
                    None,
                    None,
                    Some(Path::new("/primary")),
                    Some(primary),
                )
                .unwrap();
            let origins = &collected.declarations[0].sources;
            assert_eq!(origins[0].source, OverlaySource::ProjectConfig);
            assert_eq!(
                origins[0].file.as_deref(),
                Some(Path::new("/project/config.json"))
            );
            assert_eq!(
                origins.len(),
                if setup_source == SetupSource::PrimaryRepo {
                    2
                } else {
                    1
                }
            );
            assert!(!origins
                .iter()
                .any(|origin| origin.binding == Some(secondary)));
        }
    }
}
