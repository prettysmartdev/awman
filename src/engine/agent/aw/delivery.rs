use super::{
    admission::{Plan, Review, FORBIDDEN},
    home::Home,
    Refusal,
};
use crate::data::{
    aw_manifest::Selector, fs::private_files::write_private_json_atomic, session::Session,
};
use crate::engine::{
    container::options::{ContainerOption, EnvLiteral, MountGuard, OverlayPermission, OverlaySpec},
    error::EngineError,
};
use std::{path::Path, sync::Arc};

/// All later reads are vetoes only. In particular they can never contribute
/// bytes to the loader's approval, even on a writable workspace.
#[derive(Clone)]
pub struct Verification {
    plan: Arc<Plan>,
    hash: String,
    carrier: OverlaySpec,
    parent: Option<OverlaySpec>,
}
impl std::fmt::Debug for Verification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("aw input verification")
    }
}
impl Verification {
    // No path-based exception to the project overlap rule. Only this
    // launch's exact private state/settings parent and read-only child.
    pub(crate) fn allows(&self, a: &OverlaySpec, b: &OverlaySpec) -> bool {
        self.parent.as_ref().is_some_and(|parent| {
            (parent == a && &self.carrier == b) || (parent == b && &self.carrier == a)
        })
    }
    pub fn verify(&self) -> Result<(), EngineError> {
        if self.plan.snapshot().is_ok_and(|s| s.hash == self.hash) {
            Ok(())
        } else {
            Err(Refusal::Changed.into())
        }
    }
}

impl super::AdmittedAwManifest {
    pub(crate) fn revalidate(&self) -> Result<(), EngineError> {
        let review = &self.0;
        if review
            .plan
            .snapshot()
            .is_ok_and(|s| s.hash == review.snapshot.hash)
        {
            Ok(())
        } else {
            Err(Refusal::Changed.into())
        }
    }
    pub(crate) fn flags(&self, flags: &[String]) -> Result<Vec<String>, EngineError> {
        if self.0.plan.flags != flags {
            return Err(Refusal::Changed.into());
        }
        Ok(Selector::parse(flags, None)
            .map_err(|_| Refusal::Changed)?
            .1)
    }

    pub(crate) fn deliver(
        &self,
        session: &Session,
        home: &Path,
        options: &mut Vec<ContainerOption>,
    ) -> Result<(), EngineError> {
        let Review { plan, snapshot } = &self.0;
        if Home::resolve(session.env()).ok().as_ref() != Some(&plan.home)
            || self.0.pending().is_some()
        {
            return Err(Refusal::Changed.into());
        }
        if home != plan.guest_home && self.uses_home() {
            return Err(Refusal::HomeChanged(home.to_owned()).into());
        }
        let mut actual = plan.clone();
        // Read back the staged files as delivered. Applying exclusions a
        // second time would hide staging bugs (including an unexpected lock).
        actual.staged = true;
        let trust = plan.home.trust(home);
        let cwd = options.iter().find_map(|o| {
            if let ContainerOption::WorkingDir(p) = o {
                Some(p)
            } else {
                None
            }
        });
        if cwd != Some(&plan.cwd) {
            return Err(Refusal::Changed.into());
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
                    return Err(Refusal::Changed.into())
                }
                _ => {}
            }
        }
        for (guest, _) in &mounts {
            if guest.starts_with(&trust)
                || home.starts_with(guest)
                || (plan.home.config != ".aw" && guest.starts_with(home.join(".aw")))
            {
                return Err(Refusal::Changed.into());
            }
        }
        for input in &snapshot.inputs {
            let (map, _) = plan.mapping(input)?;
            let mut matches = mounts
                .iter()
                .filter(|(target, _)| input.starts_with(target))
                .collect::<Vec<_>>();
            matches.sort_by_key(|(p, _)| p.components().count());
            let Some((guest, host)) = matches.pop() else {
                return Err(Refusal::Changed.into());
            };
            if **guest != map.guest
                || matches.last().is_some_and(|(g, _)| g == guest)
                || mounts.iter().any(|(target, _)| target.starts_with(input))
            {
                return Err(Refusal::Changed.into());
            }
            if map.settings {
                if **host == map.host {
                    return Err(Refusal::Changed.into());
                }
                actual.maps.iter_mut().find(|m| m.settings).unwrap().host = host.to_path_buf();
            } else if **host != map.host {
                return Err(Refusal::Changed.into());
            }
        }
        let mut parent = None;
        for &(guest, host) in &mounts {
            if !trust.starts_with(guest) {
                continue;
            }
            let expected = if plan.home.config == ".aw" {
                home.join(".aw")
            } else {
                home.join(".local/state/aw")
            };
            let owned_parent = plan.home.config != ".aw" && plan.profile.as_deref() == Some(host)
                || options.iter().any(|opt| match opt {
                    ContainerOption::TemporaryDirectoryMount { guard, .. }
                    | ContainerOption::RetainMountGuard(guard) => guard.host_path() == host,
                    _ => false,
                });
            if parent.is_some() || guest != expected || !owned_parent {
                return Err(Refusal::Changed.into());
            }
            // Create the nested mount point here. A runtime would create it
            // as root inside this private copy, and awman could then not
            // remove the copy after the run.
            crate::data::fs::private_files::create_private_dir(
                &host.join(trust.strip_prefix(guest).map_err(|_| Refusal::Changed)?),
            )?;
            parent = Some(OverlaySpec {
                container_path: guest.to_owned(),
                host_path: host.to_owned(),
                permission: OverlayPermission::ReadWrite,
            });
        }
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder
            .prefix("awman-aw-trust-")
            .tempdir_in(session.env().temp_dir())
            .map_err(|_| Refusal::Changed)?;
        // A writable alias (for example a workspace-local TMPDIR) could
        // otherwise expose the private record via a second guest path.
        // Both sides are resolved paths, so a link cannot hide the alias.
        if mounts
            .iter()
            .any(|(_, source)| dir.path().starts_with(source))
        {
            return Err(Refusal::Changed.into());
        }
        crate::data::fs::private_files::create_private_dir(dir.path())?;
        write_private_json_atomic(
            &dir.path().join(snapshot.record.filename()),
            &snapshot.record,
            || Ok(()),
        )?;
        let carrier = OverlaySpec {
            host_path: dir.path().to_owned(),
            container_path: trust,
            permission: OverlayPermission::ReadOnly,
        };
        let guard = Verification {
            plan: Arc::new(actual),
            hash: snapshot.hash.clone(),
            parent,
            carrier: carrier.clone(),
        };
        guard.verify()?;
        options.push(ContainerOption::Overlay(carrier));
        options.push(ContainerOption::RetainMountGuard(MountGuard::new_dir(dir)));
        // The loader uses the validated record for resume. An injected
        // selector could turn it into an explicit (implicitly chosen) input.
        if plan.resume.is_none() {
            options.push(ContainerOption::EnvLiteral(EnvLiteral {
                key: "AW_MANIFEST".into(),
                value: snapshot.record.path.to_string_lossy().into_owned(),
            }));
        }
        options.push(ContainerOption::AwVerification(Arc::new(guard)));
        Ok(())
    }
}

impl PartialEq for Verification {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && Arc::ptr_eq(&self.plan, &other.plan)
    }
}
