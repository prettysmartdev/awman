//! Pure preflight for the existing HostAgentPinger capability. Only a
//! self-contained host setup is eligible. No checkout or session inputs.
use super::home::Home;
use crate::data::{
    aw_manifest::{Manifest, COMPONENT_LIMIT, TEXT_LIMIT},
    config::env::EnvSnapshot,
    fs::{aw_inputs, safe_tree::TreeTrust},
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

/// The variables the ping may pass on, or why it may not run.
pub(crate) fn allowed(
    env: &EnvSnapshot,
    excluded: &[PathBuf],
    scratch: &Path,
) -> Result<BTreeSet<String>, String> {
    const UNSAFE: &str = "the aw home cannot be read safely";
    let home = Home::resolve(env).map_err(|_| UNSAFE)?;
    let config = home.root.join(home.config);
    let overlaps = |path: &Path| {
        excluded
            .iter()
            .any(|root| path.starts_with(root) || root.starts_with(path))
    };
    let roles = if home.config == ".aw" {
        [".aw/state", ".aw/data", ".aw/cache"]
    } else {
        [".local/state/aw", ".local/share/aw", ".cache/aw"]
    };
    if excluded.is_empty()
        || scratch.canonicalize().map_or(true, |path| overlaps(&path))
        || overlaps(&config)
        || excluded.iter().any(|p| home.root.starts_with(p))
        || env
            .get("HOME")
            .is_none_or(|path| Path::new(path) != home.root)
        || roles.iter().any(|rel| overlaps(&home.root.join(rel)))
    {
        return Err("the aw home is not apart from this workspace".into());
    }
    // Reject even dangling aliases along role paths. A relocated role or
    // dynamically expanded program grant cannot be proved safe here.
    for rel in roles {
        aw_inputs::directory(&home.root, Path::new(rel)).map_err(|_| UNSAFE)?;
    }
    let rel = Path::new("manifests/default.toml");
    let read = |rel: &Path, limit| {
        aw_inputs::file(&config, rel, &TreeTrust::HostOwned, limit).map_err(|_| UNSAFE)
    };
    let bytes = read(rel, TEXT_LIMIT)?.ok_or("there is no default manifest")?;
    read(&rel.with_extension("lock"), TEXT_LIMIT)?;
    let manifest: Manifest = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| toml::from_str(text).ok())
        .ok_or("the default manifest cannot be read")?;
    if manifest.aw.contains_key("paths")
        || manifest
            .aw
            .get("log")
            .and_then(|log| log.get("file"))
            .is_some()
    {
        return Err("the default manifest sets its own paths".into());
    }
    if manifest.hook.len() > 64 || !manifest.plugin.is_empty() {
        return Err("the default manifest has plugins or too many hooks".into());
    }
    let mut allowed: BTreeSet<String> = [
        "HOME",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TERM",
        "COLORTERM",
        "AW_REGISTRY_AUTH",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    for hook in manifest.hook {
        let declined = |why| format!("hook {:?} {why}", hook.name);
        if !hook.permissions.process.is_empty() {
            return Err(declined("may run programs"));
        }
        if (hook.permissions.fs.iter()).any(|g| !matches!(g.host.as_str(), "{cwd}" | "{add-dir}")) {
            return Err(declined("may use files outside the working directory"));
        }
        if let Some(path) = &hook.path {
            let local = Path::new("manifests").join(path);
            if !local.starts_with("manifests") || read(&local, COMPONENT_LIMIT)?.is_none() {
                return Err(declined("has no component in the aw home"));
            }
        }
        // Never let a reference reintroduce a selector, loader variable,
        // PATH, proxy, startup file or interpreter override.
        for name in hook.secret_names() {
            if !["AW_", "XDG_", "LD_", "DYLD_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
                && ["_KEY", "_TOKEN", "_SECRET", "_PASSWORD"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
                && crate::data::config::workflows::valid_env_name(&name)
            {
                allowed.insert(name);
            }
        }
    }
    Ok(allowed)
}
