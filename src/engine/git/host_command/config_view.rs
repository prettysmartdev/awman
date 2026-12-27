//! A view of a repository whose configuration awman writes.
//!
//! All commands of one operation see the same settings, whatever happens to the
//! repository's file meanwhile. A command through this view never opens the repository's configuration: Git
//! reads a private file that holds only settings which describe the
//! repository. Objects, refs, HEAD and the index stay the live ones.
use super::super::transport::TransportGuard;
use super::config_scan;
use crate::data::config::env::EnvSnapshot;
use crate::engine::error::EngineError;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;

type Result<T> = std::result::Result<T, EngineError>;

/// What Git reads from the common directory besides `config`. Entries that
/// do not exist are linked as well, because Git may create them (such as
/// `packed-refs`) while a query runs. `hooks` is left out on purpose.
const SHARED: [&str; 9] = [
    "info",
    "logs",
    "modules",
    "objects",
    "packed-refs",
    "refs",
    "reftable",
    "shallow",
    "worktrees",
];

/// `core.*` settings that change what a query reports or how it reads the
/// repository. None of them names a program.
const CORE: [&str; 38] = [
    "abbrev",
    "attributesfile",
    "autocrlf",
    "bare",
    "bigfilethreshold",
    "checkroundtripencoding",
    "checkstat",
    "commitgraph",
    "compression",
    "deltabasecachelimit",
    "eol",
    "excludesfile",
    "filemode",
    "fsync",
    "fsyncmethod",
    "ignorecase",
    "ignorestat",
    "logallrefupdates",
    "loosecompression",
    "longpaths",
    "maxtreedepth",
    "multipackindex",
    "packedgitlimit",
    "packedgitwindowsize",
    "precomposeunicode",
    "prefersymlinkrefs",
    "preloadindex",
    "protecthfs",
    "protectntfs",
    "quotepath",
    "repositoryformatversion",
    "safecrlf",
    "sharedrepository",
    "sparsecheckout",
    "sparsecheckoutcone",
    "splitindex",
    "symlinks",
    "trustctime",
];

/// Whether a repository's setting enters the view. The list names what is
/// kept, so a setting a later Git adds stays out until it is reviewed.
fn keep(section: &[u8], name: &[u8], variable: &[u8]) -> bool {
    let is = |names: &[&str]| names.iter().any(|name| name.as_bytes() == variable);
    match section {
        b"core" => name.is_empty() && (is(&CORE) || is(&["untrackedcache", "usereplacerefs"])),
        // The view already holds per-worktree settings, and a query must not
        // fetch objects a partial clone lacks.
        b"extensions" => !is(&["worktreeconfig", "partialclone"]),
        b"branch" | b"feature" | b"i18n" | b"index" | b"sparse" | b"status" => true,
        b"diff" if name.is_empty() => !is(&["external", "tool", "guitool"]),
        b"diff" => is(&["binary"]),
        b"remote" => is(&["url", "pushurl", "fetch"]),
        b"submodule" => !is(&["update"]),
        // A driver stays, because without one Git merges the file as text.
        // [`view_config`] replaces its command.
        b"merge" => true,
        b"user" | b"author" | b"committer" => is(&["name", "email", "useconfigonly"]),
        _ => false,
    }
}

/// The private directory behind a query. Keep it until the query has ended.
pub struct ConfigView {
    _dir: tempfile::TempDir,
    /// The live Git directory, a linked worktree's own.
    pub git_dir: PathBuf,
    common_dir: PathBuf,
    work_tree: Option<PathBuf>,
    /// The live index of the checkout.
    pub index: PathBuf,
    /// The overrides that a command with this view needs. They stay right as
    /// long as the view exists, because no one but awman writes its settings.
    pins: config_scan::Pins,
}

impl ConfigView {
    /// Read the layout and configuration of the repository at `cwd` once.
    pub fn new(snapshot: &EnvSnapshot, cwd: &Path, guard: &TransportGuard) -> Result<Self> {
        // First, because it also reports a broken configuration and a Git that
        // is too old in the same words as every other command.
        let config = view_config(&config_scan::list(snapshot, cwd, guard)?);
        let query = |args: &[&str]| -> Result<Vec<u8>> {
            let mut command = crate::engine::host_cli::command(snapshot, "git");
            config_scan::read_only(&mut command, cwd);
            // As for every host command: the checkout, not its
            // configuration, says where the working tree is.
            if cwd.join(".git").exists() {
                command
                    .arg("-c")
                    .arg(format!("core.worktree={}", cwd.display()));
            }
            let output = guard.output(command.args(args))?;
            if !output.status.success() {
                return Err(EngineError::Git(format!(
                    "git {} failed: {}",
                    args[0],
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            Ok(output.stdout)
        };
        let layout = query(&[
            "rev-parse",
            "--absolute-git-dir",
            "--git-common-dir",
            "--git-path",
            "index",
        ])?;
        let lines: Vec<&[u8]> = layout
            .strip_suffix(b"\n")
            .unwrap_or(&layout)
            .split(|byte| *byte == b'\n')
            .collect();
        let [git_dir, common, index] = lines[..] else {
            return Err(EngineError::Git(
                "cannot observe a repository whose path contains a line break".into(),
            ));
        };
        let path = |bytes: &[u8]| cwd.join(OsString::from_vec(bytes.to_vec()));
        let common = path(common)
            .canonicalize()
            .map_err(|error| EngineError::io(path(common), error))?;
        let work_tree = if cwd.join(".git").exists() {
            Some(cwd.to_path_buf())
        } else {
            // A bare repository has none; Git then reports the usual error.
            query(&["rev-parse", "--show-toplevel"])
                .ok()
                .map(|top| path(top.strip_suffix(b"\n").unwrap_or(&top)))
        };

        let create = |error| EngineError::Git(format!("create private Git view: {error}"));
        let dir = tempfile::tempdir().map_err(create)?;
        let common_dir = dir.path().join("common");
        std::fs::create_dir(&common_dir).map_err(create)?;
        std::fs::File::create(common_dir.join("config"))
            .and_then(|mut file| file.write_all(&config))
            .map_err(create)?;
        for name in SHARED {
            std::os::unix::fs::symlink(common.join(name), common_dir.join(name)).map_err(create)?;
        }
        let mut view = Self {
            git_dir: path(git_dir),
            index: path(index),
            _dir: dir,
            common_dir,
            work_tree,
            pins: Default::default(),
        };
        view.pins = config_scan::scan(snapshot, cwd, guard, &view.env())?;
        Ok(view)
    }

    /// The environment that makes Git use this view.
    fn env(&self) -> Vec<(&'static str, OsString)> {
        let mut env = vec![
            ("GIT_DIR", self.git_dir.clone().into_os_string()),
            ("GIT_COMMON_DIR", self.common_dir.clone().into_os_string()),
        ];
        if let Some(work_tree) = &self.work_tree {
            env.push(("GIT_WORK_TREE", work_tree.clone().into_os_string()));
        }
        env
    }

    /// A command that reads its configuration from this view.
    pub fn command(&self, snapshot: &EnvSnapshot, cwd: &Path) -> Result<Command> {
        let mut command = super::hardened_command(snapshot, cwd, &self.pins)?;
        command.envs(self.env());
        Ok(command)
    }
}

/// The view's configuration file, from `git config --null --show-scope
/// --list`. Git has already expanded includes and ordered the settings.
fn view_config(list: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut fields = list.split(|byte| *byte == 0);
    while let (Some(scope), Some(setting)) = (fields.next(), fields.next()) {
        if matches!(scope, b"global" | b"system" | b"command") {
            continue;
        }
        let (key, value) = match setting.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&setting[..end], Some(&setting[end + 1..])),
            None => (setting, None),
        };
        let Some((section, name, variable)) = config_scan::split_key(key) else {
            continue;
        };
        if !keep(section, name, variable) {
            continue;
        }
        let value = match (section, variable) {
            (b"merge", b"driver") => Some(&b"false"[..]),
            _ => value,
        };
        out.push(b'[');
        out.extend(section);
        // `branch..merge` has an empty subsection, `status.short` has none.
        if key.len() > section.len() + 1 + variable.len() {
            out.extend(b" ");
            quote(&mut out, name);
        }
        out.extend(b"]\n\t");
        out.extend(variable);
        // A setting without a value means true; keep it that way.
        if let Some(value) = value {
            out.extend(b" = ");
            quote(&mut out, value);
        }
        out.push(b'\n');
    }
    out
}

fn quote(out: &mut Vec<u8>, text: &[u8]) {
    out.push(b'"');
    for byte in text {
        match byte {
            b'"' | b'\\' => out.extend([b'\\', *byte]),
            b'\n' => out.extend(b"\\n"),
            _ => out.push(*byte),
        }
    }
    out.push(b'"');
}
