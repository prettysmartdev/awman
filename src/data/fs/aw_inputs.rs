//! One descriptor-relative read per input. A missing name is distinct
//! from every open or traversal failure, including a dangling symlink.
use super::safe_tree::TreeTrust;
use crate::data::aw_manifest::PluginTree;
use std::{io, path::Path};

pub(crate) struct PluginInput {
    pub entries: PluginTree,
    pub metadata: Vec<u8>,
    pub has_servers: bool,
}

/// Why an input was refused, as what follows "it". The errors made here and
/// the shared reader's already read that way.
pub(crate) fn cause(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::NotADirectory => {
            "is reached through a link or a file. Replace the link with a real directory".into()
        }
        _ if error.get_ref().is_some() => error.to_string(),
        _ => format!("cannot be read: {error}"),
    }
}

#[cfg(unix)]
pub(crate) use unix::{directory, file, plugin};

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::data::aw_manifest::{digest, COMPONENT_LIMIT, CONFIG_LIMIT};
    use crate::data::fs::safe_tree::{
        platform::{context_root, open_dir_at},
        read_stable_at, StableReadError,
    };
    use nix::{
        fcntl::AtFlags,
        sys::stat::{fstat, fstatat, SFlag},
    };
    use std::os::fd::OwnedFd;

    fn refused(why: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, why)
    }
    const OWNER: &str = "must belong to you and not be writable by everyone. Correct it with \
                         chown or chmod o-w";

    /// The user's own settings must be theirs, and not writable by everyone.
    /// Group access alone is accepted: where each user has a group of their
    /// own, as on Ubuntu, that is how `aw init` leaves its files.
    fn check(dir: &OwnedFd, trust: &TreeTrust) -> io::Result<()> {
        if matches!(trust, TreeTrust::HostOwned) {
            let stat = fstat(dir)?;
            if stat.st_uid != nix::unistd::geteuid().as_raw() || stat.st_mode & 0o002 != 0 {
                return Err(refused(OWNER));
            }
        }
        Ok(())
    }

    fn open(root: &Path, relative: &Path, trust: &TreeTrust) -> io::Result<OwnedFd> {
        let mut dir = context_root(root, false)?;
        check(&dir, trust)?;
        for part in relative.components() {
            let std::path::Component::Normal(name) = part else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            dir = open_dir_at(&dir, name)?;
            check(&dir, trust)?;
        }
        Ok(dir)
    }
    pub(crate) fn directory(root: &Path, relative: &Path) -> io::Result<bool> {
        match open(root, relative, &TreeTrust::HostOwned) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
    pub(crate) fn file(
        root: &Path,
        relative: &Path,
        trust: &TreeTrust,
        limit: u64,
    ) -> io::Result<Option<Vec<u8>>> {
        let name = relative.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let dir = match open(
            root,
            relative.parent().ok_or(io::ErrorKind::InvalidInput)?,
            trust,
        ) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        match read_stable_at(&dir, name, trust, limit) {
            Ok(f) if matches!(trust, TreeTrust::HostOwned) && f.mode & 0o002 != 0 => {
                Err(refused(OWNER))
            }
            Ok(f) => Ok(Some(f.bytes)),
            Err(StableReadError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io::Error::other(e)),
        }
    }

    struct Walk<'a> {
        trust: &'a TreeTrust,
        remaining: u64,
        count: usize,
        input: PluginInput,
    }
    impl Walk<'_> {
        fn visit(&mut self, dir: OwnedFd, prefix: &Path, depth: usize) -> io::Result<()> {
            if depth > 32 {
                return Err(refused("is nested more than 32 directories deep"));
            }
            check(&dir, self.trust)?;
            let before = fstat(&dir)?;
            let entries = nix::dir::Dir::from_fd(nix::unistd::dup(&dir)?)?;
            for item in entries.into_iter() {
                let item = item?;
                let name = item.file_name().to_str().map_err(io::Error::other)?;
                if matches!(name, "." | "..") || depth == 0 && name == ".git" {
                    continue;
                }
                // A host plugin is loaded from awman's private copy, which
                // never holds these names. Digest what will be delivered.
                if matches!(self.trust, TreeTrust::HostOwned)
                    && crate::data::fs::safe_tree::host_copy_skips(name.as_ref())
                {
                    continue;
                }
                self.count += 1;
                if self.count > 2048 || name.contains('\\') {
                    return Err(refused(
                        "has more than 2048 entries, or a name with a backslash",
                    ));
                }
                let path = prefix.join(name);
                let stat = fstatat(&dir, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
                if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR {
                    self.visit(open_dir_at(&dir, name.as_ref())?, &path, depth + 1)?;
                } else {
                    let f = read_stable_at(&dir, name.as_ref(), self.trust, self.remaining)
                        .map_err(io::Error::other)?;
                    if matches!(self.trust, TreeTrust::HostOwned) && f.mode & 0o002 != 0 {
                        return Err(refused(OWNER));
                    }
                    self.remaining -= f.bytes.len() as u64;
                    let kind = if f.mode & 0o111 != 0 { "exec" } else { "file" };
                    let entry = (kind, digest(&f.bytes));
                    if self
                        .input
                        .entries
                        .insert(path.to_string_lossy().into_owned(), entry)
                        .is_some()
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    if path == Path::new("mcp.json") {
                        if f.bytes.len() as u64 > CONFIG_LIMIT {
                            return Err(refused("has an mcp.json over 1 MiB"));
                        }
                        self.input.has_servers =
                            serde_json::from_slice::<serde_json::Value>(&f.bytes).is_ok_and(|v| {
                                v["mcpServers"].as_object().is_some_and(|m| !m.is_empty())
                            });
                    }
                    if path == Path::new("plugin.json") {
                        if f.bytes.len() as u64 > CONFIG_LIMIT {
                            return Err(refused("has a plugin.json over 1 MiB"));
                        }
                        self.input.metadata = f.bytes;
                    }
                }
            }
            let after = fstat(&dir)?;
            if (before.st_ctime, before.st_ctime_nsec) != (after.st_ctime, after.st_ctime_nsec) {
                return Err(io::Error::other("plugin changed during inspection"));
            }
            Ok(())
        }
    }
    pub(crate) fn plugin(
        root: &Path,
        relative: &Path,
        trust: &TreeTrust,
    ) -> io::Result<Option<PluginInput>> {
        let dir = match open(root, relative, trust) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let mut walk = Walk {
            trust,
            remaining: COMPONENT_LIMIT,
            count: 0,
            input: PluginInput {
                entries: Default::default(),
                metadata: Vec::new(),
                has_servers: false,
            },
        };
        walk.visit(dir, Path::new(""), 0)?;
        Ok(Some(walk.input))
    }
}

// The no-follow primitive is mandatory for this executable input.
#[cfg(not(unix))]
pub(crate) fn file(_: &Path, _: &Path, _: &TreeTrust, _: u64) -> io::Result<Option<Vec<u8>>> {
    Err(io::ErrorKind::Unsupported.into())
}
#[cfg(not(unix))]
pub(crate) fn plugin(_: &Path, _: &Path, _: &TreeTrust) -> io::Result<Option<PluginInput>> {
    Err(io::ErrorKind::Unsupported.into())
}
#[cfg(not(unix))]
pub(crate) fn directory(_: &Path, _: &Path) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}
