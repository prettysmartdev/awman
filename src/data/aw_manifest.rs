//! Data shared by admission, the review UI and the guest loader's trust record.
//! No evaluation or secret expansion takes place here.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const TEXT_LIMIT: u64 = 256 * 1024;
pub const CONFIG_LIMIT: u64 = 1024 * 1024;
pub const COMPONENT_LIMIT: u64 = 64 * CONFIG_LIMIT;

pub fn digest(bytes: &[u8]) -> String {
    crate::data::fs::hash::sha256_hex(bytes)
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Selector {
    Flag(String),
    EnvironmentPath(String),
    Name(String),
    Discover,
}

impl Selector {
    /// Consume selectors exactly once. Like clap's Set, repeated selectors
    /// conflict even when the values agree. No short-option clusters may hide
    /// a manifest, prompt or transport switch.
    pub fn parse(flags: &[String], env: Option<&str>) -> Result<(Self, Vec<String>), &'static str> {
        let mut rest = Vec::new();
        let mut args = flags.iter();
        let mut explicit = None;
        while let Some(arg) = args.next() {
            let value = if matches!(arg.as_str(), "-m" | "--manifest") {
                args.next()
                    .filter(|s| !s.starts_with('-'))
                    .ok_or("missing manifest path")?
                    .as_str()
            } else if let Some(path) = arg.strip_prefix("--manifest=") {
                path
            } else if let Some(path) = arg.strip_prefix("-m") {
                path.strip_prefix('=').unwrap_or(path)
            } else {
                if arg.starts_with('-')
                    && !arg.starts_with("--")
                    && arg.len() > 2
                    && !arg[1..].bytes().all(|c| c == b'v')
                {
                    return Err("use separate long options instead of combined short flags");
                }
                rest.push(arg.clone());
                continue;
            };
            if value.is_empty() || explicit.replace(value).is_some() {
                return Err("supply one nonempty manifest path");
            }
        }
        let selected = match (explicit, env) {
            (Some(path), _) => Self::Flag(path.into()),
            (_, None) => Self::Discover,
            (_, Some(s)) if s.contains('/') || s.ends_with(".toml") => {
                Self::EnvironmentPath(s.into())
            }
            (_, Some(s))
                if !s.is_empty()
                    && s.len() <= 64
                    && s.bytes().enumerate().all(|(i, b)| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || i > 0 && matches!(b, b'-' | b'_')
                    }) =>
            {
                Self::Name(s.into())
            }
            _ => return Err("invalid AW_MANIFEST name"),
        };
        Ok((selected, rest))
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Manifest {
    pub hook: Vec<Hook>,
    pub plugin: Vec<Plugin>,
    pub aw: toml::Table,
}
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Hook {
    pub source: Option<String>,
    pub name: String,
    pub path: Option<String>,
    pub sha256: Option<String>,
    pub config: toml::Table,
    pub permissions: Permissions,
}
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Permissions {
    pub process: Vec<String>,
    pub fs: Vec<Grant>,
}
#[derive(Deserialize)]
pub struct Grant {
    pub host: String,
    pub guest: Option<String>,
}
#[derive(Deserialize)]
pub struct Plugin {
    pub mcp: Option<bool>,
    pub skills: Option<bool>,
    #[serde(default)]
    pub permissions: Permissions,
    pub path: Option<String>,
    pub name: Option<String>,
    #[serde(default)]
    pub hooks: toml::Table,
}
#[derive(Deserialize, Default)]
pub struct Lock {
    pub version: Option<u32>,
    #[serde(default)]
    pub component: Vec<Pin>,
}
#[derive(Deserialize)]
pub struct Pin {
    pub hook: String,
    pub source: String,
    pub sha256: String,
}
impl Lock {
    /// Whether every named hook is pinned here or in the manifest. aw also
    /// locks its default components, so `true` is not proof of completeness.
    pub fn covers(&self, hooks: &[Hook]) -> bool {
        hooks
            .iter()
            .all(|h| h.sha256.is_some() || self.component.iter().any(|p| p.hook == h.name))
    }

    pub fn pinned(&self, hook: &Hook, path: &str) -> bool {
        let valid = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if let Some(hash) = &hook.sha256 {
            return valid(hash);
        }
        let mut pins = self.component.iter().filter(|p| p.hook == hook.name);
        self.version == Some(1)
            && pins
                .next()
                .is_some_and(|p| p.source == path && valid(&p.sha256))
            && pins.next().is_none()
    }
}

impl Hook {
    pub fn secret_names(&self) -> BTreeSet<String> {
        fn visit(v: &toml::Value, names: &mut BTreeSet<String>) {
            match v {
                toml::Value::Array(items) => items.iter().for_each(|i| visit(i, names)),
                toml::Value::Table(t) => {
                    if let Some(name) = t.get("env").and_then(toml::Value::as_str) {
                        if t.len() == 1
                            || t.len() == 2 && t.get("format").is_some_and(toml::Value::is_str)
                        {
                            names.insert(name.to_owned());
                        }
                    }
                    t.values().for_each(|i| visit(i, names));
                }
                _ => {}
            }
        }
        let mut names = BTreeSet::new();
        self.config.values().for_each(|v| visit(v, &mut names));
        names
    }

    pub fn process_file(&self) -> Option<&str> {
        if self.permissions.process.is_empty() {
            return None;
        }
        self.config.get("file")?.as_str()
    }

    /// Like aw_data::resolve::referenced_host. Grant hosts are paths in
    /// awman's guest. A grant guest is a second, WASI-local namespace.
    pub fn referenced_host(
        &self,
        file: &str,
        dir: &Path,
        cwd: &Path,
        home: &Path,
    ) -> Option<PathBuf> {
        if file.is_empty() || file.split('/').any(|p| p == "..") {
            return None;
        }
        let grants = self
            .permissions
            .fs
            .iter()
            .filter(|g| g.host != "{add-dir}")
            .map(|g| {
                let host = dir.join(
                    g.host
                        .replace("{cwd}", &cwd.to_string_lossy())
                        .replace("{home}", &home.to_string_lossy()),
                );
                let guest = g
                    .guest
                    .clone()
                    .unwrap_or_else(|| host.to_string_lossy().into_owned());
                (host, guest)
            });
        if !file.starts_with('/') {
            return Some(grants.into_iter().next()?.0.join(file));
        }
        grants
            .filter_map(|(host, guest)| {
                let base = guest.trim_end_matches('/');
                let rest = file.strip_prefix(base)?;
                (rest.is_empty() || rest.starts_with('/'))
                    .then(|| (base.len(), host.join(rest.trim_start_matches('/'))))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, p)| p)
    }
}

/// Keys are portable UTF-8 paths, sorted bytewise like the loader.
pub type PluginTree = BTreeMap<String, (&'static str, String)>;
pub fn tree_digest(entries: &PluginTree) -> String {
    let mut hash = Sha256::new();
    for (path, (kind, sum)) in entries {
        hash.update(format!("{path}\0{kind}\0{sum}\n"));
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Default)]
pub struct Inventory(Vec<String>);
impl Inventory {
    pub fn add(&mut self, kind: &str, path: &str, mode: &str, hash: Option<&str>) {
        let presence = if hash.is_some() { "present" } else { "absent" };
        self.0.push(format!(
            "{kind}\0{path}\0{presence}\0{mode}\0{}\n",
            hash.unwrap_or("")
        ));
    }
    pub fn digest(mut self) -> String {
        self.0.sort();
        digest(format!("awman-aw-manifest-v1\0{}", self.0.concat()).as_bytes())
    }
}

/// Deliberately not Debug: the raw manifest is only shown in exact review.
#[derive(Serialize)]
pub struct Record {
    pub path: PathBuf,
    pub manifest: String,
    pub lock: Option<String>,
    pub plugins: BTreeMap<String, String>,
    pub files: BTreeMap<PathBuf, String>,
}
impl Record {
    pub fn filename(&self) -> String {
        format!("{}.json", digest(self.path.to_string_lossy().as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selector_precedence_and_duplicates() {
        let parse = |args: &[&str], env| {
            Selector::parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), env)
        };
        for args in [
            &["-m", "a"][..],
            &["--manifest", "a"],
            &["--manifest=a"],
            &["-ma"],
        ] {
            assert_eq!(
                parse(args, Some("ignored")).unwrap(),
                (Selector::Flag("a".into()), vec![])
            );
        }
        for args in [
            &["-m", "a", "--manifest=a"][..],
            &["--manifest"],
            &["-m", "--message"],
            &["--manifest="],
            &["-vmx"],
        ] {
            assert!(parse(args, None).is_err());
        }
        assert_eq!(
            parse(&["--note=--manifest=other"], Some("work")).unwrap(),
            (
                Selector::Name("work".into()),
                vec!["--note=--manifest=other".into()]
            )
        );
        for path in ["work.toml", "team/name"] {
            assert_eq!(
                parse(&[], Some(path)).unwrap().0,
                Selector::EnvironmentPath(path.into())
            );
        }
        assert_eq!(parse(&[], None).unwrap().0, Selector::Discover);
    }
    #[test]
    fn references_are_shapes_and_process_files_follow_grants() {
        let m: Manifest = toml::from_str(include_str!(
            "../../tests/fixtures/aw/manifests/secrets/aw.toml"
        ))
        .unwrap();
        let names: Vec<_> = m.hook.iter().flat_map(Hook::secret_names).collect();
        assert_eq!(names, ["ANTHROPIC_API_KEY", "GH_TOKEN", "MCP_TOKEN"]);
        for (text, expected) in [
            (
                include_str!("../../tests/fixtures/aw/manifests/process-config/aw.toml"),
                Some("/workspace/tools/.mcp.json"),
            ),
            (
                include_str!("../../tests/fixtures/aw/manifests/process-config-absolute/aw.toml"),
                Some("/workspace/tools/mcp.json"),
            ),
            (
                include_str!("../../tests/fixtures/aw/manifests/process-config-escape/aw.toml"),
                None,
            ),
        ] {
            let m: Manifest = toml::from_str(text).unwrap();
            let hook = &m.hook[1];
            assert_eq!(
                hook.referenced_host(
                    hook.process_file().unwrap(),
                    Path::new("/elsewhere"),
                    Path::new("/workspace"),
                    Path::new("/home/awman")
                )
                .as_deref(),
                expected.map(Path::new)
            );
        }
    }
}
