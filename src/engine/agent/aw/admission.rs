use super::{
    home::{relocation, Home, CONFIG_ROOTS, GUEST_HOME},
    layout, refused, unsafe_input, Refusal,
};
use crate::data::{
    aw_manifest::{
        access, digest, missing_variables, only_extends, parse, Inventory, Lock, Manifest,
        Selector, COMPONENT_LIMIT, CONFIG_LIMIT, TEXT_LIMIT,
    },
    config::{
        effective::Layer,
        host_settings::HostCopyPolicy,
        overlays::{OverlaySource, TypedOverlay},
    },
    fs::{
        agent_trust::{AwManifestTrustStore, TrustKey},
        aw_forks, aw_inputs,
        data_paths::data_home,
        overlay_paths::OverlayPathResolver,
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
/// aw's own long options that take no value.
const SWITCHES: &[&str] = &["--fork", "--stdio", "--verbose", "--help", "--version"];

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
    /// Where this worktree's forks are kept.
    pub(super) forks: PathBuf,
    pub(super) staged: bool,
    policy: Arc<HostCopyPolicy>,
    pub(super) profile: Option<PathBuf>,
    pub(super) profiled: bool,
    pub(super) resume: Option<crate::data::settings_profile::NativeSessionId>,
    selector: Selector,
    pub(super) flags: Vec<String>,
    selected_by: String,
    /// What repository-level configuration contributes to the selection.
    configured: Vec<String>,
    /// Whether any of it makes a host-owned manifest need approval.
    needs_review: bool,
    workspace: PathBuf,
}

pub(super) struct Snapshot {
    /// The selected manifest's guest path, passed to aw with `-m`.
    pub path: PathBuf,
    /// Guest paths of the present files a process hook reads.
    pub files: Vec<PathBuf>,
    pub hash: String,
    pub key: Option<TrustKey>,
    pub inventory: Inventory,
    pub review: String,
    /// Each variable the manifest names, with the first hook that does.
    names: BTreeMap<String, String>,
    /// The sibling lock is absent or misses a hook.
    unlocked: bool,
    pub inputs: Vec<PathBuf>,
    pub relocated: bool,
}

/// Inspection cannot be passed to the builder. Only a successful trust-store
/// lookup (or no workspace-controlled input) seals the snapshot.
pub struct Review {
    pub(super) plan: Plan,
    pub(super) snapshot: Snapshot,
}
pub struct AdmittedAwManifest(
    pub(super) Review,
    /// The private aw homes of this admission's launches, until they end.
    pub(super) std::sync::Mutex<Vec<super::delivery::PrivateHome>>,
);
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
            return Err(self.untrusted().into());
        }
        Ok(Arc::new(AdmittedAwManifest(self, Default::default())))
    }
    pub fn untrusted(&self) -> Refusal {
        Refusal::Untrusted(format!(" {:?}", self.snapshot.path))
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
        let unused = ["AW_MANIFEST", "AW_FORK"].into_iter().filter(|name| {
            session.env().get(name).is_some_and(|v| !v.is_empty())
                && !requested.iter().any(|n| n == name)
                && (*name == "AW_FORK" || self.plan.selector == Selector::Discover)
        });
        let names = &self.snapshot.names;
        missing_variables(names, &delivered, requested)
            .chain(unused.map(|name| {
                format!(
                    "{name} is set on this host, but this launch does not use it. Add --overlay \
                     \"env({name})\" to pass it."
                )
            }))
            .chain(self.plan.relocation.clone())
            .chain(self.snapshot.unlocked.then(|| {
                let path = self.plan.host_path(&self.snapshot.path);
                let fix = match self.plan.read_only {
                    true => "aw cannot write it in a read-only workspace. ",
                    false => "",
                };
                format!(
                    "aw manifest {path:?} has no complete lock. {fix}Run aw update -m {path:?}."
                )
            }))
            .collect()
    }
}

/// `path` without `.` and `..`, before any check against the mounts.
fn normalized(path: &Path) -> Result<PathBuf, Refusal> {
    if !path.is_absolute()
        || path
            .to_str()
            .is_none_or(|s| s.contains(['\0', '\\']) || s.len() > 4096)
    {
        return Err(unsafe_input(path));
    }
    Ok(OverlayPathResolver::normalize_lexically(path))
}

/// `base` joined with a manifest's own reference, which aw resolves itself.
/// `..` may only lead it: after a directory name aw would follow a link there
/// and read another file than the one reviewed. (The selector needs no such
/// rule: aw is started with the resolved path.)
fn joined(base: &Path, reference: &str) -> Result<PathBuf, Refusal> {
    let path = base.join(reference);
    let mut named = false;
    for part in Path::new(reference).components() {
        match part {
            std::path::Component::ParentDir if named => {
                return Err(refused(&path, "is written with .. after a directory name"))
            }
            std::path::Component::Normal(_) => named = true,
            _ => {}
        }
    }
    normalized(&path)
}

fn selectors(
    session: &Session,
    agent: &AgentName,
    run: &AgentRunOptions,
) -> Result<(Selector, String, Vec<String>, bool), EngineError> {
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
    let (selector, remaining) = Selector::parse(&flags, value("AW_MANIFEST"))
        .map_err(|reason| conflict("--manifest", &reason))?;
    // One rule for a role location, whether an env() overlay or a flag moves it.
    let moved = |env: &str, flag: &str| {
        requested.iter().any(|name| name == env)
            || remaining.iter().any(|f| f.split('=').next() == Some(flag))
    };
    if moved("AW_CACHE_DIR", "--cache-dir") {
        return Err(conflict(
            "AW_CACHE_DIR",
            "aw runs precompiled code from its cache, so awman sets this location for every \
             launch. Remove the env() overlay or --cache-dir",
        ));
    }
    if run.profile_state.is_some() || run.settings_profile_name.is_some() {
        for (env, flag) in [
            ("AW_STATE_DIR", "--state-dir"),
            ("AW_DATA_DIR", "--data-dir"),
        ] {
            if moved(env, flag) {
                return Err(conflict(
                    env,
                    &format!(
                        "a settings profile keeps aw's sessions. Remove the env() overlay or {flag}"
                    ),
                ));
            }
        }
    }
    // A long option takes the word after it, which can itself be called "run"
    // or "test". Only the manifest tells which hook options are switches, so a
    // word that is left over is refused whatever it says: after a switch, aw
    // could read `run NAME` as another manifest than the reviewed one.
    let mut args = remaining.iter().peekable();
    while let Some(f) = args.next() {
        let home = f.split('=').next() == Some("--home");
        if home || f == "--" || !f.starts_with('-') {
            return Err(conflict(
                "agent flags",
                &format!(
                    "{f:?} is not an option or its value. Use --manifest for a path or \
                     AW_MANIFEST for a name"
                ),
            ));
        }
        if f.starts_with("--") && !f.contains('=') && !SWITCHES.contains(&f.as_str()) {
            args.next_if(|value| !value.starts_with('-'));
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
    let by_flag = match layer {
        Layer::Flag => "--agent-flag".into(),
        layer => format!("agents.flags.aw ({})", layer.as_str()),
    };
    let mut facts = Vec::new();
    let mut needs_review = false;
    if matches!(layer, Layer::Repo | Layer::Project | Layer::Task) && !flags.is_empty() {
        facts.push(format!("{} agents.flags.aw {flags:?}", layer.as_str()));
        needs_review = !only_extends(&flags);
    }
    let mut env_origin = String::new();
    for entry in &run.overlay_declarations {
        if let TypedOverlay::Env(k) = &entry.overlay {
            if matches!(k.as_str(), "AW_MANIFEST" | "AW_FORK") {
                for source in &entry.sources {
                    if k == "AW_MANIFEST" {
                        env_origin = format!(" ({})", source.source.label());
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
                    needs_review = true;
                }
            }
        }
    }
    let by = match &selector {
        Selector::Flag(_) => by_flag,
        Selector::Name(_) | Selector::EnvironmentPath(_) => format!("AW_MANIFEST{env_origin}"),
        Selector::Discover => "guest working directory".into(),
    };
    Ok((selector, by, facts, needs_review))
}

impl AgentEngine {
    pub fn inspect_aw(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
    ) -> Result<Review, EngineError> {
        let (selector, selected_by, configured, needs_review) =
            selectors(self.workspace_exclusion_session(session), agent, run)?;
        let home = Home::resolve(session.env())?;
        let relocation = relocation(session.env());
        let guest_home = normalized(&self.aw_guest_home(session, agent, run))?;
        let workspace = session
            .definition_root()
            .canonicalize()
            .map_err(|_| refused(session.definition_root(), "cannot be read"))?;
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
        let store = data_home(session.env())?.into_path_buf();
        // Forks kept for this worktree, read-only outside every add-dir. One is
        // only ever selected explicitly, and reviewed like a workspace manifest.
        let worktree = maps.iter().find(|m| cwd.starts_with(&m.guest));
        let forks = aw_forks::dir(&store, &worktree.unwrap_or(&maps[0]).host);
        if !aw_forks::list(&forks).is_empty() {
            maps.push(Mapping {
                guest: aw_forks::GUEST.into(),
                host: forks.clone(),
                identity: workspace.clone(),
                settings: false,
            });
        }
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
                return Err(refused(
                    &guest,
                    "is a mount over the container's aw home, state or cache, or over the \
                     workspace. Mount it somewhere else",
                )
                .into());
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
            forks,
            policy,
            staged: false,
            flags: resolve_agent_flags(self.workspace_exclusion_session(session), agent, run),
            selector,
            selected_by,
            configured,
            needs_review,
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
                        || m.guest == Path::new(aw_forks::GUEST)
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
            Err(Refusal::NotFound(..)) if plan.resume.is_some() => {
                return Err(resume_error("the recorded manifest is missing"))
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

impl AdmittedAwManifest {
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
            return Err(layout(&self.0.snapshot.path, "the settings profile or session").into());
        }
        if let (Some(id), Some(state)) = (&run.native_session, &run.profile_state) {
            if super::super::profile_state::resume_manifest(&state.run_dir, id)?
                != self.0.snapshot.path
            {
                return Err(layout(&self.0.snapshot.path, "the session's manifest").into());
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
            return Err(refused(
                &path,
                "is hidden from the container or inside .git",
            ));
        }
        let map = self
            .maps
            .iter()
            .filter(|m| path.starts_with(&m.guest))
            .max_by_key(|m| m.guest.components().count())
            .ok_or_else(|| {
                refused(
                    &path,
                    "is outside this launch's mounts. Keep it in the workspace or the aw home, \
                     or mount it with a dir() overlay",
                )
            })?;
        let rel = path.strip_prefix(&map.guest).unwrap().to_owned();
        if rel.as_os_str().is_empty()
            || map.settings && !(rel.starts_with("manifests") || rel.starts_with("plugins"))
        {
            return Err(refused(
                &path,
                "is a mounted directory itself, or not below manifests/ or plugins/ of the aw home",
            ));
        }
        Ok((map, rel))
    }

    /// Where a mapped guest path is on the host, for a command the user runs.
    fn host_path(&self, guest: &Path) -> PathBuf {
        self.mapping(guest)
            .map_or_else(|_| guest.to_owned(), |(map, rel)| map.host.join(rel))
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
        aw_inputs::file(&m.host, &rel, &self.trust(m), limit)
            .map_err(|e| refused(path, aw_inputs::cause(&e)))
    }

    fn named(&self, name: &str) -> PathBuf {
        let manifests = self.guest_home.join(self.home.config).join("manifests");
        manifests.join(format!("{name}.toml"))
    }
    fn selector_path(&self) -> Result<PathBuf, Refusal> {
        match &self.selector {
            Selector::Flag(s) | Selector::EnvironmentPath(s) => normalized(&self.cwd.join(s)),
            Selector::Name(name) => Ok(self.named(name)),
            Selector::Discover => Ok(self.cwd.join("aw.toml")),
        }
    }
    fn select(&self) -> Result<(PathBuf, Vec<u8>, String), Refusal> {
        let path = self.selector_path()?;
        // A kept fork belongs to one worktree, which may have none to mount.
        let fork = path.starts_with(aw_forks::GUEST);
        let found = match self.read(&path, TEXT_LIMIT) {
            Err(_) if fork && !self.maps.iter().any(|m| m.host == self.forks) => None,
            read => read?,
        };
        if let Some(bytes) = found {
            return Ok((path, bytes, self.selected_by.clone()));
        }
        if self.selector != Selector::Discover {
            return Err(Refusal::NotFound(
                format!("{path:?}"),
                self.selected_by.clone(),
                if fork {
                    "This worktree has no such kept fork: repeat the --branch, --pr or \
                     --worktree of the session that made it."
                } else {
                    "It is a path in the container: select an existing mounted path or a \
                     named manifest."
                },
            ));
        }
        let default = self.named("default");
        let Some(bytes) = self.read(&default, TEXT_LIMIT)? else {
            let mut notes = String::new();
            let other = self.home.root.join(".config/aw/manifests/default.toml");
            if self.home.config == ".aw" && other.exists() {
                notes.push_str(" ~/.aw exists without one and takes precedence over ~/.config/aw.");
            }
            if let Some(note) = &self.relocation {
                notes.push_str(&format!(" {note}"));
            }
            return Err(Refusal::Missing(notes));
        };
        Ok((default, bytes, "host default".into()))
    }

    pub(super) fn snapshot(&self) -> Result<Snapshot, Refusal> {
        let (path, bytes, origin) = self.select()?;
        let utf8 =
            |bytes, path| String::from_utf8(bytes).map_err(|_| refused(path, "is not UTF-8 text"));
        let text = utf8(bytes, &path)?;
        let manifest: Manifest = parse(&text).map_err(|e| refused(&path, e))?;
        if manifest.hook.len() > 64 || manifest.plugin.len() > 32 {
            return Err(refused(&path, "has more than 64 hooks or 32 plugins"));
        }
        let relocated = manifest.aw.contains_key("paths");
        let lock_path = path.with_extension("lock");
        let lock_text = self
            .read(&lock_path, TEXT_LIMIT)?
            .map(|bytes| utf8(bytes, &lock_path))
            .transpose()?;
        let lock: Lock =
            parse(lock_text.as_deref().unwrap_or_default()).map_err(|e| refused(&lock_path, e))?;
        let covered = lock_text.is_some() && lock.covers(&manifest.hook);
        let mut inventory = Inventory::default();
        let mut inputs = vec![path.clone(), lock_path.clone()];
        let mut names = BTreeMap::new();
        for hook in access(&text) {
            for name in hook.names {
                names.entry(name).or_insert_with(|| hook.owner.clone());
            }
        }
        let mut files = Vec::new();
        let mut plugins = BTreeSet::new();
        for fact in &self.configured {
            inventory.add("selector", fact, "", Some(&digest(fact.as_bytes())));
        }
        for (kind, p, value) in [
            ("manifest", &path, Some(&text)),
            ("lock", &lock_path, lock_text.as_ref()),
        ] {
            let sum = value.map(|s| digest(s.as_bytes()));
            inventory.add(kind, &p.to_string_lossy(), "", sum.as_deref());
        }
        let dir = path.parent().ok_or_else(|| unsafe_input(&path))?;
        for hook in manifest.hook {
            if let Some(local) = &hook.path {
                let p = joined(dir, local)?;
                let pinned = lock.pinned(&hook, local);
                if !pinned && !self.mapping(&p)?.0.settings {
                    return Err(Refusal::Unpinned(
                        format!("{:?} {p:?}", hook.name),
                        self.host_path(&path),
                    ));
                }
                let hash = self.read(&p, COMPONENT_LIMIT)?.map(|b| digest(&b));
                let mode = if pinned { "pinned" } else { "private" };
                inventory.add("component", &p.to_string_lossy(), mode, hash.as_deref());
                inputs.push(p);
            }
            if let Some(file) = hook.process_file() {
                if hook.permissions.fs.iter().any(|g| g.host == "{add-dir}") {
                    return Err(refused(
                        &path,
                        "has a hook with config.file and an {add-dir} grant, so the file it \
                         reads is not known",
                    ));
                }
                if let Some(p) = hook.referenced_host(file, dir, &self.cwd, &self.guest_home) {
                    // aw follows links in a grant's host before it applies a `..`.
                    if p.components().any(|c| c == std::path::Component::ParentDir) {
                        return Err(refused(&p, "is reached through a grant written with .."));
                    }
                    let p = normalized(&p)?;
                    let hash = self.read(&p, CONFIG_LIMIT)?.map(|b| digest(&b));
                    inventory.add("process-config", &p.to_string_lossy(), "", hash.as_deref());
                    if hash.is_some() && !files.contains(&p) {
                        files.push(p.clone());
                    }
                    inputs.push(p);
                } else {
                    inventory.add("process-config", file, "unreadable", None);
                }
            }
        }
        for plugin in manifest.plugin {
            let root = match (&plugin.path, &plugin.name) {
                (Some(s), None) => joined(dir, s)?,
                (None, Some(s)) if !s.contains('/') => normalized(
                    &self
                        .guest_home
                        .join(self.home.config)
                        .join("plugins")
                        .join(s),
                )?,
                _ => {
                    return Err(refused(
                        &path,
                        "has a [[plugin]] without exactly one path or plain name",
                    ))
                }
            };
            let (m, rel) = self.mapping(&root)?;
            if self.maps.iter().any(|map| map.guest.starts_with(&root))
                || self.excluded.iter().any(|p| p.starts_with(&root))
                || m.settings
                    && self
                        .policy
                        .has_exclusion_below(&Path::new(self.home.config).join(&rel))
            {
                return Err(refused(
                    &root,
                    "is a plugin with another mount or an excluded path in it",
                ));
            }
            inputs.push(root.clone());
            let tree = aw_inputs::plugin(&m.host, &rel, &self.trust(m))
                .map_err(|e| refused(&root, aw_inputs::cause(&e)))?;
            let Some(tree) = tree else {
                inventory.add("plugin", &root.to_string_lossy(), "", None);
                continue;
            };
            let metadata: serde_json::Value =
                serde_json::from_slice(&tree.metadata).unwrap_or_default();
            let name = metadata["name"]
                .as_str()
                .ok_or_else(|| refused(&root, "has no plugin.json that is JSON with a name"))?;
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
                return Err(refused(
                    &root,
                    "has a plugin hook that sets config.file, which awman cannot review",
                ));
            }
            if plugin.mcp.unwrap_or(true)
                && !plugin.permissions.process.is_empty()
                && tree.has_servers
            {
                files.push(root.join("mcp.json"));
            }
            if !plugins.insert(name.to_owned()) {
                let cause = format!("has the plugin name {name:?}, which another plugin has too");
                return Err(refused(&root, cause));
            }
            inventory.plugin(name, &root, &tree.entries);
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
        let mut needs_review = self.needs_review;
        for p in &inputs {
            let (map, _) = self.mapping(p)?;
            needs_review |= !map.settings;
        }
        let key = needs_review.then(|| TrustKey::AwManifest {
            workspace: workspace.clone(),
            manifest: manifest.clone(),
        });
        let hash = inventory.digest();
        let mut header = format!(
            "aw manifest {path:?} via {origin}\nApproval is for {manifest:?} in {workspace:?}\n"
        );
        if lock_text.is_none() && !source.settings && !self.read_only {
            header.push_str(
                "It has no lock: the first run writes one, and the next launch asks once more.\n",
            );
        }
        let review = inventory.review(&header, &text);
        Ok(Snapshot {
            relocated,
            path,
            files,
            hash,
            key,
            review,
            names,
            inventory,
            unlocked: !covered,
            inputs,
        })
    }
}
