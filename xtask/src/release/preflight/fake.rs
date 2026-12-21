//! Fault-world adapter. It forwards all native production interfaces unchanged.
use super::{
    exercise::process_pids,
    record::{Cleanup, Ownership},
};
use crate::release::{
    error::{Step, Stop},
    native::NativeHost,
    plan::NativePlan,
    world::{ExerciseOps, ExerciseOutcome, ExerciseReq, Hosts},
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
#[derive(Debug, Clone, Default, Deserialize)]
struct Fault {
    outcome: String,
    code: Option<String>,
}
pub struct ModelledOps;
fn model(req: &ExerciseReq, fault: &Fault) -> ExerciseOutcome {
    let mut out = ExerciseOutcome {
        result: Ok(()),
        identity: BTreeMap::from([("modelled".into(), "true".into())]),
        ownership: None,
        cleanup: Cleanup::NotNeeded,
        not_exercised: None,
    };
    if fault.outcome == "interrupt-before"
        || req.interrupted.load(std::sync::atomic::Ordering::SeqCst)
    {
        out.result = Err(Stop::new("interrupted", "interrupted before allocation"));
        return out;
    }
    if matches!(fault.outcome.as_str(), "blocked" | "failed") {
        out.result = Err(Stop::new(
            fault
                .code
                .as_deref()
                .unwrap_or(if fault.outcome == "failed" {
                    "native-failed"
                } else {
                    "native-blocked"
                }),
            "scripted prerequisite failure",
        ));
        return out;
    }
    let result = (|| {
        crate::release::util::private_dir(req.dir)?;
        crate::release::util::write_json(
            &req.dir.join("intent.json"),
            &serde_json::json!({"modelled":true,"resource":"private-modelled-resource"}),
        )?;
        std::fs::write(req.dir.join("allocated"), b"owned").map_err(anyhow::Error::from)?;
        Ok(())
    })();
    out.ownership = Some(Ownership {
        intent: "intent.json".into(),
        resources: vec!["private-modelled-resource".into()],
        pids: process_pids(req.dir),
    });
    if let Err(e) = result {
        out.result = Err(e);
        return out;
    }
    if fault.outcome == "cleanup-unverified" {
        out.cleanup = Cleanup::Unverified {
            detail: "scripted unreadable cleanup inventory".into(),
        };
        return out;
    }
    out.cleanup = reconcile_model(&req.dir.join("intent.json"));
    if out.cleanup == Cleanup::Verified {
        let _ = crate::release::util::write_json(
            &req.dir.join("done.json"),
            &serde_json::json!({"cleanup_verified":true}),
        );
    }
    out.result = match fault.outcome.as_str() {
        "interrupt-after" => Err(Stop::new(
            "interrupted",
            "interrupted after allocation; owned cleanup verified",
        )),
        _ => Ok(()),
    };
    out
}
fn reconcile_model(intent: &Path) -> Cleanup {
    let dir = intent.parent().unwrap();
    if dir.join("refuse-cleanup").exists() {
        return Cleanup::Unverified {
            detail: "scripted unreadable cleanup inventory".into(),
        };
    }
    if dir.join("allocated").exists() {
        if let Err(e) = std::fs::remove_file(dir.join("allocated")) {
            return Cleanup::Unverified {
                detail: e.to_string(),
            };
        }
    }
    if dir.join("allocated").exists() {
        Cleanup::Unverified {
            detail: "modelled allocation remains".into(),
        }
    } else {
        Cleanup::Verified
    }
}
impl ExerciseOps for ModelledOps {
    fn apple_lifecycle(&self, _image: &Path, req: &ExerciseReq) -> ExerciseOutcome {
        model(req, &Fault::default())
    }
    fn linux_access(
        &self,
        _destination: &str,
        _sha: Option<&str>,
        req: &ExerciseReq,
    ) -> ExerciseOutcome {
        model(req, &Fault::default())
    }
    fn reconcile(&self, intent: &Path, _budget: Duration) -> Cleanup {
        reconcile_model(intent)
    }
}
pub struct ScriptedHosts {
    inner: Box<dyn Hosts>,
    dir: PathBuf,
}
impl ScriptedHosts {
    /// Append-only call log `<world>/preflight-calls.log` for test assertions.
    fn log(&self, line: &str) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("preflight-calls.log"))
        {
            let _ = writeln!(f, "{line}");
        }
    }
    pub fn new(inner: Box<dyn Hosts>, dir: &Path) -> Self {
        Self {
            inner,
            dir: dir.into(),
        }
    }
    fn fault(&self, id: &str) -> Step<Fault> {
        let path = self.dir.join("preflight.json");
        if !path.exists() {
            return Ok(Fault::default());
        }
        let faults: BTreeMap<String, Fault> = crate::release::util::read_json(&path)?;
        Ok(faults.get(id).cloned().unwrap_or_default())
    }
    fn run(&self, id: &str, req: &ExerciseReq) -> ExerciseOutcome {
        self.log(id);
        match self.fault(id) {
            Ok(fault) => {
                let out = model(req, &fault);
                if fault.outcome == "cleanup-unverified" {
                    let _ = std::fs::write(req.dir.join("refuse-cleanup"), b"uncertain");
                }
                out
            }
            Err(e) => ExerciseOutcome {
                result: Err(e),
                identity: BTreeMap::new(),
                ownership: None,
                cleanup: Cleanup::NotNeeded,
                not_exercised: None,
            },
        }
    }
}
impl ExerciseOps for ScriptedHosts {
    fn apple_lifecycle(&self, _image: &Path, req: &ExerciseReq) -> ExerciseOutcome {
        self.run("mac.apple.lifecycle", req)
    }
    fn linux_access(&self, _dest: &str, _sha: Option<&str>, req: &ExerciseReq) -> ExerciseOutcome {
        self.run("linux.kvm.access", req)
    }
    fn reconcile(&self, intent: &Path, _budget: Duration) -> Cleanup {
        reconcile_model(intent)
    }
}
impl Hosts for ScriptedHosts {
    fn exercise(&self) -> Option<&dyn ExerciseOps> {
        Some(self)
    }
    fn host(&self, n: &NativePlan, h: Option<&str>) -> Step<Box<dyn NativeHost>> {
        self.inner.host(n, h)
    }
}
