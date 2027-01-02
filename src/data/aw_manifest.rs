//! Data shared by admission and the review UI.
//! No evaluation or secret expansion takes place here.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};

pub const TEXT_LIMIT: u64 = 256 * 1024;
pub const CONFIG_LIMIT: u64 = 1024 * 1024;
pub const COMPONENT_LIMIT: u64 = 64 * CONFIG_LIMIT;

pub fn digest(bytes: &[u8]) -> String {
    crate::data::fs::hash::sha256_hex(bytes)
}

/// Parse a manifest or lock. The error is the position only: what the parser
/// says can quote the file.
pub fn parse<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, String> {
    toml::from_str(text).map_err(|e| {
        let at = e.span().map_or(0, |s| s.start).min(text.len());
        let before = String::from_utf8_lossy(&text.as_bytes()[..at]);
        let line = before.matches('\n').count() + 1;
        let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
        format!("has a TOML error at line {line}, column {column}")
    })
}

/// One line of repository text, with everything a terminal would act on shown
/// as an escape.
fn line(text: &str) -> String {
    crate::data::config::agent_definition::escape_for_display(text).replace('\n', "\\n")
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
    pub fn parse(flags: &[String], env: Option<&str>) -> Result<(Self, Vec<String>), String> {
        let mut rest = Vec::new();
        let mut args = flags.iter();
        let mut explicit = None;
        while let Some(arg) = args.next() {
            let value = if matches!(arg.as_str(), "-m" | "--manifest") {
                args.next()
                    .filter(|s| !s.starts_with('-'))
                    .ok_or_else(|| format!("{arg:?} has no manifest path"))?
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
                    return Err(format!(
                        "{arg:?}: use separate long options instead of combined short flags"
                    ));
                }
                rest.push(arg.clone());
                continue;
            };
            if value.is_empty() || explicit.replace(value).is_some() {
                return Err(format!("{arg:?}: supply one nonempty manifest path"));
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
            _ => return Err("invalid AW_MANIFEST name".into()),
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

/// The names of the `{ env = "NAME" }` references in a hook's config.
fn references(config: &toml::Table) -> BTreeSet<String> {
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
    config.values().for_each(|v| visit(v, &mut names));
    names
}

/// What one hook, plugin or plugin hook is granted, as written, and every
/// variable its config and `permissions.env` name.
pub struct Access {
    pub owner: String,
    pub permissions: Option<String>,
    pub names: BTreeSet<String>,
}

/// The [`Access`] of everything in a manifest that parsed. aw takes the grants
/// and references of a plugin's hooks from here, never from the plugin.
pub fn access(text: &str) -> Vec<Access> {
    fn add(found: &mut Vec<Access>, owner: String, entry: &toml::Table) {
        let table = |key| entry.get(key).and_then(toml::Value::as_table);
        let permissions = table("permissions");
        let mut names = table("config").map(references).unwrap_or_default();
        let env = permissions.and_then(|p| p.get("env")?.as_array());
        names.extend(
            env.into_iter()
                .flatten()
                .filter_map(|n| n.as_str().map(String::from)),
        );
        found.push(Access {
            owner,
            permissions: permissions.map(|p| line(&toml::Value::Table(p.clone()).to_string())),
            names,
        });
    }
    let root: toml::Table = toml::from_str(text).unwrap_or_default();
    let entries = |kind| {
        let list = root.get(kind).and_then(toml::Value::as_array);
        list.into_iter().flatten().filter_map(toml::Value::as_table)
    };
    let label = |kind: &str, entry: &toml::Table, keys: &[&str]| {
        let name = keys.iter().find_map(|k| entry.get(*k)?.as_str());
        line(&format!("{kind} {:?}", name.unwrap_or_default()))
    };
    let mut found = Vec::new();
    for hook in entries("hook") {
        add(&mut found, label("hook", hook, &["name"]), hook);
    }
    for plugin in entries("plugin") {
        let owner = label("plugin", plugin, &["name", "path"]);
        add(&mut found, owner.clone(), plugin);
        let hooks = plugin.get("hooks").and_then(toml::Value::as_table);
        for (name, hook) in hooks.into_iter().flatten() {
            if let Some(hook) = hook.as_table() {
                add(&mut found, line(&format!("{owner} hook {name:?}")), hook);
            }
        }
    }
    found
}

/// One warning for each variable in `names` (with its first owner) that a
/// launch does not deliver. Never a value.
pub fn missing_variables<'a>(
    names: &'a BTreeMap<String, String>,
    delivered: &'a BTreeSet<&str>,
    requested: &'a [String],
) -> impl Iterator<Item = String> + 'a {
    let missing = names
        .iter()
        .filter(|(n, _)| !delivered.contains(n.as_str()));
    missing.map(|(name, owner)| {
        let needs = format!("aw {owner} needs {}, which", line(name));
        if requested.contains(name) {
            format!("{needs} is not set on this host.")
        } else if crate::data::config::agent_definition::is_posix_env_name(name) {
            format!("{needs} this launch does not pass. Add --overlay \"env({name})\".")
        } else {
            format!("{needs} this launch does not pass.")
        }
    })
}

/// Whether agent flags only turn on fork mode or name further directories,
/// which alone do not make a host-owned manifest need approval.
pub fn only_extends(flags: &[String]) -> bool {
    let mut args = flags.iter().peekable();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--fork" => {}
            // A switch is never a value, as in the launch's own checks.
            "--add-dir" => drop(args.next_if(|value| !value.starts_with('-'))),
            _ if flag.starts_with("--fork=") || flag.starts_with("--add-dir=") => {}
            _ => return false,
        }
    }
    true
}

impl Hook {
    pub fn secret_names(&self) -> BTreeSet<String> {
        references(&self.config)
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

/// Every input of a launch: what the approval digest covers, and the review
/// text that shows it.
#[derive(Default, Clone, PartialEq)]
pub struct Inventory {
    entries: Vec<String>,
    inputs: String,
    digests: String,
}
impl Inventory {
    pub fn add(&mut self, kind: &str, path: &str, mode: &str, hash: Option<&str>) {
        let presence = if hash.is_some() { "present" } else { "absent" };
        self.entries.push(format!(
            "{kind}\0{path}\0{presence}\0{mode}\0{}\n",
            hash.unwrap_or("")
        ));
        if kind == "selector" {
            return writeln!(self.inputs, "  configured: {}", line(path)).unwrap();
        }
        let (path, hash) = (line(&format!("{path:?}")), hash.unwrap_or("absent"));
        match kind {
            "manifest" | "lock" => {}
            "plugin-entry" if mode != "exec" => {}
            _ => writeln!(self.inputs, "  {kind} {path} {mode}").unwrap(),
        }
        writeln!(self.digests, "  {kind} {path} {hash}").unwrap();
    }

    pub fn plugin(&mut self, name: &str, root: &Path, tree: &PluginTree) {
        let shown = line(&format!("plugin {name:?} {root:?}"));
        writeln!(self.inputs, "  {shown} ({} files)", tree.len()).unwrap();
        writeln!(self.digests, "  {shown} {}", tree_digest(tree)).unwrap();
        for (entry, (mode, hash)) in tree {
            let path = root.join(entry);
            self.add("plugin-entry", &path.to_string_lossy(), mode, Some(hash));
        }
    }

    pub fn digest(&self) -> String {
        let mut entries = self.entries.clone();
        entries.sort();
        digest(format!("awman-aw-manifest-v1\0{}", entries.concat()).as_bytes())
    }

    /// The path of an input that differs, or `None` for equal digests.
    pub fn changed<'a>(&'a self, other: &'a Self) -> Option<&'a str> {
        let differs = |a: &'a Self, b: &Self| {
            let entry = a.entries.iter().find(|e| !b.entries.contains(e))?;
            entry.split('\0').nth(1)
        };
        let path = || differs(self, other).or_else(|| differs(other, self));
        (self.digest() != other.digest()).then(|| path().unwrap_or_default())
    }

    /// What a reviewer reads: who may do what first, the manifest line by
    /// line, digests last.
    pub fn review(&self, header: &str, text: &str) -> String {
        let mut out = header.to_owned();
        out.push_str("Permissions and variables:\n");
        for access in access(text) {
            if let Some(permissions) = access.permissions {
                writeln!(out, "  {} may use {permissions}", access.owner).unwrap();
            }
            for name in access.names {
                writeln!(out, "  {} reads {}", access.owner, line(&name)).unwrap();
            }
        }
        if !self.inputs.is_empty() {
            write!(out, "Other inputs:\n{}", self.inputs).unwrap();
        }
        out.push_str("Manifest:\n");
        for text in text.lines() {
            writeln!(out, "  {}", line(text)).unwrap();
        }
        let all = self.digest();
        write!(out, "SHA-256:\n{}  all inputs {all}\n", self.digests).unwrap();
        out
    }
}

/// How two reviews differ, line by line with a little context, or `None` when
/// only the whole review says it.
pub fn changes(before: &str, now: &str) -> Option<String> {
    const CONTEXT: usize = 2;
    let (old, new): (Vec<_>, Vec<_>) = (before.lines().collect(), now.lines().collect());
    if old == new || old.len() * new.len() > 4_000_000 {
        return None;
    }
    // common[i][j]: the longest common subsequence of old[i..] and new[j..].
    let mut common = vec![vec![0u32; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i][j] = if old[i] == new[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut lines) = (0, 0, Vec::new());
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            lines.push((' ', new[j]));
            (i, j) = (i + 1, j + 1);
        } else if j == new.len() || i < old.len() && common[i + 1][j] >= common[i][j + 1] {
            lines.push(('-', old[i]));
            i += 1;
        } else {
            lines.push(('+', new[j]));
            j += 1;
        }
    }
    let mut out = String::new();
    let mut skipped = false;
    for (at, (mark, text)) in lines.iter().enumerate() {
        let near = at.saturating_sub(CONTEXT)..(at + CONTEXT + 1).min(lines.len());
        if lines[near].iter().all(|(mark, _)| *mark == ' ') {
            skipped = true;
            continue;
        }
        if std::mem::take(&mut skipped) {
            out.push_str("  ...\n");
        }
        writeln!(out, "{mark} {text}").unwrap();
    }
    Some(out)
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
    #[test]
    fn reviews_list_access_first_and_escape_each_line() {
        let text = "[[hook]]\nname='shell'\nconfig={key={env='HOOK_KEY'}}\n\
                    permissions={process=['sh'],env=['HOOK_ENV']}\n# \u{9b}2J\u{202e}x\n\
                    [[plugin]]\npath='p'\npermissions.env=['PLUGIN_ENV']\n\
                    hooks.lint={config={k={env='LINT_KEY'}},permissions={fs=[{host='{cwd}'}]}}\n";
        let mut inventory = Inventory::default();
        inventory.add(
            "selector",
            "repo agents.flags.aw [\"--fork\"]",
            "",
            Some("f"),
        );
        inventory.add("manifest", "/w/aw.toml", "", Some("m1"));
        inventory.add("lock", "/w/aw.lock", "", None);
        let review = inventory.review("aw manifest x\n", text);
        let lines: Vec<_> = review.lines().collect();
        let at = |line: &str| {
            let found = lines.iter().position(|l| *l == line);
            found.unwrap_or_else(|| panic!("no {line:?} in\n{review}"))
        };
        let order = [
            at("aw manifest x"),
            at("Permissions and variables:"),
            at("  hook \"shell\" may use { env = [\"HOOK_ENV\"], process = [\"sh\"] }"),
            at("  hook \"shell\" reads HOOK_ENV"),
            at("  hook \"shell\" reads HOOK_KEY"),
            at("  plugin \"p\" reads PLUGIN_ENV"),
            at("  plugin \"p\" hook \"lint\" reads LINT_KEY"),
            at("Other inputs:"),
            at("  configured: repo agents.flags.aw [\"--fork\"]"),
            at("Manifest:"),
            at("  # \\u{9b}2J\\u{202e}x"),
            at("SHA-256:"),
            at("  manifest \"/w/aw.toml\" m1"),
            at("  lock \"/w/aw.lock\" absent"),
        ];
        assert!(order.is_sorted(), "{order:?}\n{review}");
        assert!(!review.contains(['\u{9b}', '\u{202e}']));
    }
    #[test]
    fn changes_show_what_differs_with_a_little_context() {
        let before = "a\nb\nc\nd\ne\nf\ng";
        assert_eq!(
            changes(before, "a\nb\nc\nd\nE\nf\ng").unwrap(),
            "  ...\n  c\n  d\n- e\n+ E\n  f\n  g\n"
        );
        // A moved line is both gone and new, and nothing is left out.
        assert_eq!(changes("x\ny", "y\nx").unwrap(), "- x\n  y\n+ x\n");
        assert_eq!(changes(before, before), None);
        assert_eq!(changes(&"a\n".repeat(3000), &"b\n".repeat(3000)), None);
    }
    #[test]
    fn toml_errors_give_the_position_and_no_content() {
        for (text, expected) in [
            (
                "[aw]\nkey = secret-text\n",
                "has a TOML error at line 2, column 7",
            ),
            (
                "[[hook]]\nname = 7\n",
                "has a TOML error at line 2, column 8",
            ),
        ] {
            assert_eq!(parse::<Manifest>(text).err().unwrap(), expected);
        }
    }
    #[test]
    fn only_fork_mode_and_directories_extend_a_launch() {
        for (flags, expected) in [
            (&["--fork", "--add-dir", "x", "--add-dir=y"][..], true),
            (&["--add-dir", "-mother.toml"], false),
            (&["--fork", "--model", "x"], false),
            (&["--add-dir", "x", "-m", "y"], false),
        ] {
            let flags: Vec<_> = flags.iter().map(|f| f.to_string()).collect();
            assert_eq!(only_extends(&flags), expected, "{flags:?}");
        }
    }
}
