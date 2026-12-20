//! Workspace exclusion settings: `workspace.excludedDirs` and
//! `workspace.excludedFiles`.
//!
//! Both are ordered lists of mount-root-relative literal paths that are hidden
//! from the live workspace view of an agent container. They are separate from
//! agent host-settings copy exclusions, Git ignore rules and image build
//! inputs. This module only parses and validates the declarations; layered
//! resolution and mount planning live in `data::workspace`.
//!
//! Layer 0: pure, no I/O.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::data::config::effective::Layer;
use crate::data::project::RepoBindingId;

/// Config key of the directory list.
pub const EXCLUDED_DIRS_KEY: &str = "workspace.excludedDirs";
/// Config key of the file list.
pub const EXCLUDED_FILES_KEY: &str = "workspace.excludedFiles";

/// Longest accepted entry, in bytes.
const MAX_ENTRY_BYTES: usize = 4096;

/// The `workspace` object of a config file. `None` means "not set in this
/// file"; an empty list is valid and affects only the declaring layer.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_dirs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_files: Option<Vec<String>>,
}

/// What kind of filesystem object an exclusion removes from the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceExclusionKind {
    Directory,
    File,
}

impl WorkspaceExclusionKind {
    /// The configuration key that declares this kind.
    pub fn key(self) -> &'static str {
        match self {
            Self::Directory => EXCLUDED_DIRS_KEY,
            Self::File => EXCLUDED_FILES_KEY,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::File => "file",
        }
    }
}

/// Where one declaration came from. Retained for diagnostics and warnings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WorkspaceExclusionSource {
    pub layer: Layer,
    pub binding: Option<RepoBindingId>,
    pub file: Option<PathBuf>,
}

impl WorkspaceExclusionSource {
    pub fn new(layer: Layer) -> Self {
        Self {
            layer,
            binding: None,
            file: None,
        }
    }

    pub fn with_binding(mut self, binding: RepoBindingId) -> Self {
        self.binding = Some(binding);
        self
    }

    pub fn with_file(mut self, file: impl Into<PathBuf>) -> Self {
        self.file = Some(file.into());
        self
    }
}

impl fmt::Display for WorkspaceExclusionSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} scope", self.layer.as_str())?;
        if let Some(binding) = &self.binding {
            write!(f, ", repository binding {binding}")?;
        }
        if let Some(file) = &self.file {
            write!(f, ", file {}", file.display())?;
        }
        Ok(())
    }
}

/// Why one entry is not a valid workspace-relative path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspacePathProblem {
    Empty,
    TooLong,
    Whitespace,
    Control,
    Absolute,
    Backslash,
    Separator,
    Dot,
    Traversal,
    Glob,
    Reserved,
    ProtectedGit,
}

impl WorkspacePathProblem {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Empty => "entries must not be empty",
            Self::TooLong => "entry is too long",
            Self::Whitespace => "entries must not start or end with whitespace",
            Self::Control => "entries must not contain control characters",
            Self::Absolute => {
                "absolute and drive-qualified paths are not allowed; use a path relative to the \
                 mount root"
            }
            Self::Backslash => "backslashes are not allowed; use `/` separators",
            Self::Separator => {
                "empty path components are not allowed (no `//` and no leading or trailing `/`)"
            }
            Self::Dot => "`.` components are not allowed",
            Self::Traversal => "`..` traversal is not allowed",
            Self::Glob => "patterns are not supported; list literal paths",
            Self::Reserved => "`:` and `,` are not allowed in entries",
            Self::ProtectedGit => "`.git` and its descendants are protected and cannot be excluded",
        }
    }
}

/// A validated, normalised path relative to a workspace mount root.
///
/// Components are separated by `/`. Internal spaces are preserved. The
/// contents are private so every value has passed [`WorkspaceRelativePath::parse`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkspaceRelativePath(String);

impl WorkspaceRelativePath {
    /// Validate raw text before any path conversion.
    pub fn parse(raw: &str) -> Result<Self, WorkspacePathProblem> {
        use WorkspacePathProblem as P;
        if raw.trim().is_empty() {
            return Err(P::Empty);
        }
        if raw.len() > MAX_ENTRY_BYTES {
            return Err(P::TooLong);
        }
        if raw.chars().any(char::is_control) {
            return Err(P::Control);
        }
        if raw.trim() != raw {
            return Err(P::Whitespace);
        }
        if raw.contains('\\') {
            return Err(P::Backslash);
        }
        if raw.starts_with(['/', '~']) {
            return Err(P::Absolute);
        }
        if raw.contains([':', ',']) {
            // A second character `:` is a drive prefix; every other use is
            // ambiguous in mount specs.
            return Err(if raw.as_bytes().get(1) == Some(&b':') {
                P::Absolute
            } else {
                P::Reserved
            });
        }
        if raw.chars().any(|c| "*?[]{}!".contains(c)) {
            return Err(P::Glob);
        }
        for component in raw.split('/') {
            match component {
                "" => return Err(P::Separator),
                "." => return Err(P::Dot),
                ".." => return Err(P::Traversal),
                _ => {}
            }
            // Case variants and Windows trailing dot/space aliases of `.git`.
            let alias = component.trim_end_matches(['.', ' ']);
            if alias.eq_ignore_ascii_case(".git") {
                return Err(P::ProtectedGit);
            }
        }
        Ok(Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Components in order.
    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// Whether `self` equals `other` or is an ancestor directory of it.
    pub fn covers(&self, other: &Self) -> bool {
        other.0 == self.0
            || (other.0.len() > self.0.len()
                && other.0.starts_with(&self.0)
                && other.0.as_bytes()[self.0.len()] == b'/')
    }
}

impl fmt::Display for WorkspaceRelativePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A rejected declaration, naming the key, entry, scope and binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceExclusionError {
    pub key: &'static str,
    pub path: String,
    pub source: WorkspaceExclusionSource,
    pub reason: String,
}

impl fmt::Display for WorkspaceExclusionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} entry `{}` ({}): {}",
            self.key, self.path, self.source, self.reason
        )
    }
}

impl std::error::Error for WorkspaceExclusionError {}

/// Validate one declared list: every entry must be a valid path. Duplicates
/// within the list are dropped, keeping the first occurrence.
pub fn validate_entries(
    kind: WorkspaceExclusionKind,
    entries: &[String],
    source: &WorkspaceExclusionSource,
) -> Result<Vec<WorkspaceRelativePath>, WorkspaceExclusionError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for entry in entries {
        let path =
            WorkspaceRelativePath::parse(entry).map_err(|problem| WorkspaceExclusionError {
                key: kind.key(),
                path: entry.clone(),
                source: source.clone(),
                reason: problem.reason().to_string(),
            })?;
        if seen.insert(path.clone()) {
            out.push(path);
        }
    }
    Ok(out)
}

impl WorkspaceConfig {
    /// Entries declared for `kind`; absent is empty.
    pub fn entries(&self, kind: WorkspaceExclusionKind) -> &[String] {
        let list = match kind {
            WorkspaceExclusionKind::Directory => &self.excluded_dirs,
            WorkspaceExclusionKind::File => &self.excluded_files,
        };
        list.as_deref().unwrap_or_default()
    }

    /// Validated directory and file lists of this one layer, in declared
    /// order and deduplicated. Rejects a path declared as both a file and a
    /// directory.
    pub fn validated(
        &self,
        source: &WorkspaceExclusionSource,
    ) -> Result<(Vec<WorkspaceRelativePath>, Vec<WorkspaceRelativePath>), WorkspaceExclusionError>
    {
        let dirs = validate_entries(
            WorkspaceExclusionKind::Directory,
            self.entries(WorkspaceExclusionKind::Directory),
            source,
        )?;
        let files = validate_entries(
            WorkspaceExclusionKind::File,
            self.entries(WorkspaceExclusionKind::File),
            source,
        )?;
        if let Some(clash) = files.iter().find(|file| dirs.contains(file)) {
            return Err(WorkspaceExclusionError {
                key: EXCLUDED_FILES_KEY,
                path: clash.to_string(),
                source: source.clone(),
                reason: format!("also declared in {EXCLUDED_DIRS_KEY}; a path is a file or a directory, not both"),
            });
        }
        Ok((dirs, files))
    }
}

/// One of the two workspace exclusion list keys.
pub fn is_exclusion_key(key_path: &str) -> bool {
    matches!(key_path, EXCLUDED_DIRS_KEY | EXCLUDED_FILES_KEY)
}

/// Validate one raw list value of a config key (used by the key table so
/// files, `config set`, env and `--set` agree). `Ok` for a non-workspace key.
pub fn validate_key_value(key_path: &str, items: &[String]) -> Result<(), String> {
    if !is_exclusion_key(key_path) {
        return Ok(());
    }
    for entry in items {
        WorkspaceRelativePath::parse(entry)
            .map_err(|p| format!("entry `{entry}`: {}", p.reason()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src() -> WorkspaceExclusionSource {
        WorkspaceExclusionSource::new(Layer::Repo)
    }

    #[test]
    fn accepts_and_preserves_literal_paths() {
        for ok in [
            "node_modules",
            "app/node_modules",
            "a b/c",
            ".next",
            "x.git",
            ".gitignore",
            "a/.github",
        ] {
            assert_eq!(WorkspaceRelativePath::parse(ok).unwrap().as_str(), ok);
        }
    }

    #[test]
    fn rejects_every_unsafe_shape() {
        use WorkspacePathProblem as P;
        let cases: &[(&str, P)] = &[
            ("", P::Empty),
            ("   ", P::Empty),
            ("/abs", P::Absolute),
            ("C:/x", P::Absolute),
            ("~/x", P::Absolute),
            ("../x", P::Traversal),
            ("a/../b", P::Traversal),
            ("a\\b", P::Backslash),
            ("a//b", P::Separator),
            ("a/", P::Separator),
            ("a/.", P::Dot),
            ("./a", P::Dot),
            ("*.js", P::Glob),
            ("a?", P::Glob),
            ("a[0]", P::Glob),
            ("a{b}", P::Glob),
            ("ab:c", P::Reserved),
            ("a,b", P::Reserved),
            (" a", P::Whitespace),
            ("a\n", P::Control),
            (".git", P::ProtectedGit),
            (".GIT", P::ProtectedGit),
            (".git/hooks", P::ProtectedGit),
            ("sub/.Git/x", P::ProtectedGit),
            (".git.", P::ProtectedGit),
            (".git ", P::Whitespace),
        ];
        for (raw, want) in cases {
            assert_eq!(WorkspaceRelativePath::parse(raw), Err(*want), "{raw:?}");
        }
        let long = "a".repeat(MAX_ENTRY_BYTES + 1);
        assert_eq!(WorkspaceRelativePath::parse(&long), Err(P::TooLong));
    }

    #[test]
    fn errors_name_key_path_scope_and_binding() {
        let binding = RepoBindingId::new();
        let source = WorkspaceExclusionSource::new(Layer::Repo).with_binding(binding);
        let err = validate_entries(
            WorkspaceExclusionKind::File,
            &["ok".into(), "../x".into()],
            &source,
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("workspace.excludedFiles"), "{text}");
        assert!(text.contains("../x"), "{text}");
        assert!(text.contains("repo scope"), "{text}");
        assert!(text.contains(&binding.to_string()), "{text}");
    }

    #[test]
    fn duplicates_collapse_and_conflicts_are_rejected() {
        let cfg = WorkspaceConfig {
            excluded_dirs: Some(vec!["a".into(), "b".into(), "a".into()]),
            excluded_files: Some(vec![]),
        };
        let (dirs, files) = cfg.validated(&src()).unwrap();
        assert_eq!(dirs.len(), 2);
        assert!(files.is_empty());
        let clash = WorkspaceConfig {
            excluded_dirs: Some(vec!["a".into()]),
            excluded_files: Some(vec!["a".into()]),
        };
        let err = clash.validated(&src()).unwrap_err();
        assert_eq!(err.key, EXCLUDED_FILES_KEY);
    }

    #[test]
    fn covers_is_component_wise() {
        let p = |s| WorkspaceRelativePath::parse(s).unwrap();
        assert!(p("a").covers(&p("a/b")));
        assert!(p("a").covers(&p("a")));
        assert!(!p("a").covers(&p("ab")));
        assert!(!p("a/b").covers(&p("a")));
    }
}

#[cfg(test)]
mod config_integration_tests {
    use super::*;
    use crate::data::config::effective::{ConfigLayers, EffectiveConfig};
    use crate::data::config::env::EnvSnapshot;
    use crate::data::config::fields::{self, FileKind};
    use crate::data::config::file::ConfigFile;
    use crate::data::config::flags::FlagConfig;
    use crate::data::config::overrides::ConfigOverrides;
    use std::path::Path;

    fn parse(json: &str, kind: FileKind) -> Result<ConfigFile, crate::data::error::DataError> {
        ConfigFile::parse(json, kind, Path::new("config.json"))
    }

    fn resolve(layers: ConfigLayers) -> EffectiveConfig {
        EffectiveConfig::resolve(layers, FlagConfig::default(), EnvSnapshot::empty()).unwrap()
    }

    #[test]
    fn keys_are_registered_lists_defaulting_to_empty_at_every_scope() {
        for path in [EXCLUDED_DIRS_KEY, EXCLUDED_FILES_KEY] {
            let resolved = fields::resolve(path).unwrap();
            assert_eq!(resolved.key.kind, fields::ValueKind::StringList);
            assert_eq!(resolved.key.default, "[]");
            for kind in [FileKind::Global, FileKind::Repo, FileKind::Project] {
                assert!(kind.admits(resolved.key.scope), "{path} {kind:?}");
            }
        }
        let cfg = EffectiveConfig::default();
        let none = cfg.workspace();
        assert!(none.entries(WorkspaceExclusionKind::Directory).is_empty());
        assert!(none.entries(WorkspaceExclusionKind::File).is_empty());
    }

    #[test]
    fn files_parse_in_global_repo_and_project_and_round_trip() {
        let text = r#"{"workspace":{"excludedDirs":["node_modules","app/dist"],"excludedFiles":[".env.local"]}}"#;
        for kind in [FileKind::Global, FileKind::Repo] {
            let file = parse(text, kind).unwrap();
            let workspace = file.workspace.clone().unwrap();
            assert_eq!(
                workspace.excluded_dirs.as_deref().unwrap(),
                ["node_modules", "app/dist"]
            );
            let again = ConfigFile::from_value(file.to_value(), kind).unwrap();
            assert_eq!(again, file);
        }
        let empty = parse(r#"{"workspace":{"excludedDirs":[]}}"#, FileKind::Repo).unwrap();
        assert_eq!(empty.workspace.unwrap().excluded_dirs, Some(vec![]));
    }

    #[test]
    fn invalid_entries_are_rejected_in_files_with_key_and_path() {
        let err = parse(
            r#"{"workspace":{"excludedDirs":["../x"]}}"#,
            FileKind::Global,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("workspace.excludedDirs") && err.contains("../x"),
            "{err}"
        );
        let err = parse(
            r#"{"workspace":{"excludedFiles":[".git/config"]}}"#,
            FileKind::Repo,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("workspace.excludedFiles"), "{err}");
        let err = parse(
            r#"{"workspace":{"excludedDirs":["a"],"excludedFiles":["a"]}}"#,
            FileKind::Global,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("global scope"), "{err}");
        assert!(parse(r#"{"workspace":{"nope":[]}}"#, FileKind::Global).is_err());
    }

    #[test]
    fn set_input_parses_and_validates_each_entry() {
        let key = fields::resolve(EXCLUDED_DIRS_KEY).unwrap().key;
        let value = fields::parse_input(key, "node_modules, app/dist").unwrap();
        fields::validate_value(key, &value).unwrap();
        assert_eq!(value, serde_json::json!(["node_modules", "app/dist"]));
        assert_eq!(
            fields::parse_input(key, "null").unwrap(),
            serde_json::Value::Null
        );
        for bad in ["/abs", "a//b", "*.js", ".git", "a/../b"] {
            let rejected =
                fields::parse_input(key, bad).and_then(|value| fields::validate_value(key, &value));
            assert!(rejected.is_err(), "{bad}");
        }
        assert!(ConfigOverrides::parse_set_args(&["workspace.excludedFiles=a\\b".into()]).is_err());
    }

    #[test]
    fn layers_add_and_a_reset_never_removes_another_layers_entries() {
        let global = parse(
            r#"{"workspace":{"excludedDirs":["node_modules"]}}"#,
            FileKind::Global,
        )
        .unwrap();
        let repo = parse(
            r#"{"workspace":{"excludedDirs":["vendor","node_modules"]}}"#,
            FileKind::Repo,
        )
        .unwrap();
        let layers = ConfigLayers {
            global: global.clone(),
            repo: repo.clone(),
            set: ConfigOverrides::parse_set_args(&["workspace.excludedDirs=null".into()]).unwrap(),
            env: ConfigOverrides::new(vec![(
                EXCLUDED_FILES_KEY.into(),
                serde_json::json!(["a.txt"]),
            )]),
            ..ConfigLayers::default()
        };
        let cfg = resolve(layers);
        let merged = cfg.workspace();
        assert_eq!(merged.excluded_dirs.unwrap(), ["node_modules", "vendor"]);
        assert_eq!(merged.excluded_files.unwrap(), ["a.txt"]);
        // Raw layers stay available for per-mount planning.
        assert_eq!(cfg.layers().repo, repo);
        assert_eq!(cfg.layers().global, global);
    }

    #[test]
    fn an_empty_repo_list_leaves_global_entries_in_place() {
        let global = parse(
            r#"{"workspace":{"excludedDirs":["node_modules"]}}"#,
            FileKind::Global,
        )
        .unwrap();
        let repo = parse(r#"{"workspace":{"excludedDirs":[]}}"#, FileKind::Repo).unwrap();
        let cfg = resolve(ConfigLayers {
            global,
            repo,
            ..ConfigLayers::default()
        });
        assert_eq!(cfg.workspace().excluded_dirs.unwrap(), ["node_modules"]);
    }

    #[test]
    fn derived_env_names_resolve_and_are_validated() {
        let env = EnvSnapshot::with_overrides([
            ("AWMAN_WORKSPACE_EXCLUDED_DIRS", "node_modules,vendor"),
            ("AWMAN_WORKSPACE_EXCLUDED_FILES", ".env.local"),
        ]);
        let overrides = ConfigOverrides::from_env(&env, |_| Vec::new()).unwrap();
        let cfg = resolve(ConfigLayers {
            env: overrides,
            ..ConfigLayers::default()
        });
        let merged = cfg.workspace();
        assert_eq!(merged.excluded_dirs.unwrap(), ["node_modules", "vendor"]);
        assert_eq!(merged.excluded_files.unwrap(), [".env.local"]);
        let bad = EnvSnapshot::with_overrides([("AWMAN_WORKSPACE_EXCLUDED_DIRS", "../x")]);
        assert!(ConfigOverrides::from_env(&bad, |_| Vec::new()).is_err());
    }

    #[test]
    fn empty_items_are_refused_in_env_set_and_config_set_but_an_empty_value_clears() {
        let key = fields::resolve(EXCLUDED_DIRS_KEY).unwrap().key;
        for raw in ["a,,b", ",a", "a,", "a, ,b"] {
            let err = fields::parse_input(key, raw).unwrap_err().to_string();
            assert!(
                err.contains(EXCLUDED_DIRS_KEY) && err.contains("empty entry"),
                "{raw}: {err}"
            );
        }
        assert!(ConfigOverrides::parse_set_args(&["workspace.excludedFiles=a,,b".into()]).is_err());
        let env = EnvSnapshot::with_overrides([("AWMAN_WORKSPACE_EXCLUDED_DIRS", "app/x,")]);
        assert!(ConfigOverrides::from_env(&env, |_| Vec::new()).is_err());
        // `config set <key> ''` still writes an empty list for its layer.
        assert_eq!(fields::parse_input(key, "").unwrap(), serde_json::json!([]));
        // Other list keys keep the generic syntax.
        let other = fields::resolve("workflows.dynamic.guidance").unwrap().key;
        assert_eq!(
            fields::parse_input(other, "a,,b").unwrap(),
            serde_json::json!(["a", "b"])
        );
    }

    #[test]
    fn invalid_entry_errors_name_the_entry_and_reason_but_never_a_placeholder_file() {
        let err = parse(
            r#"{"workspace":{"excludedDirs":["ok","a/../b","also-ok"]}}"#,
            FileKind::Global,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("entry `a/../b`:"), "{err}");
        assert!(err.contains("config.json"), "{err}");
        let err = ConfigFile::from_value(
            serde_json::json!({"workspace":{"excludedDirs":["x"],"excludedFiles":["x"]}}),
            FileKind::Repo,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("repo scope"), "{err}");
        assert!(!err.contains("<config>"), "{err}");
    }
}
