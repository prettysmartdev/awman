use super::*;

#[test]
fn test_create_basic() {
    let sb = TestSandbox::new();
    let (entry, handle) = sb.fuse_create_root("newfile.txt").unwrap();
    assert!(entry.inode >= 3);
    let mode = entry.attr.st_mode as u32;
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFREG as u32);
    assert_eq!(mode & 0o777, 0o644);
    assert!(handle > 0); // handle 0 is reserved for init
}

#[test]
fn test_create_guest_ownership() {
    let sb = TestSandbox::new();
    // Create with uid=1000, gid=2000 context.
    let (entry, _handle, _opts) = sb
        .fs
        .create(
            sb.ctx_as(1000, 2000),
            ROOT_INODE,
            &TestSandbox::cstr("owned.txt"),
            0o644,
            false,
            libc::O_RDWR as u32,
            0,
            Extensions::default(),
        )
        .unwrap();
    let (st, _timeout) = sb.fs.getattr(sb.ctx(), entry.inode, None).unwrap();
    assert_eq!(st.st_uid, 1000);
    assert_eq!(st.st_gid, 2000);
}

#[test]
fn test_create_umask() {
    let sb = TestSandbox::new();
    // mode 0o777 with umask 0o022 should give 0o755.
    let (entry, _handle, _opts) = sb
        .fs
        .create(
            sb.ctx(),
            ROOT_INODE,
            &TestSandbox::cstr("masked.txt"),
            0o777,
            false,
            libc::O_RDWR as u32,
            0o022,
            Extensions::default(),
        )
        .unwrap();
    let mode = entry.attr.st_mode as u32;
    assert_eq!(mode & 0o777, 0o755);
}

#[test]
fn test_create_write_then_read() {
    let sb = TestSandbox::new();
    let (entry, handle) = sb.fuse_create_root("roundtrip.txt").unwrap();
    let data = b"hello world";
    sb.fuse_write(entry.inode, handle, data, 0).unwrap();
    // Flush and release.
    sb.fs.flush(sb.ctx(), entry.inode, handle, 0).unwrap();
    sb.fs
        .release(sb.ctx(), entry.inode, 0, handle, false, false, None)
        .unwrap();
    // Re-open and read.
    let handle2 = sb.fuse_open(entry.inode, libc::O_RDONLY as u32).unwrap();
    let read_data = sb.fuse_read(entry.inode, handle2, 4096, 0).unwrap();
    assert_eq!(&read_data[..], data);
}

#[test]
fn test_mkdir_basic() {
    let sb = TestSandbox::new();
    let entry = sb.fuse_mkdir_root("subdir").unwrap();
    assert!(entry.inode >= 3);
    let mode = entry.attr.st_mode as u32;
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFDIR as u32);
    assert_eq!(mode & 0o777, 0o755);
}

#[test]
fn test_mkdir_nested() {
    let sb = TestSandbox::new();
    let parent = sb.fuse_mkdir_root("parent").unwrap();
    let child = sb.fuse_mkdir(parent.inode, "child", 0o755).unwrap();
    let mode = child.attr.st_mode as u32;
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFDIR as u32);
}

#[test]
fn test_mkdir_ownership() {
    let sb = TestSandbox::new();
    let entry = sb
        .fs
        .mkdir(
            sb.ctx_as(1000, 2000),
            ROOT_INODE,
            &TestSandbox::cstr("owned_dir"),
            0o755,
            0,
            Extensions::default(),
        )
        .unwrap();
    let (st, _timeout) = sb.fs.getattr(sb.ctx(), entry.inode, None).unwrap();
    assert_eq!(st.st_uid, 1000);
    assert_eq!(st.st_gid, 2000);
}

#[test]
fn test_mknod_regular() {
    let sb = TestSandbox::new();
    let entry = sb
        .fs
        .mknod(
            sb.ctx(),
            ROOT_INODE,
            &TestSandbox::cstr("regular"),
            libc::S_IFREG as u32 | 0o644,
            0,
            0,
            Extensions::default(),
        )
        .unwrap();
    let mode = entry.attr.st_mode as u32;
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFREG as u32);
    assert_eq!(mode & 0o777, 0o644);
}

#[test]
fn test_mknod_fifo() {
    let sb = TestSandbox::new();
    let entry = sb
        .fs
        .mknod(
            sb.ctx(),
            ROOT_INODE,
            &TestSandbox::cstr("myfifo"),
            libc::S_IFIFO as u32 | 0o644,
            0,
            0,
            Extensions::default(),
        )
        .unwrap();
    let (st, _timeout) = sb.fs.getattr(sb.ctx(), entry.inode, None).unwrap();
    let mode = st.st_mode as u32;
    // File type should be FIFO (stored in xattr override).
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFIFO as u32);
}

#[test]
fn test_mknod_block_device() {
    let sb = TestSandbox::new();
    let rdev = 0x0801u32; // major=8, minor=1 (e.g. sda1)
    let entry = sb
        .fs
        .mknod(
            sb.ctx(),
            ROOT_INODE,
            &TestSandbox::cstr("blkdev"),
            libc::S_IFBLK as u32 | 0o660,
            rdev,
            0,
            Extensions::default(),
        )
        .unwrap();
    let (st, _timeout) = sb.fs.getattr(sb.ctx(), entry.inode, None).unwrap();
    let mode = st.st_mode as u32;
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFBLK as u32);
    assert_eq!(st.st_rdev as u32, rdev);
}

#[test]
fn test_mknod_char_device() {
    let sb = TestSandbox::new();
    let rdev = 0x0501u32; // major=5, minor=1 (e.g. console)
    let entry = sb
        .fs
        .mknod(
            sb.ctx(),
            ROOT_INODE,
            &TestSandbox::cstr("chrdev"),
            libc::S_IFCHR as u32 | 0o666,
            rdev,
            0,
            Extensions::default(),
        )
        .unwrap();
    let (st, _timeout) = sb.fs.getattr(sb.ctx(), entry.inode, None).unwrap();
    let mode = st.st_mode as u32;
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFCHR as u32);
    assert_eq!(st.st_rdev as u32, rdev);
}

#[test]
fn test_symlink_and_readlink() {
    let sb = TestSandbox::new();
    let entry = sb
        .fs
        .symlink(
            sb.ctx(),
            &TestSandbox::cstr("/target/path"),
            ROOT_INODE,
            &TestSandbox::cstr("mylink"),
            Extensions::default(),
        )
        .unwrap();
    assert!(entry.inode >= 3);
    let target = sb.fs.readlink(sb.ctx(), entry.inode).unwrap();
    assert_eq!(&target[..], b"/target/path");
}

#[test]
fn test_symlink_stat_shows_link() {
    let sb = TestSandbox::new();
    let entry = sb
        .fs
        .symlink(
            sb.ctx(),
            &TestSandbox::cstr("/somewhere"),
            ROOT_INODE,
            &TestSandbox::cstr("link2"),
            Extensions::default(),
        )
        .unwrap();
    let (st, _timeout) = sb.fs.getattr(sb.ctx(), entry.inode, None).unwrap();
    let mode = st.st_mode as u32;
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFLNK as u32);
}

#[test]
fn test_symlink_stat_uses_guest_ownership() {
    let sb = TestSandbox::new();
    let entry = sb
        .fs
        .symlink(
            sb.ctx_as(1234, 2345),
            &TestSandbox::cstr("/owned/target"),
            ROOT_INODE,
            &TestSandbox::cstr("owned-link"),
            Extensions::default(),
        )
        .unwrap();
    let (st, _timeout) = sb.fs.getattr(sb.ctx(), entry.inode, None).unwrap();
    assert_eq!(st.st_uid, 1234);
    assert_eq!(st.st_gid, 2345);
    let mode = st.st_mode as u32;
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFLNK as u32);
}

#[test]
fn test_host_symlink_open_rejected_but_readlink_allowed() {
    let sb = TestSandbox::new();
    std::os::unix::fs::symlink("/host/target", sb.root.join("host-link")).unwrap();

    let entry = sb.lookup_root("host-link").unwrap();
    TestSandbox::assert_errno(
        sb.fuse_open(entry.inode, libc::O_RDONLY as u32),
        LINUX_ELOOP,
    );

    let target = sb.fs.readlink(sb.ctx(), entry.inode).unwrap();
    assert_eq!(&target[..], b"/host/target");
}

#[test]
fn test_readlink_non_symlink() {
    let sb = TestSandbox::new();
    let (entry, _handle) = sb.fuse_create_root("regular.txt").unwrap();
    let result = sb.fs.readlink(sb.ctx(), entry.inode);
    TestSandbox::assert_errno(result, LINUX_EINVAL);
}

#[test]
fn test_link_basic() {
    let sb = TestSandbox::new();
    let (entry, _handle) = sb.fuse_create_root("original.txt").unwrap();
    let link_entry = sb
        .fs
        .link(
            sb.ctx(),
            entry.inode,
            ROOT_INODE,
            &TestSandbox::cstr("hardlink.txt"),
        )
        .unwrap();
    // The link should be accessible via lookup.
    let looked_up = sb.lookup_root("hardlink.txt").unwrap();
    assert!(looked_up.inode >= 3);
    // Link entry should have same attributes.
    let mode = link_entry.attr.st_mode as u32;
    assert_eq!(mode & libc::S_IFMT as u32, libc::S_IFREG as u32);
}

#[test]
fn test_link_shares_data() {
    let sb = TestSandbox::new();
    let (entry, handle) = sb.fuse_create_root("source.txt").unwrap();
    sb.fuse_write(entry.inode, handle, b"shared data", 0)
        .unwrap();
    sb.fs.flush(sb.ctx(), entry.inode, handle, 0).unwrap();

    // Create a hard link.
    let link_entry = sb
        .fs
        .link(
            sb.ctx(),
            entry.inode,
            ROOT_INODE,
            &TestSandbox::cstr("link.txt"),
        )
        .unwrap();

    // Read through the link — should see the same data.
    let link_handle = sb
        .fuse_open(link_entry.inode, libc::O_RDONLY as u32)
        .unwrap();
    let data = sb
        .fuse_read(link_entry.inode, link_handle, 4096, 0)
        .unwrap();
    assert_eq!(&data[..], b"shared data");
}

#[test]
fn test_link_init_inode_rejected() {
    let sb = TestSandbox::new();
    let result = sb.fs.link(
        sb.ctx(),
        INIT_INODE,
        ROOT_INODE,
        &TestSandbox::cstr("link_to_init"),
    );
    TestSandbox::assert_errno(result, LINUX_EACCES);
}

#[test]
fn test_link_init_name_rejected() {
    let sb = TestSandbox::new();
    let (entry, _handle) = sb.fuse_create_root("source").unwrap();
    let result = sb.fs.link(
        sb.ctx(),
        entry.inode,
        ROOT_INODE,
        &TestSandbox::cstr("init.krun"),
    );
    TestSandbox::assert_errno(result, LINUX_EACCES);
}

//--------------------------------------------------------------------------------------------------
// Tests: CREATE on a name another writer already published
//--------------------------------------------------------------------------------------------------

/// Linux `O_EXCL` as the guest sends it over FUSE.
const LINUX_O_EXCL: u32 = 0x80;

/// A failed CREATE must never remove a file it did not create.
///
/// The guest has no cached entry for a file the host just published, so its
/// `open(O_CREAT)` arrives as CREATE without `O_EXCL` and lands on the existing
/// file. The host file is read-only, which makes the metadata update fail for
/// an unprivileged backend; the rollback used to `unlink` the name, deleting
/// the host's file.
#[test]
fn test_create_failure_keeps_preexisting_host_file() {
    use std::os::unix::fs::PermissionsExt;

    let sb = TestSandbox::new();
    let path = sb.host_create_file("published", b"host bytes");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();

    let result = sb.fuse_create_flags(ROOT_INODE, "published", 0o644, false, libc::O_RDONLY as u32);

    // An unprivileged Linux backend cannot write the override xattr of a
    // read-only file, so this is the failing-rollback path. (root, and hosts
    // that allow the owner to set it, simply succeed; the invariant below
    // holds either way.)
    #[cfg(target_os = "linux")]
    if unsafe { libc::geteuid() } != 0 {
        assert!(
            result.is_err(),
            "metadata update on a read-only file must fail"
        );
    }
    drop(result);

    assert_eq!(
        std::fs::read(&path).expect("a failed CREATE must not unlink an existing file"),
        b"host bytes"
    );
}

/// CREATE without `O_EXCL` on an existing file opens that file, untruncated.
#[test]
fn test_create_without_excl_opens_existing_file() {
    let sb = TestSandbox::new();
    let path = sb.host_create_file("existing", b"keep me");

    let (entry, handle) = sb
        .fuse_create_flags(ROOT_INODE, "existing", 0o644, false, libc::O_RDWR as u32)
        .unwrap();

    assert_eq!(
        sb.fuse_read(entry.inode, handle, 64, 0).unwrap(),
        b"keep me"
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
}

/// CREATE with `O_EXCL` on an existing file is `EEXIST` and leaves it alone:
/// the exclusive lock-file protocol (`index.lock`) holds across the boundary.
#[test]
fn test_create_excl_on_existing_file_is_eexist_and_keeps_it() {
    let sb = TestSandbox::new();
    let path = sb.host_create_file("index.lock", b"held by host");

    let result = sb.fuse_create_flags(
        ROOT_INODE,
        "index.lock",
        0o644,
        false,
        libc::O_RDWR as u32 | LINUX_O_EXCL,
    );

    TestSandbox::assert_errno(result, LINUX_EEXIST);
    assert_eq!(std::fs::read(&path).unwrap(), b"held by host");
}

/// CREATE with `O_EXCL` on a free name still creates it.
#[test]
fn test_create_excl_on_free_name_creates() {
    let sb = TestSandbox::new();

    let (entry, handle) = sb
        .fuse_create_flags(
            ROOT_INODE,
            "index.lock",
            0o644,
            false,
            libc::O_RDWR as u32 | LINUX_O_EXCL,
        )
        .unwrap();
    sb.fuse_write(entry.inode, handle, b"guest", 0).unwrap();

    assert_eq!(std::fs::read(sb.root.join("index.lock")).unwrap(), b"guest");
}
