//! `workItems` section: local work item files and trusted external sources.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Default work items directory, relative to the repo root.
pub const DEFAULT_WORK_ITEMS_DIR: &str = "aspec/work-items";
/// Template file name inside the work items directory.
pub const DEFAULT_WORK_ITEM_TEMPLATE: &str = "0000-template.md";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum WorkItemSource {
    #[default]
    Local,
    Github,
    Linear,
    Http {
        name: String,
    },
    /// An unrecognized persisted value. Kept so config loading can warn and
    /// work-item operations can fail closed rather than silently use local.
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkItemConfigError {
    #[error(
        "unknown work item source `{value}` (expected `local`, `github`, `linear`, or `http:<name>`)"
    )]
    UnknownSource { value: String },
    #[error("workItems.linear.teamId must be a Linear team UUID")]
    InvalidLinearTeamId { value: String },
    #[error(
        "workItems.source is \"linear\" but workItems.linear.teamId is not set; set it to the \
         UUID of the team new issues belong to"
    )]
    MissingLinearTeamId,
    #[error("invalid work item provider name `{name}` (must match [a-z0-9][a-z0-9_-]{{0,62}})")]
    InvalidProviderName { name: String },
    #[error("unknown work item provider `{name}`")]
    UnknownProvider { name: String },
    #[error("invalid baseUrl for work item provider `{name}`: {reason}")]
    InvalidBaseUrl { name: String, reason: String },
    #[error("invalid tokenEnv for work item provider `{name}`")]
    InvalidTokenEnv { name: String },
    #[error("work item provider `{name}` is untrusted outside the global config file")]
    UntrustedProviderOverride { name: String },
}

impl WorkItemSource {
    pub fn parse(value: &str) -> Result<Self, WorkItemConfigError> {
        match value {
            "local" => Ok(Self::Local),
            "github" => Ok(Self::Github),
            "linear" => Ok(Self::Linear),
            _ => match value.strip_prefix("http:") {
                Some(name) => {
                    validate_provider_name(name)?;
                    Ok(Self::Http { name: name.into() })
                }
                None => Err(WorkItemConfigError::UnknownSource {
                    value: value.into(),
                }),
            },
        }
    }

    pub fn as_config_value(&self) -> String {
        match self {
            Self::Local => "local".into(),
            Self::Github => "github".into(),
            Self::Linear => "linear".into(),
            Self::Http { name } => format!("http:{name}"),
            Self::Invalid(value) => value.clone(),
        }
    }
}

impl Serialize for WorkItemSource {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.as_config_value())
    }
}

impl<'de> Deserialize<'de> for WorkItemSource {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(Self::parse(&value).unwrap_or(Self::Invalid(value)))
    }
}

pub fn validate_provider_name(name: &str) -> Result<(), WorkItemConfigError> {
    if crate::data::config::fields::is_valid_map_name(name) {
        Ok(())
    } else {
        Err(WorkItemConfigError::InvalidProviderName { name: name.into() })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkItemProviderConfig {
    pub base_url: String,
    pub token_env: String,
}

impl WorkItemProviderConfig {
    pub fn validate(&self, name: &str) -> Result<(), WorkItemConfigError> {
        validate_provider_name(name)?;
        let invalid = |reason: &str| WorkItemConfigError::InvalidBaseUrl {
            name: name.into(),
            reason: reason.into(),
        };
        let url = reqwest::Url::parse(&self.base_url).map_err(|e| invalid(&e.to_string()))?;
        if !matches!(url.scheme(), "https" | "http") {
            return Err(invalid("must use https, or http on loopback"));
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid("userinfo, query, and fragment are not allowed"));
        }
        if url.scheme() == "http" && !is_loopback_host(&url) {
            return Err(invalid(
                "http is allowed only for literal loopback addresses",
            ));
        }
        if !valid_env_name(&self.token_env) {
            return Err(WorkItemConfigError::InvalidTokenEnv { name: name.into() });
        }
        Ok(())
    }
}

/// Whether `url` names a loopback host: `localhost` or a literal loopback
/// IPv4/IPv6 address. Shared by config validation and the HTTP transport so the
/// two never disagree about which `http` base URLs are allowed.
pub fn is_loopback_host(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// The `workItems.linear` block. It names only the team new issues belong to:
/// the API host is fixed and the key comes from `LINEAR_API_KEY`, so
/// `deny_unknown_fields` rejects any attempt to configure either.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LinearWorkItemsConfig {
    /// Team UUID used when creating an issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
}

/// The canonical (lowercase) form of a `workItems.linear.teamId` value.
pub fn parse_linear_team_id(value: &str) -> Result<String, WorkItemConfigError> {
    crate::data::work_item_ref::canonical_uuid(value).ok_or_else(|| {
        WorkItemConfigError::InvalidLinearTeamId {
            value: value.into(),
        }
    })
}

/// The `workItems` block. Provider definitions are trusted global config;
/// repo config may only select a provider by name.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkItemsConfig {
    /// Work items directory (relative to the repo root, or absolute).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Work item template (relative to the repo root, or absolute).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<WorkItemSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<BTreeMap<String, WorkItemProviderConfig>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear: Option<LinearWorkItemsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<GithubWorkItemsConfig>,
}

/// `workItems.github`: project settings only.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GithubWorkItemsConfig {
    /// `owner/repo` whose issues a bare number resolves to for a project with
    /// project-owned setup, instead of the primary repository's origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
}

/// Parse a `workItems.github.repository` value: exactly `owner/repo`.
pub fn parse_github_repository_setting(
    value: &str,
) -> Result<crate::data::work_item_ref::GithubRepository, String> {
    let invalid = || format!("{value:?} is not a GitHub repository of the form owner/repo");
    if value.trim() != value || value.matches('/').count() != 1 || value.contains('#') {
        return Err(invalid());
    }
    match crate::data::work_item_ref::WorkItemRef::parse(&format!("{value}#1")) {
        Ok(crate::data::work_item_ref::WorkItemRef::Github {
            repository: Some(repository),
            ..
        }) => Ok(repository),
        _ => Err(invalid()),
    }
}

impl WorkItemsConfig {
    pub fn validate_providers(&self) -> Result<(), WorkItemConfigError> {
        for (name, provider) in self.providers.iter().flatten() {
            provider.validate(name)?;
        }
        Ok(())
    }

    /// `github.repository`, when present, is `owner/repo`.
    pub fn validate_github(&self) -> Result<(), String> {
        if let Some(repository) = self.github.as_ref().and_then(|g| g.repository.as_deref()) {
            parse_github_repository_setting(repository)?;
        }
        Ok(())
    }

    /// `linear.teamId`, when present, is a UUID.
    pub fn validate_linear(&self) -> Result<(), WorkItemConfigError> {
        if let Some(team_id) = self.linear.as_ref().and_then(|l| l.team_id.as_deref()) {
            parse_linear_team_id(team_id)?;
        }
        Ok(())
    }
}

/// Under primary-repository setup, work items live in the primary repository.
/// A project-layer `workItems.dir` would silently read the project folder
/// instead and hide the primary's own directory, so it is refused.
pub fn refuse_project_work_item_settings(
    project_file: &crate::data::config::ConfigFile,
    setup_source: crate::data::project::SetupSource,
) -> Result<(), String> {
    if setup_source == crate::data::project::SetupSource::PrimaryRepo
        && project_file
            .work_items
            .as_ref()
            .is_some_and(|w| w.dir.is_some())
    {
        return Err(
            "workItems.dir in project settings is not allowed when the project uses its \
                    primary repository's setup; set it in the primary repository's \
                    .awman/config.json, or switch the project to project-owned setup"
                .into(),
        );
    }
    if setup_source == crate::data::project::SetupSource::PrimaryRepo
        && project_file
            .work_items
            .as_ref()
            .and_then(|w| w.github.as_ref())
            .is_some_and(|g| g.repository.is_some())
    {
        return Err(
            "workItems.github.repository is only allowed for a project with project-owned \
             setup; with primary-repository setup, GitHub issues come from the primary \
             repository's origin"
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::config::effective::{ConfigLayers, EffectiveConfig};
    use crate::data::config::env::EnvSnapshot;
    use crate::data::config::file::{ConfigFile, FileKind};
    use crate::data::config::{fields, ConfigOverrides};

    #[test]
    fn http_base_urls_are_accepted_only_on_loopback() {
        let provider = |base_url: &str| WorkItemProviderConfig {
            base_url: base_url.into(),
            token_env: "TRACKER_TOKEN".into(),
        };
        for base in [
            "http://127.0.0.1:8080/items",
            "http://[::1]:8080/items",
            "http://localhost:8080/items",
            "http://LOCALHOST/items",
            "https://tracker.example/items",
        ] {
            assert_eq!(provider(base).validate("tracker"), Ok(()), "{base}");
        }
        for base in [
            "http://10.0.0.1/items",
            "http://[2001:db8::1]/items",
            "http://tracker.example/items",
            "http://localhost.evil.example/items",
        ] {
            assert!(provider(base).validate("tracker").is_err(), "{base}");
        }
    }

    #[test]
    fn source_serializes_as_a_single_config_string() {
        let config = WorkItemsConfig {
            source: Some(WorkItemSource::Http {
                name: "issues".into(),
            }),
            ..Default::default()
        };
        let value = serde_json::to_value(&config).unwrap();
        assert_eq!(value["source"], "http:issues");
        assert_eq!(
            serde_json::from_value::<WorkItemsConfig>(value).unwrap(),
            config
        );
    }

    #[test]
    fn parses_accepted_sources_and_preserves_unknown_values() {
        assert_eq!(WorkItemSource::default(), WorkItemSource::Local);
        assert_eq!(
            WorkItemSource::parse("local").unwrap(),
            WorkItemSource::Local
        );
        assert_eq!(
            WorkItemSource::parse("github").unwrap(),
            WorkItemSource::Github
        );
        assert_eq!(
            WorkItemSource::parse("http:issues").unwrap(),
            WorkItemSource::Http {
                name: "issues".into()
            }
        );
        let unknown: WorkItemsConfig = serde_json::from_str(r#"{"source":"mystery"}"#).unwrap();
        assert_eq!(
            unknown.source,
            Some(WorkItemSource::Invalid("mystery".into()))
        );
        assert!(WorkItemSource::parse("mystery").is_err());
        assert!(WorkItemSource::parse("http:missing-provider").is_ok());
        assert!(WorkItemSource::parse("http:").is_err());
    }

    #[test]
    fn provider_names_and_urls_are_validated() {
        assert!(validate_provider_name("a-1_ok").is_ok());
        assert!(validate_provider_name("Bad").is_err());
        let config = WorkItemProviderConfig {
            base_url: "https://issues.example/api".into(),
            token_env: "ISSUES_TOKEN".into(),
        };
        assert!(config.validate("issues").is_ok());
        assert!(WorkItemProviderConfig {
            base_url: "http://example.com".into(),
            ..config.clone()
        }
        .validate("issues")
        .is_err());
        assert!(WorkItemProviderConfig {
            token_env: "TOKEN-SECRET".into(),
            ..config
        }
        .validate("issues")
        .is_err());
    }

    #[test]
    fn source_set_validation_rejects_unknown_values() {
        let key = crate::data::config::fields::resolve("workItems.source").unwrap();
        assert_eq!(
            crate::data::config::fields::parse_input(key.key, "github").unwrap(),
            serde_json::json!("github")
        );
        assert!(crate::data::config::fields::parse_input(key.key, "elsewhere").is_err());
    }

    #[test]
    fn repo_provider_definitions_are_rejected_by_scope_validation() {
        let value = serde_json::json!({
            "workItems": { "providers": { "team": {
                "baseUrl": "https://issues.example",
                "tokenEnv": "ISSUES_TOKEN"
            }}}
        });
        let error =
            crate::data::config::ConfigFile::from_value(value, crate::data::config::FileKind::Repo)
                .unwrap_err()
                .to_string();
        assert!(error.contains("global config file"), "{error}");
    }

    const TEAM: &str = "5e1f0000-0000-4000-8000-0000000000ab";

    fn repo_file(work_items: serde_json::Value) -> Result<ConfigFile, crate::data::DataError> {
        ConfigFile::from_value(
            serde_json::json!({ "workItems": work_items }),
            FileKind::Repo,
        )
    }

    fn effective(repo: ConfigFile, env: &EnvSnapshot) -> EffectiveConfig {
        EffectiveConfig::resolve(
            ConfigLayers {
                repo,
                env: ConfigOverrides::from_env(env, |_| Vec::new()).unwrap(),
                ..Default::default()
            },
            Default::default(),
            env.clone(),
        )
        .unwrap()
    }

    #[test]
    fn linear_source_and_team_round_trip() {
        let value = serde_json::json!({
            "source": "linear",
            "linear": { "teamId": TEAM }
        });
        let config: WorkItemsConfig = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(config.source, Some(WorkItemSource::Linear));
        assert_eq!(
            config.linear,
            Some(LinearWorkItemsConfig {
                team_id: Some(TEAM.into())
            })
        );
        assert_eq!(serde_json::to_value(&config).unwrap(), value);
        assert_eq!(
            WorkItemSource::parse("linear").unwrap(),
            WorkItemSource::Linear
        );
        assert_eq!(WorkItemSource::Linear.as_config_value(), "linear");
        for value in ["Linear", "linear:", "linear:ENG"] {
            assert!(WorkItemSource::parse(value).is_err(), "{value}");
        }

        let effective = effective(repo_file(value).unwrap(), &EnvSnapshot::default());
        assert_eq!(effective.work_item_source(), Ok(WorkItemSource::Linear));
        assert_eq!(effective.linear_team_id(), Ok(Some(TEAM.into())));
        assert!(effective.load_warnings().is_empty());
    }

    #[test]
    fn the_unset_source_stays_local_and_linear_needs_no_team_to_read() {
        let unset = effective(ConfigFile::default(), &EnvSnapshot::default());
        assert_eq!(unset.work_item_source(), Ok(WorkItemSource::Local));
        assert_eq!(unset.linear_team_id(), Ok(None));
        for value in [
            serde_json::json!({ "source": "linear" }),
            serde_json::json!({ "source": "linear", "linear": {} }),
        ] {
            let linear = effective(repo_file(value).unwrap(), &EnvSnapshot::default());
            assert_eq!(linear.work_item_source(), Ok(WorkItemSource::Linear));
            assert_eq!(linear.linear_team_id(), Ok(None));
            assert!(linear.load_warnings().is_empty());
        }
    }

    #[test]
    fn repo_config_cannot_choose_a_linear_host_variable_or_token() {
        for key in ["apiUrl", "baseUrl", "tokenEnv", "apiKey", "token"] {
            let value = serde_json::json!({ "linear": { "teamId": TEAM, key: "x" } });
            assert!(repo_file(value.clone()).is_err(), "{key}");
            assert!(
                serde_json::from_value::<WorkItemsConfig>(value).is_err(),
                "{key}"
            );
            let path = format!("workItems.linear.{key}");
            assert!(fields::resolve(&path).is_err(), "{path}");
        }
    }

    #[test]
    fn linear_team_id_must_be_a_uuid_in_every_input() {
        let key = fields::resolve("workItems.linear.teamId").unwrap().key;
        assert_eq!(key.scope, fields::KeyScope::Repo);
        assert!(!key.sensitive);
        for bad in ["", "ENG", "5e1f000000004000800000000000ab", "{x}"] {
            let error = repo_file(serde_json::json!({ "linear": { "teamId": bad } }))
                .unwrap_err()
                .to_string();
            assert!(error.contains("workItems.linear.teamId"), "{error}");
            assert!(fields::parse_input(key, bad).is_err(), "{bad:?}");
            let env = EnvSnapshot::with_overrides([("AWMAN_WORK_ITEMS_LINEAR_TEAM_ID", bad)]);
            // An empty variable is "unset", not a value.
            assert_eq!(
                ConfigOverrides::from_env(&env, |_| Vec::new()).is_err(),
                !bad.is_empty(),
                "{bad:?}"
            );
            // An override that skipped input parsing is refused at merge time.
            let layers = ConfigLayers {
                set: ConfigOverrides::new(vec![(
                    "workItems.linear.teamId".into(),
                    serde_json::json!(bad),
                )]),
                ..Default::default()
            };
            assert!(
                EffectiveConfig::resolve(layers, Default::default(), env).is_err(),
                "{bad:?}"
            );
        }
        assert_eq!(
            fields::parse_input(key, TEAM).unwrap(),
            serde_json::json!(TEAM)
        );
        assert_eq!(
            fields::parse_input(key, "null").unwrap(),
            serde_json::Value::Null
        );
    }

    #[test]
    fn linear_team_id_is_lowercased_and_the_environment_wins_over_the_file() {
        let upper = TEAM.to_ascii_uppercase();
        let file = || repo_file(serde_json::json!({ "linear": { "teamId": upper } })).unwrap();
        assert_eq!(
            effective(file(), &EnvSnapshot::default()).linear_team_id(),
            Ok(Some(TEAM.into()))
        );
        let other = "1a2b3c4d-0000-4000-8000-abcdefabcdef";
        let env = EnvSnapshot::with_overrides([("AWMAN_WORK_ITEMS_LINEAR_TEAM_ID", other)]);
        assert_eq!(
            effective(file(), &env).linear_team_id(),
            Ok(Some(other.into()))
        );
    }

    #[test]
    fn linear_settings_do_not_select_or_disturb_another_source() {
        for source in ["local", "github"] {
            let file = repo_file(serde_json::json!({
                "source": source,
                "linear": { "teamId": TEAM }
            }))
            .unwrap();
            let config = effective(file, &EnvSnapshot::default());
            assert_eq!(
                config.work_item_source(),
                Ok(WorkItemSource::parse(source).unwrap())
            );
            assert!(config.load_warnings().is_empty());
        }
    }

    #[test]
    fn an_invalid_team_id_is_refused_when_layers_are_resolved() {
        // Built directly, so file loading has not had a chance to refuse it.
        let repo = ConfigFile {
            work_items: Some(WorkItemsConfig {
                linear: Some(LinearWorkItemsConfig {
                    team_id: Some("not-a-uuid".into()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let error = EffectiveConfig::from_files(
            Default::default(),
            repo,
            Default::default(),
            Default::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("workItems.linear.teamId"), "{error}");
    }

    #[test]
    fn linear_credential_and_test_endpoint_come_only_from_the_environment() {
        use crate::data::config::env::{
            AWMAN_TEST_ISOLATION, AWMAN_TEST_LINEAR_API_URL, LINEAR_API_KEY,
        };
        let empty = EnvSnapshot::with_overrides([(LINEAR_API_KEY, "")]);
        assert_eq!(empty.linear_api_key(), None);
        assert_eq!(EnvSnapshot::default().linear_api_key(), None);
        let set = EnvSnapshot::with_overrides([(LINEAR_API_KEY, "key")]);
        assert_eq!(set.linear_api_key(), Some("key"));

        let url = "http://127.0.0.1:9/graphql";
        for isolation in ["", "0", "off"] {
            let env = EnvSnapshot::with_overrides([
                (AWMAN_TEST_ISOLATION, isolation),
                (AWMAN_TEST_LINEAR_API_URL, url),
            ]);
            assert_eq!(env.test_linear_api_url(), None, "{isolation:?}");
        }
        let isolated = EnvSnapshot::with_overrides([
            (AWMAN_TEST_ISOLATION, "1"),
            (AWMAN_TEST_LINEAR_API_URL, url),
        ]);
        assert_eq!(isolated.test_linear_api_url(), Some(url));
        // Never read as a config variable.
        assert!(ConfigOverrides::from_env(&isolated, |_| Vec::new())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn unknown_provider_does_not_resolve_as_local_and_warns() {
        let config = crate::data::config::EffectiveConfig::from_files(
            crate::data::config::ConfigFile::default(),
            serde_json::from_value(serde_json::json!({
                "workItems": { "source": "http:missing" }
            }))
            .unwrap(),
            Default::default(),
            Default::default(),
        )
        .unwrap();
        assert!(matches!(
            config.work_item_source(),
            Err(WorkItemConfigError::UnknownProvider { .. })
        ));
        assert!(!config.load_warnings().is_empty());
    }
}
