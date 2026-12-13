//! Host-side replacement of an object the guest already looked up.
//!
//! The guest kernel caches a directory entry for `entry_timeout` and keeps
//! addressing the object by the node id it was given, without a new LOOKUP.
//! A host writer that publishes by `rename(2)` (Git's `index.lock` → `index`)
//! changes which object the pathname names underneath that cached node id.
//!
//! The backend must then say that the *handle* is stale (`ESTALE`), so the
//! guest VFS repeats the path walk and looks the name up again. Answering
//! `ENOENT` makes the guest believe the file does not exist — Git reads a
//! missing index as an empty one and reports every tracked file as deleted and
//! untracked. Serving the old object's bytes instead would hide the newer host
//! state.
//!
//! These tests drive the backend exactly as the guest kernel does: LOOKUP once,
//! then address the object only by the returned node id.

use super::*;

/// Linux `ESTALE`: the FUSE reply code that makes the guest VFS revalidate.
const LINUX_ESTALE: i32 = 116;

//--------------------------------------------------------------------------------------------------
// Helpers
//--------------------------------------------------------------------------------------------------

/// Publish `contents` at `rel` the way Git publishes its index: write a
/// complete sibling `<name>.lock`, then rename it over the destination.
fn host_atomic_replace(sb: &TestSandbox, rel: &str, contents: &[u8]) {
    let dest = sb.root.join(rel);
    let mut lock = dest.clone().into_os_string();
    lock.push(".lock");
    let lock = PathBuf::from(lock);
    std::fs::write(&lock, contents).unwrap();
    std::fs::rename(&lock, &dest).unwrap();
}

/// A repository-shaped tree with a looked-up (guest-cached) `.git/index`.
/// Returns the `.git` directory entry and the cached index entry.
fn cached_index(sb: &TestSandbox, contents: &[u8]) -> (Entry, Entry) {
    sb.host_create_dir(".git");
    sb.host_create_file(".git/index", contents);
    let git = sb.lookup_root(".git").unwrap();
    let index = sb.lookup(git.inode, "index").unwrap();
    (git, index)
}

fn read_all(sb: &TestSandbox, inode: u64) -> Vec<u8> {
    let handle = sb.fuse_open(inode, libc::O_RDONLY as u32).unwrap();
    let data = sb.fuse_read(inode, handle, 1 << 16, 0).unwrap();
    sb.fs
        .release(sb.ctx(), inode, 0, handle, false, false, None)
        .unwrap();
    data
}

//--------------------------------------------------------------------------------------------------
// Tests: lookup → host atomic replacement → access through the cached identity
//--------------------------------------------------------------------------------------------------

/// The reported failure: OPEN through the cached node id after a host rename.
///
/// Linux reaches this through `get_inode_fd_linux` (alias reopen + identity
/// check); macOS through the `/.vol/<dev>/<ino>` reopen in `open_inode_fd`.
#[test]
fn test_host_replace_open_via_cached_inode_is_stale_not_missing() {
    let sb = TestSandbox::new();
    let (git, cached) = cached_index(&sb, b"index-v1");

    host_atomic_replace(&sb, ".git/index", b"index-v2-staged");

    // The pathname still names a file; the guest must not be told otherwise.
    assert!(sb.root.join(".git/index").exists());
    TestSandbox::assert_errno(
        sb.fuse_open(cached.inode, libc::O_RDONLY as u32),
        LINUX_ESTALE,
    );

    // What the guest VFS does on ESTALE: look the name up again in the same
    // (confined) parent. It must get a different node and the new bytes.
    let fresh = sb.lookup(git.inode, "index").unwrap();
    assert_ne!(fresh.inode, cached.inode, "replacement must be a new node");
    assert_eq!(read_all(&sb, fresh.inode), b"index-v2-staged");
}

/// GETATTR without a handle takes the same identity path (`stat_inode`).
#[test]
fn test_host_replace_getattr_via_cached_inode_is_stale_not_missing() {
    let sb = TestSandbox::new();
    let (git, cached) = cached_index(&sb, b"index-v1");

    host_atomic_replace(&sb, ".git/index", b"index-v2-longer");

    TestSandbox::assert_errno(sb.fs.getattr(sb.ctx(), cached.inode, None), LINUX_ESTALE);

    let fresh = sb.lookup(git.inode, "index").unwrap();
    assert_eq!(fresh.attr.st_size as usize, b"index-v2-longer".len());
}

/// Repeated host publications (a background `git status` refreshing the index
/// every poll) never surface as a missing file, and each re-lookup observes
/// exactly the latest published bytes.
#[test]
fn test_repeated_host_replace_never_reports_missing_index() {
    let sb = TestSandbox::new();
    let (git, mut cached) = cached_index(&sb, b"generation-0");

    for generation in 1..=25 {
        let contents = format!("generation-{generation}");
        host_atomic_replace(&sb, ".git/index", contents.as_bytes());

        TestSandbox::assert_errno(
            sb.fuse_open(cached.inode, libc::O_RDONLY as u32),
            LINUX_ESTALE,
        );
        let fresh = sb.lookup(git.inode, "index").unwrap();
        assert_eq!(read_all(&sb, fresh.inode), contents.as_bytes());

        // The kernel drops the invalidated dentry and forgets the old node.
        sb.fs.forget(sb.ctx(), cached.inode, 1);
        cached = fresh;
    }
}

/// A handle opened before the replacement keeps reading the object it opened
/// (ordinary POSIX semantics for an open file), while new opens by name see
/// the replacement. Old bytes are never served to a *new* open.
#[test]
fn test_host_replace_open_handle_keeps_old_object_new_open_sees_new() {
    let sb = TestSandbox::new();
    let (git, cached) = cached_index(&sb, b"index-v1");
    let handle = sb.fuse_open(cached.inode, libc::O_RDONLY as u32).unwrap();

    host_atomic_replace(&sb, ".git/index", b"index-v2");

    assert_eq!(
        sb.fuse_read(cached.inode, handle, 1024, 0).unwrap(),
        b"index-v1"
    );
    TestSandbox::assert_errno(
        sb.fuse_open(cached.inode, libc::O_RDONLY as u32),
        LINUX_ESTALE,
    );
    let fresh = sb.lookup(git.inode, "index").unwrap();
    assert_eq!(read_all(&sb, fresh.inode), b"index-v2");
}

/// A replaced *directory* is stale for operations that use it as a parent, so
/// the guest re-resolves the whole path instead of seeing an empty tree.
#[test]
fn test_host_replace_parent_directory_is_stale_for_child_lookup() {
    let sb = TestSandbox::new();
    sb.host_create_dir("repo");
    sb.host_create_file("repo/tracked.txt", b"old");
    let cached_dir = sb.lookup_root("repo").unwrap();

    sb.host_create_dir("repo.new");
    sb.host_create_file("repo.new/tracked.txt", b"new");
    std::fs::rename(sb.root.join("repo"), sb.root.join("repo.old")).unwrap();
    std::fs::rename(sb.root.join("repo.new"), sb.root.join("repo")).unwrap();
    std::fs::remove_dir_all(sb.root.join("repo.old")).unwrap();

    TestSandbox::assert_errno(sb.lookup(cached_dir.inode, "tracked.txt"), LINUX_ESTALE);

    let fresh_dir = sb.lookup_root("repo").unwrap();
    let fresh = sb.lookup(fresh_dir.inode, "tracked.txt").unwrap();
    assert_eq!(read_all(&sb, fresh.inode), b"new");
}

//--------------------------------------------------------------------------------------------------
// Tests: a host file system that reuses inode numbers
//--------------------------------------------------------------------------------------------------

/// Two replacements between guest accesses. Host file systems reuse inode
/// numbers, so the third object may carry the first one's number. Whatever
/// the host does, the node the guest cached for the first object is either
/// stale or denotes the object now at the name — never missing, never an
/// earlier object's bytes — and a re-lookup reports the current size.
#[test]
fn test_double_host_replace_is_stale_or_current_never_missing_or_old() {
    for _ in 0..20 {
        let sb = TestSandbox::new();
        let (git, cached) = cached_index(&sb, b"index-v1");

        host_atomic_replace(&sb, ".git/index", b"index-v2-longer");
        host_atomic_replace(&sb, ".git/index", b"index-v3-the-longest-of-all");

        match sb.fuse_open(cached.inode, libc::O_RDONLY as u32) {
            Err(error) => assert_eq!(
                error.raw_os_error(),
                Some(LINUX_ESTALE),
                "a replaced index must be stale, not {error:?}"
            ),
            Ok(handle) => assert_eq!(
                sb.fuse_read(cached.inode, handle, 1 << 16, 0).unwrap(),
                b"index-v3-the-longest-of-all",
                "an earlier object's bytes were served through the cached node"
            ),
        }

        let fresh = sb.lookup(git.inode, "index").unwrap();
        assert_eq!(
            fresh.attr.st_size as usize,
            b"index-v3-the-longest-of-all".len()
        );
        assert_eq!(read_all(&sb, fresh.inode), b"index-v3-the-longest-of-all");
    }
}

/// A stale response cannot adopt the replacement for concurrent requests.
/// A new LOOKUP must allocate a new guest inode, and forgetting the old node
/// must not discard the replacement's deduplication mapping.
#[cfg(target_os = "linux")]
#[test]
fn test_reused_inode_number_stays_stale_and_lookup_allocates_a_new_node() {
    use std::sync::atomic::Ordering;

    let sb = TestSandbox::new();
    let (git, cached) = cached_index(&sb, b"index-v1");
    let data = sb
        .fs
        .inodes
        .read()
        .unwrap()
        .get(&cached.inode)
        .cloned()
        .unwrap();
    let recorded = data.birth.load(Ordering::Acquire);
    if recorded == 0 {
        // Birth-time reuse protection cannot be qualified on this filesystem.
        assert_eq!(read_all(&sb, cached.inode), b"index-v1");
        return;
    }
    data.birth
        .store(recorded.wrapping_add(7).max(1), Ordering::Release);
    for _ in 0..3 {
        TestSandbox::assert_errno(
            sb.fuse_open(cached.inode, libc::O_RDONLY as u32),
            LINUX_ESTALE,
        );
    }
    let fresh = sb.lookup(git.inode, "index").unwrap();
    assert_ne!(fresh.inode, cached.inode);
    assert_eq!(read_all(&sb, fresh.inode), b"index-v1");
    TestSandbox::assert_errno(
        sb.fuse_open(cached.inode, libc::O_RDONLY as u32),
        LINUX_ESTALE,
    );
    sb.fs.forget(sb.ctx(), cached.inode, 1);
    assert_eq!(sb.lookup(git.inode, "index").unwrap().inode, fresh.inode);
}

/// A directory node cannot silently change identity just because a second
/// request arrived without a pathname the guest could revalidate.
#[cfg(target_os = "linux")]
#[test]
fn test_reused_directory_node_never_adopts_another_directory() {
    use std::sync::atomic::Ordering;

    let sb = TestSandbox::new();
    sb.host_create_dir("dir");
    sb.host_create_file("dir/child.txt", b"child");
    let dir = sb.lookup_root("dir").unwrap();
    let data = sb
        .fs
        .inodes
        .read()
        .unwrap()
        .get(&dir.inode)
        .cloned()
        .unwrap();
    let recorded = data.birth.load(Ordering::Acquire);
    if recorded == 0 {
        return;
    }
    data.birth
        .store(recorded.wrapping_add(7).max(1), Ordering::Release);
    for _ in 0..3 {
        TestSandbox::assert_errno(sb.lookup(dir.inode, "child.txt"), LINUX_ESTALE);
    }
    let fresh = sb.lookup_root("dir").unwrap();
    assert_ne!(fresh.inode, dir.inode);
    assert_eq!(
        read_all(&sb, sb.lookup(fresh.inode, "child.txt").unwrap().inode),
        b"child"
    );
}

//--------------------------------------------------------------------------------------------------
// Tests: error semantics that must not change
//--------------------------------------------------------------------------------------------------

/// A name that is really gone is still reported by LOOKUP as `ENOENT`; the
/// stale-handle answer never invents a file.
#[test]
fn test_host_delete_lookup_is_still_enoent() {
    let sb = TestSandbox::new();
    let (git, _cached) = cached_index(&sb, b"index-v1");

    std::fs::remove_file(sb.root.join(".git/index")).unwrap();

    TestSandbox::assert_errno(sb.lookup(git.inode, "index"), LINUX_ENOENT);
}

/// Linux records the guest-visible names of an inode, so it can tell "the
/// name now names something else" (stale) from "no known name reaches this
/// object any more" (missing). A host delete keeps the exact `ENOENT`.
#[cfg(target_os = "linux")]
#[test]
fn test_host_delete_open_via_cached_inode_is_enoent_on_linux() {
    let sb = TestSandbox::new();
    let (_git, cached) = cached_index(&sb, b"index-v1");

    std::fs::remove_file(sb.root.join(".git/index")).unwrap();

    TestSandbox::assert_errno(
        sb.fuse_open(cached.inode, libc::O_RDONLY as u32),
        LINUX_ENOENT,
    );
    TestSandbox::assert_errno(sb.fs.getattr(sb.ctx(), cached.inode, None), LINUX_ENOENT);
}

/// macOS addresses a node only by `/.vol/<dev>/<ino>` and records no name. An
/// identity the host removed — replaced or deleted — is a stale handle; the
/// guest's re-lookup then yields the exact answer (`ENOENT` for a deletion,
/// covered by `test_host_delete_lookup_is_still_enoent`).
#[cfg(target_os = "macos")]
#[test]
fn test_host_delete_open_via_cached_inode_is_stale_on_macos() {
    let sb = TestSandbox::new();
    let (_git, cached) = cached_index(&sb, b"index-v1");

    std::fs::remove_file(sb.root.join(".git/index")).unwrap();

    TestSandbox::assert_errno(
        sb.fuse_open(cached.inode, libc::O_RDONLY as u32),
        LINUX_ESTALE,
    );
    TestSandbox::assert_errno(sb.fs.getattr(sb.ctx(), cached.inode, None), LINUX_ESTALE);
}

/// A guest-side unlink is not a host replacement: the guest removed the name
/// itself and the existing open-after-unlink pin keeps working.
#[test]
fn test_guest_unlink_then_reopen_is_not_reported_stale() {
    let sb = TestSandbox::new();
    let (entry, handle) = sb.fuse_create_root("scratch.txt").unwrap();
    sb.fuse_write(entry.inode, handle, b"pinned", 0).unwrap();
    sb.fs
        .unlink(sb.ctx(), ROOT_INODE, &TestSandbox::cstr("scratch.txt"))
        .unwrap();

    let reopened = sb.fuse_open(entry.inode, libc::O_RDONLY as u32).unwrap();
    assert_eq!(
        sb.fuse_read(entry.inode, reopened, 1024, 0).unwrap(),
        b"pinned"
    );
}

/// A host permission failure on the way to the object is preserved; it is
/// neither "missing" nor "stale".
#[cfg(target_os = "linux")]
#[test]
fn test_host_permission_error_is_not_reported_stale() {
    use std::os::unix::fs::PermissionsExt;

    // Root bypasses directory search permission; the case is then vacuous.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let sb = TestSandbox::new();
    sb.host_create_dir("locked");
    sb.host_create_file("locked/file.txt", b"secret");
    let dir = sb.lookup_root("locked").unwrap();
    let cached = sb.lookup(dir.inode, "file.txt").unwrap();

    let locked = sb.root.join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = sb.fuse_open(cached.inode, libc::O_RDONLY as u32);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

    TestSandbox::assert_errno(result, LINUX_EACCES);
}

/// Confinement: a host replacement by a symlink that points outside the
/// export never makes the cached node resolve through it.
#[test]
fn test_host_replace_with_escaping_symlink_is_not_followed() {
    let sb = TestSandbox::new();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), b"outside-secret").unwrap();
    let (git, cached) = cached_index(&sb, b"index-v1");

    std::fs::remove_file(sb.root.join(".git/index")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret"), sb.root.join(".git/index")).unwrap();

    // The cached node is stale (the name now names another object), never the
    // symlink target.
    let stale = sb.fuse_open(cached.inode, libc::O_RDONLY as u32);
    assert!(stale.is_err(), "a replaced node must not open");
    assert_ne!(stale.err().unwrap().raw_os_error(), Some(0));

    // A fresh lookup yields the link itself; opening it never follows it.
    let link = sb.lookup(git.inode, "index").unwrap();
    assert_eq!(
        link.attr.st_mode as u32 & libc::S_IFMT as u32,
        libc::S_IFLNK as u32
    );
    match sb.fuse_open(link.inode, libc::O_RDONLY as u32) {
        Err(_) => {}
        Ok(handle) => {
            let data = sb
                .fuse_read(link.inode, handle, 1024, 0)
                .unwrap_or_default();
            assert_ne!(data, b"outside-secret", "symlink target leaked");
        }
    }
}

/// OPEN cannot identify which cached hard-link name the guest used. A live
/// backup alias must never serve old index bytes for a replaced index name.
#[cfg(target_os = "linux")]
#[test]
fn test_host_replacement_with_surviving_alias_retires_the_old_node() {
    let sb = TestSandbox::new();
    let (git, cached) = cached_index(&sb, b"old index");
    std::fs::hard_link(sb.root.join(".git/index"), sb.root.join("backup")).unwrap();
    assert_eq!(sb.lookup_root("backup").unwrap().inode, cached.inode);
    host_atomic_replace(&sb, ".git/index", b"new staged index");
    for _ in 0..2 {
        TestSandbox::assert_errno(
            sb.fuse_open(cached.inode, libc::O_RDONLY as u32),
            LINUX_ESTALE,
        );
    }
    let backup = sb.lookup_root("backup").unwrap();
    assert_ne!(backup.inode, cached.inode);
    assert_eq!(read_all(&sb, backup.inode), b"old index");
    let current = sb.lookup(git.inode, "index").unwrap();
    assert_eq!(read_all(&sb, current.inode), b"new staged index");
    // Looking up the backup must not revive the old cached index node.
    TestSandbox::assert_errno(
        sb.fuse_open(cached.inode, libc::O_RDONLY as u32),
        LINUX_ESTALE,
    );
    sb.fs.forget(sb.ctx(), cached.inode, 2);
    assert_eq!(sb.lookup_root("backup").unwrap().inode, backup.inode);
}
