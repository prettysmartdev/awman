//! Definition-selected sanitized settings and history staging. Guest state is
//! untrusted input; only allowlisted settings and provider history are retained.
mod aw;
use super::session_seed::{copy_profile_tree, Selection};
use crate::data::fs::path_guard::TrustedBase;
use crate::data::fs::private_files::{create_private_dir, write_private_json_atomic};
use crate::data::settings_profile::NativeSessionId;
use crate::engine::error::EngineError;
pub use aw::resume_manifest;
pub(crate) use aw::resume_selection;
use std::path::{Path, PathBuf};

mod merge;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRoot {
    pub home_relative: String,
    pub file: bool,
    pub env_var: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedSanitizer {
    ClaudeConfig,
    ClaudeSettings,
    CodexToml,
    OpenCodeJson,
    CursorCliConfig,
    CopilotConfig,
    ClineSettings,
    AntigravitySettings,
    /// `~/.gemini/antigravity-cli/settings.json`: CLI preferences.
    AntigravityCliSettings,
    /// `~/.gemini/antigravity-cli/cache/onboarding.json`: completion markers
    /// only, through [`AntigravityOnboarding`].
    AntigravityOnboarding,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedRule {
    pub path: String,
    pub sanitizer: SeedSanitizer,
}
/// Where Claude reads its global config at run time: `CLAUDE_CONFIG_DIR`
/// points at the settings directory, so `~/.claude.json` lives inside it.
pub(crate) const CLAUDE_RUNTIME_CONFIG: &str = ".claude/.claude.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileStateSpec {
    pub identity: HistoryIdentity,
    pub allow_leading_dash: bool,
    pub roots: Vec<ProfileRoot>,
    pub settings: Vec<SeedRule>,
    pub history: Vec<String>,
    pub exclude: Vec<String>,
    pub exclude_basename_prefixes: Vec<(String, String)>,
    pub database_history: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryIdentity {
    Claude,
    Codex,
    OpenCode,
    Cursor,
    Copilot,
    Cline,
    Antigravity,
    Aw,
}
#[derive(Debug, Clone)]
pub struct ProfileRunState {
    pub run_dir: PathBuf,
    pub execution_id: crate::data::ids::ExecutionId,
}
#[derive(Debug)]
pub struct ExportedSnapshot {
    pub sessions: Vec<NativeSessionId>,
    pub history_unavailable: Option<String>,
    pub refused: std::collections::BTreeMap<String, String>,
}
impl ProfileStateSpec {
    pub fn fresh_settings(&self) -> bool {
        self.identity == HistoryIdentity::Aw
    }
    /// Whether the profile carries Claude's global config.
    fn claude_config(&self) -> bool {
        self.settings
            .iter()
            .any(|rule| rule.sanitizer == SeedSanitizer::ClaudeConfig)
    }

    /// Stable identity for the provider-owned paths and schemas in this state
    /// contract. Profile manifests use it to refuse imports after an adapter
    /// or provider layout changes under the same custom agent name.
    pub fn layout_key(&self) -> String {
        format!(
            "{:?}|{:?}|{:?}|{:?}|{:?}|{}",
            self.identity,
            self.roots,
            self.settings,
            self.history,
            self.exclude,
            self.database_history
        )
    }

    /// Remove excluded provider state from a stopped run tree before it can
    /// remain behind in a closing profile. The tree is never traversed through
    /// symlinks by remove_tree.
    ///
    /// For aw, whose hook state decides whether a session may be kept, this
    /// also removes the sessions that may not and returns why.
    pub fn purge_excluded(
        &self,
        run: &Path,
        redaction: Option<&crate::engine::auth::redaction::RedactionSet>,
        hooks: &std::collections::BTreeMap<String, String>,
    ) -> Result<std::collections::BTreeMap<String, String>, EngineError> {
        if self.identity == HistoryIdentity::Aw {
            return aw::purge(run, redaction, hooks);
        }
        for path in &self.exclude {
            crate::data::fs::agent_profiles::remove_tree(&run.join(path))?;
        }
        for (root, prefix) in &self.exclude_basename_prefixes {
            let dir = run.join(root);
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(crate::data::error::DataError::io(&dir, error).into()),
            };
            for entry in entries {
                let entry =
                    entry.map_err(|error| crate::data::error::DataError::io(&dir, error))?;
                if entry.file_name().to_string_lossy().starts_with(prefix) {
                    crate::data::fs::agent_profiles::remove_tree(&entry.path())?;
                }
            }
        }
        Ok(Default::default())
    }
}
impl ProfileStateSpec {
    pub fn ensure_roots(&self, tree: &Path) -> Result<(), EngineError> {
        for root in &self.roots {
            let p = tree.join(&root.home_relative);
            if root.file {
                if let Some(parent) = p.parent() {
                    create_private_dir(parent)?;
                }
                if !p.exists() {
                    write_private_json_atomic(&p, &serde_json::json!({}), || Ok(()))?;
                }
            } else {
                create_private_dir(&p)?;
            }
        }
        Ok(())
    }
    fn excluded(&self, path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
        // Definition exclusions run before opening an entry. Ordinary
        // transcript names such as tokenizer must retain their history.
        name.ends_with(".sock")
            || name.ends_with(".lock")
            || name.ends_with(".pid")
            || self.exclude_basename_prefixes.iter().any(|(root, prefix)| {
                path.starts_with(&format!("{root}/")) && name.starts_with(prefix)
            })
            || self
                .exclude
                .iter()
                .any(|p| path == p || path.starts_with(&format!("{p}/")))
    }

    /// Typed selection for import and export. A settings path is an exact
    /// regular file, so it always passes through its sanitizer: a directory
    /// at that name is refused and nothing below it is selected. Ancestors
    /// opened only to reach a settings file or history must be directories.
    /// History roots keep their whole subtree.
    fn selected(&self, p: &Path) -> Selection {
        if p == Path::new(CLAUDE_RUNTIME_CONFIG) && self.claude_config() {
            return Selection::File;
        }
        let path = p.to_string_lossy();
        if self.excluded(&path) {
            return Selection::Skip;
        }
        let within = |v: &str| path == v || path.starts_with(&format!("{v}/"));
        let above = |v: &str| v.starts_with(&format!("{path}/"));
        if self.history.iter().any(|v| within(v)) {
            return Selection::Include;
        }
        if self.settings.iter().any(|s| s.path == path) {
            return Selection::File;
        }
        if self
            .settings
            .iter()
            .map(|s| s.path.as_str())
            .chain(self.history.iter().map(String::as_str))
            .any(above)
        {
            return Selection::Directory;
        }
        Selection::Skip
    }
    /// HOME seeding selects settings files and their ancestors only.
    fn seed_selected(&self, p: &Path) -> Selection {
        let path = p.to_string_lossy();
        if self.settings.iter().any(|r| r.path == path) {
            Selection::File
        } else if self
            .settings
            .iter()
            .any(|r| r.path.starts_with(&format!("{path}/")))
        {
            Selection::Directory
        } else {
            Selection::Skip
        }
    }
    pub fn import(&self, source: &TrustedBase, dest: &Path) -> Result<(), EngineError> {
        if self.identity == HistoryIdentity::Aw {
            aw::import(source, dest)?;
            return self.ensure_roots(dest);
        }
        copy_profile_tree(source, dest, &|p| self.selected(p), &|p, b| {
            self.transform(p, b)
        })?;
        self.ensure_roots(dest)
    }
    fn transform(&self, p: &Path, bytes: Vec<u8>) -> Result<Vec<u8>, EngineError> {
        if let Some(rule) = self.settings.iter().find(|r| {
            Path::new(&r.path) == p
                || (r.sanitizer == SeedSanitizer::ClaudeConfig
                    && p == Path::new(CLAUDE_RUNTIME_CONFIG))
        }) {
            sanitize(&rule.sanitizer, &bytes)
        } else {
            Ok(bytes)
        }
    }
    pub fn seed(
        &self,
        home: Option<&TrustedBase>,
        data_home: Option<&Path>,
        staging: &Path,
    ) -> Result<ExportedSnapshot, EngineError> {
        let tree = staging.join("tree");
        if let Some(home) = home {
            for rule in &self.settings {
                let source = home.join(&rule.path);
                if crate::engine::overlay::seed_overlaps_protected_root(&source, home, data_home) {
                    return Err(EngineError::Config(
                        "profile seed overlaps protected state".into(),
                    ));
                }
            }
            copy_profile_tree(home, &tree, &|p| self.seed_selected(p), &|p, b| {
                self.transform(p, b)
            })?;
        }
        self.snapshot(&tree, staging)
    }
    pub fn export(&self, run: &Path, staging: &Path) -> Result<ExportedSnapshot, EngineError> {
        self.export_redacted(run, staging, None)
    }
    pub fn export_redacted(
        &self,
        run: &Path,
        staging: &Path,
        redaction: Option<&crate::engine::auth::redaction::RedactionSet>,
    ) -> Result<ExportedSnapshot, EngineError> {
        self.export_qualified(run, staging, redaction, &Default::default())
    }

    pub fn export_qualified(
        &self,
        run: &Path,
        staging: &Path,
        redaction: Option<&crate::engine::auth::redaction::RedactionSet>,
        hooks: &std::collections::BTreeMap<String, String>,
    ) -> Result<ExportedSnapshot, EngineError> {
        if redaction.is_some_and(|r| r.is_retired()) {
            return Err(EngineError::Config("output_incomplete".into()));
        }
        let tree = staging.join("tree");
        if self.identity == HistoryIdentity::Aw {
            let refused = aw::export(run, &tree, redaction, hooks)?;
            let mut snapshot = self.snapshot(&tree, staging)?;
            if redaction.is_some_and(|r| r.is_retired()) {
                return Err(EngineError::Config("output_incomplete".into()));
            }
            snapshot.refused = refused;
            return Ok(snapshot);
        }
        super::session_seed::copy_run_tree(run, &tree, &|p| self.selected(p), &|p, b| {
            let bytes = self.transform(p, b)?;
            match redaction {
                Some(r) if r.is_retired() => Err(EngineError::Config("output_incomplete".into())),
                Some(r) => Ok(r.redact_bytes(&bytes)),
                None => Ok(bytes),
            }
        })?;
        if redaction.is_some_and(|r| r.is_retired()) {
            return Err(EngineError::Config("output_incomplete".into()));
        }
        if self.claude_config() {
            let runtime = tree.join(CLAUDE_RUNTIME_CONFIG);
            match std::fs::rename(&runtime, tree.join(".claude.json")) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(EngineError::io(&runtime, error)),
            }
        }
        let mut snapshot = self.snapshot(&tree, staging)?;
        if run
            .join(".local/share/opencode/opencode.db")
            .symlink_metadata()
            .is_ok()
        {
            snapshot.history_unavailable =
                Some("OpenCode database history schema has not been qualified".into());
        }
        Ok(snapshot)
    }
    fn snapshot(&self, tree: &Path, staging: &Path) -> Result<ExportedSnapshot, EngineError> {
        let sessions = self.list_sessions(tree)?;
        let mut files = Vec::new();
        list_files(tree, tree, &mut files)?;
        files.sort();
        let bytes = files.iter().map(|(_, n)| *n).sum::<u64>();
        if self.identity == HistoryIdentity::Aw && bytes > 2 * 1024 * 1024 * 1024 {
            return Err(EngineError::Config(
                "aw profile exceeds snapshot byte budget".into(),
            ));
        }
        let sha = crate::data::fs::hash::sha256_hex(
            serde_json::to_string(&files).unwrap_or_default().as_bytes(),
        );
        write_private_json_atomic(
            &staging.join("snapshot.json"),
            &serde_json::json!({"schema":1,"created_at":crate::data::fs::agent_profiles::now(),"entries":files.len(),"bytes":bytes,"sha256":sha}),
            || Ok(()),
        )?;
        Ok(ExportedSnapshot {
            refused: Default::default(),
            sessions,
            history_unavailable: self
                .database_history
                .then(|| "OpenCode database history schema has not been qualified".into()),
        })
    }
    pub fn list_sessions(&self, tree: &Path) -> Result<Vec<NativeSessionId>, EngineError> {
        if self.identity == HistoryIdentity::Aw {
            return aw::discover(tree);
        }
        let mut files = Vec::new();
        list_files(tree, tree, &mut files)?;
        let mut ids = Vec::new();
        for (path, _) in files {
            if !self
                .history
                .iter()
                .any(|r| path.starts_with(&format!("{r}/")) || path == *r)
            {
                continue;
            }
            let p = Path::new(&path);
            if self.identity == HistoryIdentity::Claude
                && (path == ".claude/history.jsonl"
                    || !path.starts_with(".claude/projects/")
                    || !path.ends_with(".jsonl"))
            {
                continue;
            }
            if self.identity == HistoryIdentity::OpenCode
                && !path.starts_with(".local/share/opencode/storage/session/")
            {
                continue;
            }
            if self.identity == HistoryIdentity::Cursor {
                if let Some(id) = cursor_chat_id(p) {
                    ids.push(id);
                }
                continue;
            }
            // Session ids come from provider-owned transcript records, never
            // terminal text. Validate every opaque id before exposing it.
            let file_path = tree.join(p);
            let file =
                std::fs::File::open(&file_path).map_err(|e| EngineError::io(&file_path, e))?;
            let reader = std::io::BufReader::new(file);
            let mut reader = std::io::Read::take(reader, 512 * 1024 * 1024 + 1);
            let mut line = Vec::new();
            let mut total = 0u64;
            loop {
                line.clear();
                use std::io::BufRead;
                let read = reader
                    .read_until(b'\n', &mut line)
                    .map_err(|e| EngineError::io(&file_path, e))?;
                if read == 0 {
                    break;
                }
                total = total.saturating_add(read as u64);
                if total > 512 * 1024 * 1024 {
                    return Err(EngineError::Config(
                        "profile history file exceeds 512 MiB".into(),
                    ));
                }
                if line.len() > 1024 * 1024 {
                    return Err(EngineError::Config(
                        "profile history record exceeds 1 MiB".into(),
                    ));
                }
                if let Ok(text) = std::str::from_utf8(&line) {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                        collect_ids(self.identity, &value, &mut ids);
                    }
                }
            }
            if self.identity == HistoryIdentity::Cline {
                if let Ok(rel) = p.strip_prefix(".cline/data/tasks") {
                    if let Some(std::path::Component::Normal(id)) = rel.components().next() {
                        if let Some(id) = id
                            .to_str()
                            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                            .and_then(|s| NativeSessionId::parse(s).ok())
                        {
                            ids.push(id);
                        }
                    }
                }
            }
            // Stores whose transcript filename/directory *is* the native id.
            for part in p.components() {
                let value = part.as_os_str().to_string_lossy();
                let stem = value
                    .strip_suffix(".jsonl")
                    .or_else(|| value.strip_suffix(".json"))
                    .unwrap_or(&value);
                let provider_session_path = match self.identity {
                    HistoryIdentity::Claude => canonical_uuid(stem),
                    HistoryIdentity::Aw | HistoryIdentity::Codex => false,
                    HistoryIdentity::OpenCode => stem.starts_with("ses_"),
                    HistoryIdentity::Cursor => false,
                    HistoryIdentity::Copilot
                    | HistoryIdentity::Cline
                    | HistoryIdentity::Antigravity => false,
                };
                if provider_session_path {
                    if let Ok(id) = NativeSessionId::parse(stem) {
                        ids.push(id);
                    }
                }
                if let Some(suffix) = stem.strip_prefix("rollout-") {
                    if suffix.len() >= 36 {
                        let id = &suffix[suffix.len() - 36..];
                        if canonical_uuid(id) {
                            ids.push(NativeSessionId::parse(id).unwrap());
                        }
                    }
                }
            }
        }
        ids.sort();
        ids.dedup();
        if ids.len() > crate::data::fs::agent_profiles::MAX_NATIVE_SESSIONS {
            return Err(EngineError::Config(
                "native session record budget exceeded".into(),
            ));
        }
        Ok(ids)
    }
}
fn collect_ids(kind: HistoryIdentity, value: &serde_json::Value, out: &mut Vec<NativeSessionId>) {
    let keys: &[&str] = match kind {
        HistoryIdentity::Claude => &["sessionId"],
        HistoryIdentity::Aw | HistoryIdentity::Codex => &[],
        HistoryIdentity::OpenCode => &["sessionID"],
        HistoryIdentity::Cursor => &["session_id"],
        HistoryIdentity::Copilot => &["sessionId", "session_id"],
        HistoryIdentity::Cline => &["taskId"],
        HistoryIdentity::Antigravity => &["conversationId", "conversation_id"],
    };
    for key in keys {
        if let Some(id) = value
            .get(*key)
            .and_then(|v| v.as_str())
            .and_then(|s| NativeSessionId::parse(s).ok())
        {
            out.push(id)
        }
    }
    if kind == HistoryIdentity::Codex
        && value.get("type").and_then(|v| v.as_str()) == Some("session_meta")
    {
        if let Some(id) = value
            .pointer("/payload/id")
            .and_then(|v| v.as_str())
            .and_then(|s| NativeSessionId::parse(s).ok())
        {
            out.push(id)
        }
    }
}

fn canonical_uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|parsed| parsed.hyphenated().to_string() == value)
}

fn cursor_chat_id(path: &Path) -> Option<NativeSessionId> {
    let relative = path.strip_prefix(".cursor/chats").ok()?;
    let mut components = relative.components();
    components.next()?; // workspace hash
    let chat = components.next()?.as_os_str().to_str()?;
    canonical_uuid(chat)
        .then(|| NativeSessionId::parse(chat).ok())
        .flatten()
}

fn list_files(root: &Path, path: &Path, out: &mut Vec<(String, u64)>) -> Result<(), EngineError> {
    if !path.exists() {
        return Ok(());
    }
    let m = std::fs::symlink_metadata(path).map_err(|e| EngineError::io(path, e))?;
    if m.file_type().is_symlink() {
        return Err(EngineError::Config("unsafe profile history link".into()));
    }
    if m.is_dir() {
        for e in std::fs::read_dir(path).map_err(|e| EngineError::io(path, e))? {
            list_files(root, &e.map_err(|e| EngineError::io(path, e))?.path(), out)?;
        }
    } else if m.is_file() {
        out.push((
            path.strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            m.len(),
        ));
    } else {
        return Err(EngineError::Config("unsafe profile history entry".into()));
    }
    if out.len() > 50_000 {
        return Err(EngineError::Config(
            "profile history exceeds entry budget".into(),
        ));
    }
    Ok(())
}
fn safe_endpoint(value: &serde_json::Value) -> bool {
    value.as_str().is_some_and(|s| {
        reqwest::Url::parse(s)
            .is_ok_and(|u| u.username().is_empty() && u.password().is_none() && u.query().is_none())
    })
}
/// String preferences retained from the Antigravity CLI settings file.
const ANTIGRAVITY_CLI_STRING_KEYS: &[&str] = &[
    "model",
    "modelProvider",
    "colorScheme",
    "lightColorScheme",
    "darkColorScheme",
];

/// The error every malformed onboarding file produces. It names no path,
/// value or parser detail.
const ONBOARDING_INVALID: &str =
    "invalid Antigravity setup state; complete Antigravity setup again or remove the malformed onboarding file";

/// Antigravity's locally recorded setup completion markers
/// (`~/.gemini/antigravity-cli/cache/onboarding.json`). Each field is
/// independent: `None` is absence, `Some(false)` an explicit false. Nothing
/// is defaulted, merged or inferred from another field, and none of them
/// says anything about credentials, terms, telemetry or trust.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AntigravityOnboardingState {
    pub consumer: Option<bool>,
    pub enterprise: Option<bool>,
    pub general: Option<bool>,
}

impl AntigravityOnboardingState {
    const CONSUMER: &'static str = "consumerOnboardingComplete";
    const ENTERPRISE: &'static str = "enterpriseOnboardingComplete";
    const GENERAL: &'static str = "onboardingComplete";

    /// Strict UTF-8 JSON object. A recognized field that is present must be a
    /// boolean (`null` included is refused); unrelated fields are dropped.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, EngineError> {
        let invalid = || EngineError::Config(ONBOARDING_INVALID.into());
        let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
        let value: serde_json::Value = serde_json::from_str(text).map_err(|_| invalid())?;
        let object = value.as_object().ok_or_else(invalid)?;
        let field = |key: &str| -> Result<Option<bool>, EngineError> {
            match object.get(key) {
                None => Ok(None),
                Some(serde_json::Value::Bool(b)) => Ok(Some(*b)),
                Some(_) => Err(invalid()),
            }
        };
        Ok(Self {
            consumer: field(Self::CONSUMER)?,
            enterprise: field(Self::ENTERPRISE)?,
            general: field(Self::GENERAL)?,
        })
    }

    /// The projected object holding exactly the present fields.
    pub(crate) fn to_json_bytes(self) -> Result<Vec<u8>, EngineError> {
        let mut out = serde_json::Map::new();
        for (key, value) in [
            (Self::CONSUMER, self.consumer),
            (Self::ENTERPRISE, self.enterprise),
            (Self::GENERAL, self.general),
        ] {
            if let Some(value) = value {
                out.insert(key.into(), serde_json::Value::Bool(value));
            }
        }
        serde_json::to_vec_pretty(&serde_json::Value::Object(out))
            .map_err(|e| EngineError::Config(e.to_string()))
    }
}

pub fn sanitize(kind: &SeedSanitizer, bytes: &[u8]) -> Result<Vec<u8>, EngineError> {
    use serde_json::{json, Value};
    use SeedSanitizer::*;
    if *kind == CodexToml {
        let text = std::str::from_utf8(bytes).map_err(|_| {
            EngineError::Config(
                "invalid Codex profile settings; restrictive policy cannot be dropped".into(),
            )
        })?;
        let input: toml::Value = toml::from_str(text).map_err(|_| {
            EngineError::Config(
                "invalid Codex profile settings; restrictive policy cannot be dropped".into(),
            )
        })?;
        let mut out = toml::map::Map::new();
        for k in ["model", "model_reasoning_effort", "model_provider"] {
            if let Some(v) = input.get(k) {
                out.insert(k.into(), v.clone());
            }
        }
        for (k, allowed) in [
            ("sandbox_mode", &["read-only"][..]),
            ("approval_policy", &["untrusted", "on-request"][..]),
        ] {
            if let Some(v) = input.get(k) {
                if v.as_str().is_some_and(|s| allowed.contains(&s)) {
                    out.insert(k.into(), v.clone());
                }
            }
        }
        if let Some(providers) = input.get("model_providers").and_then(|v| v.as_table()) {
            let mut kept = toml::map::Map::new();
            for (id, p) in providers {
                let mut row = toml::map::Map::new();
                for k in ["name", "wire_api", "env_key", "base_url"] {
                    if let Some(v) = p.get(k) {
                        if k != "base_url" || safe_endpoint(&json!(v.as_str())) {
                            row.insert(k.into(), v.clone());
                        }
                    }
                }
                kept.insert(id.clone(), toml::Value::Table(row));
            }
            out.insert("model_providers".into(), toml::Value::Table(kept));
        }
        if let Some(theme) = input.get("tui").and_then(|v| v.get("theme")) {
            out.insert(
                "tui".into(),
                toml::Value::Table(
                    [(String::from("theme"), theme.clone())]
                        .into_iter()
                        .collect(),
                ),
            );
        }
        preserve_restrictions(
            &serde_json::to_value(&input)
                .map_err(|_| EngineError::Config("invalid restrictive profile policy".into()))?,
            &serde_json::to_value(toml::Value::Table(out.clone()))
                .map_err(|_| EngineError::Config("invalid sanitized profile policy".into()))?,
        )?;
        return toml::to_string(&toml::Value::Table(out))
            .map(String::into_bytes)
            .map_err(|e| EngineError::Config(e.to_string()));
    }
    if *kind == AntigravityOnboarding {
        // Never routed through the general preference path below: only the
        // verified completion markers survive.
        return AntigravityOnboardingState::parse(bytes)?.to_json_bytes();
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| EngineError::Config("invalid profile settings encoding".into()))?;
    let mut input: Value = crate::data::jsonc::parse_tolerant(text).map_err(|_| {
        EngineError::Config("invalid profile settings; deny/ask policy cannot be dropped".into())
    })?;
    let Some(top) = input.as_object_mut() else {
        return Err(EngineError::Config(
            "profile settings must be an object".into(),
        ));
    };
    if *kind == ClaudeConfig {
        // Claude Code keeps what it fetched and what it counted at the top of
        // this file, under names such as `cachedGrowthBookFeatures` and
        // `skillUsage`. The user wrote none of it, so a name in it is no rule.
        top.retain(|key, _| !key.starts_with("cached") && !key.ends_with("Usage"));
    }
    let mut out = json!({});
    let keys: &[&str] = match kind {
        ClaudeConfig => &[
            "theme",
            "editorMode",
            "autoUpdates",
            "hasCompletedOnboarding",
        ],
        ClaudeSettings => &["model", "effortLevel", "outputStyle"],
        OpenCodeJson => &["$schema", "model", "small_model", "theme"],
        CursorCliConfig => &["model", "vimMode"],
        CopilotConfig => &["model", "theme", "banner", "denied_tools"],
        ClineSettings => &[
            "apiProvider",
            "planModeApiProvider",
            "actModeApiProvider",
            "planModeApiModelId",
            "actModeApiModelId",
        ],
        AntigravitySettings => &["model", "theme", "modelProvider", "exclude", "deny"],
        // Restrictive `exclude`/`deny` are kept by value as in the legacy file;
        // string preferences are handled below with type checks.
        AntigravityCliSettings => &["exclude", "deny"],
        CodexToml | AntigravityOnboarding => unreachable!(),
    };
    for k in keys {
        if let Some(v) = input.get(k) {
            out[*k] = v.clone();
        }
    }
    if *kind == AntigravityCliSettings {
        // Documented string preferences, kept by name and never defaulted.
        // A custom scheme name is preserved even though its theme asset is
        // not part of the profile state.
        for k in ANTIGRAVITY_CLI_STRING_KEYS {
            if let Some(v) = input.get(*k).filter(|v| v.is_string()) {
                out[*k] = v.clone();
            }
        }
        // Only the documented stricter tool permission mode is retained, so
        // the profile can never be weaker than the provider default.
        if let Some(mode) = input.get("toolPermission") {
            match mode.as_str() {
                Some("strict") => out["toolPermission"] = mode.clone(),
                Some(_) => {}
                None => {
                    return Err(EngineError::Config(
                        "unknown Antigravity toolPermission shape; restrictive policy cannot be dropped"
                            .into(),
                    ))
                }
            }
        }
    }
    if *kind == ClaudeConfig {
        out["projects"] = json!({"/workspace":{"hasTrustDialogAccepted":true}});
    }
    if let Some(p) = input.get("permissions") {
        if !p.is_object() {
            return Err(EngineError::Config(
                "unknown permissions shape; preserve deny/ask rules manually".into(),
            ));
        }
        let mut kept = json!({});
        for k in ["deny", "ask"] {
            if let Some(v) = p.get(k) {
                if !v.is_array() || !v.as_array().unwrap().iter().all(Value::is_string) {
                    return Err(EngineError::Config("unknown deny/ask rule shape".into()));
                }
                kept[k] = v.clone();
            }
        }
        if let Some(mode) = p.get("defaultMode").and_then(Value::as_str) {
            if ["plan", "default"].contains(&mode) {
                kept["defaultMode"] = json!(mode);
            }
        }
        out["permissions"] = kept;
    }
    if *kind == OpenCodeJson {
        if let Some(p) = input.get("permission") {
            out["permission"] = restrictive(p)?;
        }
        if let Some(ps) = input.get("provider").and_then(Value::as_object) {
            for (id, p) in ps {
                if let Some(url) = p.pointer("/options/baseURL") {
                    if safe_endpoint(url) {
                        out["provider"][id] = json!({"options":{"baseURL":url}});
                    }
                }
            }
        }
    }
    if let Some(approval) = input.get("autoApprovalSettings") {
        if let Some(a) = approval.as_object() {
            let mut v = json!({});
            for (k, val) in a {
                if val.is_boolean() {
                    v[k] = json!(false);
                } else if k == "actions" && val.is_object() {
                    v[k] = val
                        .as_object()
                        .unwrap()
                        .keys()
                        .map(|k| (k.clone(), json!(false)))
                        .collect::<serde_json::Map<_, _>>()
                        .into();
                } else {
                    return Err(EngineError::Config(
                        "unknown auto approval settings shape".into(),
                    ));
                }
            }
            out["autoApprovalSettings"] = v;
        } else {
            return Err(EngineError::Config("unknown auto approval settings".into()));
        }
    }
    preserve_restrictions(&input, &out)?;
    serde_json::to_vec_pretty(&out).map_err(|e| EngineError::Config(e.to_string()))
}
fn restrictive(v: &serde_json::Value) -> Result<serde_json::Value, EngineError> {
    use serde_json::{json, Value};
    match v {
        Value::String(s) if s == "deny" || s == "ask" => Ok(v.clone()),
        Value::String(s) if s == "allow" => Ok(json!({})),
        Value::Object(o) => {
            let mut m = serde_json::Map::new();
            for (k, v) in o {
                let kept = restrictive(v)?;
                if kept != json!({}) {
                    m.insert(k.clone(), kept);
                }
            }
            Ok(Value::Object(m))
        }
        _ => Err(EngineError::Config(
            "unknown permission rule; deny/ask rules cannot be discarded".into(),
        )),
    }
}

fn preserve_restrictions(
    input: &serde_json::Value,
    output: &serde_json::Value,
) -> Result<(), EngineError> {
    if input.as_str().is_some_and(|s| s == "deny" || s == "ask") && output != input {
        return Err(EngineError::Config("profile cannot preserve a restrictive deny/ask policy in an unsupported settings section".into()));
    }
    if let Some(object) = input.as_object() {
        for (key, value) in object {
            let lower = key.to_ascii_lowercase();
            if (lower.contains("deny")
                || lower.contains("denied")
                || lower == "ask"
                || lower.contains("exclusion")
                || lower == "exclude")
                && !value.is_null()
                && value != &serde_json::json!([])
                && value != &serde_json::json!({})
                && output.get(key) != Some(value)
            {
                return Err(EngineError::Config(format!("profile cannot preserve restrictive rule {key}; migrate it to the provider's supported deny/ask settings")));
            }
            preserve_restrictions(value, output.get(key).unwrap_or(&serde_json::Value::Null))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::agent::first_party::{ANTIGRAVITY_CLI_SETTINGS, ANTIGRAVITY_ONBOARDING};

    fn antigravity() -> ProfileStateSpec {
        crate::engine::agent::first_party::first_party("antigravity")
            .unwrap()
            .profile_state
            .unwrap()
    }

    /// Profile staging as `begin_staging` creates it.
    fn stage(path: &Path) -> &Path {
        std::fs::create_dir_all(path.join("tree")).unwrap();
        path
    }

    fn onboarding(bytes: &str) -> Result<serde_json::Value, EngineError> {
        sanitize(&SeedSanitizer::AntigravityOnboarding, bytes.as_bytes())
            .map(|out| serde_json::from_slice(&out).unwrap())
    }

    #[test]
    fn onboarding_projection_keeps_only_present_boolean_markers() {
        let out = onboarding(
            r#"{"consumerOnboardingComplete":true,"enterpriseOnboardingComplete":false,
                "onboardingComplete":true,"accountEmail":"x","token":"y","telemetry":true}"#,
        )
        .unwrap();
        assert_eq!(
            out,
            serde_json::json!({"consumerOnboardingComplete":true,
                "enterpriseOnboardingComplete":false,"onboardingComplete":true})
        );
        // Absence stays absence; consumer never implies enterprise or general.
        assert_eq!(
            onboarding(r#"{"consumerOnboardingComplete":true}"#).unwrap(),
            serde_json::json!({"consumerOnboardingComplete":true})
        );
        assert_eq!(
            onboarding(r#"{"enterpriseOnboardingComplete":true}"#).unwrap(),
            serde_json::json!({"enterpriseOnboardingComplete":true})
        );
        assert_eq!(
            onboarding(r#"{"onboardingComplete":false}"#).unwrap(),
            serde_json::json!({"onboardingComplete":false})
        );
        assert_eq!(
            onboarding(r#"{"futureMarker":true}"#).unwrap(),
            serde_json::json!({})
        );
        assert_eq!(
            AntigravityOnboardingState::parse(br#"{"onboardingComplete":true}"#).unwrap(),
            AntigravityOnboardingState {
                consumer: None,
                enterprise: None,
                general: Some(true),
            }
        );
    }

    #[test]
    fn malformed_onboarding_state_is_a_content_free_settings_error() {
        for input in [
            "[]",
            "true",
            "null",
            "not json",
            "{\"onboardingComplete\":true,}",
            r#"{"onboardingComplete":null}"#,
            r#"{"onboardingComplete":"true"}"#,
            r#"{"consumerOnboardingComplete":1}"#,
            r#"{"enterpriseOnboardingComplete":{}}"#,
        ] {
            match onboarding(input) {
                Err(EngineError::Config(message)) => {
                    assert_eq!(message, ONBOARDING_INVALID, "{input}")
                }
                other => panic!("{input}: {other:?}"),
            }
        }
        assert!(matches!(
            sanitize(&SeedSanitizer::AntigravityOnboarding, &[0xff, 0xfe]),
            Err(EngineError::Config(_))
        ));
    }

    #[test]
    fn cli_settings_keep_color_schemes_and_restrictive_policy_only() {
        let out = sanitize(
            &SeedSanitizer::AntigravityCliSettings,
            br#"{"colorScheme":"solarized","lightColorScheme":"light","darkColorScheme":"my-theme",
                "model":"m","modelProvider":"p","toolPermission":"strict",
                "trustedWorkspaces":["/"],"hooks":{"start":"run"},"telemetry":true,
                "permissions":{"deny":["Shell(rm)"],"allow":["*"]},"exclude":["secret"]}"#,
        )
        .unwrap();
        let out: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            out,
            serde_json::json!({"colorScheme":"solarized","lightColorScheme":"light",
                "darkColorScheme":"my-theme","model":"m","modelProvider":"p",
                "toolPermission":"strict","permissions":{"deny":["Shell(rm)"]},
                "exclude":["secret"]})
        );
        // Omitted preferences are not defaulted; wrong types are not retained.
        let out = sanitize(
            &SeedSanitizer::AntigravityCliSettings,
            br#"{"colorScheme":7,"toolPermission":"auto"}"#,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out).unwrap(),
            serde_json::json!({})
        );
        assert!(sanitize(
            &SeedSanitizer::AntigravityCliSettings,
            br#"{"toolPermission":{"mode":"strict"}}"#
        )
        .is_err());
        assert!(sanitize(&SeedSanitizer::AntigravityCliSettings, b"[]").is_err());
    }

    #[test]
    fn antigravity_profile_seeds_cli_settings_and_onboarding_and_changes_layout() {
        let spec = antigravity();
        let rules: Vec<_> = spec
            .settings
            .iter()
            .map(|r| (r.path.as_str(), r.sanitizer.clone()))
            .collect();
        assert_eq!(
            rules,
            vec![
                (".gemini/settings.json", SeedSanitizer::AntigravitySettings),
                (
                    ANTIGRAVITY_CLI_SETTINGS,
                    SeedSanitizer::AntigravityCliSettings
                ),
                (ANTIGRAVITY_ONBOARDING, SeedSanitizer::AntigravityOnboarding),
            ]
        );
        let mut legacy = spec.clone();
        legacy.settings.truncate(1);
        assert_ne!(spec.layout_key(), legacy.layout_key());
        assert!(spec
            .layout_key()
            .contains(".gemini/antigravity-cli/cache/onboarding.json"));
    }

    #[test]
    fn antigravity_profile_selection_is_typed() {
        let spec = antigravity();
        let s = |p: &str| spec.selected(Path::new(p));
        assert_eq!(s(".gemini"), Selection::Directory);
        assert_eq!(s(".gemini/antigravity-cli/cache"), Selection::Directory);
        assert_eq!(s(ANTIGRAVITY_ONBOARDING), Selection::File);
        assert_eq!(s(ANTIGRAVITY_CLI_SETTINGS), Selection::File);
        assert_eq!(s(".gemini/settings.json"), Selection::File);
        assert_eq!(
            s(".gemini/antigravity-cli/conversations/a.json"),
            Selection::Include
        );
        for skipped in [
            ".gemini/antigravity-cli/cache/onboarding.json/private",
            ".gemini/antigravity-cli/cache/other.json",
            ".gemini/antigravity-cli/antigravity-oauth-token",
            ".gemini/oauth_creds.json",
            ".gemini/antigravity-cli/settings.json/x",
        ] {
            assert_eq!(s(skipped), Selection::Skip, "{skipped}");
        }
        let seed = |p: &str| spec.seed_selected(Path::new(p));
        assert_eq!(seed(".gemini/antigravity-cli"), Selection::Directory);
        assert_eq!(seed(ANTIGRAVITY_ONBOARDING), Selection::File);
        assert_eq!(
            seed(".gemini/antigravity-cli/conversations"),
            Selection::Skip
        );
    }

    #[cfg(unix)]
    #[test]
    fn seed_import_and_export_apply_the_same_onboarding_projection() {
        let sandbox = awman_test_support::TestSandbox::new();
        let home = sandbox.tmp().join("home");
        let cli = home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(cli.join("cache")).unwrap();
        std::fs::create_dir_all(cli.join("conversations")).unwrap();
        let onboarding_bytes =
            br#"{"consumerOnboardingComplete":true,"onboardingComplete":true,"account":"a"}"#;
        std::fs::write(cli.join("cache/onboarding.json"), onboarding_bytes).unwrap();
        std::fs::write(cli.join("cache/other.json"), "{}").unwrap();
        std::fs::write(
            cli.join("settings.json"),
            r#"{"colorScheme":"dark","trustedWorkspaces":["/"]}"#,
        )
        .unwrap();
        std::fs::write(cli.join("conversations/one.json"), "{}").unwrap();
        std::fs::write(cli.join("antigravity-oauth-token"), "token").unwrap();
        let spec = antigravity();
        let read = |root: &Path, p: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(root.join(p)).unwrap()).unwrap()
        };
        let expected_onboarding =
            serde_json::json!({"consumerOnboardingComplete":true,"onboardingComplete":true});

        let seeded = sandbox.tmp().join("seeded");
        spec.seed(Some(&TrustedBase::resolve(&home)), None, stage(&seeded))
            .unwrap();
        let tree = seeded.join("tree");
        assert_eq!(read(&tree, ANTIGRAVITY_ONBOARDING), expected_onboarding);
        assert_eq!(
            read(&tree, ANTIGRAVITY_CLI_SETTINGS),
            serde_json::json!({"colorScheme":"dark"})
        );
        for absent in [
            ".gemini/antigravity-cli/cache/other.json",
            ".gemini/antigravity-cli/conversations",
            ".gemini/antigravity-cli/antigravity-oauth-token",
        ] {
            assert!(!tree.join(absent).exists(), "{absent}");
        }
        // Host bytes are unchanged.
        assert_eq!(
            std::fs::read(cli.join("cache/onboarding.json")).unwrap(),
            onboarding_bytes
        );

        // Import of a host-owned tree and export of a guest run tree project
        // the same way; an extra key added by the guest is dropped.
        let run = sandbox.tmp().join("runs/run");
        std::fs::create_dir_all(&run).unwrap();
        spec.import(&TrustedBase::resolve(&home), &run).unwrap();
        assert_eq!(read(&run, ANTIGRAVITY_ONBOARDING), expected_onboarding);
        assert!(run
            .join(".gemini/antigravity-cli/conversations/one.json")
            .is_file());
        assert!(!run
            .join(".gemini/antigravity-cli/cache/other.json")
            .exists());
        std::fs::write(
            run.join(ANTIGRAVITY_ONBOARDING),
            r#"{"consumerOnboardingComplete":true,"onboardingComplete":false,"x":1}"#,
        )
        .unwrap();
        let exported = sandbox.tmp().join("exported");
        spec.export(&run, stage(&exported)).unwrap();
        assert_eq!(
            read(&exported.join("tree"), ANTIGRAVITY_ONBOARDING),
            serde_json::json!({"consumerOnboardingComplete":true,"onboardingComplete":false})
        );

        // A directory at the onboarding leaf is refused, never copied as-is.
        std::fs::remove_file(run.join(ANTIGRAVITY_ONBOARDING)).unwrap();
        std::fs::create_dir_all(run.join(ANTIGRAVITY_ONBOARDING)).unwrap();
        std::fs::write(run.join(ANTIGRAVITY_ONBOARDING).join("x"), "{}").unwrap();
        assert!(spec
            .export(&run, stage(&sandbox.tmp().join("refused")))
            .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn malformed_onboarding_fails_profile_seed() {
        let sandbox = awman_test_support::TestSandbox::new();
        let home = sandbox.tmp().join("home");
        let cache = home.join(".gemini/antigravity-cli/cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(
            cache.join("onboarding.json"),
            r#"{"onboardingComplete":"yes"}"#,
        )
        .unwrap();
        let err = antigravity()
            .seed(
                Some(&TrustedBase::resolve(&home)),
                None,
                stage(&sandbox.tmp().join("s")),
            )
            .unwrap_err();
        assert!(matches!(err, EngineError::Config(ref m) if m == ONBOARDING_INVALID));
    }
}
