use super::{
    admission::{Plan, Review, FORBIDDEN},
    home::Home,
    layout, Refusal,
};
use crate::data::{
    aw_manifest::{Inventory, Selector, TEXT_LIMIT},
    fs::{aw_forks, aw_inputs, safe_tree::TreeTrust},
    session::Session,
};
use crate::engine::{
    container::options::{ContainerOption, EnvLiteral, MountGuard, OverlayPermission, OverlaySpec},
    error::EngineError,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// One launch's private copy of the aw home, kept until its forks are.
pub(super) struct PrivateHome {
    host: PathBuf,
    /// The forks the copy started with: the user's own, which stay theirs.
    before: Vec<String>,
    _copy: Option<MountGuard>,
}

/// aw's names of the forks in the aw home at `home`.
fn forks(home: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(home.join("manifests"))
        .into_iter()
        .flatten()
        .flatten()
        .take(1024)
        .filter_map(|entry| {
            let name = entry
                .file_name()
                .to_str()?
                .strip_suffix(".toml")?
                .to_owned();
            aw_forks::parts(&name).is_some().then_some(name)
        })
        .collect();
    names.sort();
    names
}

/// All later reads are vetoes only: they can stop a launch whose inputs
/// changed after review, and never approve anything.
#[derive(Clone)]
pub struct Verification {
    plan: Arc<Plan>,
    approved: Inventory,
    /// The reviewed files a process hook reads, each mounted read-only.
    configs: Vec<OverlaySpec>,
}
impl std::fmt::Debug for Verification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("aw input verification")
    }
}
impl Verification {
    // No path-based exception to the project overlap rule. Only this
    // launch's exact read-only files, each inside the mount it was read from.
    pub(crate) fn allows(&self, a: &OverlaySpec, b: &OverlaySpec) -> bool {
        a.container_path != b.container_path && (self.reads(a) || self.reads(b))
    }
    /// Whether `mount` is one of this launch's read-only reviewed files.
    pub(crate) fn reads(&self, mount: &OverlaySpec) -> bool {
        self.configs.contains(mount)
    }
    pub fn verify(&self) -> Result<(), EngineError> {
        self.plan.unchanged(&self.approved)
    }
}

impl Plan {
    /// Read every input again and name the one that is no longer as approved.
    fn unchanged(&self, approved: &Inventory) -> Result<(), EngineError> {
        let changed = match self.snapshot() {
            Ok(now) => approved
                .changed(&now.inventory)
                .map(|path| format!("{path:?}")),
            Err(Refusal::Unsafe(path, _) | Refusal::NotFound(path, ..)) => Some(path),
            Err(_) => Some("\"aw.toml\"".into()),
        };
        changed.map_or(Ok(()), |path| Err(Refusal::Changed(path).into()))
    }
}

impl super::AdmittedAwManifest {
    pub(crate) fn revalidate(&self) -> Result<(), EngineError> {
        self.0.plan.unchanged(&self.0.snapshot.inventory)
    }
    pub(crate) fn flags(&self, flags: &[String]) -> Result<Vec<String>, EngineError> {
        let differ = || layout(&self.0.snapshot.path, "the agent flags");
        if self.0.plan.flags != flags {
            return Err(differ().into());
        }
        Ok(Selector::parse(flags, None).map_err(|_| differ())?.1)
    }

    /// After a launch ended: keep each fork aw made in it for this worktree,
    /// as its `.toml` and `.lock` only, and say how to run it. Nothing else of
    /// the private home is kept, and nothing goes to the host aw home.
    /// `launch` is what the launch needs before the flag, to be in this
    /// worktree again.
    pub fn keep_forks(&self, launch: &str) -> Vec<String> {
        let plan = &self.0.plan;
        let trust = TreeTrust::GuestWritable {
            staging: plan.store.clone(),
        };
        let mut lines = Vec::new();
        for home in self.1.lock().unwrap().drain(..) {
            let made = forks(&home.host)
                .into_iter()
                .filter(|made| !home.before.contains(made));
            // One launch cannot push out everything kept before it.
            for made in made.take(aw_forks::CAP / 4) {
                let read = |extension: &str| {
                    let file = Path::new("manifests").join(format!("{made}.{extension}"));
                    aw_inputs::file(&home.host, &file, &trust, TEXT_LIMIT)
                        .ok()
                        .flatten()
                };
                let kept = read("toml")
                    .zip(read("lock"))
                    .ok_or_else(|| "it has no readable manifest and lock".to_owned())
                    .and_then(|(manifest, lock)| {
                        aw_forks::keep(&plan.forks, &made, &manifest, &lock)
                            .map_err(|e| e.to_string())
                    });
                lines.push(match kept {
                    Ok(name) => format!(
                        "aw: kept fork {name} for this worktree. Run it with \
                         {launch}--agent-flag=--manifest={}/{name}.toml",
                        aw_forks::GUEST
                    ),
                    Err(why) => format!("aw: fork {made} was not kept: {why}."),
                });
            }
        }
        lines
    }

    pub(crate) fn deliver(
        &self,
        session: &Session,
        home: &Path,
        options: &mut Vec<ContainerOption>,
    ) -> Result<(), EngineError> {
        let Review { plan, snapshot } = &self.0;
        let differs = |what: &str| EngineError::from(layout(&snapshot.path, what));
        if self.0.pending().is_some() {
            return Err(self.0.untrusted().into());
        }
        if Home::resolve(session.env()).ok().as_ref() != Some(&plan.home) {
            return Err(differs("your aw home"));
        }
        if home != plan.guest_home && self.uses_home() {
            return Err(differs(&format!("the image's home directory {home:?}")));
        }
        let mut actual = plan.clone();
        // Read back the staged files as delivered. Applying exclusions a
        // second time would hide staging bugs (including an unexpected lock).
        actual.staged = true;
        let cwd = options.iter().find_map(|o| {
            if let ContainerOption::WorkingDir(p) = o {
                Some(p)
            } else {
                None
            }
        });
        if cwd != Some(&plan.cwd) {
            return Err(differs("the working directory"));
        }
        if let Some(kept) = plan.maps.iter().find(|m| m.host == plan.forks) {
            options.push(ContainerOption::Overlay(OverlaySpec {
                host_path: kept.host.clone(),
                container_path: kept.guest.clone(),
                permission: OverlayPermission::ReadOnly,
            }));
        }
        let mut mounts: Vec<(&Path, &Path)> = Vec::new();
        for opt in options.iter() {
            match opt {
                ContainerOption::Overlay(m) => mounts.push((&m.container_path, &m.host_path)),
                ContainerOption::TemporaryDirectoryMount {
                    container_path,
                    guard,
                    ..
                } => mounts.push((container_path, guard.host_path())),
                // The read-only workspace environment names XDG defaults
                // explicitly; those relocate nothing.
                ContainerOption::EnvLiteral(EnvLiteral { key, value })
                    if [
                        ("XDG_CACHE_HOME", ".cache"),
                        ("XDG_STATE_HOME", ".local/state"),
                    ]
                    .iter()
                    .any(|(name, dir)| key == name && Path::new(value) == home.join(dir)) => {}
                ContainerOption::EnvPassthrough(crate::engine::container::options::EnvVar(key))
                | ContainerOption::EnvOverride { key, .. }
                | ContainerOption::EnvLiteral(EnvLiteral { key, .. })
                    if FORBIDDEN.contains(&key.as_str()) || key == "AW_MANIFEST" =>
                {
                    return Err(differs(&format!("the environment variable {key}")))
                }
                _ => {}
            }
        }
        for (guest, _) in &mounts {
            if home.starts_with(guest)
                || (plan.home.config != ".aw" && guest.starts_with(home.join(".aw")))
            {
                return Err(differs(&format!("the mount {guest:?}")));
            }
        }
        for input in &snapshot.inputs {
            let differs = || differs(&format!("the mount of {input:?}"));
            let (map, _) = plan.mapping(input)?;
            let mut matches = mounts
                .iter()
                .filter(|(target, _)| input.starts_with(target))
                .collect::<Vec<_>>();
            matches.sort_by_key(|(p, _)| p.components().count());
            let Some((guest, host)) = matches.pop() else {
                return Err(differs());
            };
            if **guest != map.guest
                || matches.last().is_some_and(|(g, _)| g == guest)
                || mounts.iter().any(|(target, _)| target.starts_with(input))
            {
                return Err(differs());
            }
            if map.settings {
                if **host == map.host {
                    return Err(differs());
                }
                actual.maps.iter_mut().find(|m| m.settings).unwrap().host = host.to_path_buf();
            } else if **host != map.host {
                return Err(differs());
            }
        }
        // aw checks these files only for a manifest with a trust record of its
        // own. Mounted read-only, the reviewed file cannot be rewritten in place.
        let mut configs = Vec::new();
        for guest in &snapshot.files {
            let (map, rel) = actual.mapping(guest)?;
            configs.push(OverlaySpec {
                host_path: map.host.join(rel),
                container_path: guest.clone(),
                permission: OverlayPermission::ReadOnly,
            });
        }
        let guard = Verification {
            plan: Arc::new(actual),
            approved: snapshot.inventory.clone(),
            configs: configs.clone(),
        };
        guard.verify()?;
        // aw writes a fork into its home, which is a private copy. Hold the copy
        // until `keep_forks` has looked at it.
        let settings = home.join(plan.home.config);
        if let Some((_, host)) = mounts.iter().find(|(guest, _)| *guest == settings) {
            let copy = options.iter().find_map(|option| match option {
                ContainerOption::TemporaryDirectoryMount { guard, .. }
                | ContainerOption::RetainMountGuard(guard)
                    if host.starts_with(guard.host_path()) =>
                {
                    Some(guard.clone())
                }
                _ => None,
            });
            self.1.lock().unwrap().push(PrivateHome {
                host: host.to_path_buf(),
                before: forks(host),
                _copy: copy,
            });
        }
        options.extend(configs.into_iter().map(ContainerOption::Overlay));
        // The selector is always explicit, for a new session and for resume:
        // aw starts the admitted path unasked and keeps no record of it.
        options.push(ContainerOption::ManagedAgentFlags(vec![
            "-m".into(),
            snapshot.path.to_string_lossy().into_owned(),
        ]));
        options.push(ContainerOption::AwVerification(Arc::new(guard)));
        Ok(())
    }
}

impl PartialEq for Verification {
    fn eq(&self, other: &Self) -> bool {
        self.approved == other.approved && Arc::ptr_eq(&self.plan, &other.plan)
    }
}
