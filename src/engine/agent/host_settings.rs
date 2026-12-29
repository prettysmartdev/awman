//! Host configuration is a selected input, never a copy of an agent's live
//! state directory. Provider layouts belong to the first-party table.
use std::path::Path;

use super::{session_seed, AgentDefinition};
use crate::data::fs::path_guard::TrustedBase;
use crate::engine::error::EngineError;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostSettingsSpec {
    pub trust: Option<WorkspaceTrustSpec>,
    /// HOME-relative files or complete configuration subtrees.
    pub paths: Vec<String>,
    /// Entries of `paths` that are exact regular-file leaves. Their ancestors
    /// are entered only to reach them, a directory at the leaf is refused and
    /// nothing below the leaf is ever selected.
    pub regular_files: Vec<String>,
    /// Filename suffixes within an exact directory (Codex config profiles).
    pub file_suffixes: Vec<(String, String)>,
    /// Sensitive filenames excluded at every depth, case-insensitively.
    pub excluded_names: Vec<String>,
    /// Additional native skill discovery roots replaced in named projects.
    pub skill_paths: Vec<String>,
    /// HOME-relative files and folders of the private copy that hold the
    /// agent's login, whether copied from `paths` or written by awman. Their
    /// values are hidden in output
    /// ([`login_values`](crate::engine::auth::redaction::login_values)).
    pub login_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTrustSpec {
    pub file: String,
    pub format: WorkspaceTrustFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceTrustFormat {
    CodexToml,
    ClaudeJson,
    JsonArray(String),
}

impl HostSettingsSpec {
    /// The exact regular-file leaf at or above `path`, unless a broader
    /// subtree selection also covers `path`.
    fn regular_file_leaf(&self, path: &Path) -> Option<&Path> {
        let leaf = self
            .regular_files
            .iter()
            .map(Path::new)
            .find(|leaf| path.starts_with(leaf))?;
        let subtree = self
            .paths
            .iter()
            .any(|selected| !self.regular_files.contains(selected) && path.starts_with(selected));
        (!subtree).then_some(leaf)
    }

    fn includes(&self, path: &Path) -> bool {
        if path.components().any(|part| {
            self.excluded_names.iter().any(|name| {
                part.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(name)
            })
        }) {
            return false;
        }
        self.paths.iter().any(|selected| {
            let selected = Path::new(selected);
            selected.starts_with(path) || path.starts_with(selected)
        }) || self.file_suffixes.iter().any(|(directory, suffix)| {
            Path::new(directory).starts_with(path)
                || (path.parent() == Some(Path::new(directory))
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(suffix)))
        })
    }
}

use crate::data::config::host_settings::HostCopyPolicy;
use crate::data::host_settings_report::{InventoryBounds, InventoryStop, SizeInventory};
#[cfg(unix)]
use crate::data::host_settings_report::{SizeRow, SizeRowKind};
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) struct SeedRequest<'a> {
    pub definition: &'a AgentDefinition,
    pub policy: &'a HostCopyPolicy,
    pub home: Option<&'a TrustedBase>,
    pub data_home: Option<&'a Path>,
    pub relative: &'a str,
    pub project: bool,
    pub cancelled: &'a AtomicBool,
}

impl SeedRequest<'_> {
    /// Whether any of this root is selected. An aw home that is not the
    /// active one is never opened, listed or copied.
    fn selects_root(&self) -> Result<bool, EngineError> {
        if self.definition.settings_mount == super::SettingsMount::Aw {
            if let Some(home) = self.home {
                if super::aw::home::active(home)?.0 != self.relative {
                    return Ok(false);
                }
            }
        }
        Ok(self.select(Path::new("")) != session_seed::Selection::Skip)
    }

    fn select(&self, path: &Path) -> session_seed::Selection {
        selection(
            self.definition,
            self.policy,
            self.relative,
            self.project,
            path,
        )
    }

    /// Selection precedes source opening, including a wholly excluded root.
    pub(crate) fn seed(&self, destination: Option<&Path>) -> Result<bool, EngineError> {
        if !self.selects_root()? {
            return Ok(false);
        }
        session_seed::seed_selected(
            self.home,
            self.data_home,
            self.relative,
            destination,
            &session_seed::SeedLimits {
                policy: self.policy,
                root: self.relative,
            },
            &|path| self.select(path),
            self.cancelled,
        )
        .map_err(|error| named(self.definition, self.relative, error))
    }

    /// Uses the same inventory selection/accounting as staging. A bounded query
    /// refuses uncertainty rather than admitting host input as absent.
    pub(crate) fn selects_any(&self) -> Result<bool, EngineError> {
        #[cfg(not(unix))]
        {
            if !self.selects_root()? {
                return Ok(false);
            }
            // Preserve the existing absence check on unsupported copy platforms.
            // An existing root still cannot be securely copied there.
            return session_seed::seed_source_exists(self.home, self.data_home, self.relative)
                .map_err(|error| named(self.definition, self.relative, error));
        }
        #[cfg(unix)]
        {
            let inventory =
                self.inventory(Path::new(self.relative), &InventoryBounds::INTERACTIVE)?;
            if inventory.stopped == Some(InventoryStop::Cancelled) {
                return Err(EngineError::HostSettingsCopyCancelled);
            }
            if inventory.total_entries != 0 {
                return Ok(true);
            }
            if !inventory.complete {
                return Err(EngineError::Config("could not determine whether selected host settings remain; inspect the settings source and retry".into()));
            }
            Ok(false)
        }
    }

    pub(crate) fn inventory(
        &self,
        level: &Path,
        bounds: &InventoryBounds,
    ) -> Result<SizeInventory, EngineError> {
        use std::path::Component;
        if !level.starts_with(self.relative)
            || !level
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(EngineError::Config(
                "inventory level must be a literal HOME-relative path inside the settings root"
                    .into(),
            ));
        }
        let mut result = SizeInventory {
            path: level.to_string_lossy().into_owned(),
            rows: vec![],
            rows_omitted: 0,
            largest_files: vec![],
            total_bytes: 0,
            total_entries: 0,
            complete: true,
            stopped: None,
        };
        let select = |path: &Path| self.select(path);
        if !self.selects_root()? {
            return Ok(result);
        }
        if self.cancelled.load(Ordering::Relaxed) {
            result.complete = false;
            result.stopped = Some(InventoryStop::Cancelled);
            return Ok(result);
        }
        #[cfg(unix)]
        {
            use crate::data::fs::safe_tree::{self, MetaKind, MetaWalkLimits, MetaWalkStop, Visit};
            use std::collections::{BTreeMap, HashMap, HashSet};
            let Some((dir, _)) =
                session_seed::open_seed_source(self.home, self.data_home, self.relative)?
            else {
                return Ok(result);
            };
            let level_relative = level.strip_prefix(self.relative).expect("validated level");
            let choose = |path: &Path| {
                if !(path.starts_with(level_relative) || level_relative.starts_with(path)) {
                    return Visit::Skip;
                }
                if path != level_relative && level_relative.starts_with(path) {
                    return if select(path) == session_seed::Selection::Skip {
                        Visit::Skip
                    } else {
                        Visit::Enter
                    };
                }
                match select(path) {
                    session_seed::Selection::Skip => Visit::Skip,
                    _ => Visit::Include,
                }
            };
            let mut rows = BTreeMap::<std::path::PathBuf, SizeRow>::new();
            let mut pending = HashSet::<std::path::PathBuf>::new();
            let mut counted = HashSet::<std::path::PathBuf>::new();
            let mut kinds = HashMap::<std::path::PathBuf, SizeRowKind>::new();
            let mut unreadable = false;
            let max_files = bounds.max_files.min(InventoryBounds::INTERACTIVE.max_files);
            let limits = MetaWalkLimits {
                max_entries: bounds
                    .max_entries
                    .min(InventoryBounds::INTERACTIVE.max_entries),
                max_depth: bounds.max_depth.min(InventoryBounds::INTERACTIVE.max_depth),
                deadline: std::time::Instant::now()
                    + bounds.deadline.min(InventoryBounds::INTERACTIVE.deadline),
            };
            let stop =
                safe_tree::walk_metadata_at(&dir, &choose, &limits, self.cancelled, &mut |entry| {
                    let full = Path::new(self.relative).join(entry.relative);
                    let _depth = entry.depth;
                    if entry.kind == MetaKind::Other {
                        unreadable = true;
                    }
                    if full == level && entry.kind != MetaKind::Directory {
                        unreadable = true;
                    }
                    if full == level || !full.starts_with(level) {
                        return;
                    }
                    let kind = match entry.kind {
                        MetaKind::File => SizeRowKind::File,
                        MetaKind::Directory => SizeRowKind::Directory,
                        MetaKind::Other => SizeRowKind::Other,
                    };
                    kinds.insert(full.clone(), kind);
                    let selected = select(entry.relative);
                    if kind == SizeRowKind::Directory
                        && matches!(
                            selected,
                            session_seed::Selection::Directory | session_seed::Selection::Prune
                        )
                    {
                        pending.insert(full);
                        return;
                    }
                    if (selected == session_seed::Selection::Directory
                        && kind != SizeRowKind::Directory)
                        || (selected == session_seed::Selection::File && kind != SizeRowKind::File)
                    {
                        // The copier refuses this entry; never count it as
                        // deliverable settings.
                        unreadable = true;
                    }
                    let mut additions = vec![(full.clone(), entry.bytes)];
                    let mut parent = full.parent();
                    while let Some(path) =
                        parent.filter(|path| *path != level && path.starts_with(level))
                    {
                        if pending.remove(path) {
                            additions.push((path.to_path_buf(), 0));
                        }
                        parent = path.parent();
                    }
                    for (path, bytes) in additions {
                        if !counted.insert(path.clone()) {
                            continue;
                        }
                        let sub = path.strip_prefix(level).expect("inside level");
                        let row_path =
                            level.join(sub.components().next().expect("child").as_os_str());
                        let row = rows.entry(row_path.clone()).or_insert_with(|| SizeRow {
                            path: row_path.to_string_lossy().into_owned(),
                            kind: *kinds.get(&row_path).unwrap_or(&SizeRowKind::Directory),
                            bytes: 0,
                            entries: 0,
                            complete: true,
                        });
                        // At most the bounded number of i64 st_size values are added;
                        // saturation is explicitly an incomplete lower bound.
                        if result.total_bytes.checked_add(bytes).is_none() {
                            unreadable = true;
                        }
                        result.total_bytes = result.total_bytes.saturating_add(bytes);
                        result.total_entries = result.total_entries.saturating_add(1);
                        row.bytes = row.bytes.saturating_add(bytes);
                        row.entries = row.entries.saturating_add(1);
                    }
                    if kind == SizeRowKind::File && max_files != 0 {
                        result.largest_files.push(SizeRow {
                            path: full.to_string_lossy().into_owned(),
                            kind,
                            bytes: entry.bytes,
                            entries: 1,
                            complete: true,
                        });
                        result.largest_files.sort_by(|a, b| {
                            b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path))
                        });
                        result.largest_files.truncate(max_files);
                    }
                })
                .map_err(|e| EngineError::io(level, e))?;
            result.stopped = match stop {
                Some(MetaWalkStop::Entries) => Some(InventoryStop::Entries),
                Some(MetaWalkStop::Depth) => Some(InventoryStop::Depth),
                Some(MetaWalkStop::Deadline) => Some(InventoryStop::Deadline),
                Some(MetaWalkStop::Cancelled) => Some(InventoryStop::Cancelled),
                None if unreadable => Some(InventoryStop::Unreadable),
                None => None,
            };
            result.complete = result.stopped.is_none();
            result.rows = rows.into_values().collect();
            result
                .rows
                .sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
            let max_rows = bounds.max_rows.min(InventoryBounds::INTERACTIVE.max_rows);
            result.rows_omitted = result.rows.len().saturating_sub(max_rows) as u64;
            result.rows.truncate(max_rows);
            if !result.complete {
                for row in &mut result.rows {
                    row.complete = false;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = bounds;
            result.complete = false;
            result.stopped = Some(InventoryStop::Unsupported);
        }
        Ok(result)
    }
}

/// Pure HOME-relative selection. Exclusions intersect the approved paths;
/// they cannot grant a new path or override a mandatory filename exclusion.
fn selection(
    definition: &AgentDefinition,
    policy: &HostCopyPolicy,
    relative: &str,
    project: bool,
    path: &Path,
) -> session_seed::Selection {
    use session_seed::Selection;
    let full = Path::new(relative).join(path);
    if policy.excludes(&full) {
        return Selection::Skip;
    }
    if path
        .components()
        .any(|part| crate::data::fs::safe_tree::host_copy_skips(part.as_os_str()))
    {
        return Selection::Skip;
    }
    if project
        && (definition.skills_mount.as_deref().is_some_and(|skills| {
            let skills = Path::new(skills);
            skills != Path::new(relative)
                && skills.starts_with(relative)
                && full.starts_with(skills)
        }) || definition.host_settings.as_ref().is_some_and(|spec| {
            spec.skill_paths
                .iter()
                .any(|skills| full.starts_with(skills))
        }))
    {
        return Selection::Skip;
    }
    let Some(spec) = &definition.host_settings else {
        return if policy.has_exclusion_below(&full) {
            Selection::Prune
        } else {
            Selection::Include
        };
    };
    if !spec.includes(&full) {
        return Selection::Skip;
    }
    if let Some(leaf) = spec.regular_file_leaf(&full) {
        // Exclusions were applied above; a file has nothing below to prune.
        return if full == leaf {
            Selection::File
        } else {
            Selection::Skip
        };
    }
    if spec.paths.iter().any(|selected| full.starts_with(selected))
        || spec.file_suffixes.iter().any(|(dir, suffix)| {
            full.parent() == Some(Path::new(dir))
                && full
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(suffix))
        })
    {
        return if policy.has_exclusion_below(&full) {
            Selection::Prune
        } else {
            Selection::Include
        };
    }
    // This is only a structural ancestor. Do not open it if every approved
    // descendant was excluded or replaced by project skills.
    if spec.paths.iter().any(|selected| {
        Path::new(selected).starts_with(&full)
            && selection(
                definition,
                policy,
                relative,
                project,
                Path::new(selected)
                    .strip_prefix(relative)
                    .unwrap_or(Path::new(selected)),
            ) != Selection::Skip
    }) || spec
        .file_suffixes
        .iter()
        .any(|(dir, _)| Path::new(dir).starts_with(&full) && !policy.excludes(Path::new(dir)))
    {
        Selection::Directory
    } else {
        Selection::Skip
    }
}

fn named(definition: &AgentDefinition, relative: &str, error: EngineError) -> EngineError {
    // These variants must cross the shared prelaunch boundary unchanged.
    if matches!(
        error,
        EngineError::HostSettingsBudget(_) | EngineError::HostSettingsCopyCancelled
    ) {
        return error;
    }
    let error = if matches!(
        definition.origin,
        super::definition::AgentOrigin::Custom { .. }
    ) && definition.host_settings.is_none()
        && is_refused_entry(&error)
    {
        EngineError::Config(format!(
            "{error}; or list only the files the agent needs in settings.host_paths"
        ))
    } else {
        error
    };
    EngineError::HostSettings {
        agent: definition.name.to_string(),
        relative: relative.to_string(),
        source: Box::new(error),
    }
}
fn is_refused_entry(error: &EngineError) -> bool {
    #[cfg(unix)]
    {
        matches!(error, EngineError::HostEntryRefused { .. })
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}
#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn exclusions_prune_approved_ancestors_without_granting_paths_or_credentials() {
        use crate::data::config::host_settings::HostExcludePath;
        use session_seed::Selection;
        let mut def = definition();
        def.host_settings = Some(HostSettingsSpec {
            paths: vec![".pi/agent/rules/deny".into(), ".pi/agent/plugins".into()],
            excluded_names: vec!["secret.json".into()],
            ..Default::default()
        });
        let policy = HostCopyPolicy::with_limits(
            "future",
            1024,
            10,
            vec![HostExcludePath::parse(".pi/agent/rules/deny").unwrap()],
        );
        assert!(matches!(
            selection(&def, &policy, ".pi/agent", false, Path::new("rules")),
            Selection::Skip
        ));
        assert!(matches!(
            selection(
                &def,
                &policy,
                ".pi/agent",
                false,
                Path::new("plugins/future-name")
            ),
            Selection::Include
        ));
        assert!(matches!(
            selection(&def, &policy, ".pi/agent", false, Path::new("unapproved")),
            Selection::Skip
        ));
        assert!(matches!(
            selection(
                &def,
                &policy,
                ".pi/agent",
                false,
                Path::new("plugins/SECRET.JSON")
            ),
            Selection::Skip
        ));
        let policy = HostCopyPolicy::with_limits(
            "future",
            1024,
            10,
            vec![HostExcludePath::parse(".pi/agent").unwrap()],
        );
        assert!(matches!(
            selection(&def, &policy, ".pi/agent", false, Path::new("")),
            Selection::Skip
        ));
    }

    fn selected(definition: &AgentDefinition, relative: &str, project: bool, path: &Path) -> bool {
        selection(
            definition,
            &HostCopyPolicy::builtin_default(definition.name.as_str()),
            relative,
            project,
            path,
        ) != session_seed::Selection::Skip
    }

    fn definition() -> AgentDefinition {
        let mut def = crate::engine::agent::first_party::first_party("codex").unwrap();
        def.settings_mount = super::super::SettingsMount::Direct(".pi/agent".into());
        def.host_settings = None;
        def
    }

    #[test]
    fn settings_are_kept_for_equal_and_ancestor_skill_destinations() {
        let mut def = definition();
        for skills in [".pi/agent", ".pi", ".pi/agent/skills", ".other"] {
            def.skills_mount = Some(skills.into());
            assert!(
                selected(&def, ".pi/agent", true, Path::new("settings.json")),
                "{skills}"
            );
            assert!(selected(
                &def,
                ".pi/agent",
                false,
                Path::new("skills/guide/SKILL.md")
            ));
            assert_eq!(
                selected(&def, ".pi/agent", true, Path::new("skills/guide/SKILL.md")),
                skills != ".pi/agent/skills"
            );
        }
    }

    #[test]
    fn approved_selection_includes_ancestors_and_subtrees_and_keeps_skill_isolation() {
        let mut def = definition();
        def.skills_mount = Some(".pi/agent/skills".into());
        def.host_settings = Some(HostSettingsSpec {
            paths: vec![
                ".pi/agent/extensions/nested/config.json".into(),
                ".pi/agent/skills".into(),
            ],
            ..Default::default()
        });
        for path in [
            "extensions",
            "extensions/nested",
            "extensions/nested/config.json",
        ] {
            assert!(selected(&def, ".pi/agent", true, Path::new(path)), "{path}");
        }
        for path in [
            "settings.json",
            "extensions/other",
            "skills",
            "skills/guide/SKILL.md",
        ] {
            assert!(
                !selected(&def, ".pi/agent", true, Path::new(path)),
                "{path}"
            );
        }
        def.host_settings = Some(HostSettingsSpec::default());
        for path in ["", "settings.json", "extensions/config.json"] {
            assert!(!selected(&def, ".pi/agent", false, Path::new(path)));
        }
    }

    fn antigravity_policy(exclude: &[&str]) -> HostCopyPolicy {
        use crate::data::config::host_settings::HostExcludePath;
        HostCopyPolicy::with_limits(
            "antigravity",
            1024 * 1024,
            1000,
            exclude
                .iter()
                .map(|path| HostExcludePath::parse(path).unwrap())
                .collect(),
        )
    }

    #[test]
    fn antigravity_selects_only_the_onboarding_leaf_of_its_cache() {
        use session_seed::Selection;
        let def = crate::engine::agent::first_party::first_party("antigravity").unwrap();
        let policy = antigravity_policy(&[]);
        let select = |path: &str| selection(&def, &policy, ".gemini", false, Path::new(path));
        assert_eq!(select("antigravity-cli"), Selection::Directory);
        assert_eq!(select("antigravity-cli/cache"), Selection::Directory);
        assert_eq!(
            select("antigravity-cli/cache/onboarding.json"),
            Selection::File
        );
        assert_eq!(select("antigravity-cli/settings.json"), Selection::Include);
        for unselected in [
            "antigravity-cli/cache/onboarding.json/private",
            "antigravity-cli/cache/other.json",
            "antigravity-cli/cache/history",
            "antigravity-cli/conversations",
            "antigravity-cli/brain",
            "antigravity-cli/antigravity-oauth-token",
            "cache/onboarding.json",
        ] {
            assert_eq!(select(unselected), Selection::Skip, "{unselected}");
        }
    }

    #[test]
    fn excluding_the_onboarding_leaf_or_an_ancestor_prunes_it() {
        use session_seed::Selection;
        let def = crate::engine::agent::first_party::first_party("antigravity").unwrap();
        for exclude in [
            ".gemini/antigravity-cli/cache/onboarding.json",
            ".gemini/antigravity-cli/cache",
        ] {
            let policy = antigravity_policy(&[exclude]);
            let select = |path: &str| selection(&def, &policy, ".gemini", false, Path::new(path));
            assert_eq!(
                select("antigravity-cli/cache/onboarding.json"),
                Selection::Skip,
                "{exclude}"
            );
            // cache/ is only structural, so nothing else keeps it open.
            assert_eq!(
                select("antigravity-cli/cache"),
                Selection::Skip,
                "{exclude}"
            );
            assert_eq!(select("antigravity-cli/settings.json"), Selection::Include);
        }
        let policy = antigravity_policy(&[".gemini/antigravity-cli"]);
        assert_eq!(
            selection(
                &def,
                &policy,
                ".gemini",
                false,
                Path::new("antigravity-cli/cache/onboarding.json")
            ),
            Selection::Skip
        );
    }

    #[cfg(unix)]
    fn antigravity_home() -> (awman_test_support::TestSandbox, std::path::PathBuf) {
        let sandbox = awman_test_support::TestSandbox::new();
        let home = sandbox.tmp().join("home");
        let cli = home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(cli.join("cache")).unwrap();
        std::fs::create_dir_all(cli.join("conversations")).unwrap();
        std::fs::write(cli.join("settings.json"), r#"{"colorScheme":"dark"}"#).unwrap();
        std::fs::write(cli.join("antigravity-oauth-token"), "token").unwrap();
        std::fs::write(cli.join("conversations/one.json"), "{}").unwrap();
        std::fs::write(cli.join("cache/other.json"), "{}").unwrap();
        (sandbox, home)
    }

    #[cfg(unix)]
    fn antigravity_seed(
        home: &Path,
        exclude: &[&str],
        destination: Option<&Path>,
    ) -> Result<bool, EngineError> {
        let def = crate::engine::agent::first_party::first_party("antigravity").unwrap();
        let policy = antigravity_policy(exclude);
        let home = TrustedBase::resolve(home);
        let cancelled = AtomicBool::new(false);
        let request = SeedRequest {
            definition: &def,
            policy: &policy,
            home: Some(&home),
            data_home: None,
            relative: ".gemini",
            project: false,
            cancelled: &cancelled,
        };
        request.selects_any()?;
        request.seed(destination)
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_staging_copies_the_onboarding_leaf_and_no_sibling_cache_state() {
        let (sandbox, home) = antigravity_home();
        let onboarding = home.join(".gemini/antigravity-cli/cache/onboarding.json");
        let bytes = br#"{"onboardingComplete":true,"consumerOnboardingComplete":false}"#;
        std::fs::write(&onboarding, bytes).unwrap();
        let dest = sandbox.tmp().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        assert!(antigravity_seed(&home, &[], Some(&dest)).unwrap());
        let cli = dest.join("antigravity-cli");
        // Ordinary selected configuration is copied intact.
        assert_eq!(
            std::fs::read(cli.join("cache/onboarding.json")).unwrap(),
            bytes
        );
        assert!(cli.join("settings.json").is_file());
        assert_eq!(std::fs::read_dir(cli.join("cache")).unwrap().count(), 1);
        for absent in ["antigravity-oauth-token", "conversations"] {
            assert!(!cli.join(absent).exists(), "{absent}");
        }
        assert_eq!(std::fs::read(&onboarding).unwrap(), bytes);

        let excluded = sandbox.tmp().join("excluded");
        std::fs::create_dir_all(&excluded).unwrap();
        antigravity_seed(
            &home,
            &[".gemini/antigravity-cli/cache/onboarding.json"],
            Some(&excluded),
        )
        .unwrap();
        assert!(!excluded.join("antigravity-cli/cache").exists());
        assert!(excluded.join("antigravity-cli/settings.json").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_at_the_onboarding_leaf_or_a_file_at_cache_is_refused() {
        let (_sandbox, home) = antigravity_home();
        let leaf = home.join(".gemini/antigravity-cli/cache/onboarding.json");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(leaf.join("private"), "x").unwrap();
        assert!(antigravity_seed(&home, &[], None).is_err());

        let (_sandbox, home) = antigravity_home();
        let cache = home.join(".gemini/antigravity-cli/cache");
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::write(&cache, "{}").unwrap();
        assert!(antigravity_seed(&home, &[], None).is_err());
        // An excluded leaf never opens either entry.
        assert!(antigravity_seed(&home, &[".gemini/antigravity-cli/cache"], None).is_ok());
    }

    #[test]
    fn first_party_skill_destinations_never_equal_or_contain_settings() {
        for name in crate::data::config::agent_definition::FIRST_PARTY_AGENT_NAMES {
            let def = crate::engine::agent::first_party::first_party(name).unwrap();
            crate::engine::overlay::OverlayEngine::check_skill_delivery(
                &def,
                &crate::data::session::AgentName::new(*name).unwrap(),
                &crate::engine::overlay::SkillDeliveryCheck {
                    names: &[],
                    project: true,
                    delivers_files: true,
                    bulk_requested: false,
                },
            )
            .unwrap();
        }
    }
}
