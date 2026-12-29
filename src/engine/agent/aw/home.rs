//! Select one layout for discovery, settings staging and the trust mount.
use super::Refusal;
use crate::data::{config::env::EnvSnapshot, fs::aw_inputs};
use std::path::{Path, PathBuf};

pub const GUEST_HOME: &str = "/home/awman";

/// The candidate configuration homes, in aw's own order of precedence.
pub const CONFIG_ROOTS: [&str; 2] = [".aw", ".config/aw"];

/// The one selection used by inspection, inventory, admission and staging:
/// the active home below `root`, and whether the host has it. An existing
/// `~/.aw` wins even when it is empty.
pub(crate) fn active(root: &Path) -> Result<(&'static str, bool), Refusal> {
    let mut exists = false;
    for config in CONFIG_ROOTS {
        exists = aw_inputs::directory(root, Path::new(config))
            .map_err(|_| super::unsafe_input(&root.join(config)))?;
        if exists {
            return Ok((config, true));
        }
    }
    Ok((CONFIG_ROOTS[1], exists))
}

/// Host variables that move aw's home for the host's own aw. awman does not
/// follow them; the notice names the variable, never its value.
pub(crate) fn relocation(env: &EnvSnapshot) -> Option<String> {
    let home = env.home_dir()?;
    let var = if env.get("AW_HOME").is_some_and(|v| !v.is_empty()) {
        "AW_HOME"
    } else {
        let moved = env
            .get("XDG_CONFIG_HOME")
            .map(Path::new)
            .is_some_and(|dir| dir.is_absolute() && dir != home.join(".config"));
        // aw ignores the XDG directories while ~/.aw exists.
        if !moved || active(&home).is_ok_and(|(config, _)| config == ".aw") {
            return None;
        }
        "XDG_CONFIG_HOME"
    };
    Some(format!(
        "{var} is set on this host, but awman does not read relocated aw homes. Keep the setup \
         in ~/.aw or ~/.config/aw."
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Home {
    pub root: PathBuf,
    pub config: &'static str,
}
impl Home {
    pub fn resolve(env: &EnvSnapshot) -> Result<Self, Refusal> {
        let root = env
            .home_dir()
            .ok_or_else(|| Refusal::Missing(String::new()))?
            .into_path_buf();
        if !root.is_absolute() {
            return Err(super::unsafe_input(&root));
        }
        let (config, _) = active(&root)?;
        Ok(Self { root, config })
    }
    pub fn trust(&self, guest: &Path) -> PathBuf {
        guest.join(if self.config == ".aw" {
            ".aw/state/trust"
        } else {
            ".local/state/aw/trust"
        })
    }
}
