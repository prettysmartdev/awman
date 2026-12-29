//! `ci/agent-images.toml`: which default images exist, and why the others
//! do not. Loading validates the list against `templates/`.
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::{collections::BTreeSet, path::Path};

pub const LIST_PATH: &str = "ci/agent-images.toml";
pub const SCHEMA: u32 = 1;
/// `127.0.0.1:<port>/<path>`: publish to a local throwaway registry instead.
pub const LOCAL_REGISTRY_ENV: &str = "AWMAN_IMAGES_LOCAL_REGISTRY";
/// Templates that are not agents and have no entry of their own.
const NOT_AGENTS: &[&str] = &["base", "project", "custom"];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageList {
    pub schema: u32,
    pub registry: String,
    pub namespace: String,
    pub platforms: Vec<String>,
    pub nightly_keep_days: u32,
    pub nightly_refresh_days: u32,
    pub base: Base,
    #[serde(default, rename = "agent")]
    pub agents: Vec<Agent>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Base {
    pub template: String,
    pub from: String,
    pub max_compressed_mib: u64,
    pub tools: Vec<String>,
    /// As for an agent: licence texts to add.
    #[serde(default)]
    pub notices: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub name: String,
    pub licence: String,
    pub source: String,
    pub reviewed: String,
    pub publish: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub agreement: Option<String>,
    #[serde(default)]
    pub agreed: Option<bool>,
    #[serde(default)]
    pub version: Vec<String>,
    #[serde(default)]
    pub max_compressed_mib: Option<u64>,
    /// A folder under `ci/agent-images/notices/` with licence texts to add.
    #[serde(default)]
    pub notices: Option<String>,
}

/// One image that is built, tested and published.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// `awman-base` or `awman-<agent>`: the package name.
    pub name: String,
    /// `ghcr.io/prettysmartdev/awman-<agent>`.
    pub repository: String,
    /// `templates/Dockerfile.<template>`.
    pub template: String,
    /// `None` for the base.
    pub agent: Option<String>,
    pub version: Vec<String>,
    pub max_compressed_mib: u64,
    pub notices: Option<String>,
}

impl Agent {
    /// Published now: the licence allows it and any required agreement is made.
    pub fn published(&self) -> bool {
        self.publish && (self.agreement.is_none() || self.agreed == Some(true))
    }
    /// Why the agent has no default image, for messages and docs.
    pub fn held_back(&self) -> Option<String> {
        if !self.publish {
            return Some(self.reason.clone().unwrap_or_default());
        }
        match (&self.agreement, self.agreed) {
            (Some(terms), agreed) if agreed != Some(true) => {
                Some(format!("waits for the maintainer's agreement to {terms}"))
            }
            _ => None,
        }
    }
}

impl ImageList {
    pub fn repository(&self, name: &str) -> String {
        // A dry run may send every image to a throwaway registry on this
        // machine. Only a loopback address is accepted, so the variable can
        // never point the publish steps at another real registry.
        if let Ok(prefix) = std::env::var(LOCAL_REGISTRY_ENV) {
            if prefix.starts_with("127.0.0.1:") || prefix.starts_with("localhost:") {
                return format!("{}/{name}", prefix.trim_end_matches('/'));
            }
        }
        format!("{}/{}/{name}", self.registry, self.namespace)
    }
    /// The base first, then every published agent in list order.
    pub fn images(&self) -> Vec<Image> {
        let mut out = vec![Image {
            name: "awman-base".into(),
            repository: self.repository("awman-base"),
            template: self.base.template.clone(),
            agent: None,
            version: Vec::new(),
            max_compressed_mib: self.base.max_compressed_mib,
            notices: self.base.notices.clone(),
        }];
        for a in self.agents.iter().filter(|a| a.published()) {
            let name = format!("awman-{}", a.name);
            out.push(Image {
                repository: self.repository(&name),
                name,
                template: a.name.clone(),
                agent: Some(a.name.clone()),
                version: a.version.clone(),
                max_compressed_mib: a.max_compressed_mib.unwrap_or(1024),
                notices: a.notices.clone(),
            });
        }
        out
    }
    pub fn image(&self, name: &str) -> Result<Image> {
        self.images()
            .into_iter()
            .find(|i| i.name == name)
            .with_context(|| format!("{name} is not a published image in {LIST_PATH}"))
    }
}

pub fn parse(text: &str) -> Result<ImageList> {
    let list: ImageList = toml::from_str(text).with_context(|| LIST_PATH.to_string())?;
    ensure!(
        list.schema == SCHEMA,
        "{LIST_PATH}: schema {} is not {SCHEMA}",
        list.schema
    );
    let host = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-._:".contains(&b))
    };
    ensure!(
        host(&list.registry),
        "{LIST_PATH}: registry is not a host name"
    );
    ensure!(
        host(&list.namespace) && !list.namespace.contains(':'),
        "{LIST_PATH}: namespace must be lower-case"
    );
    ensure!(
        list.platforms == ["linux/amd64", "linux/arm64"],
        "{LIST_PATH}: platforms must be linux/amd64 and linux/arm64"
    );
    // An image pushed by digest can wait this long for its release tag: its
    // archives allow a rerun for 14 days, and the evidence of that rerun is
    // valid for another 14.
    ensure!(
        list.nightly_keep_days > 28,
        "{LIST_PATH}: nightly_keep_days must be more than the 28 days an untagged release image may wait"
    );
    ensure!(
        list.nightly_refresh_days >= 1,
        "{LIST_PATH}: nightly_refresh_days"
    );
    ensure!(
        list.base.from.contains("@sha256:"),
        "{LIST_PATH}: base.from must be pinned by digest"
    );
    let mut seen = BTreeSet::new();
    for a in &list.agents {
        let ok = !a.name.is_empty()
            && a.name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        ensure!(ok, "{LIST_PATH}: agent name {:?}", a.name);
        ensure!(
            seen.insert(&a.name),
            "{LIST_PATH}: agent {} is listed twice",
            a.name
        );
        ensure!(
            !a.licence.is_empty() && a.source.starts_with("https://"),
            "{LIST_PATH}: agent {} needs a licence and an https source",
            a.name
        );
        ensure!(
            a.reviewed.len() == 10
                && awman_time::NaiveDate::parse_from_str(&a.reviewed, "%Y-%m-%d").is_ok(),
            "{LIST_PATH}: agent {} needs reviewed = \"YYYY-MM-DD\"",
            a.name
        );
        if a.publish {
            ensure!(
                a.reason.is_none() && !a.version.is_empty(),
                "{LIST_PATH}: published agent {} needs a version command and no reason",
                a.name
            );
            ensure!(
                a.agreement.is_some() == a.agreed.is_some(),
                "{LIST_PATH}: agent {}: agreement and agreed go together",
                a.name
            );
        } else {
            ensure!(
                a.reason.as_deref().is_some_and(|r| !r.trim().is_empty()),
                "{LIST_PATH}: agent {} is not published and needs a reason",
                a.name
            );
            ensure!(
                a.agreement.is_none() && a.agreed.is_none() && a.version.is_empty(),
                "{LIST_PATH}: agent {} is not published and takes only a reason",
                a.name
            );
        }
    }
    Ok(list)
}

/// Load the list and hold it against `templates/`: every agent template has
/// an entry, every entry has a template, and the base pin matches its recipe.
pub fn load(root: &Path) -> Result<ImageList> {
    let text =
        std::fs::read_to_string(root.join(LIST_PATH)).with_context(|| LIST_PATH.to_string())?;
    let list = parse(&text)?;
    let mut templates = BTreeSet::new();
    for entry in std::fs::read_dir(root.join("templates")).context("templates/")? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_prefix("Dockerfile.") {
            templates.insert(stem.to_string());
        }
    }
    for a in &list.agents {
        if !templates.contains(&a.name) {
            // An agent whose template has not landed yet may be listed as not published.
            ensure!(
                !a.publish,
                "{LIST_PATH}: published agent {} has no templates/Dockerfile.{}",
                a.name,
                a.name
            );
        }
    }
    for t in &templates {
        if NOT_AGENTS.contains(&t.as_str()) {
            continue;
        }
        if !list.agents.iter().any(|a| &a.name == t) {
            bail!("templates/Dockerfile.{t} has no entry in {LIST_PATH}: say whether its licence allows publishing it");
        }
    }
    let recipe = std::fs::read_to_string(
        root.join("templates")
            .join(format!("Dockerfile.{}", list.base.template)),
    )
    .context("base template")?;
    let from = recipe
        .lines()
        .find_map(|l| l.strip_prefix("FROM "))
        .context("base template has no FROM line")?;
    ensure!(
        from.trim() == list.base.from,
        "{LIST_PATH}: base.from differs from the FROM line of templates/Dockerfile.{}",
        list.base.template
    );
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_list() -> ImageList {
        load(&crate::gates::root()).unwrap()
    }

    #[test]
    fn the_committed_list_loads_and_publishes_only_cleared_agents() {
        let list = repo_list();
        let names: Vec<String> = list.images().into_iter().map(|i| i.name).collect();
        assert_eq!(names[0], "awman-base");
        for held in ["copilot", "cline", "cursor", "antigravity"] {
            assert!(!names.contains(&format!("awman-{held}")), "{held}");
        }
        assert!(names.contains(&"awman-codex".to_string()));
        assert_eq!(
            list.repository("awman-codex"),
            "ghcr.io/prettysmartdev/awman-codex"
        );
    }

    #[test]
    fn an_agent_that_needs_an_agreement_waits_for_it() {
        let text = std::fs::read_to_string(crate::gates::root().join(LIST_PATH)).unwrap();
        // Whatever the committed answer is, test both.
        let waiting = parse(&text.replace("agreed = true", "agreed = false")).unwrap();
        let claude = waiting.agents.iter().find(|a| a.name == "claude").unwrap();
        assert_eq!(claude.agreed, Some(false));
        assert!(!claude.published());
        assert!(claude.held_back().unwrap().contains("agreement"));
        assert!(!waiting.images().iter().any(|i| i.name == "awman-claude"));
        let agreed = parse(&text.replace("agreed = false", "agreed = true")).unwrap();
        assert!(agreed.images().iter().any(|i| i.name == "awman-claude"));
    }

    #[test]
    fn a_held_back_agent_needs_a_reason_and_a_published_one_a_version() {
        let text = std::fs::read_to_string(crate::gates::root().join(LIST_PATH)).unwrap();
        let no_reason = text.replace(
            "reason = \"its terms grant no right to redistribute the CLI\"\n",
            "",
        );
        assert!(format!("{:#}", parse(&no_reason).unwrap_err()).contains("needs a reason"));
        let no_version = text.replace("version = [\"codex\", \"--version\"]\n", "");
        assert!(format!("{:#}", parse(&no_version).unwrap_err()).contains("version command"));
        let unpinned = text.replace("@sha256:", ":");
        assert!(parse(&unpinned).is_err());
    }
}
