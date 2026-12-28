//! `ConfigCommand` — `awman config [show] | get | set | unset`.
//!
//! Every key, its type, scope, sensitivity and whether a running daemon
//! applies it live come from the key table (`data::config::fields`). Old keys
//! are unknown keys; the key table's moved-to hint says where they went.
//!
//! - `show`: one row per key in table order (map entries under their map's
//!   header), with the global, repo and effective value, the layer the
//!   effective value comes from, and the type; sensitive values masked.
//! - `get`: the same row for one key.
//! - `set` / `unset`: write one file — chosen by the key's scope unless
//!   `--global`, `--repo` or `--task <name>` names one — print the file
//!   written, and tell a running daemon to reload when the key is live.

mod live;
pub mod work_server_unlink;

use crate::data::project::ProjectErrorCode;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;

use crate::command::commands::Command;
use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;
use crate::command::project::actions::shell_quote;
use crate::data::config::config_json::{
    config_field_json, config_field_value, remove_config_field, set_config_field,
};
use crate::data::config::effective::{mask, Layer};
use crate::data::config::fields::{self, ConfigKey, KeyError, KeyScope, ValueKind, CONFIG_KEYS};
use crate::data::config::file::{global_config_path, repo_config_path, ConfigFile, FileKind};
use crate::data::config::host_access;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::Session;

pub use live::{running_in, DaemonReloader, LiveApply, LocalDaemons, ReloadReply, RunningDaemon};

use crate::data::config::show::{
    ConfigDisposition, ConfigEditValue, ConfigFileTarget, ConfigRowCapabilities, ConfigRowMeta,
    ConfigScopeDocs, ConfigScopeValues,
};
pub use crate::data::config::show::{ConfigEditRequest, ConfigRowKind};

/// What kind of value a row holds, for rendering and editing widgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigFieldKind {
    Bool,
    Number,
    Enum,
    String,
}

impl ConfigFieldKind {
    fn of(kind: ValueKind) -> Self {
        match kind {
            ValueKind::Bool => Self::Bool,
            ValueKind::Int { .. } => Self::Number,
            ValueKind::Enum(_) => Self::Enum,
            _ => Self::String,
        }
    }
}

/// Which file `config set` / `unset` writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigTarget {
    /// Chosen by the key's scope: global keys → the global file; repo and
    /// task keys → the repo file inside a Git repository, else global.
    Auto,
    Global,
    Repo,
    Project(String),
    Task(String),
}

impl ConfigTarget {
    fn from_flags(ctx: &BuildContext) -> Self {
        if ctx.flags.bool("global") {
            Self::Global
        } else if ctx.flags.bool("repo") {
            Self::Repo
        } else if let Some(project) = ctx.flags.string("project") {
            Self::Project(project)
        } else if let Some(task) = ctx.flags.string("task") {
            Self::Task(task)
        } else {
            Self::Auto
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConfigShowFlags {
    pub json: bool,
}

#[derive(Debug, Clone)]
pub struct ConfigGetFlags {
    pub field: String,
    pub json: bool,
}

#[derive(Debug, Clone)]
pub struct ConfigSetFlags {
    pub field: String,
    pub value: String,
    pub target: ConfigTarget,
}

#[derive(Debug, Clone)]
pub struct ConfigUnsetFlags {
    pub field: String,
    pub target: ConfigTarget,
}

#[derive(Debug, Clone)]
pub enum ConfigSubcommand {
    Show(ConfigShowFlags),
    Get(ConfigGetFlags),
    Set(ConfigSetFlags),
    Unset(ConfigUnsetFlags),
}

/// `runtime.kind` maturity, stated by `config show` (never in the value).
pub const RUNTIME_MATURITY_NOTE: &str =
    "runtime.kind: docker and apple are stable; builtin is experimental.";

#[derive(Debug, Clone, Serialize)]
pub struct ConfigShowOutcome {
    #[serde(rename = "setupSource")]
    pub setup_source: Option<crate::data::project::SetupSource>,
    pub project_file: Option<String>,
    pub rows: Vec<ConfigFieldRow>,
    /// The selected TUI backend, described with the hand-off's shared wording.
    pub resolved_backend: String,
    pub notes: Vec<String>,
}

/// One row of `config show` / the TUI config dialog.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigFieldRow {
    #[serde(rename = "project")]
    pub project_value: Option<String>,
    pub project_writable: bool,
    pub field: String,
    pub global_value: Option<String>,
    pub repo_value: Option<String>,
    pub task_value: Option<String>,
    pub effective_value: Option<String>,
    /// The layer the effective value comes from.
    pub source: Layer,
    /// The key table's type text (`duration`, `enum stdio|acp`, …).
    pub type_name: String,
    pub kind: ConfigFieldKind,
    pub sensitive: bool,
    pub read_only: bool,
    pub global_writable: bool,
    pub repo_writable: bool,
    pub value_hint: Option<String>,
    pub shape: ConfigRowKind,
    pub typed: ConfigScopeValues,
    pub meta: ConfigRowMeta,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigGetOutcome {
    #[serde(rename = "project")]
    pub project_value: Option<String>,
    #[serde(rename = "setupSource")]
    pub setup_source: Option<crate::data::project::SetupSource>,
    pub source_file: Option<String>,
    pub field: String,
    pub global_value: Option<String>,
    pub repo_value: Option<String>,
    pub effective_value: Option<String>,
    pub source: Layer,
    pub type_name: String,
    /// What the user must know about this key's value.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// What `config set` / `unset` did.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigSetOutcome {
    pub field: String,
    /// The value written (masked for sensitive keys); `None` for `unset`.
    pub value: Option<String>,
    /// `global`, `repo` or `task`.
    pub scope: String,
    /// The file written.
    pub path: String,
    pub live: LiveApply,
}

/// An edit that failed validation or could not be written.
#[derive(Debug, Clone)]
pub struct ConfigEditRejection {
    pub edit: ConfigEditValue,
    pub field: String,
    pub value: String,
    pub global: bool,
    pub reason: String,
}

pub trait ConfigCommandFrontend: UserMessageSink + Send + Sync {
    fn present_config_table(
        &mut self,
        rows: &[ConfigFieldRow],
        rejected: Option<&ConfigEditRejection>,
    ) -> Result<Option<ConfigEditRequest>, CommandError>;
}

pub struct ConfigCommand {
    project_name: Option<String>,
    /// `--project` requires the local owner's project authority.
    project_local_owner: bool,
    sub: ConfigSubcommand,
    session: Session,
    reloader: Arc<dyn DaemonReloader>,
}

impl ConfigCommand {
    pub fn new(sub: ConfigSubcommand, session: Session) -> Self {
        Self {
            project_name: None,
            project_local_owner: false,
            sub,
            session,
            reloader: Arc::new(LocalDaemons),
        }
    }

    /// Replace how running daemons are found and asked to reload (tests).
    pub fn with_reloader(mut self, reloader: Arc<dyn DaemonReloader>) -> Self {
        self.reloader = reloader;
        self
    }

    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        let sub = match ctx.caller.leaf() {
            // Bare `awman config` is `awman config show`.
            "config" | "show" => ConfigSubcommand::Show(ConfigShowFlags {
                json: ctx.flags.bool("json"),
            }),
            "get" => ConfigSubcommand::Get(ConfigGetFlags {
                field: ctx.args.require("key")?,
                json: ctx.flags.bool("json"),
            }),
            "set" => ConfigSubcommand::Set(ConfigSetFlags {
                field: ctx.args.require("key")?,
                value: ctx.args.require("value")?,
                target: ConfigTarget::from_flags(ctx),
            }),
            "unset" => ConfigSubcommand::Unset(ConfigUnsetFlags {
                field: ctx.args.require("key")?,
                target: ConfigTarget::from_flags(ctx),
            }),
            _ => return Err(CommandError::unknown_command(&ctx.path())),
        };
        let mut command = Self::new(sub, ctx.session.clone());
        command.project_name = ctx.flags.string("project");
        command.project_local_owner = ctx.project_local_owner;
        Ok(command)
    }

    pub fn subcommand(&self) -> &ConfigSubcommand {
        &self.sub
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", content = "payload")]
pub enum ConfigOutcome {
    Show(ConfigShowOutcome),
    Get(ConfigGetOutcome),
    Set(ConfigSetOutcome),
    Unset(ConfigSetOutcome),
}

fn key_error(error: KeyError) -> CommandError {
    CommandError::Other(error.to_string())
}

/// Display text of the value at `path` in `doc`, masked for sensitive keys.
fn display(doc: &serde_json::Value, path: &str, key: &ConfigKey) -> Option<String> {
    let value = config_field_value(doc, path)?;
    Some(if key.sensitive { mask(&value) } else { value })
}

fn writability(key: &ConfigKey) -> (bool, bool) {
    (
        key.kind != ValueKind::Object && FileKind::Global.admits(key.scope),
        key.kind != ValueKind::Object && FileKind::Repo.admits(key.scope),
    )
}

pub(crate) fn value_hint(key: &ConfigKey) -> Option<String> {
    Some(match key.kind {
        ValueKind::Enum(values) => values.join(" | "),
        ValueKind::Bool => "true | false".into(),
        ValueKind::Duration => "e.g. 30s, 15m".into(),
        ValueKind::Size => "e.g. 512MiB, 4GiB".into(),
        ValueKind::StringList => {
            "comma-separated list or JSON array of strings (preserves commas and quotes)".into()
        }
        ValueKind::IntList => "comma-separated list".into(),
        ValueKind::StringMap => "k=v,k2=v2".into(),
        ValueKind::Object => "edit in the config file".into(),
        _ => return None,
    })
}

/// The documents a row reads values from.
pub struct ConfigDocs<'a> {
    pub project: Option<&'a serde_json::Value>,
    pub global: &'a serde_json::Value,
    pub repo: &'a serde_json::Value,
    /// Already masked.
    pub effective: &'a serde_json::Value,
    /// Layer of the effective value at a concrete path.
    pub source: &'a dyn Fn(&str) -> Layer,
}

fn row(
    path: String,
    key: &ConfigKey,
    docs: &ConfigDocs<'_>,
    shape: ConfigRowKind,
) -> ConfigFieldRow {
    let typed = ConfigScopeValues::for_key(
        key,
        &path,
        &ConfigScopeDocs {
            global: Some(docs.global),
            project: docs.project,
            repo: Some(docs.repo),
            effective: Some(docs.effective),
        },
    );
    let mut meta = scope_disposition(key, &path, &shape, &typed);
    if key.sensitive {
        // Presence can enable explicit removal without projecting the secret
        // (or a masked placeholder) as editable data.
        meta.capabilities.remove_override = [Some(docs.global), docs.project, Some(docs.repo)]
            .into_iter()
            .flatten()
            .any(|doc| config_field_json(doc, &path).is_some());
    }
    let (global_writable, repo_writable) = writability(key);
    ConfigFieldRow {
        project_value: docs.project.and_then(|doc| display(doc, &path, key)),
        project_writable: meta.capabilities.set && fields::is_project_setting(key),
        global_value: display(docs.global, &path, key),
        repo_value: display(docs.repo, &path, key),
        task_value: None,
        // `effective` is already masked (`EffectiveConfig::masked_value`).
        effective_value: config_field_value(docs.effective, &path),
        source: (docs.source)(&path),
        type_name: key.kind.describe(),
        kind: ConfigFieldKind::of(key.kind),
        sensitive: key.sensitive,
        read_only: !meta.capabilities.set,
        global_writable: global_writable && meta.capabilities.set,
        repo_writable: repo_writable && meta.capabilities.set,
        value_hint: value_hint(key),
        shape,
        typed,
        meta,
        field: path,
    }
}

/// The names bound at a map path in any of `docs`.
fn names_at(docs: &[&serde_json::Value], map_path: &str) -> Vec<String> {
    let mut names: Vec<String> = crate::data::config::fields::builtin_member_names(map_path)
        .iter()
        .map(|n| (*n).to_string())
        .collect();
    for doc in docs {
        let node = map_path.split('.').try_fold(*doc, |v, part| v.get(part));
        for name in node
            .and_then(|v| v.as_object())
            .into_iter()
            .flat_map(|m| m.keys())
        {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    names
}

/// Shared schema-based presentation policy; project context refines this below.
fn scope_disposition(
    key: &ConfigKey,
    path: &str,
    shape: &ConfigRowKind,
    typed: &ConfigScopeValues,
) -> ConfigRowMeta {
    let mut meta = ConfigRowMeta {
        format_help: value_hint(key),
        capabilities: ConfigRowCapabilities {
            set: !shape.is_header() && key.kind != ValueKind::Object,
            add_member: matches!(
                shape,
                ConfigRowKind::MapHeader { .. }
                    | ConfigRowKind::MapEntry
                    | ConfigRowKind::ListHeader { .. }
                    | ConfigRowKind::ListEntry
            ),
            remove_override: key.kind != ValueKind::Object
                && !matches!(shape, ConfigRowKind::MapHeader { .. })
                && (typed.global.is_some() || typed.repo.is_some() || typed.project.is_some()),
        },
        ..Default::default()
    };
    if let Some(header) = fields::header_path(key) {
        meta.collection = Some(header.to_string());
    }
    meta.member_noun = match fields::header_path(key) {
        Some("agents.flags") => Some("flags".into()),
        Some("workflows.dynamic.agentsToModels") => Some("models".into()),
        Some("workflows.dynamic.guidance") => Some("instruction".into()),
        Some("overlays") => Some("overlay".into()),
        _ => None,
    };
    if key.kind == ValueKind::Object {
        meta.disposition = ConfigDisposition::FileOnly;
        meta.reason = Some(
            "Edit this object in the config file; inline object editing is unavailable.".into(),
        );
    } else if meta.collection.is_some() {
        meta.disposition = ConfigDisposition::Collection;
    }
    if key.path == host_access::DEPRECATED_HOST_PORTS_KEY {
        meta.replaced_by = Some(host_access::HOST_PORTS_KEY.into());
        meta.help = Some(format!(
            "Deprecated: use {}, which wins when one file sets both.",
            host_access::HOST_PORTS_KEY
        ));
    } else if key.path == host_access::HOST_PORTS_KEY {
        meta.help = Some(host_access::HOST_PORTS_ENFORCEMENT.into());
    }
    if fields::key_shape(key) == fields::KeyShape::List {
        meta.format_help = Some("One entry is one string, preserved verbatim; use the entry editor or a JSON array for the whole list.".into());
        meta.help = Some(format!("Additive list: an empty local list does not suppress inherited entries. Remove override / inherit unsets the local list.{}",
            if path.starts_with("workflows.dynamic.guidance") { " Guidance permits at most 50 effective instructions, each non-blank and at most 1,000 characters." } else { "" }));
    } else if fields::key_shape(key) == fields::KeyShape::MapMember {
        meta.help = Some("Named maps are replaced as a whole by a higher file layer. An empty local map remains an explicit override.".into());
    }
    meta
}

/// Rows in catalogue order. Collections retain an entry point even when empty.
/// List entry positions belong independently to each scope, never to the merged list.
pub fn collect_config_rows(docs: &ConfigDocs<'_>) -> Vec<ConfigFieldRow> {
    let mut rows = Vec::new();
    let mut documents = vec![docs.global];
    documents.extend(docs.project);
    documents.extend([docs.repo, docs.effective]);
    for key in CONFIG_KEYS {
        use fields::KeyShape;
        let shape = fields::key_shape(key);
        if key.scope == KeyScope::ProjectMeta || shape == KeyShape::Hidden {
            continue;
        }
        match shape {
            KeyShape::List => {
                let header = row(
                    key.path.into(),
                    key,
                    docs,
                    ConfigRowKind::ListHeader {
                        child_prefix: format!("{}.", key.path),
                    },
                );
                let count = header.typed.list_rows();
                rows.push(header.clone());
                for index in 0..count {
                    let mut entry = header.clone();
                    entry.field = format!("{}.{index}", key.path);
                    entry.shape = ConfigRowKind::ListEntry;
                    entry.typed = header.typed.list_entry(index);
                    let text = |v: &Option<serde_json::Value>| {
                        v.as_ref().and_then(|v| v.as_str()).map(str::to_owned)
                    };
                    entry.global_value = text(&entry.typed.global);
                    entry.project_value = text(&entry.typed.project);
                    entry.repo_value = text(&entry.typed.repo);
                    entry.effective_value = None;
                    entry.meta.list_index = Some(index);
                    entry.meta.capabilities.set = true;
                    entry.meta.capabilities.remove_override = true;
                    entry.read_only = false;
                    let (global, repo) = writability(key);
                    entry.global_writable = global;
                    entry.repo_writable = repo;
                    entry.project_writable = fields::is_project_setting(key);
                    rows.push(entry);
                }
            }
            KeyShape::MapMember | KeyShape::ObjectMember => {
                let path = fields::header_path(key).expect("collection header");
                let header = fields::resolve_header(path).expect("schema header");
                let mut header_row =
                    row(path.into(), key, docs, ConfigRowKind::for_header(&header));
                if shape == KeyShape::MapMember {
                    header_row.global_value = None;
                    header_row.project_value = None;
                    header_row.repo_value = None;
                    header_row.effective_value = None;
                    header_row.typed = Default::default();
                }
                rows.push(header_row);
                for name in names_at(&documents, path) {
                    rows.push(row(
                        format!("{path}.{name}"),
                        key,
                        docs,
                        ConfigRowKind::for_leaf(key),
                    ));
                }
            }
            KeyShape::NestedLeaf => {
                if let Some(path) = fields::nested_file_header(key) {
                    if !rows
                        .iter()
                        .any(|existing: &ConfigFieldRow| existing.field == path)
                    {
                        let mut header = row(path.into(), key, docs, ConfigRowKind::ObjectHeader);
                        header.typed = Default::default();
                        header.global_value = None;
                        header.project_value = None;
                        header.repo_value = None;
                        header.effective_value = None;
                        header.type_name = "object".into();
                        header.value_hint = None;
                        header.meta.format_help = None;
                        header.read_only = true;
                        header.global_writable = false;
                        header.repo_writable = false;
                        header.project_writable = false;
                        header.meta.disposition = ConfigDisposition::FileOnly;
                        header.meta.capabilities = Default::default();
                        header.meta.reason = Some("Add named agent override objects in the config file; existing leaf values can be edited inline.".into());
                        rows.push(header);
                    }
                }
                fn expand(pattern: &str, docs: &[&serde_json::Value]) -> Vec<String> {
                    let Some(star) = pattern.find('*') else {
                        return vec![pattern.into()];
                    };
                    let prefix = pattern[..star].trim_end_matches('.');
                    names_at(docs, prefix)
                        .into_iter()
                        .flat_map(|name| expand(&pattern.replacen('*', &name, 1), docs))
                        .collect()
                }
                for path in expand(key.path, &documents) {
                    rows.push(row(path, key, docs, ConfigRowKind::Scalar));
                }
            }
            _ => rows.push(row(
                key.path.into(),
                key,
                docs,
                ConfigRowKind::for_leaf(key),
            )),
        }
    }
    rows
}

fn scope_file_targets(rows: &mut [ConfigFieldRow], session: &Session) {
    let global = global_config_path(session.env()).ok();
    let repo = repo_config_path(session.git_root());
    for row in rows
        .iter_mut()
        .filter(|r| r.meta.disposition == ConfigDisposition::FileOnly)
    {
        if !session.is_git_repo() {
            row.meta.file_target = global.as_ref().map(|p| ConfigFileTarget {
                path: p.display().to_string(),
                json_key: row.field.clone(),
            });
            row.meta.help = global.as_ref().map(|p| format!("No repository scope is available here. Edit JSON key {} in the global config file {}.", row.field, p.display()));
            continue;
        }
        row.meta.file_target = Some(ConfigFileTarget {
            path: repo.display().to_string(),
            json_key: row.field.clone(),
        });
        row.meta.help = global.as_ref().map(|p| format!("Repository scope: {}. Global scope: {}. Edit JSON key {} in the selected scope's file.", repo.display(), p.display(), row.field));
    }
}

/// What `config show` and `config get` say about the host ports: which
/// runtime enforces them, and every layer that uses the deprecated key.
/// Empty when no list is set.
fn host_ports_notes(config: &crate::data::config::EffectiveConfig) -> Vec<String> {
    let mut notes = Vec::new();
    if config.source_of(host_access::HOST_PORTS_KEY) != Layer::Default {
        notes.push(host_access::HOST_PORTS_ENFORCEMENT.to_string());
    }
    notes.extend(config.layers().deprecated_host_ports());
    notes
}

/// The rows of the session's merged config.
fn session_rows(session: &Session) -> Vec<ConfigFieldRow> {
    let config = session.effective_config();
    let layers = config.layers();
    let (global, repo) = (layers.global.to_value(), layers.repo.to_value());
    let project = layers.project.as_ref().map(|p| p.file.to_value());
    let effective = config.masked_value();
    let source = |path: &str| config.source_of(path);
    let mut rows = collect_config_rows(&ConfigDocs {
        project: project.as_ref(),
        global: &global,
        repo: &repo,
        effective: &effective,
        source: &source,
    });
    scope_file_targets(&mut rows, session);
    if let Some(backend) = rows.iter_mut().find(|row| row.field == "tui.backend") {
        backend.effective_value = Some(
            match config.tui_backend() {
                crate::data::config::tui::TuiBackend::Auto => "auto",
                crate::data::config::tui::TuiBackend::Daemon => "daemon",
                crate::data::config::tui::TuiBackend::Builtin => "builtin",
            }
            .into(),
        );
        backend.source = config.source_of("tui.backend");
    }
    rows
}

/// A key (or a whole named map entry, for `unset`) resolved to the row whose
/// scope decides the file.
fn resolve_for_edit(path: &str, allow_map_entry: bool) -> Result<&'static ConfigKey, CommandError> {
    match fields::resolve(path) {
        Ok(resolved) if resolved.key.scope == KeyScope::ProjectMeta => {
            Err(key_error(KeyError::Scope {
                path: path.into(),
                allowed: "typed project operations",
                found: "config set/unset",
            }))
        }
        Ok(resolved) => Ok(resolved.key),
        Err(error @ KeyError::Unknown { .. }) if allow_map_entry => {
            // `unset workServers.foo` names a whole map entry.
            let pattern = fields::pattern_of(path).ok_or_else(|| key_error(error.clone()))?;
            if !pattern.ends_with('*') {
                return Err(key_error(error));
            }
            let prefix = format!("{pattern}.");
            CONFIG_KEYS
                .iter()
                .find(|k| k.path.starts_with(&prefix))
                .ok_or_else(|| key_error(error))
        }
        Err(error) => Err(key_error(error)),
    }
}

/// Which file a `config set` / `unset` writes, and where it is.
fn target_file(
    session: &Session,
    key: &ConfigKey,
    path: &str,
    target: &ConfigTarget,
) -> Result<(FileKind, PathBuf), CommandError> {
    let kind = match target {
        ConfigTarget::Global => FileKind::Global,
        ConfigTarget::Project(_) => FileKind::Project,
        ConfigTarget::Repo if !session.is_git_repo() => {
            return Err(CommandError::Other(
                "--repo needs a Git repository; run it inside one or use --global".into(),
            ))
        }
        ConfigTarget::Repo => FileKind::Repo,
        ConfigTarget::Task(_) => FileKind::Task,
        ConfigTarget::Auto if key.scope == KeyScope::Global || !session.is_git_repo() => {
            FileKind::Global
        }
        // A project-owned tab ignores the repository layer: writing there
        // would report success for a setting that never applies (behaviour
        // review F12).
        ConfigTarget::Auto
            if session
                .project()
                .is_some_and(|p| p.setup_source == crate::data::project::SetupSource::Project) =>
        {
            let name = session
                .project()
                .map(|p| shell_quote(p.name.as_str()))
                .unwrap_or_default();
            return Err(CommandError::Other(format!(
                "this session uses project-owned setup, so repository settings are ignored; \
                 save with --project {name} (or --global)"
            )));
        }
        ConfigTarget::Auto => FileKind::Repo,
    };
    if !kind.admits(key.scope) {
        return Err(key_error(KeyError::Scope {
            path: path.to_string(),
            allowed: key.scope.allowed_files(),
            found: kind.as_str(),
        }));
    }
    let file = match (kind, target) {
        (FileKind::Global, _) => global_config_path(session.env())?,
        (FileKind::Project, ConfigTarget::Project(name)) => {
            crate::data::project::ProjectStore::from_env(session.env())?
                .find_by_name(name)
                .map_err(crate::data::error::DataError::from)?
                .config_path
        }
        (FileKind::Task, ConfigTarget::Task(name)) => {
            let squad = crate::data::fs::squad_paths::SquadPaths::from_env(session.env())?;
            let file = crate::data::config::file::task_config_path(&squad, name)?;
            if !file.parent().is_some_and(std::path::Path::exists) {
                return Err(CommandError::Other(format!("no squad task named `{name}`")));
            }
            file
        }
        _ => repo_config_path(session.git_root()),
    };
    Ok((kind, file))
}

/// Validate and write (or, with `raw = None`, remove) one key. Returns the
/// file kind and path written.
fn write_key(
    session: &Session,
    path: &str,
    raw: Option<&str>,
    target: &ConfigTarget,
) -> Result<(FileKind, PathBuf, &'static ConfigKey), CommandError> {
    let key = resolve_for_edit(path, raw.is_none())?;
    let value = match raw {
        Some(raw) => Some(fields::parse_input(key, raw).map_err(key_error)?),
        None => None,
    };
    write_value(session, path, key, value, target)
}

/// All editor encodings converge on the normal typed, full-document writer.
fn write_value(
    session: &Session,
    path: &str,
    key: &'static ConfigKey,
    value: Option<serde_json::Value>,
    target: &ConfigTarget,
) -> Result<(FileKind, PathBuf, &'static ConfigKey), CommandError> {
    let (kind, file) = target_file(session, key, path, target)?;
    if let ConfigTarget::Project(name) = target {
        let store = crate::data::project::ProjectStore::from_env(session.env())?;
        let record = store
            .find_by_name(name)
            .map_err(crate::data::error::DataError::from)?;
        store
            .update_settings(record.metadata.id, &record.revision, &mut |doc| {
                match &value {
                    Some(value) if !value.is_null() => set_config_field(doc, path, value.clone()),
                    _ => remove_config_field(doc, path),
                };
                Ok(())
            })
            .map_err(crate::data::error::DataError::from)?;
        return Ok((kind, file, key));
    }
    let mut doc = ConfigFile::load(&file, kind)?.to_value();
    let before = doc.clone();
    match value {
        Some(value) if !value.is_null() => set_config_field(&mut doc, path, value),
        // `set key null` and `unset key` both remove the key from the file.
        _ => {
            remove_config_field(&mut doc, path);
        }
    }
    let candidate = ConfigFile::from_value(doc, kind)?;
    // Reject merged limits and cross-layer name collisions before publishing,
    // so a failed edit can reopen with its original structured input.
    let mut layers = session.effective_config().layers().clone();
    match kind {
        FileKind::Global => layers.global = candidate.clone(),
        FileKind::Repo => layers.repo = candidate.clone(),
        FileKind::Task => layers.task = Some(candidate.clone()),
        FileKind::Project => unreachable!("project writes use the store"),
    }
    if kind == FileKind::Repo {
        for policy in &mut layers.mounted_repos {
            if policy.root == session.git_root() {
                policy.file = candidate.clone();
            }
        }
    }
    layers.refresh_env(session.env())?;
    validate_introduced_map_names(&layers, &before, &candidate.to_value())?;
    crate::data::config::EffectiveConfig::resolve(
        layers,
        session.flags().clone(),
        session.env().clone(),
    )?;
    candidate.save(&file, kind)?;
    Ok((kind, file, key))
}

fn write_editor_edit(
    session: &Session,
    edit: &ConfigEditRequest,
    target: &ConfigTarget,
) -> Result<(), CommandError> {
    match &edit.value {
        ConfigEditValue::Raw(raw) => {
            // An editor never reparses text into an additive list: commas can
            // occur inside one entry. Only an explicit JSON array is lossless.
            if let Ok(resolved) = fields::resolve(&edit.field) {
                if fields::key_shape(resolved.key) == fields::KeyShape::List {
                    return match fields::parse_editor_input(resolved.key, raw) {
                        Ok(fields::ParsedEdit::Set(value)) if raw.trim_start().starts_with('[') => {
                            write_value(session, &edit.field, resolved.key, Some(value), target)
                                .map(|_| ())
                        }
                        Err(e) => Err(key_error(e)),
                        _ => Err(key_error(KeyError::Value {
                            path: edit.field.clone(),
                            reason: "edit additive list entries one at a time, or send the whole list as a JSON array of strings; text is never split on commas".into(),
                        })),
                    };
                }
            }
            write_key(session, &edit.field, Some(raw), target).map(|_| ())
        }
        ConfigEditValue::Unset => write_key(session, &edit.field, None, target).map(|_| ()),
        ConfigEditValue::List(list) => {
            let key = resolve_for_edit(&edit.field, false)?;
            let value = fields::string_list_value(key, &list.items).map_err(key_error)?;
            write_value(session, &edit.field, key, Some(value), target).map(|_| ())
        }
    }
}

/// Whole-map replacement may keep spelling variants (`my-agent` in one layer,
/// `my_agent` in another) apart, so existing variants stay valid. A name a
/// write *introduces* into a layer must not collide with a name in any layer,
/// using the shared schema rule.
pub(crate) fn validate_introduced_map_names(
    layers: &crate::data::config::ConfigLayers,
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> Result<(), CommandError> {
    let mut docs = vec![layers.global.to_value(), layers.repo.to_value()];
    docs.extend(layers.project.as_ref().map(|p| p.file.to_value()));
    docs.extend(layers.task.as_ref().map(ConfigFile::to_value));
    for overrides in [&layers.env, &layers.set] {
        let mut doc = serde_json::json!({});
        for (path, value) in overrides.iter() {
            set_config_field(&mut doc, path, value.clone());
        }
        docs.push(doc);
    }
    docs.push(after.clone());
    let docs: Vec<_> = docs.iter().collect();
    for key in CONFIG_KEYS
        .iter()
        .filter(|k| fields::key_shape(k) == fields::KeyShape::MapMember)
    {
        let header = fields::header_path(key).expect("map header");
        let existing = names_at(&[before], header);
        let names = names_at(&docs, header);
        for name in names_at(&[after], header)
            .iter()
            .filter(|name| !existing.contains(name))
        {
            let others: Vec<_> = names.iter().filter(|other| *other != name).collect();
            fields::check_map_member(header, name, &others).map_err(key_error)?;
        }
    }
    Ok(())
}

fn unlinked_work_server(path: &str) -> Option<&str> {
    let mut parts = path.split('.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("workServers"), Some(name), None) if !name.is_empty() => Some(name),
        _ => None,
    }
}

fn reopen(session: &Session) -> Result<Session, CommandError> {
    if let Some(project) = &session.effective_config().layers().project {
        return project_view(session, &project.project_id.to_string());
    }
    let opts = crate::data::session::SessionOpenOptions {
        env: Some(session.env().clone()),
        ..Default::default()
    };
    let mut reopened = if session.is_git_repo() {
        Session::open_at_git_root(
            session.working_dir().to_path_buf(),
            session.git_root().to_path_buf(),
            opts,
        )
    } else {
        Session::open_at_directory_root(session.git_root().to_path_buf(), opts)
    }
    .map_err(CommandError::from)?;
    // Keep this invocation's `--set` layer.
    reopened.add_overrides(session.effective_config().layers().set.clone())?;
    Ok(reopened)
}

fn project_view(session: &Session, name: &str) -> Result<Session, CommandError> {
    use crate::data::project::{BindingSource, ProjectStore};
    let store = ProjectStore::from_env(session.env())?;
    let record = match name.parse() {
        Ok(id) => store.find(id),
        Err(_) => store.find_by_name(name),
    }
    .map_err(crate::data::error::DataError::from)?;
    // Unapproved metadata may name roots an agent wrote: never read the
    // repository configuration of bindings that were not approved.
    if record.status != crate::data::project::ProjectStatus::Ready {
        return Err(CommandError::ProjectNeedsApproval {
            name: record.metadata.name.to_string(),
        });
    }
    let mut repos = Vec::new();
    let mut primary = None;
    for binding in &record.metadata.repos {
        match &binding.source {
            BindingSource::Local { root } => {
                repos.push((binding.id, binding.slug.clone(), root.clone()));
                if binding.id == record.metadata.primary_repo_id {
                    primary = Some(root.clone());
                }
            }
            BindingSource::Remote { .. } => {
                return Err(CommandError::Other(
                    "project config inspection requires target-resolved remote bindings".into(),
                ))
            }
        }
    }
    let source = crate::data::config::ProjectConfigSource {
        record: &record,
        repos,
    };
    let previous = session.effective_config();
    let mut layers = crate::data::config::ConfigLayers::load_with_project(
        session.env(),
        primary.as_deref(),
        Some(&source),
        previous.layers().set.clone(),
    )?;
    layers.task = previous.layers().task.clone();
    layers.refresh_env(session.env())?;
    let config = crate::data::config::EffectiveConfig::resolve(
        layers,
        session.flags().clone(),
        session.env().clone(),
    )?;
    let mut view = session.clone();
    view.replace_config(config)?;
    Ok(view)
}

// ─── WI 0118: the project editor's config section ───────────────────────────

/// Resolve against this record's bindings. Callers must authorize any proposed
/// binding set before calling; this function never consults an active TUI tab.
pub(crate) fn resolve_project_config(
    env: &crate::data::config::env::EnvSnapshot,
    record: &crate::data::project::ProjectRecord,
) -> Result<crate::data::config::EffectiveConfig, CommandError> {
    use crate::data::project::{BindingSource, ProjectStatus};
    if record.status != ProjectStatus::Ready {
        return Err(CommandError::ProjectNeedsApproval {
            name: record.metadata.name.to_string(),
        });
    }
    let mut repos = Vec::new();
    let mut primary = None;
    for binding in &record.metadata.repos {
        let BindingSource::Local { root } = &binding.source else {
            return Err(CommandError::Other(
                "project config inspection requires target-resolved remote bindings".into(),
            ));
        };
        repos.push((binding.id, binding.slug.clone(), root.clone()));
        if binding.id == record.metadata.primary_repo_id {
            primary = Some(root.clone());
        }
    }
    let source = crate::data::config::ProjectConfigSource { record, repos };
    let mut layers = crate::data::config::ConfigLayers::load_with_project(
        env,
        primary.as_deref(),
        Some(&source),
        Default::default(),
    )?;
    layers.refresh_env(env)?;
    Ok(crate::data::config::EffectiveConfig::resolve(
        layers,
        Default::default(),
        env.clone(),
    )?)
}

/// Project applicability is a presentation policy, not a new file-scope rule.
fn project_disposition(
    key: &ConfigKey,
    row: &ConfigFieldRow,
    record: &crate::data::project::ProjectRecord,
) -> ConfigRowMeta {
    use crate::data::project::{BindingSource, SetupSource};
    let mut meta = row.meta.clone();
    let stored = config_field_json(&record.settings.to_value(), &row.field).is_some();
    // A stored map header can be removed as a whole so the project inherits
    // again; an empty local map is otherwise still a whole-map override.
    meta.capabilities.remove_override = stored && key.kind != ValueKind::Object;
    let primary = record
        .metadata
        .binding(record.metadata.primary_repo_id)
        .and_then(|b| match &b.source {
            BindingSource::Local { root } => Some(root.display().to_string()),
            _ => None,
        })
        .unwrap_or_else(|| "the primary repository root".into());
    if key.kind == ValueKind::Object || meta.disposition == ConfigDisposition::FileOnly {
        meta.capabilities = Default::default();
        meta.file_target = Some(ConfigFileTarget {
            path: record.config_path.display().to_string(),
            json_key: row.field.clone(),
        });
    }
    if row.field == "tui.backend"
        || row.field == "tui.integrations"
        || row.field.starts_with("tui.integrations.")
    {
        meta.disposition = ConfigDisposition::Restricted;
        meta.capabilities.set = false;
        meta.capabilities.add_member = false;
        meta.reason = Some(if row.field == "tui.backend" {
            "Process/startup configuration: selecting a project does not switch the running backend. Select the backend in launch configuration (global config, environment or flag)."
        } else {
            "Process configuration: integrations are detected when the TUI/process connects; selecting a project does not activate integrations per project. There are currently no compiled-in integrations."
        }.into());
    }
    if row.field == "skills.setupDir" {
        meta.context_dependent = true;
        if record.metadata.setup_source == SetupSource::Project {
            meta.disposition = ConfigDisposition::IgnoredForSetup;
            meta.capabilities.set = false;
            meta.reason = Some("Ignored with project-owned setup; a stored override is preserved until you remove it.".into());
        } else {
            meta.help = Some(format!(
                "Relative paths use the primary repository root: {primary}."
            ));
        }
    }
    if row.field == "runtime.dockerfile" {
        meta.context_dependent = true;
        meta.help = Some(if record.metadata.setup_source == SetupSource::Project {
            format!("A project-supplied relative path resolves from the project folder {}. The effective Dockerfile must remain inside that setup root; an absolute path inside it is accepted.", record.dir.display())
        } else {
            format!("A project-supplied relative path resolves from the project folder {}. The effective Dockerfile must be inside the primary repository root {primary}; an absolute path inside it is accepted. Prefer the primary repository's .awman/config.json for this setting.", record.dir.display())
        });
    }
    if row.field.starts_with("workItems.") {
        meta.context_dependent = true;
        meta.help = Some(format!("In both setup modes the project work-item value overrides the primary repository value; task, environment and explicit overrides remain higher. Relative workItems.dir and workItems.template paths use the primary repository root: {primary}."));
    } else if stored
        && key.merge != fields::Merge::Concat
        && key.kind != ValueKind::Object
        && matches!(
            row.source,
            Layer::Repo | Layer::Task | Layer::Env | Layer::Set
        )
    {
        let shadow = format!(
            "The saved project override is shadowed by the {} layer in the saved effective view.",
            row.source.as_str()
        );
        meta.help = Some(match meta.help.take() {
            Some(help) => format!("{help} {shadow}"),
            None => shadow,
        });
    }
    meta
}

/// Typed settings for the approved record, including empty collection headers.
pub fn project_config_entries(
    env: &crate::data::config::env::EnvSnapshot,
    record: &crate::data::project::ProjectRecord,
) -> Result<Vec<crate::data::project::ProjectConfigEntry>, CommandError> {
    let config = resolve_project_config(env, record)?;
    let layers = config.layers();
    let (global, repo) = (layers.global.to_value(), layers.repo.to_value());
    let project = layers.project.as_ref().map(|p| p.file.to_value());
    let effective = config.masked_value();
    let source = |path: &str| config.source_of(path);
    let rows = collect_config_rows(&ConfigDocs {
        project: project.as_ref(),
        global: &global,
        repo: &repo,
        effective: &effective,
        source: &source,
    });
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let path = if matches!(row.shape, ConfigRowKind::ListEntry) {
                row.meta.collection.as_deref()?
            } else {
                &row.field
            };
            let key = fields::resolve(path)
                .ok()
                .map(|r| r.key)
                .or_else(|| fields::resolve_header(path).map(|r| r.key))?;
            if !fields::is_project_setting(key) {
                return None;
            }
            // Project lists expose only project-file positions; inherited entries
            // stay in the header's effective view and cannot be removed here.
            if matches!(row.shape, ConfigRowKind::ListEntry) && row.typed.project.is_none() {
                return None;
            }
            let meta = project_disposition(key, &row, record);
            Some(crate::data::project::ProjectConfigEntry {
                key: row.field,
                project_value: row.typed.project,
                effective_value: row.typed.effective,
                provenance: row.source.as_str().into(),
                settable: meta.capabilities.set,
                shape: row.shape,
                meta,
            })
        })
        .collect())
}

/// Apply ordinary project-config changes to a project document. Returns
/// one `(key, code, message)` per refused change; `project.*` metadata and
/// keys the project layer may not hold are refused. `project` names the
/// project in suggested commands. The caller validates the whole resulting
/// document afterwards.
pub fn apply_project_config_changes(
    project: &crate::data::project::ProjectName,
    doc: &mut serde_json::Value,
    changes: &[crate::data::project::CandidateConfigChange],
) -> Vec<(String, ProjectErrorCode, String)> {
    use crate::data::project::CandidateConfigChange;
    let quoted = shell_quote(project.as_str());
    let mut refused = vec![];
    // Whole-map removals apply first, so a draft that removes a project map
    // override and adds members ends with exactly those members, whatever
    // order the draft listed them in.
    let map_removal = |change: &&CandidateConfigChange| {
        matches!(change, CandidateConfigChange::Unset { .. })
            && fields::resolve_header(change.key())
                .is_some_and(|h| h.shape == fields::KeyShape::MapMember)
    };
    let ordered = changes
        .iter()
        .filter(map_removal)
        .chain(changes.iter().filter(|c| !map_removal(c)));
    for change in ordered {
        let path = change.key();
        if path == "project" || path.starts_with("project.") {
            refused.push((
                path.to_string(),
                ProjectErrorCode::ProjectConfigMetadata,
                format!("project metadata cannot be changed as a setting; run `awman project edit {quoted}` to change the name, repositories, primary or setup source"),
            ));
            continue;
        }
        // Removing a whole named map (`agents.flags`) returns the project to
        // inheritance. Headers are never settable leaves, so only `Unset`.
        if let CandidateConfigChange::Unset { .. } = change {
            if let Some(header) = fields::resolve_header(path).filter(|h| {
                h.shape == fields::KeyShape::MapMember && fields::is_project_setting(h.key)
            }) {
                remove_config_field(doc, &header.path);
                continue;
            }
        }
        let key =
            match resolve_for_edit(path, matches!(change, CandidateConfigChange::Unset { .. })) {
                Ok(key) => key,
                Err(e) => {
                    refused.push((
                        path.to_string(),
                        ProjectErrorCode::ProjectConfigKeyInvalid,
                        format!(
                        "{e}; run `awman config show --project {quoted}` to see the supported keys"
                    ),
                    ));
                    continue;
                }
            };
        if key.kind == ValueKind::Object {
            refused.push((
                path.to_string(),
                ProjectErrorCode::ProjectConfigScope,
                format!(
                    "{path} is a group of settings; choose an individual setting within this group"
                ),
            ));
            continue;
        }
        if !FileKind::Project.admits(key.scope) {
            refused.push((
                path.to_string(),
                ProjectErrorCode::ProjectConfigScope,
                format!(
                    "{path} cannot be set for a project; remove it from this draft and set it in an allowed configuration layer instead (allowed in: {})",
                    key.scope.allowed_files()
                ),
            ));
            continue;
        }
        match change {
            CandidateConfigChange::Unset { .. } => remove_config_field(doc, path),
            CandidateConfigChange::Set { value, .. } => {
                let parsed = match value {
                    serde_json::Value::String(_) if fields::key_shape(key) == fields::KeyShape::List => Err(KeyError::Value {
                        path: path.into(),
                        reason: "send a typed JSON array at the parent list key; edit one entry as one string, without comma splitting".into(),
                    }),
                    serde_json::Value::String(raw) => fields::parse_input(key, raw),
                    other => fields::validate_value(key, other).and_then(|()| {
                        if key.kind == ValueKind::StringList && !other.is_null() {
                            let items = crate::data::config::show::list_items(Some(other))
                                .expect("validated string list");
                            fields::string_list_value(key, &items)
                        } else { Ok(other.clone()) }
                    }),
                };
                match parsed {
                    Ok(value) if value.is_null() => remove_config_field(doc, path),
                    Ok(value) => set_config_field(doc, path, value),
                    Err(e) => refused.push((
                        path.to_string(),
                        ProjectErrorCode::ProjectConfigValueInvalid,
                        format!("{e}; correct the value for {path}, or remove this project override to inherit its value"),
                    )),
                }
            }
        }
    }
    refused
}

fn scope_name(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Project => "project",
        FileKind::Global => "global",
        FileKind::Repo => "repo",
        FileKind::Task => "task",
    }
}

#[async_trait]
impl Command for ConfigCommand {
    type Frontend = Box<dyn ConfigCommandFrontend>;
    type Outcome = ConfigOutcome;

    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        // Security review M5: reading or writing a project by name is a
        // local-owner action; an API-admitted session may
        // only use the project it was admitted to (through its own tab).
        let targets_project = self.project_name.is_some()
            || matches!(
                &self.sub,
                ConfigSubcommand::Set(ConfigSetFlags {
                    target: ConfigTarget::Project(_),
                    ..
                }) | ConfigSubcommand::Unset(ConfigUnsetFlags {
                    target: ConfigTarget::Project(_),
                    ..
                })
            );
        if targets_project && !self.project_local_owner {
            return Err(CommandError::ProjectBindingUnauthorized {
                slug: self.project_name.clone().unwrap_or_default(),
                reason: "only the local owner can read or change a project's configuration by name"
                    .into(),
            });
        }
        let session = match &self.project_name {
            Some(name) => project_view(&self.session, name)?,
            None => self.session,
        };
        let reloader = self.reloader;
        let outcome = match self.sub {
            ConfigSubcommand::Show(_) => {
                let mut session = session;
                let mut rejected: Option<ConfigEditRejection> = None;
                loop {
                    let rows = session_rows(&session);
                    match frontend.present_config_table(&rows, rejected.take().as_ref())? {
                        None => {
                            break ConfigOutcome::Show(ConfigShowOutcome {
                                setup_source: session.effective_config().setup_source(),
                                project_file: session
                                    .effective_config()
                                    .layers()
                                    .project
                                    .as_ref()
                                    .map(|p| p.path.display().to_string()),
                                rows,
                                resolved_backend: resolved_backend(&session).await,
                                notes: {
                                    let mut notes = vec![RUNTIME_MATURITY_NOTE.to_string()];
                                    notes.extend(host_ports_notes(&session.effective_config()));
                                    if let Some(source) = session.effective_config().setup_source()
                                    {
                                        notes.push(format!("setup source: {}", source.as_str()));
                                    }
                                    notes
                                },
                            })
                        }
                        Some(edit) => {
                            let target = if edit.global {
                                ConfigTarget::Global
                            } else {
                                ConfigTarget::Auto
                            };
                            let written = write_editor_edit(&session, &edit, &target);
                            match written {
                                Ok(()) => session = reopen(&session)?,
                                Err(error) => {
                                    let reason = error.to_string();
                                    frontend.write_message(UserMessage {
                                        level: MessageLevel::Warning,
                                        text: format!("Config edit not saved: {reason}"),
                                    });
                                    rejected = Some(ConfigEditRejection {
                                        edit: edit.value.clone(),
                                        field: edit.field,
                                        value: edit.value.describe(),
                                        global: edit.global,
                                        reason,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            ConfigSubcommand::Get(f) => {
                let key = fields::resolve(&f.field).map_err(key_error)?.key;
                let config = session.effective_config();
                let layers = config.layers();
                let (global, repo) = (layers.global.to_value(), layers.repo.to_value());
                let effective = config.masked_value();
                ConfigOutcome::Get(ConfigGetOutcome {
                    project_value: layers
                        .project
                        .as_ref()
                        .and_then(|p| display(&p.file.to_value(), &f.field, key)),
                    setup_source: config.setup_source(),
                    source_file: if config.source_of(&f.field) == Layer::Project {
                        layers
                            .project
                            .as_ref()
                            .map(|p| p.path.display().to_string())
                    } else {
                        None
                    },
                    global_value: display(&global, &f.field, key),
                    repo_value: display(&repo, &f.field, key),
                    effective_value: config_field_value(&effective, &f.field),
                    source: config.source_of(&f.field),
                    type_name: key.kind.describe(),
                    notes: if matches!(
                        key.path,
                        host_access::HOST_PORTS_KEY | host_access::DEPRECATED_HOST_PORTS_KEY
                    ) {
                        host_ports_notes(&config)
                    } else {
                        Vec::new()
                    },
                    field: f.field,
                })
            }
            ConfigSubcommand::Set(f) => {
                let (kind, file, key) = write_key(&session, &f.field, Some(&f.value), &f.target)?;
                let live = if kind == FileKind::Project {
                    LiveApply::NextStart
                } else {
                    live::apply(reloader.as_ref(), &session, key, &f.field)
                };
                ConfigOutcome::Set(ConfigSetOutcome {
                    value: Some(if key.sensitive {
                        mask(&f.value)
                    } else {
                        f.value
                    }),
                    field: f.field,
                    scope: scope_name(kind).into(),
                    path: file.display().to_string(),
                    live,
                })
            }
            ConfigSubcommand::Unset(f) => {
                let (kind, file, key) = write_key(&session, &f.field, None, &f.target)?;
                let live = live::apply(reloader.as_ref(), &session, key, &f.field);
                if let Some(name) = unlinked_work_server(&f.field) {
                    // The daemon has reloaded (it stopped claiming for this
                    // server); the token goes now, or after the last lease.
                    let disposition =
                        work_server_unlink::dispose_token(reloader.as_ref(), &session, name)?;
                    if let Some(text) = work_server_unlink::deferred_message(name, &disposition) {
                        frontend.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text,
                        });
                    }
                }
                ConfigOutcome::Unset(ConfigSetOutcome {
                    value: None,
                    field: f.field,
                    scope: scope_name(kind).into(),
                    path: file.display().to_string(),
                    live,
                })
            }
        };
        Ok(outcome)
    }
}

/// Describe the backend that is available to this invocation. This is a
/// read-only probe: config show never starts or enables a daemon.
async fn resolved_backend(session: &Session) -> String {
    use crate::command::engine_handoff::{self, BackendSelection, EngineEnable};
    use crate::data::config::tui::TuiBackend;

    let config = session.effective_config();
    if config.tui_backend() == TuiBackend::Builtin {
        return engine_handoff::describe(&BackendSelection::Builtin);
    }
    let Ok(Some(client)) = super::daemon::client::DaemonClient::discover(session.env()) else {
        return if config.tui_backend() == TuiBackend::Daemon {
            "backend: daemon (unavailable)".into()
        } else {
            engine_handoff::describe(&BackendSelection::Builtin)
        };
    };
    let Ok(status) = client
        .call_as::<crate::command::daemon_api::core::StatusResponse>(
            &super::daemon::actions::Request::get("/v1/status"),
        )
        .await
    else {
        return "backend: daemon (unavailable)".into();
    };
    let Some(engine) = status.features.get("engine") else {
        return "backend: daemon (engine off)".into();
    };
    use crate::command::daemon_api::FeatureState;
    if matches!(engine.state, FeatureState::Off | FeatureState::Draining) {
        return format!(
            "backend: daemon (engine {})",
            match engine.state {
                FeatureState::Off => "off",
                FeatureState::Draining => "draining",
                _ => unreachable!(),
            }
        );
    }
    let Ok(paths) = crate::data::fs::DataPaths::from_env(session.env()) else {
        return "backend: daemon (unavailable)".into();
    };
    let Ok(Some(endpoint)) = crate::engine::remote::local::discover(&paths.daemon()) else {
        return "backend: daemon (unavailable)".into();
    };
    let persistent = engine.state != FeatureState::Ephemeral;
    let selection = BackendSelection::Daemon {
        pid: endpoint.pid,
        endpoint,
        enabled: if persistent {
            EngineEnable::AlreadyOn
        } else {
            EngineEnable::Ephemeral
        },
        persistent,
        integrations: Vec::new(),
    };
    engine_handoff::describe(&selection)
}

#[cfg(test)]
mod project_authority_tests {
    use super::*;

    #[test]
    fn object_hints_outside_a_repository_name_the_global_file() {
        let sandbox = awman_test_support::TestSandbox::named(
            "command::config::object_hints_outside_a_repository_name_the_global_file",
        );
        let env = crate::data::config::EnvSnapshot::with_overrides([
            ("HOME", sandbox.home().to_string_lossy().as_ref()),
            (
                "AWMAN_HOME",
                sandbox.awman_home().to_string_lossy().as_ref(),
            ),
        ]);
        let session = Session::open_at_directory_root(
            sandbox.work(),
            crate::data::session::SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let global = global_config_path(&env).unwrap().display().to_string();
        let rows = session_rows(&session);
        let object = rows
            .iter()
            .find(|r| r.field == "runtime.builtin.images")
            .unwrap();
        assert_eq!(object.meta.file_target.as_ref().unwrap().path, global);
        assert!(object
            .meta
            .help
            .as_ref()
            .unwrap()
            .contains("No repository scope"));
        assert!(!object.meta.capabilities.any());
    }

    struct NoFrontend;
    impl UserMessageSink for NoFrontend {
        fn write_message(&mut self, _: crate::data::message::UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    impl ConfigCommandFrontend for NoFrontend {
        fn present_config_table(
            &mut self,
            _: &[ConfigFieldRow],
            _: Option<&ConfigEditRejection>,
        ) -> Result<Option<ConfigEditRequest>, CommandError> {
            Ok(None)
        }
    }

    /// Security review M5: without the local owner's project authority (an
    /// API-admitted session), `config set/unset --project`
    /// is refused before any project is looked up or written.
    #[tokio::test]
    async fn project_targets_require_the_local_owner() {
        let sandbox = awman_test_support::TestSandbox::named(
            "command::config::project_targets_require_the_local_owner",
        );
        let env = crate::data::config::EnvSnapshot::with_overrides([
            ("HOME", sandbox.home().to_string_lossy().as_ref()),
            (
                "AWMAN_HOME",
                sandbox.awman_home().to_string_lossy().as_ref(),
            ),
        ]);
        let session = Session::open_at_directory_root(
            sandbox.work(),
            crate::data::session::SessionOpenOptions {
                env: Some(env),
                ..Default::default()
            },
        )
        .unwrap();
        for sub in [
            ConfigSubcommand::Set(ConfigSetFlags {
                field: "agents.default".into(),
                value: "codex".into(),
                target: ConfigTarget::Project("Payments".into()),
            }),
            ConfigSubcommand::Unset(ConfigUnsetFlags {
                field: "agents.default".into(),
                target: ConfigTarget::Project("Payments".into()),
            }),
        ] {
            let error = ConfigCommand::new(sub, session.clone())
                .run_with_frontend(Box::new(NoFrontend))
                .await
                .unwrap_err();
            assert!(
                matches!(error, CommandError::ProjectBindingUnauthorized { .. }),
                "{error:?}"
            );
        }
        sandbox.finish();
    }
}
