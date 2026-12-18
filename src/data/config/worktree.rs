//! `worktree` section: naming and merge-back behaviour.

use serde::{Deserialize, Serialize};

/// The `worktree` block.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub naming: Option<WorktreeNamingConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_dirty_merge_target: Option<OnDirtyMergeTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_fix: Option<MergeFixConfig>,
}

/// Independently inherited settings for generated checkout names.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeNamingConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_separator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_separator: Option<String>,
}

/// `worktree.mergeFix`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MergeFixConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failure: Option<OnMergeFailure>,
    /// Path relative to the git root of a prompt template replacing the
    /// built-in `merge-fix-prompt.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_template: Option<String>,
}

/// `--on-dirty-merge-target` / `worktree.onDirtyMergeTarget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnDirtyMergeTarget {
    Ask,
    Commit,
    Stash,
    Fail,
}

impl std::str::FromStr for OnDirtyMergeTarget {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "commit" => Ok(Self::Commit),
            "stash" => Ok(Self::Stash),
            "fail" => Ok(Self::Fail),
            other => Err(format!(
                "unknown value '{other}' (expected ask, commit, stash or fail)"
            )),
        }
    }
}

/// `--on-merge-failure` / `worktree.mergeFix.onFailure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnMergeFailure {
    Ask,
    Agent,
    Keep,
}

impl std::str::FromStr for OnMergeFailure {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(Self::Ask),
            "agent" => Ok(Self::Agent),
            "keep" => Ok(Self::Keep),
            other => Err(format!(
                "unknown value '{other}' (expected ask, agent or keep)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::data::checkout_paths::{generate_checkout_name, NamingPurpose, NamingRequest};
    use crate::data::config::effective::{ConfigLayers, EffectiveConfig, Layer, ProjectLayer};
    use crate::data::config::{EnvSnapshot, FileKind, FlagConfig};
    use crate::data::project::{ProjectId, ProjectRevision, SetupSource};
    use serde_json::json;

    fn config(value: serde_json::Value, kind: FileKind) -> crate::data::config::file::ConfigFile {
        crate::data::config::file::ConfigFile::from_value(value, kind).unwrap()
    }
    fn effective(layers: ConfigLayers) -> EffectiveConfig {
        EffectiveConfig::resolve(layers, FlagConfig::default(), EnvSnapshot::empty()).unwrap()
    }
    fn branch(config: &EffectiveConfig) -> String {
        let policy = config.worktree_naming_policy().unwrap();
        generate_checkout_name(&NamingRequest {
            purpose: NamingPurpose::WorkItem,
            identifier: Some("ENG-123"),
            title: Some("Some issue name"),
            label: None,
            policy: &policy,
            ordinal: None,
        })
        .branch
        .as_str()
        .to_owned()
    }
    #[test]
    fn naming_resolves_leaves_and_project_setup_sources() {
        let global = config(
            json!({"worktree":{"naming":{"prefix":"connor", "prefixSeparator":"."}}}),
            FileKind::Global,
        );
        let repo = config(
            json!({"worktree":{"naming":{"partSeparator":"_", "prefixSeparator":"/"}}}),
            FileKind::Repo,
        );
        let project_file = config(
            json!({"worktree":{"naming":{"partSeparator":"-"}}}),
            FileKind::Repo,
        );
        let project = |setup_source| ProjectLayer {
            file: project_file.clone(),
            path: "/project/config.json".into(),
            root: "/project".into(),
            project_id: ProjectId::new(),
            revision: ProjectRevision::of_bytes(b"test"),
            setup_source,
        };
        let default = effective(ConfigLayers {
            global: global.clone(),
            ..Default::default()
        });
        assert_eq!(branch(&default), "connor.ENG-123-some-issue-name");
        let default_repo = effective(ConfigLayers {
            global: global.clone(),
            repo: repo.clone(),
            ..Default::default()
        });
        assert_eq!(branch(&default_repo), "connor/ENG-123_some_issue_name");
        assert_eq!(
            default_repo.source_of("worktree.naming.prefix"),
            Layer::Global
        );
        assert_eq!(
            default_repo.source_of("worktree.naming.partSeparator"),
            Layer::Repo
        );
        let primary = effective(ConfigLayers {
            global: global.clone(),
            repo: repo.clone(),
            project: Some(project(SetupSource::PrimaryRepo)),
            ..Default::default()
        });
        assert_eq!(branch(&primary), "connor/ENG-123_some_issue_name");
        let owned = effective(ConfigLayers {
            global,
            repo,
            project: Some(project(SetupSource::Project)),
            ..Default::default()
        });
        assert_eq!(branch(&owned), "connor.ENG-123-some-issue-name");
        assert_eq!(
            owned.source_of("worktree.naming.partSeparator"),
            Layer::Project
        );
        let empty = effective(ConfigLayers {
            repo: config(json!({"worktree":{"naming":{"prefix":""}}}), FileKind::Repo),
            ..Default::default()
        });
        assert_eq!(branch(&empty), "ENG-123-some-issue-name");
        assert_eq!(empty.source_of("worktree.naming.prefix"), Layer::Repo);
    }
    #[test]
    fn naming_rejects_invalid_prefix_and_combinations() {
        let error = crate::data::config::file::ConfigFile::from_value(
            json!({"worktree":{"naming":{"prefix":"connor/"}}}),
            FileKind::Repo,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("worktree.naming.prefix")
                && error.contains("connor")
                && error.contains("separator"),
            "{error}"
        );
        let config = effective(ConfigLayers {
            repo: config(
                json!({"worktree":{"naming":{"prefix":"refs", "prefixSeparator":"/"}}}),
                FileKind::Repo,
            ),
            ..Default::default()
        });
        let error = config.worktree_naming_policy().unwrap_err();
        assert_eq!(error.key, "worktree.naming.prefix");
        assert_eq!(error.layer, Layer::Repo);

        // Each file is valid alone; the combination is refused, and the
        // error names the separator and the layer that introduced it.
        let combined = effective(ConfigLayers {
            global: self::config(
                json!({"worktree":{"naming":{"prefix":"refs", "prefixSeparator":"."}}}),
                FileKind::Global,
            ),
            repo: self::config(
                json!({"worktree":{"naming":{"prefixSeparator":"/"}}}),
                FileKind::Repo,
            ),
            ..Default::default()
        });
        let error = combined.worktree_naming_policy().unwrap_err();
        assert_eq!(error.key, "worktree.naming.prefixSeparator");
        assert_eq!(error.layer, Layer::Repo);
    }
    #[test]
    fn naming_environment_overrides_one_leaf_above_files() {
        let layers = ConfigLayers {
            global: config(
                json!({"worktree":{"naming":{"prefix":"connor"}}}),
                FileKind::Global,
            ),
            repo: config(
                json!({"worktree":{"naming":{"partSeparator":"-"}}}),
                FileKind::Repo,
            ),
            env: crate::data::config::overrides::ConfigOverrides::from_env(
                &EnvSnapshot::with_overrides([("AWMAN_WORKTREE_NAMING_PART_SEPARATOR", "_")]),
                |_| Vec::new(),
            )
            .unwrap(),
            ..Default::default()
        };
        let config = effective(layers);
        assert_eq!(branch(&config), "connor/ENG-123_some_issue_name");
        assert_eq!(config.source_of("worktree.naming.prefix"), Layer::Global);
        assert_eq!(
            config.source_of("worktree.naming.partSeparator"),
            Layer::Env
        );
    }
}
