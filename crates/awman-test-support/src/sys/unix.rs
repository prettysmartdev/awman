//! Unix: every child leads its own process group; killing the group kills
//! the tree. Descriptors other than 0–2 are marked close-on-exec in the
//! parent before each spawn, so a child never inherits a stray descriptor
//! (fork-inherited locks, design 8.8: e6a2d429, e6322996, f5b724fc).

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use std::os::unix::process::CommandExt;
use std::process::Command;

/// The process group of one supervised child (its pgid equals its pid).
#[derive(Debug)]
pub(crate) struct Group {
    pgid: i32,
}

/// Configure `cmd` so the child leads a new process group.
pub(crate) fn prepare(cmd: &mut Command) {
    cmd.process_group(0);
    #[cfg(target_os = "linux")]
    prevent_group_escape(cmd);
}

/// Descendants inherit this kernel filter across fork/exec. They may create
/// children, but cannot start a new session. Group creation remains available
/// for the runner contract; the root ownership probe below catches such escapes.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn prevent_group_escape(cmd: &mut Command) {
    // SAFETY: pre_exec uses only stack data and async-signal-safe prctl calls.
    // The kernel copies the filter before the stack storage goes out of scope.
    unsafe {
        cmd.pre_exec(|| {
            let mut filter = [
                libc::sock_filter {
                    code: 0x20,
                    jt: 0,
                    jf: 0,
                    k: 0,
                },
                libc::sock_filter {
                    code: 0x15,
                    jt: 1,
                    jf: 0,
                    k: libc::SYS_setsid as u32,
                },
                libc::sock_filter {
                    code: 0x06,
                    jt: 0,
                    jf: 0,
                    k: 0x7fff0000,
                },
                libc::sock_filter {
                    code: 0x06,
                    jt: 0,
                    jf: 0,
                    k: 0x00050000 | libc::EPERM as u32,
                },
            ];
            let program = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_mut_ptr(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_SECCOMP, 2, &program) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Enforce an offline child without a user namespace: remapping the caller's
/// UID would invalidate the production checks on root-owned state parents.
/// The supervisor closes inherited descriptors, and this filter only permits
/// new Unix sockets. It survives exec and is inherited by all descendants.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) fn deny_ip_network(cmd: &mut Command) {
    const fn instruction(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter { code, jt, jf, k }
    }
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc00000b7;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const ARCH: u32 = 0;

    // Unsupported ABIs fail closed. SAFETY: the post-fork closure uses only
    // stack storage and prctl syscalls; the kernel copies the filter
    // synchronously. No allocation or lock occurs.
    unsafe {
        cmd.pre_exec(|| {
            let mut filter = [
                instruction(0x20, 0, 0, 4), // seccomp_data.arch
                instruction(0x15, 1, 0, ARCH),
                instruction(0x06, 0, 0, 0x80000000), // kill on a different ABI
                instruction(0x20, 0, 0, 0),          // seccomp_data.nr
                instruction(0x35, 0, 1, 0x40000000), // x32 ABI bit
                instruction(0x06, 0, 0, 0x80000000),
                // io_uring can create sockets without a socket syscall.
                instruction(0x15, 0, 1, libc::SYS_io_uring_setup as u32),
                instruction(0x06, 0, 0, 0x00050000 | libc::EPERM as u32),
                instruction(0x15, 0, 1, libc::SYS_io_uring_enter as u32),
                instruction(0x06, 0, 0, 0x00050000 | libc::EPERM as u32),
                instruction(0x15, 0, 1, libc::SYS_io_uring_register as u32),
                instruction(0x06, 0, 0, 0x00050000 | libc::EPERM as u32),
                instruction(0x15, 2, 0, libc::SYS_socket as u32),
                instruction(0x15, 1, 0, libc::SYS_socketpair as u32),
                instruction(0x06, 0, 0, 0x7fff0000), // other syscalls allowed
                instruction(0x20, 0, 0, 16),         // socket family: args[0]
                instruction(0x15, 1, 0, libc::AF_UNIX as u32),
                instruction(0x06, 0, 0, 0x00050000 | libc::EPERM as u32),
                instruction(0x06, 0, 0, 0x7fff0000),
            ];
            let program = libc::sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_mut_ptr(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_SECCOMP, 2, &program) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Run before every spawn: mark every open descriptor above 2 close-on-exec.
pub(crate) fn before_spawn() {
    mark_inherited_descriptors_cloexec();
}

/// Called right after a successful spawn.
pub(crate) fn after_spawn(child: &std::process::Child) -> std::io::Result<Group> {
    Ok(Group {
        pgid: child.id() as i32,
    })
}

impl Group {
    /// The process-group ID (for evidence).
    pub(crate) fn id(&self) -> i64 {
        i64::from(self.pgid)
    }

    /// SIGKILL to every member. Errors (group already gone) are ignored.
    pub(crate) fn kill(&self) {
        let _ = killpg(Pid::from_raw(self.pgid), Signal::SIGKILL);
    }

    /// SIGTERM to every member.
    pub(crate) fn terminate(&self) {
        let _ = killpg(Pid::from_raw(self.pgid), Signal::SIGTERM);
    }

    /// SIGINT to every member (what a terminal's Ctrl-C does).
    pub(crate) fn interrupt(&self) {
        let _ = killpg(Pid::from_raw(self.pgid), Signal::SIGINT);
    }

    /// Whether any member is still alive. Call only after the leader was
    /// reaped and before the group was observed empty (identity is not
    /// reused while any member lives).
    pub(crate) fn has_members(&self) -> bool {
        if killpg(Pid::from_raw(self.pgid), None).is_err() {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            // killpg also finds zombies. A finished Git child can briefly
            // leave one awaiting reaping, but it owns no live resource.
            let Ok(entries) = std::fs::read_dir("/proc") else {
                return true;
            };
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    continue;
                };
                let Some((_, fields)) = stat.rsplit_once(") ") else {
                    continue;
                };
                let mut fields = fields.split_whitespace();
                let state = fields.next();
                let _parent = fields.next();
                let group = fields.next().and_then(|s| s.parse::<i32>().ok());
                if group == Some(self.pgid) && state != Some("Z") {
                    return true;
                }
            }
            false
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }
}

/// Whether `err` is "text file busy" (an executable still open for writing
/// in some forked-but-not-yet-exec'd process).
pub(crate) fn is_text_file_busy(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(libc::ETXTBSY)
}

fn open_descriptors() -> Vec<i32> {
    let dir = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (3..256).collect();
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse().ok()))
        .filter(|fd: &i32| *fd > 2)
        .collect()
}

#[allow(unsafe_code)]
fn mark_inherited_descriptors_cloexec() {
    for fd in open_descriptors() {
        // SAFETY: F_GETFD/F_SETFD only read and set the close-on-exec flag of
        // a descriptor number; they do not touch memory. A number that is not
        // (or no longer) an open descriptor makes fcntl fail with EBADF,
        // which is ignored. No Rust object's invariants depend on this flag.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

/// Linux fallback ownership probe: exact inherited private roots, never argv substrings.
/// This complements group cleanup; a delegated cgroup is still required for hostile
/// programs that deliberately erase their environment (pending native containment).
#[cfg(target_os = "linux")]
pub(crate) fn escaped_processes(root: &std::path::Path) -> Vec<crate::Leak> {
    let mut leaks = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return leaks;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid == std::process::id() as i32 {
            continue;
        }
        let path = entry.path();
        let identity = || -> Option<String> {
            let stat = std::fs::read_to_string(path.join("stat")).ok()?;
            let fields = stat
                .rsplit_once(") ")?
                .1
                .split_whitespace()
                .collect::<Vec<_>>();
            if fields.first() == Some(&"Z") {
                return None;
            }
            Some(fields.get(19)?.to_string())
        };
        let Some(start) = identity() else { continue };
        let Ok(env) = std::fs::read(path.join("environ")) else {
            continue;
        };
        let owned = env.split(|b| *b == 0).any(|e| {
            [
                b"HOME=".as_slice(),
                b"TMPDIR=".as_slice(),
                b"AWMAN_HOME=".as_slice(),
            ]
            .iter()
            .any(|key| {
                e.strip_prefix(*key)
                    .and_then(|value| std::str::from_utf8(value).ok())
                    .is_some_and(|value| std::path::Path::new(value).starts_with(root))
            })
        });
        if owned && identity().as_deref() == Some(start.as_str()) {
            let _ = nix::sys::signal::kill(Pid::from_raw(pid), Signal::SIGKILL);
            leaks.push(crate::Leak::new(
                "process",
                format!("pid {pid} escaped its group with a private sandbox root"),
            ));
        }
    }
    leaks
}
#[cfg(not(target_os = "linux"))]
pub(crate) fn escaped_processes(_root: &std::path::Path) -> Vec<crate::Leak> {
    Vec::new()
}

/// Set or clear the flag that makes `dir` immutable for every user, root
/// included. Setting it needs root on Linux.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) fn set_immutable(dir: &std::path::Path, immutable: bool) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    /// `FS_IMMUTABLE_FL` of `linux/fs.h`.
    const IMMUTABLE: libc::c_int = 0x10;
    let file = std::fs::File::open(dir)?;
    // The kernel reads and writes an `int` for both requests, whatever the
    // `long` in their definitions says.
    let mut flags: libc::c_int = 0;
    // SAFETY: `file` is an open descriptor for the whole call and `flags` is
    // a live `int`, which is what both requests read or write.
    unsafe {
        if libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if immutable {
            flags |= IMMUTABLE;
        } else {
            flags &= !IMMUTABLE;
        }
        if libc::ioctl(file.as_raw_fd(), libc::FS_IOC_SETFLAGS, &flags) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Set or clear the flag that makes `dir` immutable for every user, root
/// included.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub(crate) fn set_immutable(dir: &std::path::Path, immutable: bool) -> std::io::Result<()> {
    use std::os::macos::fs::MetadataExt;
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let current = std::fs::metadata(dir)?.st_flags();
    let flags = if immutable {
        current | libc::UF_IMMUTABLE
    } else {
        current & !libc::UF_IMMUTABLE
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    if unsafe { libc::chflags(path.as_ptr(), flags) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// No flag is known here that refuses root.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn set_immutable(_dir: &std::path::Path, _immutable: bool) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}
