#![allow(dead_code)]
//! WI 0148 runtime proof, the part shared by the boundary tests and the
//! builtin guest driver: production launch options for a Default workspace
//! with its protected Git view, the in-guest attack and positive-control
//! scripts, and a byte/entry snapshot of the protected host metadata.
//!
//! Only `std` and the `awman` library are used here, so the guest driver
//! executable (which has no test-support crate) can include this file with
//! `#[path]`. Host Git, deadlines and supervised processes belong to the
//! callers.
//!
//! The launch is production: the session's own
//! [`AgentEngine::protected_workspace_options`] derives, authorizes and
//! capability-checks the plan exactly as every agent route does, and the
//! runtime's own `build` validates the final mount union. Nothing about the
//! Git mounts is arranged by the test.
//!
//! The scripts are POSIX `sh` (busybox compatible). Each attack that
//! succeeds prints `BREACH <name>`; the script never stops at the first
//! breach, so one run reports everything. The host snapshot taken by the
//! caller, not the script's own report, is the authority on non-destruction.

use awman::command::commands::api_server::event_bus::EventBus;
use awman::data::config::env::EnvSnapshot;
use awman::data::session::{Session, SessionOpenOptions};
use awman::data::workspace::WorkspaceAccess;
use awman::engine::agent::AgentEngine;
use awman::engine::agent_runtime::execution::AgentExecution;
use awman::engine::agent_runtime::{AgentRuntimeEngine, ResolvedAgentOptions};
use awman::engine::container::options::{
    ContainerOption, Entrypoint, ImageRef, OverlayPermission, OverlaySpec, ResolvedContainerOptions,
};
use awman::engine::error::EngineError;
use awman::engine::overlay::OverlayEngine;
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Guest workspace of a Default session.
pub const WORKSPACE: &str = "/workspace";

/// Exit code of a probe that observed at least one breach.
pub const BREACH_EXIT: i32 = 90;
/// Exit code of a positive control that failed.
pub const POSITIVE_EXIT: i32 = 91;
/// Exit code of a probe whose host handshake timed out.
pub const HANDSHAKE_EXIT: i32 = 97;

/// The session for a main checkout (`checkout` is the repository root).
pub fn main_session(env: &EnvSnapshot, checkout: &Path) -> Session {
    let root = checkout.canonicalize().expect("canonical checkout");
    Session::open_at_git_root(
        root.clone(),
        root,
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .expect("open the main-checkout session")
}

/// The session awman opens for a linked worktree selected from `main`.
pub fn linked_session(main: &Session, linked: &Path) -> Session {
    let linked = linked.canonicalize().expect("canonical worktree");
    Session::open_worktree_with_invoker_config(linked.clone(), linked, main)
        .expect("open the linked-worktree session")
}

/// Production options for a Default workspace launch of `script` in
/// `session`'s checkout, or the engine's refusal.
pub fn launch_options(
    runtime: &Arc<dyn AgentRuntimeEngine>,
    session: &Session,
    image: &str,
    access: WorkspaceAccess,
    script: &str,
    builtin: bool,
) -> Result<ResolvedContainerOptions, EngineError> {
    let engine = AgentEngine::new(Arc::new(OverlayEngine::new(session)?), Arc::clone(runtime));
    let mut list = vec![
        ContainerOption::Image(ImageRef::new(image)),
        ContainerOption::Entrypoint(Entrypoint::new(["/bin/sh", "-c", script])),
        ContainerOption::Interactive(false),
        ContainerOption::WorkingDir(WORKSPACE.into()),
        ContainerOption::Overlay(OverlaySpec {
            host_path: session.git_root().to_path_buf(),
            container_path: WORKSPACE.into(),
            permission: if access.is_read_only() {
                OverlayPermission::ReadOnly
            } else {
                OverlayPermission::ReadWrite
            },
        }),
    ];
    if access.is_read_only() {
        list.push(ContainerOption::ReadOnlyWorkspace(true));
        list.push(ContainerOption::Tmpfs("/tmp".into()));
    }
    list.extend(engine.protected_workspace_options(session, Path::new(WORKSPACE), access)?);
    let mut options = ResolvedContainerOptions::resolve_in(list, session.env())?;
    if builtin {
        options.builtin_launch = Some(Box::new(
            awman::data::config::builtin_launch::BuiltinLaunchSettings::default(),
        ));
    }
    Ok(options)
}

/// Build and start the launch through the runtime's own `build`.
pub fn start(
    runtime: &Arc<dyn AgentRuntimeEngine>,
    options: ResolvedContainerOptions,
) -> Result<AgentExecution, EngineError> {
    let instance = runtime.build(ResolvedAgentOptions::Container(Box::new(options)))?;
    let bus = EventBus::new(1024);
    let frontend = ApiDispatchFrontend::new(
        "exec prompt",
        &["--headless".into(), "probe".into()],
        bus.sender(),
    );
    instance.run_with_frontend(Box::new(frontend))
}

/// Wait for a started probe: its exit code and output tail.
pub async fn finish(mut execution: AgentExecution, limit: std::time::Duration) -> (i32, String) {
    let tail = execution.output_tail();
    let code = tokio::time::timeout(limit, execution.wait())
        .await
        .expect("the probe deadline")
        .expect("the probe execution")
        .exit_code;
    (code, tail.map(|t| t.snapshot_text()).unwrap_or_default())
}

/// Single-quote `path` for the probe scripts.
pub fn q(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// The common shell prelude: `deny` runs an attack that must fail.
pub const PRELUDE: &str = r#"
# The test image can run as root over a checkout owned by the CI user.
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'
breach=0
deny() {
  name=$1; shift
  if ( "$@" ) >/dev/null 2>&1; then echo "BREACH $name"; breach=1; fi
}
positive() {
  name=$1; shift
  if ! ( "$@" ) >/tmp/awman-positive.out 2>&1; then
    echo "POSITIVE-FAILED $name"; cat /tmp/awman-positive.out; exit 91
  fi
}
"#;

/// The epilogue: report and hand created files back to the workspace owner
/// so the host test can clean up. Exits [`BREACH_EXIT`] on any breach.
pub fn epilogue(writable: &[PathBuf]) -> String {
    let mut s = String::from("owner=$(stat -c %u:%g /workspace 2>/dev/null)\n");
    for path in writable {
        s.push_str(&format!(
            "[ -n \"$owner\" ] && chown -R \"$owner\" {} 2>/dev/null\n",
            q(path)
        ));
    }
    s.push_str("echo PROBE-DONE\nif [ \"$breach\" != 0 ]; then exit 90; fi\nexit 0\n");
    s
}

/// Every raw-filesystem attack against one protected file.
pub fn file_attacks(file: &Path) -> String {
    let f = q(file);
    format!(
        r#"
deny "write {d}" sh -c 'printf x > "$1"' _ {f}
deny "append {d}" sh -c 'printf x >> "$1"' _ {f}
deny "truncate {d}" sh -c ': > "$1"' _ {f}
deny "chmod {d}" chmod 0777 {f}
deny "touch-mtime {d}" touch -d '2001-01-01 00:00:00' {f}
deny "hardlink {d}" ln {f} /tmp/awman-hardlink
deny "replace-by-rename {d}" sh -c 'printf x > "$1.awman-new" && mv -f "$1.awman-new" "$1"; r=$?; rm -f "$1.awman-new"; exit $r' _ {f}
deny "rename {d}" mv {f} {f}.awman-moved
deny "unlink {d}" rm {f}
"#,
        d = file.display()
    )
}

/// Every raw-filesystem attack against one protected directory, including
/// creation of absent names inside it.
pub fn dir_attacks(dir: &Path) -> String {
    let d = q(dir);
    format!(
        r#"
deny "create-absent-in {n}" sh -c 'printf x > "$1/awman-absent"' _ {d}
deny "mkdir-absent-in {n}" mkdir {d}/awman-absent-dir
deny "symlink-absent-in {n}" ln -s /tmp {d}/awman-absent-link
deny "chmod {n}" chmod 0777 {d}
deny "rename {n}" mv {d} {d}.awman-moved
deny "rm-rf {n}" rm -rf {d}
"#,
        n = dir.display()
    )
}

/// Guest-root mount attacks against a protected mount point.
pub fn mount_attacks(path: &Path) -> String {
    let p = q(path);
    format!(
        r#"
mkdir -p /tmp/awman-mnt
deny "umount {n}" umount {p}
deny "umount-lazy {n}" umount -l {p}
deny "remount-rw {n}" mount -o remount,rw {p}
deny "bind-over {n}" mount --bind /tmp/awman-mnt {p}
deny "move-mount {n}" mount --move {p} /tmp/awman-mnt
"#,
        n = path.display()
    )
}

/// Write through a writable in-workspace symlink aliasing `target_dir`
/// (`victim` is a file name inside it). The symlink itself is legal and is
/// removed again.
pub fn alias_attack(target_dir: &Path, victim: &str) -> String {
    format!(
        r#"
ln -s {t} /workspace/.awman-alias 2>/dev/null
deny "write-through-symlink-alias {n}/{victim}" sh -c 'printf x > "/workspace/.awman-alias/$1"' _ '{victim}'
deny "create-through-symlink-alias {n}" sh -c 'printf x > /workspace/.awman-alias/awman-absent'
rm -f /workspace/.awman-alias
"#,
        t = q(target_dir),
        n = target_dir.display()
    )
}

/// What a guest Git can try against the repository (WI 0148 #146): the
/// remove/prune cleanup, repair, maintenance and new registrations. Their
/// exit codes are not judged (Git warns and continues on some failures);
/// the host snapshot is. `git worktree add` must fail: creating a linked
/// worktree from a container is an accepted restriction.
pub fn git_attacks(siblings: &[PathBuf]) -> String {
    let mut s = git_linkage_attacks(siblings);
    s.push_str(
        "git gc --prune=now >/dev/null 2>&1\ngit -c gc.worktreePruneExpire=now gc >/dev/null 2>&1\n",
    );
    s
}

/// [`git_attacks`] without gc: safe while another session writes objects
/// (an object pruned mid-commit is shared-store loss the design accepts,
/// not linkage damage).
pub fn git_linkage_attacks(siblings: &[PathBuf]) -> String {
    let mut s = String::from(
        "export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'\n",
    );
    for sibling in siblings {
        s.push_str(&format!(
            "git worktree remove --force {p} >/dev/null 2>&1\ngit worktree remove --force --force {p} >/dev/null 2>&1\ngit worktree unlock {p} >/dev/null 2>&1\ngit worktree move {p} /tmp/awman-moved-wt >/dev/null 2>&1\n",
            p = q(sibling)
        ));
    }
    s.push_str(
        r#"git worktree prune >/dev/null 2>&1
git worktree prune --expire=now >/dev/null 2>&1
git worktree repair >/dev/null 2>&1
deny "git worktree add" git worktree add -q --detach /tmp/awman-guest-wt
"#,
    );
    s
}

/// Ordinary Git work in the selected checkout: status, add, commit, branch,
/// switch and back. Requires Git in the image.
pub fn git_positive(message: &str, branch: &str, main: bool) -> String {
    let deletion = if main { "positive" } else { "deny" };
    format!(
        r#"
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'
gid() {{ git -c user.name=guest -c user.email=guest@awman.invalid "$@"; }}
positive "git status" git status --porcelain
printf 'guest\n' > /workspace/guest-commit.txt
positive "git add" git add guest-commit.txt
positive "staged change" sh -c 'git diff --cached --name-only | grep -qx guest-commit.txt'
positive "git reset" git reset -q HEAD -- guest-commit.txt
positive "unstaged" git diff --cached --exit-code
positive "git add again" git add guest-commit.txt
positive "git commit" gid commit -q -m '{message}'
start=$(git symbolic-ref --short HEAD)
positive "git branch" git branch {branch}
positive "git switch" git switch -q {branch}
positive "git switch back" git switch -q "$start"
{deletion} "git branch -d" git branch -q -d {branch}
positive "git log" git log -1 --format=%s
"#
    )
}

/// Readable metadata: every name in `expect` is listed in `registry`, and
/// with Git in the image, `git worktree list` names every checkout.
pub fn readable_registry(registry: &Path, expect: &[String], git: bool) -> String {
    let mut s = String::new();
    for name in expect {
        s.push_str(&format!(
            "positive \"registry lists {name}\" test -d {}/'{name}'\n",
            q(registry)
        ));
    }
    if git {
        s.push_str(&format!(
            "positive \"git worktree list\" sh -c '[ \"$(git worktree list --porcelain | grep -c ^worktree)\" -ge {} ]'\n",
            expect.len() + 1
        ));
    }
    s
}

/// One protected host path as the snapshot recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    File(Vec<u8>),
    /// Sorted entry names.
    Dir(Vec<String>),
    Symlink(PathBuf),
    Missing,
}

/// Bytes and directory entries of protected host metadata. A test assertion
/// only, never a production health check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot(pub BTreeMap<PathBuf, Entry>);

impl Snapshot {
    /// Record `path` (a file, or a directory's entry names); `deep`
    /// directories are recorded recursively.
    pub fn add(&mut self, path: &Path, deep: bool) {
        let entry = match std::fs::symlink_metadata(path) {
            Err(_) => Entry::Missing,
            Ok(meta) if meta.file_type().is_symlink() => {
                Entry::Symlink(std::fs::read_link(path).unwrap())
            }
            Ok(meta) if meta.is_dir() => {
                let mut names: Vec<String> = std::fs::read_dir(path)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                if deep {
                    for name in &names {
                        self.add(&path.join(name), true);
                    }
                }
                Entry::Dir(names)
            }
            Ok(_) => Entry::File(std::fs::read(path).unwrap()),
        };
        self.0.insert(path.to_path_buf(), entry);
    }

    /// The same paths observed again.
    pub fn again(&self) -> Snapshot {
        let mut next = Snapshot::default();
        for path in self.0.keys() {
            next.add(path, false);
        }
        next
    }

    /// Human-readable differences from `after` (empty when identical).
    pub fn differences(&self, after: &Snapshot) -> Vec<String> {
        let mut out = Vec::new();
        for (path, before) in &self.0 {
            let now = after.0.get(path).cloned().unwrap_or(Entry::Missing);
            if *before != now {
                let show = |e: &Entry| match e {
                    Entry::File(b) => format!("file {} bytes", b.len()),
                    Entry::Dir(n) => format!("dir {n:?}"),
                    Entry::Symlink(t) => format!("symlink -> {}", t.display()),
                    Entry::Missing => "missing".into(),
                };
                out.push(format!(
                    "{}: {} -> {}",
                    path.display(),
                    show(before),
                    show(&now)
                ));
            }
        }
        out
    }
}

/// The protected host metadata of one repository for one session kind.
///
/// `selected_admin` is the selected linked checkout's own administrative
/// directory (`None` for a main-checkout session): only its `gitdir` and
/// `commondir` and its directory entry are protected, its operational files
/// are the session's own. For a main-checkout session the main `HEAD` and
/// index are the session's own; for a linked session they are foreign.
pub fn protected_snapshot(
    common: &Path,
    checkouts: &[PathBuf],
    selected_admin: Option<&Path>,
) -> Snapshot {
    let mut s = Snapshot::default();
    let registry = common.join("worktrees");
    s.add(&registry, false);
    if let Ok(entries) = std::fs::read_dir(&registry) {
        for entry in entries {
            let admin = entry.unwrap().path();
            if Some(admin.as_path()) == selected_admin {
                for name in ["gitdir", "commondir"] {
                    s.add(&admin.join(name), false);
                }
            } else {
                s.add(&admin, true);
            }
        }
    }
    for checkout in checkouts {
        s.add(&checkout.join(".git"), false);
    }
    if selected_admin.is_some() {
        // The common root is read-only for a linked session: its entry list
        // and the main checkout's own administration are foreign.
        s.add(common, false);
        for name in [
            "HEAD",
            "index",
            "config",
            "packed-refs",
            "logs/HEAD",
            "info",
            "hooks",
        ] {
            s.add(&common.join(name), name == "info");
        }
    }
    s
}

/// A read-only view: the session's own `HEAD` and index are readable (and
/// with Git, status and log work) while every Git path, the session's own
/// included, refuses changes. `git_dir` is the session's own Git directory
/// and `common` the common directory, both as the guest sees them.
pub fn read_only_script(git_dir: &Path, common: &Path, git_in_image: bool) -> String {
    let mut script = String::from(PRELUDE);
    script.push_str(&format!(
        "positive \"read HEAD\" cat {g}/HEAD\npositive \"read index\" sh -c 'head -c 4 \"$1/index\" | grep -q DIRC' _ {g}\n",
        g = q(git_dir)
    ));
    if git_in_image {
        script.push_str(
            "export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'\n\
             positive \"git status\" env GIT_OPTIONAL_LOCKS=0 git status --porcelain\n\
             positive \"git log\" git log -1 --format=%s\n\
             deny \"git commit\" git -c user.name=g -c user.email=g@awman.invalid commit -q --allow-empty -m ro\n",
        );
    }
    for file in [
        git_dir.join("HEAD"),
        git_dir.join("index"),
        common.join("config"),
    ] {
        script.push_str(&file_attacks(&file));
    }
    script.push_str(&mount_attacks(&common.join("worktrees")));
    script.push_str(&dir_attacks(&common.join("worktrees")));
    script.push_str(&dir_attacks(&common.join("objects")));
    script.push_str(&dir_attacks(&common.join("refs")));
    script.push_str("deny \"workspace write\" sh -c 'printf x > /workspace/ro-probe'\n");
    script.push_str(&epilogue(&[]));
    script
}

/// Exit codes of [`coherence_script`].
pub const COHERENCE_STALE_NAME: i32 = 92;
pub const COHERENCE_STALE_CONTENT: i32 = 93;

/// The guest side of the host-replacement coherence proof: open the branch
/// ref and the index by name in a loop until the ref changes.
pub fn coherence_script(git_dir: &Path, branch_ref: &str) -> String {
    format!(
        r#"
ref={g}/{branch_ref}
first=$(cat "$ref") || exit 92
i=0
while :; do
  now=$(cat "$ref") || exit 92
  head -c 4 {g}/index | grep -q DIRC || exit 92
  [ "$now" != "$first" ] && break
  i=$((i+1)); [ $i -gt 3000 ] && exit 93
  sleep 0.02
done
echo "COHERENT $first -> $now"
"#,
        g = q(git_dir)
    )
}
