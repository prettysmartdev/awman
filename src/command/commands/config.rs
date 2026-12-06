//! `ConfigCommand` — `awman config [show] | get | set | unset`.
//!
//! Every key, its type, scope, sensitivity and whether a running daemon
//! applies it live come from the key table (`data::config::fields`). Old keys
//! are unknown keys; the key table's moved-to hint says where they went.
//!
//! - `show`: one row per key in table order (map entries under their map's
//!   header), with the global, repo and effective value, the layer the
//!   effective value comes from, and the type; sensitive values masked. Then
//!   a read-only `state` section naming the per-repo `state.json`.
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
use crate::data::config::config_json::{config_field_value, remove_config_field, set_config_field};
use crate::data::config::effective::{mask, Layer};
use crate::data::config::fields::{self, ConfigKey, KeyError, KeyScope, ValueKind, CONFIG_KEYS};
use crate::data::config::file::{global_config_path, repo_config_path, ConfigFile, FileKind};
use crate::data::config::state::RepoState;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::Session;

pub use live::{DaemonReloader, LiveApply, LocalDaemons, ReloadReply, RunningDaemon};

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

/// The per-repo state `config show` prints under its own heading. It is
/// state, not config: nothing here can be set with `config set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigStateSection {
    /// The `state.json` file the values come from.
    pub path: String,
    #[serde(rename = "autoAgentAuthAccepted")]
    pub auto_agent_auth_accepted: Option<bool>,
}

/// `runtime.kind` maturity, stated by `config show` (never in the value).
pub const RUNTIME_MATURITY_NOTE: &str =
    "runtime.kind: docker and apple are stable; builtin and sbx are experimental.";

#[derive(Debug, Clone, Serialize)]
pub struct ConfigShowOutcome {
    #[serde(rename = "setupSource")]
    pub setup_source: Option<crate::data::project::SetupSource>,
    pub project_file: Option<String>,
    pub rows: Vec<ConfigFieldRow>,
    /// `None` outside a Git repository (state is per repository).
    pub state: Option<ConfigStateSection>,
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
        ValueKind::StringList | ValueKind::IntList => "comma-separated list".into(),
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
    let (global_writable, repo_writable) = writability(key);
    ConfigFieldRow {
        project_value: docs.project.and_then(|doc| display(doc, &path, key)),
        project_writable: key.kind != ValueKind::Object
            && FileKind::Project.admits(key.scope)
            && key.scope != KeyScope::ProjectMeta,
        global_value: display(docs.global, &path, key),
        repo_value: display(docs.repo, &path, key),
        task_value: None,
        // `effective` is already masked (`EffectiveConfig::masked_value`).
        effective_value: config_field_value(docs.effective, &path),
        source: (docs.source)(&path),
        type_name: key.kind.describe(),
        kind: ConfigFieldKind::of(key.kind),
        sensitive: key.sensitive,
        read_only: key.kind == ValueKind::Object,
        global_writable,
        repo_writable,
        value_hint: value_hint(key),
        shape,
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

/// One row per key, in key-table order. A map whose members are leaves
/// (`agents.flags.*`) gets a header row and one row per name present in any
/// file; a map of objects (`workServers.*.url`) gets one row per name and leaf.
pub fn collect_config_rows(docs: &ConfigDocs<'_>) -> Vec<ConfigFieldRow> {
    let mut rows = Vec::new();
    for key in CONFIG_KEYS {
        // The enclosing StringMap row displays these values. The leaf row
        // gives `config set workServers.x.labels.pool value` a scalar type.
        if key.scope == KeyScope::ProjectMeta || key.path == "workServers.*.labels.*" {
            continue;
        }
        let Some(star) = key.path.find('*') else {
            rows.push(row(key.path.to_string(), key, docs, ConfigRowKind::Scalar));
            continue;
        };
        let map_path = key.path[..star].trim_end_matches('.');
        let mut documents = vec![docs.global];
        documents.extend(docs.project);
        documents.extend([docs.repo, docs.effective]);
        let names = names_at(&documents, map_path);
        if key.path.ends_with(".*") {
            let prefix: &'static str = &key.path[..key.path.len() - 1];
            let mut header = row(
                map_path.to_string(),
                key,
                docs,
                ConfigRowKind::MapHeader {
                    child_prefix: prefix.to_owned(),
                },
            );
            header.global_value = None;
            header.project_value = None;
            header.repo_value = None;
            header.effective_value = None;
            header.kind = ConfigFieldKind::String;
            header.read_only = true;
            rows.push(header);
            for name in names {
                rows.push(row(
                    format!("{prefix}{name}"),
                    key,
                    docs,
                    ConfigRowKind::MapEntry,
                ));
            }
        } else {
            for name in names {
                let path = key.path.replacen('*', &name, 1);
                rows.push(row(path, key, docs, ConfigRowKind::Scalar));
            }
        }
    }
    rows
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

/// The `state` section: the per-repo `state.json` and what it holds.
fn state_section(session: &Session) -> Option<ConfigStateSection> {
    if !session.is_git_repo() {
        return None;
    }
    let data = crate::data::fs::DataPaths::from_env(session.env()).ok()?;
    let git_root = session.git_root();
    Some(ConfigStateSection {
        path: RepoState::path(&data, git_root).display().to_string(),
        auto_agent_auth_accepted: RepoState::load(&data, git_root)
            .unwrap_or_default()
            .auto_agent_auth_accepted,
    })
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
    match value {
        Some(value) if !value.is_null() => set_config_field(&mut doc, path, value),
        // `set key null` and `unset key` both remove the key from the file.
        _ => {
            remove_config_field(&mut doc, path);
        }
    }
    ConfigFile::from_value(doc, kind)?.save(&file, kind)?;
    Ok((kind, file, key))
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

/// Every ordinary configuration key a project file may hold, for an approved
/// project record: the project file's value, the effective value a session
/// in this project resolves, and the layer that supplies it. `project.*`
/// metadata and keys the project layer does not admit are never listed.
/// Reads only the approved record's bindings.
pub fn project_config_entries(
    env: &crate::data::config::env::EnvSnapshot,
    record: &crate::data::project::ProjectRecord,
) -> Result<Vec<crate::data::project::ProjectConfigEntry>, CommandError> {
    use crate::data::project::{BindingSource, ProjectConfigEntry, ProjectStatus};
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
    let config =
        crate::data::config::EffectiveConfig::resolve(layers, Default::default(), env.clone())?;
    let layers = config.layers();
    let (global, repo) = (layers.global.to_value(), layers.repo.to_value());
    let project = layers.project.as_ref().map(|p| p.file.to_value());
    let effective = config.masked_value();
    let source_of = |path: &str| config.source_of(path);
    let rows = collect_config_rows(&ConfigDocs {
        project: project.as_ref(),
        global: &global,
        repo: &repo,
        effective: &effective,
        source: &source_of,
    });
    // Scope comes from the shared catalogue, not a second key allowlist.
    let project_key = |key: &str| {
        crate::data::config::fields::resolve(key).is_ok_and(|resolved| {
            use crate::data::config::fields::{FileKind, KeyScope};
            resolved.key.scope != KeyScope::ProjectMeta
                && FileKind::Project.admits(resolved.key.scope)
        })
    };
    Ok(rows
        .into_iter()
        .filter(|row| !matches!(row.shape, ConfigRowKind::MapHeader { .. }))
        .filter(|row| project_key(&row.field))
        .map(|row| ProjectConfigEntry {
            key: row.field,
            project_value: row.project_value.map(serde_json::Value::String),
            effective_value: row.effective_value.map(serde_json::Value::String),
            provenance: row.source.as_str().to_string(),
            settable: row.project_writable && !row.read_only,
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
    for change in changes {
        let path = change.key();
        if path == "project" || path.starts_with("project.") {
            refused.push((
                path.to_string(),
                ProjectErrorCode::ProjectConfigMetadata,
                format!("project metadata cannot be changed as a setting; run `awman project edit {quoted}` to change the name, repositories, primary or setup source"),
            ));
            continue;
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
                    serde_json::Value::String(raw) => fields::parse_input(key, raw),
                    other => Ok(other.clone()),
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
        // local-owner action; a web primary or an API-admitted session may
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
                                state: state_section(&session),
                                resolved_backend: resolved_backend(&session).await,
                                notes: {
                                    let mut notes = vec![RUNTIME_MATURITY_NOTE.to_string()];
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
                            match write_key(&session, &edit.field, Some(&edit.value), &target) {
                                Ok(_) => session = reopen(&session)?,
                                Err(error) => {
                                    let reason = error.to_string();
                                    frontend.write_message(UserMessage {
                                        level: MessageLevel::Warning,
                                        text: format!("Config edit not saved: {reason}"),
                                    });
                                    rejected = Some(ConfigEditRejection {
                                        field: edit.field,
                                        value: edit.value,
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

    /// Security review M5: without the local owner's project authority (a web
    /// primary or an API-admitted session), `config set/unset --project`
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
