use super::{
    home::{relocation, Home, CONFIG_ROOTS, GUEST_HOME},
    unsafe_input, Refusal,
};
use crate::data::{
    aw_manifest::{
        digest, tree_digest, Inventory, Lock, Manifest, Plugin, PluginTree, Record, Selector,
        COMPONENT_LIMIT, CONFIG_LIMIT, TEXT_LIMIT,
    },
    config::{
        effective::Layer,
        host_settings::HostCopyPolicy,
        overlays::{OverlaySource, TypedOverlay},
    },
    fs::{
        agent_trust::{AwManifestTrustStore, TrustKey},
        aw_inputs,
        data_paths::data_home,
        safe_tree::{host_copy_skips, TreeTrust},
    },
    session::{AgentName, Session},
};
use crate::engine::{
    agent::{resolve_agent_flags, AgentEngine, AgentRunOptions},
    error::EngineError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) fn conflict(name: &str, reason: &str) -> EngineError {
    EngineError::AgentModeConflict {
        agent: "aw".into(),
        selector: name.into(),
        origin: "aw launch",
        reason: reason.into(),
    }
}
pub(super) const FORBIDDEN: &[&str] = &[
    "HOME",
    "AW_HOME",
    "AW_DEV_COMPONENTS",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
];
/// Role locations awman sets itself for every launch.
const OWNED: &[&str] = &["AW_STATE_DIR", "AW_CACHE_DIR", "AW_DATA_DIR"];

#[derive(Clone)]
pub(super) struct Mapping {
    pub guest: PathBuf,
    pub host: PathBuf,
    identity: PathBuf,
    pub settings: bool,
}

#[derive(Clone)]
pub(super) struct Plan {
    pub home: Home,
    /// The guest HOME every settings and `~` path was mapped with.
    pub guest_home: PathBuf,
    /// Host variables that relocate aw's home, which awman does not follow.
    relocation: Option<String>,
    read_only: bool,
    pub cwd: PathBuf,
    pub maps: Vec<Mapping>,
    excluded: Vec<PathBuf>,
    pub store: PathBuf,
    pub(super) staged: bool,
    policy: Arc<HostCopyPolicy>,
    pub(super) profile: Option<PathBuf>,
    pub(super) profiled: bool,
    pub(super) resume: Option<crate::data::settings_profile::NativeSessionId>,
    selector: Selector,
    pub(super) flags: Vec<String>,
    selected_by: String,
    configured: Vec<String>,
    workspace: PathBuf,
}

pub(super) struct Snapshot {
    pub record: Record,
    pub hash: String,
    pub key: Option<TrustKey>,
    pub review: String,
    pub names: BTreeSet<String>,
    /// A workspace manifest whose sibling lock is absent or misses a hook.
    unlocked: bool,
    pub inputs: Vec<PathBuf>,
    pub hooks: BTreeMap<String, String>,
    pub relocated: bool,
}

/// Inspection cannot be passed to the builder. Only a successful trust-store
/// lookup (or no workspace-controlled input) seals the snapshot.
pub struct Review {
    pub(super) plan: Plan,
    pub(super) snapshot: Snapshot,
}
pub struct AdmittedAwManifest(pub(super) Review);
impl std::fmt::Debug for AdmittedAwManifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmittedAwManifest")
            .field("digest", &self.0.snapshot.hash)
            .finish()
    }
}
impl Review {
    pub fn body(&self) -> &str {
        &self.snapshot.review
    }
    pub fn pending(&self) -> Option<(&Path, &TrustKey, &str)> {
        let key = self.snapshot.key.as_ref()?;
        (!AwManifestTrustStore::is_trusted(&self.plan.store, key, &self.snapshot.hash)).then_some((
            &self.plan.store,
            key,
            &self.snapshot.hash,
        ))
    }
    pub fn admit(self) -> Result<Arc<AdmittedAwManifest>, EngineError> {
        if self.pending().is_some() {
            return Err(Refusal::Untrusted.into());
        }
        Ok(Arc::new(AdmittedAwManifest(self)))
    }
    pub fn warnings(&self, session: &Session, run: &AgentRunOptions) -> Vec<String> {
        let requested = run.env_passthrough.as_deref().unwrap_or_default();
        let mut delivered: BTreeSet<_> = session
            .env()
            .var_names()
            .into_iter()
            .filter(|n| requested.iter().any(|s| s == n))
            .collect();
        if let Some(secrets) = &run.command_secrets {
            delivered.extend(secrets.names().filter(|n| requested.iter().any(|s| s == n)));
        }
        delivered.extend(run.grant_env.iter().map(|(k, _)| k.as_str()));
        delivered.extend([
            "AW_MANIFEST",
            "AW_STATE_DIR",
            "AW_DATA_DIR",
            "AW_CACHE_DIR",
            "HOME",
            "PATH",
        ]);
        self.snapshot
            .names
            .iter()
            .filter(|n| !delivered.contains(n.as_str()))
            .map(|n| {
                let why = if requested.contains(n) {
                    "selected variable is unset"
                } else {
                    "no overlay names it"
                };
                format!("aw hook references {n:?}, but it will not be delivered ({why}).")
            })
            .chain(self.plan.relocation.clone())
            .chain((self.plan.read_only && self.snapshot.unlocked).then(|| {
                "The aw manifest's lock is missing or incomplete, and aw cannot write it in a \
                 read-only workspace. Run aw update -m <manifest> and commit the lock."
                    .to_owned()
            }))
            .collect()
    }
}

fn normalized(path: &Path) -> Result<PathBuf, Refusal> {
    if !path.is_absolute()
        || path
            .to_str()
            .is_none_or(|s| s.contains(['\0', '\\']) || s.len() > 4096)
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(unsafe_input(path));
    }
    Ok(path.components().collect())
}

fn selectors(
    session: &Session,
    agent: &AgentName,
    run: &AgentRunOptions,
) -> Result<(Selector, String, Vec<String>), EngineError> {
    let flags = resolve_agent_flags(session, agent, run);
    let requested = run.env_passthrough.as_deref().unwrap_or_default();
    let value = |k: &str| {
        requested
            .iter()
            .any(|n| n == k)
            .then(|| {
                run.command_secrets
                    .as_ref()
                    .and_then(|s| s.get(k))
                    .map(|s| s.expose())
                    .or_else(|| session.env().get(k))
            })
            .flatten()
    };
    for name in FORBIDDEN {
        if requested.iter().any(|s| s == name) {
            return Err(conflict(
                name,
                "this environment override could relocate aw's trust store or components",
            ));
        }
    }
    for name in OWNED {
        if requested.iter().any(|s| s == name) {
            return Err(conflict(
                name,
                "awman sets this location for every launch. Remove the env() overlay",
            ));
        }
    }
    let (selector, remaining) = Selector::parse(&flags, value("AW_MANIFEST"))
        .map_err(|reason| conflict("--manifest", reason))?;
    if remaining
        .iter()
        .any(|f| f.split('=').next() == Some("--cache-dir"))
    {
        return Err(conflict(
            "--cache-dir",
            "aw runs precompiled code from its cache, so awman sets this location for every launch",
        ));
    }
    if (run.profile_state.is_some() || run.settings_profile_name.is_some())
        && remaining
            .iter()
            .any(|f| matches!(f.split('=').next(), Some("--state-dir" | "--data-dir")))
    {
        return Err(conflict(
            "--state-dir",
            "remove state and data overrides when using a profile",
        ));
    }
    // A directory or log file can itself be called "test" or "run".
    // Only consume core options. Hook arity depends on the selected manifest.
    // Never consume a switch as a value, including the end-of-options marker.
    let mut args = remaining.iter().peekable();
    while let Some(f) = args.next() {
        if matches!(
            f.as_str(),
            "--add-dir" | "--log-file" | "--state-dir" | "--data-dir"
        ) {
            args.next_if(|value| !value.starts_with('-'));
            continue;
        }
        if matches!(
            f.as_str(),
            "init"
                | "add"
                | "check"
                | "ls"
                | "new"
                | "test"
                | "inspect"
                | "update"
                | "trust"
                | "cache"
                | "explain"
                | "run"
                | "--"
                | "--home"
        ) || f.starts_with("--home=")
        {
            return Err(conflict(
                "agent flags",
                "use --manifest for a path or AW_MANIFEST for a name",
            ));
        }
    }
    let config = session.effective_config();
    let layer = run.agent_flags_origin.unwrap_or_else(|| {
        if run.agent_flags.is_some() {
            Layer::Flag
        } else {
            config.source_of("agents.flags.aw")
        }
    });
    let origin = layer.as_str();
    let mut facts = Vec::new();
    if matches!(layer, Layer::Repo | Layer::Project | Layer::Task) {
        for (i, flag) in flags.iter().enumerate() {
            let key = flag.split('=').next().unwrap_or_default();
            if matches!(
                key,
                "--manifest" | "-m" | "--state-dir" | "--data-dir" | "--fork" | "--add-dir"
            ) || flag.starts_with("-m")
            {
                let arg = if matches!(
                    flag.as_str(),
                    "--manifest" | "-m" | "--state-dir" | "--data-dir" | "--add-dir"
                ) {
                    flags.get(i + 1).map(String::as_str)
                } else {
                    None
                };
                facts.push(format!("{origin} agents.flags.aw {flag:?} {arg:?}"));
            }
        }
    }
    let mut env_origin = String::new();
    for entry in &run.overlay_declarations {
        if let TypedOverlay::Env(k) = &entry.overlay {
            if matches!(k.as_str(), "AW_MANIFEST" | "AW_FORK") {
                for source in &entry.sources {
                    if k == "AW_MANIFEST" {
                        env_origin = format!(" ({:?})", source.source);
                    }
                    if matches!(
                        source.source,
                        OverlaySource::Cli
                            | OverlaySource::SetFlag
                            | OverlaySource::Environment
                            | OverlaySource::GlobalConfig
                    ) {
                        continue;
                    }
                    let hash = value(k).map(|v| digest(v.as_bytes()));
                    facts.push(format!("{:?} env({k}) {hash:?}", source.source));
                }
            }
        }
    }
    let by = match &selector {
        Selector::Flag(_) => format!("manifest flag ({origin})"),
        Selector::Name(_) | Selector::EnvironmentPath(_) => format!("AW_MANIFEST{env_origin}"),
        Selector::Discover => "discovery".into(),
    };
    Ok((selector, by, facts))
}

impl AgentEngine {
    pub fn inspect_aw(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
    ) -> Result<Review, EngineError> {
        let (selector, selected_by, configured) =
            selectors(self.workspace_exclusion_session(session), agent, run)?;
        let home = Home::resolve(session.env())?;
        let relocation = relocation(session.env());
        let guest_home = normalized(&self.aw_guest_home(session, agent, run))?;
        let workspace = session
            .definition_root()
            .canonicalize()
            .map_err(|_| unsafe_input(session.definition_root()))?;
        let mut maps = Vec::new();
        let cwd = if let Some(view) = self.project_view_for(session, agent, run)? {
            for repo in view.plan().repos() {
                maps.push(Mapping {
                    guest: repo.guest_path.clone(),
                    host: repo.host_path.clone(),
                    identity: repo.original_root.clone(),
                    settings: false,
                });
            }
            view.cwd().to_owned()
        } else {
            super::super::check_workspace_authority(session, session.git_root())?;
            let guest = PathBuf::from(crate::data::workspace::WORKSPACE_GUEST_PATH);
            maps.push(Mapping {
                guest: guest.clone(),
                host: session.git_root().to_owned(),
                identity: workspace.clone(),
                settings: false,
            });
            guest
        };
        let resolution = self.agent_workspace_exclusions(session, agent, run)?;
        self.require_workspace_exclusions(&resolution)?;
        let mut directories = run.directory_overlays.clone();
        let base = self.workspace_exclusion_session(session).working_dir();
        resolution.retain_surviving(&mut directories, base);
        let excluded = resolution
            .plans()
            .iter()
            .flat_map(|p| p.targets())
            .map(|t| t.guest_target().to_owned())
            .collect();
        for dir in directories {
            let mount =
                self.overlay_engine
                    .resolve_user_overlay(&dir, base, guest_home.to_str())?;
            let guest = normalized(&mount.container_path)?;
            if CONFIG_ROOTS
                .iter()
                .any(|config| guest.starts_with(guest_home.join(config)))
                || guest.starts_with(guest_home.join(".local/state/aw"))
                // aw runs precompiled native code from its cache, which no
                // approval or pin covers. Nothing may supply or export it.
                || guest.starts_with(guest_home.join(".cache/aw"))
                || guest_home.join(".cache/aw").starts_with(&guest)
                || guest_home.starts_with(&guest)
                || maps.iter().any(|m| m.guest.starts_with(&guest))
            {
                return Err(unsafe_input(&guest).into());
            }
            maps.push(Mapping {
                guest,
                host: mount.host_path,
                identity: workspace.clone(),
                settings: false,
            });
        }
        let config = guest_home.join(home.config);
        maps.push(Mapping {
            guest: config,
            host: home.root.join(home.config),
            identity: workspace.clone(),
            settings: true,
        });
        let policy = match &run.host_copy {
            Some(policy) => policy.clone(),
            None => self.overlay_engine.host_copy_policy(
                &self.workspace_exclusion_session(session).effective_config(),
                agent,
                &*self.resolve_definition(session, agent)?,
            )?,
        };
        let store = data_home(session.env())?.into_path_buf();
        #[cfg(all(unix, not(target_os = "linux")))]
        if !store.exists() {
            crate::data::fs::private_files::create_private_dir(&store)?;
        }
        let mut plan = Plan {
            profiled: run.profile_state.is_some() || run.settings_profile_name.is_some(),
            profile: run
                .profile_state
                .as_ref()
                .map(|p| p.run_dir.join(".local/state/aw")),
            resume: run.native_session.clone(),
            home,
            guest_home,
            relocation,
            read_only: self.read_only_workspace,
            cwd,
            maps,
            excluded,
            store,
            policy,
            staged: false,
            flags: resolve_agent_flags(self.workspace_exclusion_session(session), agent, run),
            selector,
            selected_by,
            configured,
            workspace,
        };
        if let Some(id) = &run.native_session {
            let run_tree = run
                .profile_state
                .as_ref()
                .ok_or_else(|| resume_error("select the owning settings profile"))?;
            let (recorded, cwd) =
                super::super::profile_state::resume_selection(&run_tree.run_dir, id)?;
            if !plan
                .maps
                .iter()
                .any(|m| !m.settings && cwd.starts_with(&m.guest))
                || plan.excluded.iter().any(|path| cwd.starts_with(path))
            {
                return Err(resume_error(
                    "the prior working directory is outside today's workspace",
                ));
            }
            if !plan.maps.iter().any(|m| {
                recorded.starts_with(&m.guest)
                    && (m.settings
                        || m.guest
                            .starts_with(crate::data::workspace::WORKSPACE_GUEST_PATH))
            }) || plan.mapping(&recorded).is_err()
            {
                return Err(resume_error(
                    "the recorded manifest is outside this launch's mounts",
                ));
            }
            if !matches!(plan.selector, Selector::Discover) && plan.selector_path()? != recorded {
                return Err(conflict(
                    "--manifest",
                    "the explicit manifest must match the recorded session manifest",
                ));
            }
            plan.selector = Selector::Flag(recorded.to_string_lossy().into_owned());
            plan.selected_by = "validated profile record".into();
        }
        let snapshot = match plan.snapshot() {
            Err(Refusal::NotFound(_)) if plan.resume.is_some() => return Err(resume_error(
                "the recorded manifest is missing, possibly a fork discarded with its private copy",
            )),
            Err(Refusal::Missing(_)) => {
                return Err(Refusal::Missing(
                    plan.relocation
                        .as_ref()
                        .map(|note| format!(" {note}"))
                        .unwrap_or_default(),
                )
                .into())
            }
            other => other?,
        };
        if plan.profiled && snapshot.relocated {
            return Err(conflict(
                "[aw.paths]",
                "remove paths that move profile storage",
            ));
        }
        Ok(Review { plan, snapshot })
    }

    /// The guest HOME of the image this launch uses. An image that does not
    /// exist yet, or whose home cannot be read, is assumed to be built from
    /// the shipped template; delivery compares it with the actual home.
    fn aw_guest_home(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
    ) -> PathBuf {
        self.runtime
            .image_home_dir(&super::super::launch_image_tag(session, agent, run))
            .ok()
            .flatten()
            .unwrap_or_else(|| GUEST_HOME.into())
            .into()
    }

    /// Whether preparing the image revealed another guest HOME than the one
    /// this admission mapped its settings paths with.
    pub(crate) fn aw_home_changed(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
    ) -> bool {
        run.aw_manifest.as_ref().is_some_and(|admitted| {
            admitted.uses_home()
                && admitted.0.plan.guest_home != self.aw_guest_home(session, agent, run)
        })
    }
}

fn resume_error(why: &str) -> EngineError {
    EngineError::NativeResumeUnsupported {
        agent: "aw".into(),
        reason: format!("{why}. Restore the recorded manifest or start a new session"),
    }
}

fn qualified_components(m: &Manifest) -> BTreeMap<String, String> {
    let mut hooks = BTreeMap::new();
    // The defaults are first-party only while the admitted manifest
    // actually retains them. An explicit hook always overrides a default.
    let removed = m.aw.get("remove").and_then(toml::Value::as_array);
    if m.aw.get("defaults").and_then(toml::Value::as_bool) != Some(false)
        && !removed.is_some_and(|names| names.iter().any(|v| v.as_str() == Some("gate")))
    {
        hooks.insert("gate".into(), "gate-ask".into());
    }
    let mut explicit = BTreeSet::new();
    for hook in &m.hook {
        hooks.remove(&hook.name);
        if !explicit.insert(&hook.name) {
            continue;
        }
        if hook.path.is_some() {
            continue;
        }
        if let Some((component, version)) = hook
            .source
            .as_deref()
            .and_then(|s| s.strip_prefix("aw:"))
            .and_then(|s| s.split_once('@'))
        {
            if matches!(component, "gate-ask" | "skills" | "context-system")
                && matches!(version, "0.3" | "0.3.0")
            {
                hooks.insert(hook.name.clone(), component.to_owned());
            }
        }
    }
    hooks
}

/// Whether aw itself supplies the plugin's `<name>:skills` hook. A plugin can
/// ship its own component under that name, whose state awman does not know.
fn builtin_skills(plugin: &Plugin, metadata: &serde_json::Value, tree: &PluginTree) -> bool {
    let ships_one = metadata
        .pointer("/extensions/dev.prettysmart.aw/hooks")
        .is_some_and(|hooks| {
            hooks
                .as_array()
                .is_none_or(|hooks| hooks.iter().any(|h| h["name"] == "skills"))
        });
    plugin.skills != Some(false)
        && !plugin.hooks.contains_key("skills")
        && !ships_one
        && tree.keys().any(|path| {
            path.strip_prefix("skills/")
                .and_then(|rest| rest.split_once('/'))
                .is_some_and(|(_, file)| file == "SKILL.md")
        })
}

impl AdmittedAwManifest {
    /// State qualification comes from exactly the bytes in the approved inventory.
    pub fn history_hooks(&self) -> &BTreeMap<String, String> {
        &self.0.snapshot.hooks
    }
    pub(crate) fn check_profile(&self, run: &AgentRunOptions) -> Result<(), EngineError> {
        let plan = &self.0.plan;
        if plan.profiled != run.profile_state.is_some()
            || plan.resume != run.native_session
            || (plan.profile.is_some()
                && plan.profile
                    != run
                        .profile_state
                        .as_ref()
                        .map(|p| p.run_dir.join(".local/state/aw")))
        {
            return Err(Refusal::Changed.into());
        }
        if let (Some(id), Some(state)) = (&run.native_session, &run.profile_state) {
            if super::super::profile_state::resume_manifest(&state.run_dir, id)?
                != self.0.snapshot.record.path
            {
                return Err(Refusal::Changed.into());
            }
        }
        Ok(())
    }
    pub(super) fn uses_home(&self) -> bool {
        let Review { plan, snapshot } = &self.0;
        snapshot
            .inputs
            .iter()
            .any(|input| input.starts_with(&plan.guest_home))
    }
}

impl Plan {
    pub(super) fn mapping(&self, path: &Path) -> Result<(&Mapping, PathBuf), Refusal> {
        let path = normalized(path)?;
        if self.excluded.iter().any(|p| path.starts_with(p))
            || path.components().any(|c| c.as_os_str() == ".git")
        {
            return Err(unsafe_input(&path));
        }
        let map = self
            .maps
            .iter()
            .filter(|m| path.starts_with(&m.guest))
            .max_by_key(|m| m.guest.components().count())
            .ok_or_else(|| unsafe_input(&path))?;
        let rel = path.strip_prefix(&map.guest).unwrap().to_owned();
        if rel.as_os_str().is_empty()
            || map.settings && !(rel.starts_with("manifests") || rel.starts_with("plugins"))
        {
            return Err(unsafe_input(&path));
        }
        Ok((map, rel))
    }

    fn trust(&self, map: &Mapping) -> TreeTrust {
        if map.settings {
            TreeTrust::HostOwned
        } else {
            TreeTrust::GuestWritable {
                staging: self.store.clone(),
            }
        }
    }
    fn read(&self, path: &Path, limit: u64) -> Result<Option<Vec<u8>>, Refusal> {
        let (m, rel) = self.mapping(path)?;
        if !self.staged
            && m.settings
            && (self
                .policy
                .excludes(&Path::new(self.home.config).join(&rel))
                || rel
                    .components()
                    .any(|part| host_copy_skips(part.as_os_str())))
        {
            return Ok(None);
        }
        aw_inputs::file(&m.host, &rel, &self.trust(m), limit).map_err(|_| unsafe_input(path))
    }

    fn selector_path(&self) -> Result<PathBuf, Refusal> {
        match &self.selector {
            Selector::Flag(s) | Selector::EnvironmentPath(s) => normalized(&self.cwd.join(s)),
            Selector::Name(n) => Ok(self
                .guest_home
                .join(self.home.config)
                .join("manifests")
                .join(format!("{n}.toml"))),
            Selector::Discover => Err(Refusal::Changed),
        }
    }
    fn select(&self) -> Result<(PathBuf, Vec<u8>, String), Refusal> {
        let named = |name: &str| {
            self.guest_home
                .join(self.home.config)
                .join("manifests")
                .join(format!("{name}.toml"))
        };
        let path = match &self.selector {
            Selector::Flag(_) | Selector::EnvironmentPath(_) | Selector::Name(_) => {
                self.selector_path()?
            }
            Selector::Discover => {
                let local = self.cwd.join("aw.toml");
                if let Some(bytes) = self.read(&local, TEXT_LIMIT)? {
                    return Ok((local, bytes, "guest working directory".into()));
                }
                let default = named("default");
                let bytes = self
                    .read(&default, TEXT_LIMIT)?
                    .ok_or_else(|| Refusal::Missing(String::new()))?;
                return Ok((default, bytes, "host default".into()));
            }
        };
        let bytes = self
            .read(&path, TEXT_LIMIT)?
            .ok_or_else(|| Refusal::NotFound(format!("{path:?}")))?;
        Ok((path, bytes, self.selected_by.clone()))
    }

    pub(super) fn snapshot(&self) -> Result<Snapshot, Refusal> {
        let (path, bytes, origin) = self.select()?;
        let text = String::from_utf8(bytes).map_err(|_| unsafe_input(&path))?;
        let manifest: Manifest = toml::from_str(&text).map_err(|_| unsafe_input(&path))?;
        if manifest.hook.len() > 64 || manifest.plugin.len() > 32 {
            return Err(unsafe_input(&path));
        }
        let mut hooks = qualified_components(&manifest);
        let explicit: BTreeSet<_> = manifest.hook.iter().map(|h| h.name.clone()).collect();
        let relocated = manifest.aw.contains_key("paths");
        let lock_path = path.with_extension("lock");
        let lock_text = self
            .read(&lock_path, TEXT_LIMIT)?
            .map(String::from_utf8)
            .transpose()
            .map_err(|_| unsafe_input(&lock_path))?;
        let lock: Lock = lock_text
            .as_deref()
            .map(toml::from_str)
            .transpose()
            .map_err(|_| unsafe_input(&lock_path))?
            .unwrap_or_default();
        let covered = lock_text.is_some() && lock.covers(&manifest.hook);
        let mut inventory = Inventory::default();
        let mut review = format!("aw manifest {path:?} via {origin}\n");
        let mut inputs = vec![path.clone(), lock_path.clone()];
        let mut names = BTreeSet::new();
        let mut files = BTreeMap::new();
        let mut plugins = BTreeMap::new();
        for fact in &self.configured {
            inventory.add("selector", fact, "", Some(&digest(fact.as_bytes())));
            writeln!(review, "{fact}").unwrap();
        }
        for (kind, p, value) in [
            ("manifest", &path, Some(&text)),
            ("lock", &lock_path, lock_text.as_ref()),
        ] {
            let sum = value.map(|s| digest(s.as_bytes()));
            inventory.add(kind, &p.to_string_lossy(), "", sum.as_deref());
            writeln!(
                review,
                "{kind} {p:?} {}",
                sum.as_deref().unwrap_or("absent")
            )
            .unwrap();
        }
        let dir = path.parent().ok_or_else(|| unsafe_input(&path))?;
        for hook in manifest.hook {
            for name in hook.secret_names() {
                writeln!(review, "hook {:?} references {name:?}", hook.name).unwrap();
                names.insert(name);
            }
            if let Some(local) = &hook.path {
                let p = normalized(&dir.join(local))?;
                let pinned = lock.pinned(&hook, local);
                if !pinned && !self.mapping(&p)?.0.settings {
                    return Err(Refusal::Unpinned(format!("{:?} {p:?}", hook.name)));
                }
                let hash = self.read(&p, COMPONENT_LIMIT)?.map(|b| digest(&b));
                let mode = if pinned { "pinned" } else { "private" };
                inventory.add("component", &p.to_string_lossy(), mode, hash.as_deref());
                writeln!(
                    review,
                    "component {p:?} {mode} {}",
                    hash.as_deref().unwrap_or("absent")
                )
                .unwrap();
                inputs.push(p);
            }
            if let Some(file) = hook.process_file() {
                if hook.permissions.fs.iter().any(|g| g.host == "{add-dir}") {
                    return Err(unsafe_input(&path));
                }
                if let Some(p) = hook.referenced_host(file, dir, &self.cwd, &self.guest_home) {
                    let p = normalized(&p)?;
                    let hash = self.read(&p, CONFIG_LIMIT)?.map(|b| digest(&b));
                    inventory.add("process-config", &p.to_string_lossy(), "", hash.as_deref());
                    writeln!(
                        review,
                        "process config {p:?} {}",
                        hash.as_deref().unwrap_or("absent")
                    )
                    .unwrap();
                    if let Some(hash) = hash {
                        files.insert(p.clone(), hash);
                    }
                    inputs.push(p);
                } else {
                    inventory.add("process-config", file, "unreadable", None);
                    writeln!(review, "process config {file:?} unreadable").unwrap();
                }
            }
        }
        for plugin in manifest.plugin {
            let root = match (&plugin.path, &plugin.name) {
                (Some(s), None) => normalized(&dir.join(s))?,
                (None, Some(s)) if !s.contains('/') => normalized(
                    &self
                        .guest_home
                        .join(self.home.config)
                        .join("plugins")
                        .join(s),
                )?,
                _ => return Err(unsafe_input(&path)),
            };
            let (m, rel) = self.mapping(&root)?;
            if self.maps.iter().any(|map| map.guest.starts_with(&root))
                || self.excluded.iter().any(|p| p.starts_with(&root))
                || m.settings
                    && self
                        .policy
                        .has_exclusion_below(&Path::new(self.home.config).join(&rel))
            {
                return Err(unsafe_input(&root));
            }
            inputs.push(root.clone());
            let tree = aw_inputs::plugin(&m.host, &rel, &self.trust(m))
                .map_err(|_| unsafe_input(&root))?;
            let Some(tree) = tree else {
                inventory.add("plugin", &root.to_string_lossy(), "", None);
                writeln!(review, "plugin {root:?} absent").unwrap();
                continue;
            };
            let metadata: serde_json::Value =
                serde_json::from_slice(&tree.metadata).map_err(|_| unsafe_input(&root))?;
            let name = metadata["name"]
                .as_str()
                .ok_or_else(|| unsafe_input(&root))?;
            let skills = format!("{name}:skills");
            if builtin_skills(&plugin, &metadata, &tree.entries) && !explicit.contains(&skills) {
                hooks.insert(skills, "skills".into());
            }
            // Plugin process-file overrides would require resolving a second
            // (plugin-private) namespace. Don't claim coverage for it.
            if plugin
                .hooks
                .values()
                .any(|v| v.get("config").and_then(|c| c.get("file")).is_some())
                || metadata
                    .pointer("/extensions/dev.prettysmart.aw/hooks")
                    .and_then(|v| v.as_array())
                    .is_some_and(|hooks| hooks.iter().any(|h| h.pointer("/config/file").is_some()))
            {
                return Err(unsafe_input(&root));
            }
            if plugin.mcp.unwrap_or(true)
                && !plugin.permissions.process.is_empty()
                && tree.has_servers
            {
                files.insert(root.join("mcp.json"), tree.entries["mcp.json"].1.clone());
            }
            let sum = tree_digest(&tree.entries);
            writeln!(
                review,
                "plugin {name:?} {root:?} {sum} ({} entries)",
                tree.entries.len()
            )
            .unwrap();
            if plugins.insert(name.to_owned(), sum).is_some() {
                return Err(unsafe_input(&root));
            }
            for (entry, (mode, hash)) in tree.entries {
                inventory.add(
                    "plugin-entry",
                    &root.join(&entry).to_string_lossy(),
                    mode,
                    Some(&hash),
                );
                writeln!(review, "  {mode} {entry:?} {hash}").unwrap();
            }
        }
        let (source, rel) = self.mapping(&path)?;
        let workspace = if source.settings {
            self.maps
                .iter()
                .find(|m| self.cwd.starts_with(&m.guest))
                .map_or(&self.workspace, |m| &m.identity)
        } else {
            &source.identity
        };
        let manifest = if source.settings {
            format!("host:{}", rel.display())
        } else if self.cwd.starts_with(&source.guest) {
            rel.to_string_lossy().into_owned()
        } else {
            format!("mount:{}", path.display())
        };
        let mut needs_review = !self.configured.is_empty();
        for p in &inputs {
            let (map, _) = self.mapping(p)?;
            needs_review |= !map.settings;
        }
        let key = needs_review.then(|| TrustKey::AwManifest {
            workspace: workspace.clone(),
            manifest: manifest.clone(),
        });
        let hash = inventory.digest();
        writeln!(review,"workspace {workspace:?} input {manifest:?}\nManifest text (escaped)\n{text:?}\nInventory SHA-256 {hash}").unwrap();
        Ok(Snapshot {
            hooks,
            relocated,
            record: Record {
                path,
                manifest: text,
                lock: lock_text,
                plugins,
                files,
            },
            hash,
            key,
            review,
            names,
            unlocked: !source.settings && !covered,
            inputs,
        })
    }
}
