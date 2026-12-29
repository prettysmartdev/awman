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

pub(crate) fn allowed(
    env: &EnvSnapshot,
    excluded: &[PathBuf],
    scratch: &Path,
) -> Option<BTreeSet<String>> {
    let home = Home::resolve(env).ok()?;
    let config = home.root.join(home.config);
    let overlaps = |path: &Path| {
        excluded
            .iter()
            .any(|root| path.starts_with(root) || root.starts_with(path))
    };
    if excluded.is_empty()
        || overlaps(&scratch.canonicalize().ok()?)
        || overlaps(&config)
        || excluded.iter().any(|p| home.root.starts_with(p))
        || Path::new(env.get("HOME")?) != home.root
    {
        return None;
    }
    // Reject even dangling aliases along role paths. A relocated role or
    // dynamically expanded program grant cannot be proved safe here.
    for rel in if home.config == ".aw" {
        [".aw/state", ".aw/data", ".aw/cache"]
    } else {
        [".local/state/aw", ".local/share/aw", ".cache/aw"]
    } {
        if overlaps(&home.root.join(rel)) {
            return None;
        }
        aw_inputs::directory(&home.root, Path::new(rel)).ok()?;
    }
    if !aw_inputs::directory(&home.root, Path::new(home.config)).ok()? {
        return None;
    }
    let rel = Path::new("manifests/default.toml");
    let bytes = aw_inputs::file(&config, rel, &TreeTrust::HostOwned, TEXT_LIMIT).ok()??;
    aw_inputs::file(
        &config,
        &rel.with_extension("lock"),
        &TreeTrust::HostOwned,
        TEXT_LIMIT,
    )
    .ok()?;
    let manifest: Manifest = toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
    if manifest.aw.contains_key("paths")
        || manifest
            .aw
            .get("log")
            .and_then(|log| log.get("file"))
            .is_some()
        || manifest.hook.len() > 64
        || !manifest.plugin.is_empty()
    {
        return None;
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
        if !hook.permissions.process.is_empty()
            || hook
                .permissions
                .fs
                .iter()
                .any(|g| !matches!(g.host.as_str(), "{cwd}" | "{add-dir}"))
        {
            return None;
        }
        if let Some(path) = &hook.path {
            let local = Path::new("manifests").join(path);
            if !local.starts_with("manifests") {
                return None;
            }
            aw_inputs::file(&config, &local, &TreeTrust::HostOwned, COMPONENT_LIMIT).ok()??;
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
    Some(allowed)
}
