//! Operator-facing release progress. Only selected identifiers and bounded,
//! sanitized service status reach the terminal; diagnostics stay in phase logs.
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

fn line(message: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "release: {message}");
    let _ = out.flush();
}

pub fn safe(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(240)
        .collect()
}

pub fn service_label(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    if value.len() > 80
        || ["token", "secret", "password", "credential"]
            .iter()
            .any(|word| lower.contains(word))
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '(' | ')'))
    {
        "[redacted]".into()
    } else {
        value.into()
    }
}

pub struct Progress {
    phase: String,
    identity: String,
    started: Instant,
    state: Arc<Mutex<BTreeMap<String, String>>>,
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
    ended: bool,
}

impl Progress {
    pub fn start(
        phase: &str,
        version: &str,
        commit: &str,
        log: &str,
        ledger: &str,
        resumed: bool,
    ) -> Self {
        let identity = format!("{version} @ {}", &commit[..commit.len().min(12)]);
        line(&format!(
            "{phase} {} {identity} (elapsed 0 s){}{}",
            if resumed { "resumed" } else { "started" },
            if log.is_empty() {
                String::new()
            } else {
                format!("; log: {log}")
            },
            if ledger.is_empty() {
                String::new()
            } else {
                format!("; timings: {ledger}")
            },
        ));
        let state = Arc::new(Mutex::new(BTreeMap::<String, String>::new()));
        let (stop, receiver) = mpsc::channel();
        let background = Arc::clone(&state);
        let name = phase.to_string();
        let heartbeat_identity = identity.clone();
        let started = Instant::now();
        let thread = std::thread::spawn(move || {
            while receiver.recv_timeout(Duration::from_secs(30)).is_err() {
                let details = background
                    .lock()
                    .map(|s| s.values().cloned().collect::<Vec<_>>().join("; "))
                    .unwrap_or_default();
                line(&format!(
                    "{name} active {heartbeat_identity} (elapsed {} s){}",
                    started.elapsed().as_secs(),
                    if details.is_empty() {
                        String::new()
                    } else {
                        format!(": {details}")
                    }
                ));
            }
        });
        Self {
            phase: phase.into(),
            identity,
            started: Instant::now(),
            state,
            stop,
            thread: Some(thread),
            ended: false,
        }
    }

    pub fn update(&self, key: &str, detail: String) {
        let detail = safe(&detail);
        if let Ok(mut state) = self.state.lock() {
            if state.get(key) != Some(&detail) {
                state.insert(key.into(), detail.clone());
                line(&format!(
                    "{}: {detail} {} (elapsed {} s)",
                    self.phase,
                    self.identity,
                    self.started.elapsed().as_secs()
                ));
            }
        }
    }

    pub fn event(&self, detail: &str) {
        line(&format!(
            "{}: {} {} (elapsed {} s)",
            self.phase,
            safe(detail),
            self.identity,
            self.started.elapsed().as_secs()
        ));
    }

    pub fn end(mut self, outcome: &str) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        line(&format!(
            "{} {outcome} {} (elapsed {} s)",
            self.phase,
            self.identity,
            self.started.elapsed().as_secs()
        ));
        self.ended = true;
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if !self.ended {
            line(&format!(
                "{} blocked {} (elapsed {} s)",
                self.phase,
                self.identity,
                self.started.elapsed().as_secs()
            ));
        }
    }
}

/// Acknowledge the signal independently of a blocked admission/transfer call.
/// Read the atomic journal only after acknowledgement; never wait for a driver lock.
pub(crate) struct InterruptWatch {
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl InterruptWatch {
    pub fn start(flag: Arc<std::sync::atomic::AtomicBool>, root: std::path::PathBuf) -> Self {
        let (stop, rx) = mpsc::channel();
        let thread = std::thread::spawn(move || loop {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                line("interrupt received; stopping. Completed work is kept.");
                line("cleanup: stopping owned native workers (10 s drain deadline); reconciling owned admission/SBX resources within their recorded cleanup deadlines; uncertain ownership is retained for resume");
                if let Ok(dirs) = std::fs::read_dir(root) {
                    for dir in dirs.flatten() {
                        let store = super::journal::Store::view(&dir.path());
                        if let Ok(checks) = std::fs::read_dir(store.path("preflight")) {
                            for c in checks.flatten() {
                                let path = c.path();
                                if path.join("intent.json").is_file()
                                    && !path.join("done.json").exists()
                                {
                                    let id = c.file_name().to_string_lossy().into_owned();
                                    let seconds =
                                        if id == "mac.apple.lifecycle" { 120 } else { 60 };
                                    line(&format!("cleanup: admission {} (cleanup deadline {} s); owned worker PIDs {:?}; intent {}", safe(&id), seconds, super::preflight::exercise::process_pids(&path), path.join("intent.json").display()));
                                }
                            }
                        }
                        if let Ok(Some(j)) = store.load() {
                            for (phase, record) in &j.phases {
                                if record.status == super::journal::Status::Running {
                                    line(&format!("cleanup: interrupted phase {}", safe(phase)));
                                }
                            }
                            for (id, n) in &j.native_stage {
                                if !j.native.contains_key(id) && n.stage != "done" {
                                    line(&format!("cleanup: native {} {} on {}; original allocation {} reconciles on resume", safe(id), safe(&n.stage), safe(n.host.as_deref().unwrap_or("recorded host")), safe(n.allocation.as_deref().unwrap_or("retained intent"))));
                                }
                            }
                            for id in j
                                .sbx_selection
                                .iter()
                                .flat_map(|s| &s.hosts)
                                .filter(|h| !j.sbx_smoke.contains_key(&h.id))
                            {
                                let intent =
                                    store.path(&format!("sbx-smoke/{}/intent.json", id.id));
                                if intent.exists() {
                                    line(&format!("cleanup: {} on {}: owned worker/intent reconciliation (cleanup commands bounded at 60 s each); {}", id.id, id.destination.as_deref().unwrap_or("this Mac"), intent.display()));
                                } else {
                                    line(&format!(
                                        "{} on {}: queued; no owned allocation recorded",
                                        id.id,
                                        id.destination.as_deref().unwrap_or("this Mac")
                                    ));
                                }
                            }
                            for (item, dispatch) in std::iter::once(("release CI", &j.ci.dispatch))
                                .chain(j.builds.iter().map(|(id, b)| (id.as_str(), &b.dispatch)))
                            {
                                if let Some(run) = dispatch.run_id {
                                    let verified = if item == "release CI" {
                                        j.ci.verified_sha256.is_some()
                                    } else {
                                        j.builds.get(item).is_some_and(|b| b.validated.is_some())
                                    };
                                    if verified {
                                        line(&format!(
                                            "completed GitHub evidence retained: {} run {}",
                                            safe(item),
                                            run
                                        ));
                                    } else {
                                        line(&format!("continues on GitHub unless already complete: {} run {} (local interruption does not cancel hosted jobs)", safe(item), run));
                                    }
                                }
                            }
                        }
                    }
                }
                break;
            }
            if rx.recv_timeout(Duration::from_millis(25)).is_ok()
                && !flag.load(std::sync::atomic::Ordering::SeqCst)
            {
                break;
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}
impl Drop for InterruptWatch {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::service_label;

    #[test]
    fn status_labels_do_not_expose_paths_or_credentials() {
        assert_eq!(service_label("Run tests"), "Run tests");
        for value in [
            "/private/tmp/job",
            "token=abc123",
            "secret value",
            "line\nnext",
        ] {
            assert_eq!(service_label(value), "[redacted]");
        }
    }
}
