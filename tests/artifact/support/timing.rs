//! Portable LocalTrace writer: test helpers cannot depend on xtask.
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub(super) struct Span {
    path: Option<PathBuf>,
    binding: Value,
    clock: String,
    start: Instant,
    events: Vec<Value>,
    event: String,
    test_id: String,
    stage: String,
    done: bool,
    loss_count: u64,
}
impl Span {
    pub(super) fn new(sandbox: &awman_test_support::TestSandbox, event: &str, stage: &str) -> Self {
        let clock = format!(
            "test:{}:{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let out = awman_test_support::runtime_env::get().evidence_dir.clone();
        let binding = out
            .as_ref()
            .and_then(|p| std::fs::read(p.join("timing-binding.json")).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(json!({}));
        let mut s = Self {
            path: out.map(|p| p.join(format!("timing-test-{}.json", clock.replace(':', "-")))),
            binding,
            clock,
            start: Instant::now(),
            events: vec![],
            event: event.into(),
            test_id: sandbox.test_id(),
            stage: stage.into(),
            done: false,
            loss_count: 0,
        };
        s.edge("begin", None);
        s
    }
    fn edge(&mut self, edge: &str, outcome: Option<&str>) {
        self.events.push(json!({"phase":"native","event":self.event,"edge":edge,"span_id":"0","binding":{},"predecessors":[],"outcome":outcome,"data":{"stage":self.stage,"test_id":self.test_id,"instance":self.clock},"stamp":{"at":awman_time::Utc::now(),"monotonic_ns":self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64,"clock_id":self.clock,"source":"host-reported","measurement":"measured","precision_ms":1}}));
        self.persist(false);
    }
    fn persist(&mut self, complete: bool) {
        if let Some(path) = &self.path {
            let result = (|| -> std::io::Result<()> {
                use std::io::Write;
                let tmp = path.with_extension("tmp");
                let mut options = std::fs::OpenOptions::new();
                options.create(true).truncate(true).write(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(&tmp)?;
                file.write_all(&serde_json::to_vec(&json!({"schema":2,"binding":self.binding,"clock_id":self.clock,"measurement":"measured","events":self.events,"complete":complete && self.loss_count == 0,"loss_count":self.loss_count}))?)?;
                file.sync_all()?;
                std::fs::rename(tmp, path)
            })();
            if result.is_err() {
                if self.loss_count == 0 {
                    eprintln!("runtime helper timing INCOMPLETE");
                }
                self.loss_count += 1;
            }
        }
    }
    pub(super) fn finish(mut self, passed: bool) {
        self.edge("end", Some(if passed { "succeeded" } else { "failed" }));
        self.done = true;
        self.persist(passed);
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        if !self.done {
            self.edge("end", Some("unknown"));
        }
    }
}
