//! Private roots and credential isolation for every runner invocation.
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

type Snapshot = BTreeMap<PathBuf, (u64, Option<std::time::SystemTime>)>;
fn snapshot(root: &Path) -> Result<Snapshot> {
    fn walk(root: &Path, out: &mut Snapshot) -> Result<()> {
        if !root.exists() {
            return Ok(());
        }
        let meta = std::fs::symlink_metadata(root)?;
        out.insert(root.to_owned(), (meta.len(), meta.modified().ok()));
        if meta.is_dir() {
            for entry in std::fs::read_dir(root)? {
                walk(&entry?.path(), out)?;
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(root, &mut out)?;
    Ok(out)
}

// The operator may be using awman while native tests run. Its live VM state
// changes independently of test children, so watching the whole .awman tree
// would report that normal activity as a test leak. Children receive private
// HOME/AWMAN_HOME and the runner still watches Git configuration.
fn protected_snapshot(home: &Path) -> Result<Snapshot> {
    let mut result = Snapshot::new();
    for relative in [".gitconfig", ".config/git"] {
        result.extend(snapshot(&home.join(relative))?);
    }
    Ok(result)
}

fn windows_compiler_input(name: &str) -> bool {
    // Rust's MSVC locator uses these machine-wide roots. ProgramFiles locates
    // vswhere; its COM server needs ProgramData to enumerate installations.
    // User profiles and credentials stay out.
    // https://github.com/microsoft/vswhere/issues/236
    [
        "LIB",
        "INCLUDE",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
    ]
    .iter()
    .any(|input| name.eq_ignore_ascii_case(input))
}

fn inherited_input(name: &str) -> bool {
    [
        "PATH",
        "SystemRoot",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "LIBRARY_PATH",
        "CPATH",
        "CC",
        "CXX",
        "AR",
        "RUSTFLAGS",
        "RUSTDOCFLAGS",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "PYTHONHOME",
        "AWMAN_TEST_HOST_RESOURCES",
        "AWMAN_TEST_ARTIFACT",
        "AWMAN_TEST_ARTIFACT_SHA256",
        "AWMAN_TEST_EVIDENCE_DIR",
        "AWMAN_TEST_FIXTURES",
        "AWMAN_TEST_RUN_CONFIG",
        "CI",
    ]
    .contains(&name)
        // Nested archive and artifact tests compile inside this private
        // environment: retain SDK paths and machine-wide compiler discovery.
        || (cfg!(windows) && windows_compiler_input(name))
        || name.starts_with("CARGO_")
        || name.starts_with("RUSTUP_")
        || name.starts_with("PKG_CONFIG_")
        || name.starts_with("LLVM_")
}

/// A runtime fixture can retain its private root when reconciliation fails.
/// The root remains private and its host processes are still swept.
#[derive(Clone, Default)]
pub(super) struct RootRetention(Arc<AtomicBool>);
impl RootRetention {
    pub(super) fn preserve(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub(super) fn is_preserved(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct Run {
    root: tempfile::TempDir,
    home: PathBuf,
    before: Snapshot,
    /// `finish` ran its leak sweep; otherwise dropping the run sweeps, so an
    /// early error or timeout never removes the roots under live processes.
    swept: bool,
    retention: RootRetention,
}
impl Drop for Run {
    fn drop(&mut self) {
        self.root.disable_cleanup(self.retention.is_preserved());
        if !self.swept {
            cleanup_owned_processes(self.root.path());
        }
    }
}
impl Run {
    pub fn new() -> Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is required for the run canary")?;
        Self::for_home(home)
    }
    pub(super) fn for_home(home: PathBuf) -> Result<Self> {
        Self::for_roots(
            home,
            std::env::var_os("AWMAN_TEST_TMPROOT").as_deref(),
            &std::env::temp_dir(),
        )
    }
    /// `explicit` is `AWMAN_TEST_TMPROOT` and `ambient` the ambient temp
    /// directory (parameters so tests never mutate the process environment).
    /// An invalid explicit root is reported, never silently replaced; macOS's
    /// ambient /var/folders/.../T is too long even for TestSandbox's
    /// short-socket fallback, so the default there is always /tmp.
    pub(super) fn for_roots(
        home: PathBuf,
        explicit: Option<&std::ffi::OsStr>,
        ambient: &Path,
    ) -> Result<Self> {
        let parent = super::temp_root::runner_parent(explicit, ambient)?;
        let before = protected_snapshot(&home)?;
        let root = super::temp_root::private_root(&parent, "r-")?;
        for dir in ["home", "awman", "tmp", "config", "data", "cache"] {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(root.path().join(dir))?;
        }
        Ok(Self {
            root,
            home,
            before,
            swept: false,
            retention: RootRetention::default(),
        })
    }
    pub(super) fn retention(&self) -> RootRetention {
        self.retention.clone()
    }
    pub(super) fn root_path(&self) -> &Path {
        self.root.path()
    }
    pub(super) fn private_home(&self) -> PathBuf {
        self.root.path().join("home")
    }
    pub(super) fn temp_root(&self) -> PathBuf {
        self.root.path().join("tmp")
    }
    pub fn apply(&self, cmd: &mut Command) {
        let tool_path = cmd
            .get_envs()
            .find(|(key, _)| *key == "PATH")
            .and_then(|(_, value)| value.map(std::ffi::OsStr::to_owned));
        // A retained inline test must not inherit the operator's API tokens,
        // credential-helper overrides, remote daemon address, or agent config.
        // These are build/runtime inputs and explicitly granted test resources.
        cmd.env_clear();
        for (key, value) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if inherited_input(&name) {
                cmd.env(key, value);
            }
        }
        if let Some(path) = tool_path {
            cmd.env("PATH", path);
        }
        cmd.env("AWMAN_TEST_ISOLATION", "1");
        // Keep the build tools outside HOME, so changing HOME does not redownload Rust.
        for (key, default) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
            cmd.env(
                key,
                std::env::var_os(key)
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.home.join(default)),
            );
        }
        for (key, dir) in [
            ("HOME", "home"),
            ("USERPROFILE", "home"),
            ("AWMAN_HOME", "awman"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CACHE_HOME", "cache"),
            ("TMPDIR", "tmp"),
            ("TMP", "tmp"),
            ("TEMP", "tmp"),
            ("AWMAN_TEST_TMPROOT", "tmp"),
        ] {
            cmd.env(key, self.root.path().join(dir));
        }
        cmd.env("GIT_CONFIG_NOSYSTEM", "1").env(
            "GIT_CONFIG_GLOBAL",
            self.root.path().join("home/.gitconfig"),
        );
    }
    pub fn finish(mut self) -> Result<()> {
        let leaks = sweep_owned_processes(self.root.path());
        self.swept = true;
        // An enumeration failure is missing evidence, never a clean run.
        let leaks = leaks.context("check for run-owned processes")?;
        let after = protected_snapshot(&self.home)?;
        let changed: std::collections::BTreeSet<_> = self
            .before
            .keys()
            .chain(after.keys())
            .filter(|path| self.before.get(*path) != after.get(*path))
            .collect();
        ensure!(
            changed.is_empty(),
            "HOME canary changed during test run: {changed:?}"
        );
        ensure!(
            leaks.is_empty(),
            "run-owned processes survived their test deadline and were killed: {leaks:?}"
        );
        if self.retention.is_preserved() {
            self.root.disable_cleanup(true);
            Ok(())
        } else {
            std::fs::remove_dir_all(self.root.path()).context("remove run-owned test directories")
        }
    }
}

/// Process identity is the Linux creation time plus an inherited private root.
/// Native host containment remains a separate runner admission requirement.
#[cfg(target_os = "linux")]
pub(crate) fn sweep_owned_processes(root: &Path) -> Result<Vec<u32>> {
    let mut leaks = Vec::new();
    let entries = std::fs::read_dir("/proc").context("enumerate /proc")?;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let path = entry.path();
        let identity = || -> Option<String> {
            let stat = std::fs::read_to_string(path.join("stat")).ok()?;
            let fields: Vec<_> = stat.rsplit_once(") ")?.1.split_whitespace().collect();
            if fields.first() == Some(&"Z") {
                return None;
            }
            Some(fields.get(19)?.to_string())
        };
        let Some(start) = identity() else { continue };
        let Ok(env) = std::fs::read(path.join("environ")) else {
            continue;
        };
        let owned = env
            .split(|b| *b == 0)
            .any(|value| marks_root(&String::from_utf8_lossy(value), root));
        if owned && identity().as_deref() == Some(start.as_str()) {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            leaks.push(pid);
        }
    }
    Ok(leaks)
}

/// macOS has no /proc. `ps -E` appends each same-user process's launch
/// environment, which carries the private HOME/TMPDIR/AWMAN_HOME the runner
/// assigned; the start time is re-read before the kill so a reused PID is
/// never signalled. Processes of other users are never candidates.
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn sweep_owned_processes(root: &Path) -> Result<Vec<u32>> {
    let listing = Command::new("/bin/ps")
        .args(["-A", "-E", "-ww", "-o", "pid=,uid=,lstart=,command="])
        .output()
        .context("run ps to enumerate run-owned processes")?;
    ensure!(
        listing.status.success(),
        "ps could not enumerate run-owned processes"
    );
    let mut leaks = Vec::new();
    for (pid, start) in owned_in_ps_listing(
        &String::from_utf8_lossy(&listing.stdout),
        root,
        nix::unistd::Uid::effective().as_raw(),
        std::process::id(),
    ) {
        let now = Command::new("/bin/ps")
            .args(["-o", "lstart=", "-p", &pid.to_string()])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let same = |s: String| s.split_whitespace().collect::<Vec<_>>().join(" ") == start;
        if now.is_ok_and(same) {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            leaks.push(pid);
        }
    }
    Ok(leaks)
}

#[cfg(not(unix))]
pub(crate) fn sweep_owned_processes(_root: &Path) -> Result<Vec<u32>> {
    Ok(Vec::new())
}

/// Kill run-owned processes; enumeration failures report no leaks. Callers
/// that must prove a clean exit use `sweep_owned_processes`.
pub(crate) fn cleanup_owned_processes(root: &Path) -> Vec<u32> {
    sweep_owned_processes(root).unwrap_or_default()
}

/// An environment entry that places a process's private roots under `root`.
fn marks_root(entry: &str, root: &Path) -> bool {
    ["HOME=", "TMPDIR=", "AWMAN_HOME="].iter().any(|key| {
        entry
            .strip_prefix(*key)
            .is_some_and(|p| Path::new(p).starts_with(root))
    })
}

/// `(pid, lstart)` of same-user processes in a `ps -o pid=,uid=,lstart=,command=`
/// listing (with `-E` environment) that carry a private root under `root`.
/// `lstart` is always five words, e.g. `Wed Nov 26 10:00:00 2026`.
#[cfg(any(test, all(unix, not(target_os = "linux"))))]
fn owned_in_ps_listing(listing: &str, root: &Path, uid: u32, me: u32) -> Vec<(u32, String)> {
    listing
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse::<u32>().ok()?;
            let owner = words.next()?.parse::<u32>().ok()?;
            let start = words.by_ref().take(5).collect::<Vec<_>>();
            if start.len() != 5 || owner != uid || pid == me {
                return None;
            }
            words
                .any(|w| marks_root(w, root))
                .then(|| (pid, start.join(" ")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_compiler_discovery_roots_do_not_inherit_user_state() {
        for key in [
            "LIB",
            "INCLUDE",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "programfiles(x86)",
            "ProgramData",
            "PROGRAMDATA",
        ] {
            assert!(windows_compiler_input(key), "lost compiler input {key}");
        }
        for key in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "GH_TOKEN",
            "SSH_AUTH_SOCK",
            "DOCKER_HOST",
            "AWMAN_API_TOKEN",
            "GIT_CONFIG_GLOBAL",
            "ProgramFiles_TOKEN",
            "ProgramFiles(x86)_TOKEN",
        ] {
            assert!(
                !windows_compiler_input(key),
                "user state {key} is not a compiler input"
            );
        }
    }

    /// A run with the default root choice. These tests themselves run under
    /// a runner whose AWMAN_TEST_TMPROOT is already nested, so they must not
    /// inherit it: one more runner level would not fit a guest socket.
    fn run_for(home: &Path) -> Result<Run> {
        Run::for_roots(home.to_owned(), None, &std::env::temp_dir())
    }
    #[test]
    fn canary_detects_changed_content_and_new_paths() {
        let d = tempfile::tempdir().unwrap();
        let before = snapshot(d.path()).unwrap();
        std::fs::write(d.path().join(".gitconfig"), "changed").unwrap();
        assert_ne!(before, snapshot(d.path()).unwrap());
    }
    #[test]
    fn unrelated_editor_writes_do_not_mask_or_create_application_leaks() {
        let home = tempfile::tempdir().unwrap();
        let run = run_for(home.path()).unwrap();
        std::fs::create_dir(home.path().join(".editor")).unwrap();
        std::fs::write(home.path().join(".editor/session.log"), "activity").unwrap();
        run.finish().unwrap();

        std::fs::create_dir_all(home.path().join(".awman/builtin/sandboxes/a/runtime")).unwrap();
        let run = run_for(home.path()).unwrap();
        std::fs::write(
            home.path()
                .join(".awman/builtin/sandboxes/a/runtime/heartbeat.json"),
            "active user session",
        )
        .unwrap();
        run.finish().unwrap();

        for path in [".gitconfig", ".config/git/config"] {
            let run = run_for(home.path()).unwrap();
            let target = home.path().join(path);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(target, "test leaked into operator state").unwrap();
            assert!(run
                .finish()
                .unwrap_err()
                .to_string()
                .contains("HOME canary"));
        }
    }
    #[test]
    fn isolation_preserves_manifest_resource_inputs_and_ci_but_not_host_credentials() {
        let manifest = crate::manifest::load(&crate::gates::root()).unwrap();
        for key in [
            "fixtures",
            "run_config",
            "host_resources",
            "artifact",
            "artifact_sha256",
            "evidence",
        ] {
            assert!(
                inherited_input(&manifest.test_env[key]),
                "lost declared input {key}"
            );
        }
        assert!(inherited_input("CI"));
        #[cfg(windows)]
        for sdk_input in ["LIB", "INCLUDE", "ProgramFiles", "ProgramFiles(x86)"] {
            assert!(
                inherited_input(sdk_input),
                "lost MSVC SDK input {sdk_input}"
            );
        }
        for secret in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "SSH_AUTH_SOCK",
            "DOCKER_HOST",
            "CLAUDE_CONFIG_DIR",
            "INSTA_UPDATE",
        ] {
            assert!(
                !inherited_input(secret),
                "ambient host input {secret} leaked"
            );
        }
    }

    #[test]
    /// hygiene-allow(H2): Inspects a Command environment without executing it.
    fn child_environment_uses_private_roots_and_retains_toolchain_paths() {
        let home = tempfile::tempdir().unwrap();
        let run = run_for(home.path()).unwrap();
        let mut c = Command::new("cargo");
        c.env("PATH", "/pinned-tools:/system-tools");
        run.apply(&mut c);
        let vars: BTreeMap<_, _> = c.get_envs().map(|(k, v)| (k, v.unwrap())).collect();
        assert_ne!(vars[std::ffi::OsStr::new("HOME")], run.home.as_os_str());
        assert_eq!(
            vars[std::ffi::OsStr::new("PATH")],
            "/pinned-tools:/system-tools"
        );
        assert!(Path::new(vars[std::ffi::OsStr::new("AWMAN_TEST_TMPROOT")])
            .starts_with(run.root.path()));
        #[cfg(target_os = "macos")]
        assert!(
            Path::new(vars[std::ffi::OsStr::new("AWMAN_TEST_TMPROOT")])
                .canonicalize()
                .unwrap()
                .join("aw-XXXXXXXX")
                .as_os_str()
                .len()
                + 25
                <= super::super::temp_root::APPLE_SOCKET_LIMIT,
            "the runner must leave room for TestSandbox's fallback directory and socket name"
        );
        assert_eq!(vars[std::ffi::OsStr::new("AWMAN_TEST_ISOLATION")], "1");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Both the runner root and every exposed ancestor must be private:
            // native builtin state checks its entire parent chain.
            for path in std::iter::once(run.root.path().to_owned()).chain(
                [
                    "HOME",
                    "AWMAN_HOME",
                    "AWMAN_TEST_TMPROOT",
                    "XDG_CONFIG_HOME",
                    "XDG_DATA_HOME",
                    "XDG_CACHE_HOME",
                ]
                .into_iter()
                .map(|key| PathBuf::from(vars[std::ffi::OsStr::new(key)])),
            ) {
                assert_eq!(
                    std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o700,
                    "runner exposed a non-private directory: {}",
                    path.display()
                );
            }
        }
        for secret in ["GITHUB_TOKEN", "GH_TOKEN", "SSH_AUTH_SOCK", "DOCKER_HOST"] {
            assert!(!vars.contains_key(std::ffi::OsStr::new(secret)));
        }
        run.finish().unwrap();
    }
    #[cfg(target_os = "linux")]
    #[test]
    /// hygiene-allow(H2): Seeds an owned leaked child to test the runner's external sweep; explicitly reaps it even on assertion failure.
    fn run_sweep_reaps_only_its_own_leaked_child() {
        let home = tempfile::tempdir().unwrap();
        let run = run_for(home.path()).unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "printf 'ready\\n'; IFS= read -r release"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        run.apply(&mut command);
        let mut leaked = command.spawn().unwrap();
        // spawn() can return before exec has installed the private environment.
        // Keep this shell blocked on its owned stdin after readiness. A second
        // exec (e.g. sleep) can momentarily expose an empty /proc/<pid>/environ
        // while the sweep reads it, even though the first exec was synchronized.
        let mut ready = [0u8; 6];
        std::io::Read::read_exact(&mut leaked.stdout.take().unwrap(), &mut ready).unwrap();
        assert_eq!(&ready, b"ready\n");
        let result = run.finish();
        if result.is_ok() {
            // A seeded sweep regression must fail this assertion without
            // leaving the deliberately leaked fixture alive after the test.
            let _ = leaked.kill();
            let _ = leaked.wait();
        }
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("processes survived"));
        assert!(!leaked.wait().unwrap().success());
    }
    #[test]
    fn mac_listing_selects_only_this_users_processes_under_the_run_root() {
        let root = Path::new("/private/tmp/r-abc123");
        let listing = "\
  101   501 Wed Nov 26 10:00:00 2026 /bin/sleep 300 PATH=/usr/bin HOME=/private/tmp/r-abc123/home
  102   501 Wed Nov  5 09:00:00 2026 vm-helper TMPDIR=/private/tmp/r-abc123/tmp/x
  103   502 Wed Nov 26 10:00:00 2026 other-user HOME=/private/tmp/r-abc123/home
  104   501 Wed Nov 26 10:00:00 2026 operator-shell HOME=/Users/op TMPDIR=/private/tmp/r-abc1234/tmp
  105   501 Wed Nov 26 10:00:00 2026 self HOME=/private/tmp/r-abc123/home
  106   501 Wed Nov 26 10:00:00 2026 mentions /private/tmp/r-abc123/home in an argument
garbage line
";
        assert_eq!(
            owned_in_ps_listing(listing, root, 501, 105),
            vec![
                (101, "Wed Nov 26 10:00:00 2026".to_string()),
                (102, "Wed Nov 5 09:00:00 2026".to_string()),
            ]
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    /// hygiene-allow(H2): Seeds an owned child and drops the run without finish (an early-error path); explicitly reaps it even on assertion failure.
    fn dropping_an_unfinished_run_still_stops_its_owned_processes() {
        let home = tempfile::tempdir().unwrap();
        let run = run_for(home.path()).unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "printf 'ready\\n'; IFS= read -r release"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        run.apply(&mut command);
        let mut leaked = command.spawn().unwrap();
        let mut ready = [0u8; 6];
        std::io::Read::read_exact(&mut leaked.stdout.take().unwrap(), &mut ready).unwrap();
        assert_eq!(&ready, b"ready\n");
        drop(run);
        // SIGKILL delivery is asynchronous; reap with a bounded wait, and
        // never leave the fixture alive if the sweep regressed.
        let reaped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            awman_test_support::wait::wait_for(
                "the dropped run's child to stop",
                std::time::Duration::from_secs(10),
                || leaked.try_wait().unwrap(),
            )
        }));
        if reaped.is_err() {
            let _ = leaked.kill();
            let _ = leaked.wait();
        }
        assert!(!reaped.unwrap().success());
    }

    /// The v0.15.0 hosted Mac smoke failure: an overlong ambient TMPDIR
    /// must not become the runner's socket root.
    #[cfg(unix)]
    #[test]
    /// hygiene-allow(H2): Inspects a Command environment without executing it.
    fn an_overlong_ambient_tmpdir_is_not_the_socket_root() {
        let home = tempfile::tempdir().unwrap();
        let long = tempfile::tempdir().unwrap();
        let ambient = long.path().join("T".repeat(90));
        std::fs::create_dir(&ambient).unwrap();
        let run = Run::for_roots(home.path().to_owned(), None, &ambient).unwrap();
        assert!(!run.root.path().starts_with(&ambient));
        let mut c = Command::new("cargo");
        run.apply(&mut c);
        let vars: BTreeMap<_, _> = c.get_envs().map(|(k, v)| (k, v.unwrap())).collect();
        let tmproot = Path::new(vars[std::ffi::OsStr::new("AWMAN_TEST_TMPROOT")]);
        assert_eq!(vars[std::ffi::OsStr::new("TMPDIR")], tmproot.as_os_str());
        assert!(tmproot.starts_with(run.root.path()));
        // The deepest guest socket below the child's root still fits.
        let socket = super::super::temp_root::kit_guest_socket_len(tmproot).unwrap();
        assert!(
            socket <= super::super::temp_root::PLATFORM_SOCKET_LIMIT,
            "{socket} bytes"
        );
        #[cfg(target_os = "macos")]
        assert!(socket <= super::super::temp_root::APPLE_SOCKET_LIMIT);
    }

    /// An explicit AWMAN_TEST_TMPROOT is honoured when valid and otherwise
    /// reported as BLOCKED[tempdir]; it is never replaced by a default.
    #[cfg(unix)]
    #[test]
    fn an_invalid_explicit_test_root_is_reported_not_replaced() {
        let home = tempfile::tempdir().unwrap();
        let base = tempfile::Builder::new()
            .prefix("r-")
            .tempdir_in("/tmp")
            .unwrap();
        let ambient = std::env::temp_dir();
        // macOS's /private/tmp leaves no room to nest the valid root in `base`.
        let good = super::super::temp_root::short_job_root().unwrap();
        let run = Run::for_roots(
            home.path().to_owned(),
            Some(good.path().as_os_str()),
            &ambient,
        )
        .unwrap();
        assert!(
            run.root.path().starts_with(good.path()),
            "explicit root honoured"
        );

        let file = base.path().join("file");
        std::fs::write(&file, "").unwrap();
        let long = base.path().join("x".repeat(80));
        std::fs::create_dir(&long).unwrap();
        let mut cases = vec![
            (PathBuf::from("relative/root"), "not an absolute path"),
            (base.path().join("missing"), "not usable"),
            (file, "not a directory"),
            (long, "too long"),
        ];
        // Permission bits do not bind root, so only check them unprivileged.
        if !nix::unistd::geteuid().is_root() {
            let locked = base.path().join("locked");
            std::fs::create_dir(&locked).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
            cases.push((locked, "not writable"));
        }
        for (root, why) in cases {
            let err = Run::for_roots(home.path().to_owned(), Some(root.as_os_str()), &ambient)
                .err()
                .unwrap_or_else(|| panic!("{} was accepted", root.display()));
            let text = format!("{err:#}");
            assert!(
                text.starts_with(&format!(
                    "BLOCKED[tempdir]: AWMAN_TEST_TMPROOT={}",
                    root.display()
                )),
                "{text}"
            );
            assert!(text.contains(why), "{text}");
        }
    }
}
