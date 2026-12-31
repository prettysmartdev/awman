//! Daemons from before the ownership lock (0.15.3 and older). They hold no
//! lock, so a root that looks free may still have one.
//!
//! Only a local endpoint that answers is evidence of such a daemon. A PID file
//! alone is not: it looks the same after a crash, also when it names a live
//! awman process, which in a restarted container is this very process.
use crate::data::fs::daemon_process::{DaemonProcess, Owner};
use crate::data::fs::daemon_sidecar::{ServerSidecar, SidecarTransportKind};
use crate::engine::error::EngineError;
use crate::engine::remote::local::endpoint_matches;
use std::path::{Path, PathBuf};

/// The older daemon that serves the root's endpoint. Its PID is known only
/// when its PID file and `server.json` agree. An error when it can't be told
/// whether anything serves there.
pub(super) fn serving_owner(process: &DaemonProcess) -> Result<Option<Owner>, EngineError> {
    let paths = process.paths();
    let sidecar = ServerSidecar::read(&paths.server_meta_file());
    let expected = paths.local_endpoint();
    let mut endpoints = vec![expected.clone()];
    let mut named = None;
    if let Ok(Some(sidecar)) = &sidecar {
        named = Some(sidecar.pid);
        let address = PathBuf::from(&sidecar.transport.address);
        if sidecar.transport.kind == SidecarTransportKind::native()
            && address != expected
            && endpoint_matches(&address, &expected)
        {
            endpoints.push(address);
        }
    }
    for endpoint in &endpoints {
        let serving = is_serving(endpoint).map_err(|error| {
            EngineError::Other(format!(
                "cannot tell whether an awman daemon is serving on {} ({error}); stop it with \
                 the awman version or service manager that started it, then retry",
                endpoint.display()
            ))
        })?;
        if serving {
            let pid = process.published_pid().filter(|pid| named == Some(*pid));
            return Ok(Some(Owner { pid, sidecar }));
        }
    }
    Ok(None)
}

/// Whether something accepts connections there. Nothing is sent.
#[cfg(unix)]
fn is_serving(endpoint: &Path) -> std::io::Result<bool> {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    use std::os::unix::fs::FileTypeExt;
    match std::fs::symlink_metadata(endpoint) {
        Ok(meta) if meta.file_type().is_socket() => {}
        // Whatever else is there serves nothing. The bind refuses it.
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    // A connect waits while the listener's queue is full, so it is bounded.
    let (tx, rx) = std::sync::mpsc::channel();
    let path = endpoint.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(std::os::unix::net::UnixStream::connect(path).map(drop));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(1)) {
        Ok(Ok(())) => Ok(true),
        Ok(Err(e)) if [NotFound, ConnectionRefused].contains(&e.kind()) => Ok(false),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
    }
}

#[cfg(windows)]
fn is_serving(endpoint: &Path) -> std::io::Result<bool> {
    const ERROR_PIPE_BUSY: i32 = 231;
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(endpoint)
    {
        Ok(_) => Ok(true),
        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
