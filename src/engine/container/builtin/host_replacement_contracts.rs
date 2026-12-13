//! Host replacement of a file the guest already looked up, against the
//! passthrough backend the builtin runtime mounts a workspace with. No
//! hypervisor: the test plays the guest kernel, which looks a name up once
//! and then addresses the object only by the node id it was given.
//!
//! Git publishes its index by renaming `index.lock` over `index`. A guest that
//! is told `ENOENT` for its cached node id reads an empty index and reports
//! every tracked file as deleted and untracked. The backend must report a
//! stale handle (`ESTALE`) instead, so the guest looks the name up again and
//! reads the published index; it must never serve the replaced object's bytes
//! to a new open.
use microsandbox_filesystem::{
    Context, DynFileSystem, Extensions, FsOptions, PassthroughConfig, PassthroughFs, ZeroCopyWriter,
};
use std::{ffi::CString, fs::File, io, os::unix::fs::FileExt, path::Path};

/// FUSE replies always carry Linux errno values, on every host.
const ENOENT: i32 = 2;
const ESTALE: i32 = 116;
const ROOT: u64 = 1;
const READ_ONLY: u32 = 0;

fn ctx() -> Context {
    Context {
        uid: 0,
        gid: 0,
        pid: 1,
    }
}

/// A workspace bind mount as the runtime configures one: no injected init
/// binary and a symlink-free root.
fn mount(root: &Path) -> PassthroughFs {
    // `init` clears the process umask for the guest's benefit; keep this test
    // process's own.
    let umask = nix::sys::stat::umask(nix::sys::stat::Mode::empty());
    let fs = PassthroughFs::new(PassthroughConfig {
        root_dir: root.canonicalize().unwrap(),
        inject_init: false,
        no_symlink_root: true,
        ..Default::default()
    })
    .expect("mount a private directory");
    fs.init(FsOptions::empty()).unwrap();
    nix::sys::stat::umask(umask);
    fs
}

fn name(text: &str) -> CString {
    CString::new(text).unwrap()
}

/// Write a complete `<name>.lock` and rename it over `<name>`.
fn publish_by_rename(path: &Path, bytes: &[u8]) {
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock");
    std::fs::write(&lock, bytes).unwrap();
    std::fs::rename(&lock, path).unwrap();
}

struct Collect(Vec<u8>);
impl ZeroCopyWriter for Collect {
    fn write_from(&mut self, file: &File, count: usize, offset: u64) -> io::Result<usize> {
        let mut buffer = vec![0; count];
        let read = file.read_at(&mut buffer, offset)?;
        self.0.extend_from_slice(&buffer[..read]);
        Ok(read)
    }
}

fn read(fs: &PassthroughFs, inode: u64) -> Vec<u8> {
    let (handle, _) = fs.open(ctx(), inode, false, READ_ONLY).unwrap();
    let handle = handle.unwrap();
    let mut out = Collect(Vec::new());
    fs.read(ctx(), inode, handle, &mut out, 1 << 16, 0, None, 0)
        .unwrap();
    fs.release(ctx(), inode, 0, handle, false, false, None)
        .unwrap();
    out.0
}

fn errno<T>(result: io::Result<T>) -> Option<i32> {
    result.err().and_then(|error| error.raw_os_error())
}

/// A repository-shaped tree whose index the "guest" has looked up.
fn looked_up_index(root: &Path) -> (PassthroughFs, u64, u64) {
    std::fs::create_dir(root.join(".git")).unwrap();
    std::fs::write(root.join(".git/index"), b"index-v1").unwrap();
    let fs = mount(root);
    let git = fs.lookup(ctx(), ROOT, &name(".git")).unwrap().inode;
    let index = fs.lookup(ctx(), git, &name("index")).unwrap().inode;
    (fs, git, index)
}

#[test]
fn a_host_replaced_index_is_a_stale_handle_and_the_new_lookup_reads_the_new_index() {
    let dir = tempfile::tempdir().unwrap();
    let (fs, git, mut cached) = looked_up_index(dir.path());

    for generation in 1..=10 {
        // The replacement is created while the cached object still exists, so
        // it is a different inode on every host file system.
        let published = format!("index-generation-{generation}-with-staged-entries");
        publish_by_rename(&dir.path().join(".git/index"), published.as_bytes());

        // The index exists on the host. The cached node must be reported
        // stale, never missing, for both ways the guest reaches it.
        assert_eq!(
            errno(fs.open(ctx(), cached, false, READ_ONLY)),
            Some(ESTALE),
            "open through the cached node after replacement {generation}"
        );
        assert_eq!(
            errno(fs.getattr(ctx(), cached, None)),
            Some(ESTALE),
            "getattr through the cached node after replacement {generation}"
        );

        // The guest's answer to ESTALE: look the name up again in its parent,
        // drop the old node, and keep the new one cached.
        let fresh = fs.lookup(ctx(), git, &name("index")).unwrap();
        assert_ne!(fresh.inode, cached);
        assert_eq!(fresh.attr.st_size as usize, published.len());
        assert_eq!(read(&fs, fresh.inode), published.as_bytes());
        fs.forget(ctx(), cached, 1);
        cached = fresh.inode;
    }
}

/// Two replacements between guest accesses: the host file system may hand the
/// first object's inode number to the third. The node cached for the first
/// object is then either stale or denotes the object now at the name; it is
/// never missing and never yields an earlier object's bytes.
#[test]
fn a_twice_replaced_index_is_stale_or_current_never_missing_or_old() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let (fs, git, cached) = looked_up_index(dir.path());
        let index = dir.path().join(".git/index");
        publish_by_rename(&index, b"index-v2-longer");
        publish_by_rename(&index, b"index-v3-the-longest-of-all");

        let was_stale = match fs.open(ctx(), cached, false, READ_ONLY) {
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(ESTALE), "{error:?}");
                // A concurrent request must still see a stale node: the
                // first error cannot adopt a reused inode behind the guest's
                // remembered attributes or page cache.
                assert_eq!(
                    errno(fs.open(ctx(), cached, false, READ_ONLY)),
                    Some(ESTALE)
                );
                true
            }
            Ok((handle, _)) => {
                let mut out = Collect(Vec::new());
                fs.read(
                    ctx(),
                    cached,
                    handle.unwrap(),
                    &mut out,
                    1 << 16,
                    0,
                    None,
                    0,
                )
                .unwrap();
                assert_eq!(out.0, b"index-v3-the-longest-of-all");
                false
            }
        };
        let fresh = fs.lookup(ctx(), git, &name("index")).unwrap();
        if was_stale {
            assert_ne!(
                fresh.inode, cached,
                "LOOKUP must allocate a new guest identity"
            );
        }
        assert_eq!(
            fresh.attr.st_size as usize,
            b"index-v3-the-longest-of-all".len()
        );
        assert_eq!(read(&fs, fresh.inode), b"index-v3-the-longest-of-all");
    }
}

#[test]
fn a_deleted_index_is_reported_missing_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let (fs, git, cached) = looked_up_index(dir.path());
    std::fs::remove_file(dir.path().join(".git/index")).unwrap();

    // Looking the name up is always exact.
    assert_eq!(errno(fs.lookup(ctx(), git, &name("index"))), Some(ENOENT));
    // Through the cached node: Linux knows the name is gone; macOS knows only
    // that the identity is, and the guest's re-lookup above gives ENOENT.
    let through_cached = errno(fs.open(ctx(), cached, false, READ_ONLY));
    if cfg!(target_os = "linux") {
        assert_eq!(through_cached, Some(ENOENT));
    } else {
        assert_eq!(through_cached, Some(ESTALE));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_backup_hard_link_cannot_serve_old_bytes_for_a_replaced_index() {
    let dir = tempfile::tempdir().unwrap();
    let (fs, git, cached) = looked_up_index(dir.path());
    std::fs::hard_link(dir.path().join(".git/index"), dir.path().join("backup")).unwrap();
    assert_eq!(
        fs.lookup(ctx(), ROOT, &name("backup")).unwrap().inode,
        cached
    );
    publish_by_rename(&dir.path().join(".git/index"), b"new staged index");
    assert_eq!(
        errno(fs.open(ctx(), cached, false, READ_ONLY)),
        Some(ESTALE)
    );
    let backup = fs.lookup(ctx(), ROOT, &name("backup")).unwrap();
    assert_ne!(backup.inode, cached);
    assert_eq!(read(&fs, backup.inode), b"index-v1");
    assert_eq!(
        errno(fs.open(ctx(), cached, false, READ_ONLY)),
        Some(ESTALE)
    );
    let current = fs.lookup(ctx(), git, &name("index")).unwrap();
    assert_eq!(read(&fs, current.inode), b"new staged index");
}

#[test]
fn a_failed_create_keeps_a_file_the_host_already_published() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let fs = mount(dir.path());
    // Published after the mount and never looked up: the guest's
    // `open(O_CREAT)` arrives as CREATE without O_EXCL. Read-only, so the
    // metadata update of an unprivileged backend fails and CREATE rolls back.
    let published = dir.path().join("published");
    std::fs::write(&published, b"host bytes").unwrap();
    std::fs::set_permissions(&published, std::fs::Permissions::from_mode(0o444)).unwrap();

    let _ = fs.create(
        ctx(),
        ROOT,
        &name("published"),
        0o644,
        false,
        READ_ONLY,
        0,
        Extensions::default(),
    );

    assert_eq!(
        std::fs::read(&published).expect("CREATE removed a file it did not create"),
        b"host bytes"
    );
}
