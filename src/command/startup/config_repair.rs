//! The configuration-only startup path (WI 0157).
//!
//! `awman config set runtime.kind <value> [--global]` and
//! `awman config unset runtime.kind [--global]` run here, before any session,
//! engine, daemon, host-agent ping or credential refresh exists. That keeps
//! the repair reachable when the global file still names a removed runtime
//! (the Docker Sandboxes spellings `sbx` and `docker-sbx-experimental`),
//! which every normal startup refuses while it loads config.
//!
//! The edit reuses the key table, the global file's scope rule and the safe
//! config writer. It never resets a file: malformed JSON and unrelated
//! invalid settings are refused with nothing written, and every other setting
//! is carried over. Saving a valid choice does not boot it; the next launch
//! reports whether that runtime can run on this host.
//!
//! An environment variable that sets `runtime.kind` outlives the file. It is
//! named in a warning after the write, and a retired or invalid value is said
//! to keep launches refused until it is cleared; it is never overridden.

use std::path::Path;

use serde_json::Value;

use crate::command::commands::config::{running_in, ConfigOutcome, ConfigSetOutcome, LiveApply};
use crate::command::dispatch::catalogue::CommandCatalogue;
use crate::command::dispatch::{CommandFrontend, ResolvedArgs, ResolvedFlags};
use crate::command::error::CommandError;
use crate::data::config::config_json::{remove_config_field, set_config_field};
use crate::data::config::effective::runtime_kind_env_var;
use crate::data::config::env::EnvSnapshot;
use crate::data::config::fields::{self, FileKind, KeyError};
use crate::data::config::file::{global_config_path, ConfigFile};
use crate::data::config::runtime::{is_retired_runtime, RuntimeSelection};
use crate::data::config::{ConfigLayers, EffectiveConfig, FlagConfig};
use crate::data::error::DataError;

/// The one key this path edits.
pub const RUNTIME_KIND: &str = "runtime.kind";

/// What the repair writes to `runtime.kind` in the global file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeKindEdit {
    /// `config set runtime.kind <value>`: the raw value, parsed by the key.
    Set(String),
    /// `config unset runtime.kind` (or `set … null`): the documented Docker
    /// default applies again.
    Unset,
}

/// A recognised global `runtime.kind` edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeKindRepair {
    edit: RuntimeKindEdit,
}

/// What the repair did: the usual `config set`/`unset` outcome, plus
/// warnings for the frontend to print (an environment override).
#[derive(Debug, Clone)]
pub struct RuntimeKindRepairOutcome {
    pub outcome: ConfigOutcome,
    pub warnings: Vec<String>,
}

impl RuntimeKindRepair {
    pub fn new(edit: RuntimeKindEdit) -> Self {
        Self { edit }
    }

    pub fn edit(&self) -> &RuntimeKindEdit {
        &self.edit
    }

    /// Recognise `config set runtime.kind …` / `config unset runtime.kind`
    /// whose file is the global one (`--global`, or the key's own global
    /// scope). Anything else — another key, `--repo`, `--task`, `--project`,
    /// a flag or argument the catalogue refuses — is `None` and takes the
    /// normal path, which reports its own error.
    pub fn recognise<F: CommandFrontend>(frontend: &F, path: &[String]) -> Option<Self> {
        let catalogue = CommandCatalogue::get();
        let raw: Vec<&str> = path.iter().map(String::as_str).collect();
        let canonical = catalogue.canonical_path(&raw);
        let set = match canonical.as_slice() {
            ["config", "set"] => true,
            ["config", "unset"] => false,
            _ => return None,
        };
        let spec = catalogue.lookup(&canonical)?;
        let args = ResolvedArgs::resolve(frontend, &canonical, spec.arguments).ok()?;
        if args.get("key").map(str::trim) != Some(RUNTIME_KIND) {
            return None;
        }
        let flags = ResolvedFlags::resolve(frontend, &canonical, spec).ok()?;
        if ["repo", "task", "project"]
            .iter()
            .any(|flag| flags.supplied(flag))
        {
            return None;
        }
        let edit = if set {
            RuntimeKindEdit::Set(args.get("value")?.to_string())
        } else {
            RuntimeKindEdit::Unset
        };
        Some(Self { edit })
    }

    /// Validate the edit against the global file and write it, constructing
    /// no runtime. Nothing is written when anything fails.
    pub fn run(&self, env: &EnvSnapshot) -> Result<RuntimeKindRepairOutcome, CommandError> {
        let key = fields::resolve(RUNTIME_KIND)
            .map_err(|e| CommandError::Other(e.to_string()))?
            .key;
        // A retired value is refused before the file is read: typed, so it
        // keeps the removal message and the invalid-usage exit code.
        let value = match &self.edit {
            RuntimeKindEdit::Set(raw) => match fields::parse_input(key, raw) {
                Ok(Value::Null) => None,
                Ok(value) => Some(value),
                Err(error @ KeyError::RetiredRuntime { .. }) => {
                    return Err(DataError::RetiredRuntime {
                        file: None,
                        error: Box::new(error),
                    }
                    .into())
                }
                Err(error) => return Err(CommandError::Other(error.to_string())),
            },
            RuntimeKindEdit::Unset => None,
        };

        let path = global_config_path(env)?;
        let mut doc = read_document(&path)?;
        match &value {
            Some(value) => set_config_field(&mut doc, RUNTIME_KIND, value.clone()),
            None => {
                remove_config_field(&mut doc, RUNTIME_KIND);
            }
        }
        // The whole candidate passes the same validation a load does; an
        // unrelated invalid setting is refused, never dropped.
        let text =
            serde_json::to_string(&doc).map_err(|e| DataError::ConfigSerialize { source: e })?;
        let candidate = ConfigFile::parse(&text, FileKind::Global, &path)?;
        EffectiveConfig::resolve(
            ConfigLayers {
                global: candidate.clone(),
                ..ConfigLayers::default()
            },
            FlagConfig::default(),
            env.clone(),
        )?;
        candidate.save(&path, FileKind::Global)?;

        // Reported, never acted on: discovery only observes the daemon root.
        let live = if running_in(env).is_some() {
            LiveApply::RestartRequired
        } else {
            LiveApply::NextStart
        };
        let written = ConfigSetOutcome {
            field: RUNTIME_KIND.to_string(),
            value: match &self.edit {
                RuntimeKindEdit::Set(raw) if value.is_some() => Some(raw.trim().to_string()),
                _ => None,
            },
            scope: "global".into(),
            path: path.display().to_string(),
            live,
        };
        let outcome = if written.value.is_some() {
            ConfigOutcome::Set(written)
        } else {
            ConfigOutcome::Unset(written)
        };
        Ok(RuntimeKindRepairOutcome {
            outcome,
            warnings: environment_warning(env).into_iter().collect(),
        })
    }
}

/// The global file as JSON; a missing file is an empty document. Malformed
/// JSON is an error naming the file.
fn read_document(path: &Path) -> Result<Value, DataError> {
    let doc: Value = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| DataError::config_parse(path, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Default::default())),
        Err(e) => Err(DataError::io(path, e)),
    }?;
    // The dotted-path editor creates missing objects. Validate the existing
    // ancestors first so it cannot panic on a scalar root or replace an
    // invalid runtime branch, discarding the user's original settings.
    let invalid_shape = |field: &str| {
        crate::data::config::file::key_error(
            KeyError::Value {
                path: field.into(),
                reason: "expected a JSON object".into(),
            },
            path,
        )
    };
    if !doc.is_object() {
        return Err(invalid_shape("(root)"));
    }
    if doc
        .get("runtime")
        .is_some_and(|runtime| !runtime.is_null() && !runtime.is_object())
    {
        return Err(invalid_shape("runtime"));
    }
    Ok(doc)
}

/// The environment variable that still decides `runtime.kind`, if any. The
/// file write never claims a launch is possible past it.
fn environment_warning(env: &EnvSnapshot) -> Option<String> {
    let var = runtime_kind_env_var(env)?;
    let raw = env.get(&var).unwrap_or_default().trim().to_string();
    Some(if is_retired_runtime(&raw) {
        format!(
            "{var}={raw} still selects the removed Docker Sandboxes runtime and overrides \
             every config file: launches stay refused until you clear {var}."
        )
    } else if RuntimeSelection::parse(Some(raw.as_str())).is_err() {
        format!(
            "{var}={raw} is not a runtime and overrides every config file: launches stay \
             refused until you clear or correct {var}."
        )
    } else {
        format!(
            "{var}={raw} overrides runtime.kind from the config file; clear {var} to use the \
             value just written."
        )
    })
}
