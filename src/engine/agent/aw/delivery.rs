use super::{
    admission::{Plan, Review, FORBIDDEN},
    home::Home,
    layout, Refusal,
};
use crate::data::{
    aw_manifest::{Inventory, Selector},
    session::Session,
};
use crate::engine::{
    container::options::{ContainerOption, EnvLiteral, OverlayPermission, OverlaySpec},
    error::EngineError,
};
use std::{path::Path, sync::Arc};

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
        a.container_path != b.container_path
            && (self.configs.contains(a) || self.configs.contains(b))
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
            Err(Refusal::Unsafe(path, _) | Refusal::NotFound(path, _)) => Some(path),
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
        // own. Mounted read-only, the reviewed bytes are what every hook reads.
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
