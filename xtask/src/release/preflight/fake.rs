//! Fault-world adapter. It forwards all native/SBX production interfaces unchanged.
use super::{
    exercise::process_pids,
    record::{Cleanup, Ownership},
};
use crate::release::{
    error::{Step, Stop},
    native::NativeHost,
    plan::NativePlan,
    runtime_smoke::sbx::{Admission, CliIdentity, SbxSmokeJob, SbxSmokeRecord, Target},
    world::{
        BuilderFacts, ExerciseOps, ExerciseOutcome, ExerciseReq, Hosts, KitInput, StorageState,
    },
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Duration,
};
#[derive(Debug, Clone, Default, Deserialize)]
struct Fault {
    outcome: String,
    code: Option<String>,
    /// Scripted SBX kit-builder listing for the repair protocol.
    #[serde(default)]
    builder: Option<BuilderScript>,
}
/// Defaults: the builder is identifiable, idle, alone and authenticated by
/// the same CLI identity the inner world reports.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct BuilderScript {
    no_coordination: bool,
    unidentifiable: bool,
    active: Vec<String>,
    unknown_rows: usize,
    unrelated: Vec<String>,
    cli_sha256: Option<String>,
    busy_on_second_inspect: bool,
    restart_fails: bool,
    inspect_fails: bool,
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
        "readonly" | "readonly-then-ok" => {
            Err(Stop::new("sbx-builder-storage", "read-only file system"))
        }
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
    fn sbx_kit_build(
        &self,
        _target: &Target,
        _input: &KitInput,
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
fn kit_id(target: &Target) -> &'static str {
    if matches!(target, Target::Local) {
        "mac.sbx.kit-build"
    } else {
        "linux.sbx.kit-build"
    }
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
    fn count(&self, line: &str) -> usize {
        std::fs::read_to_string(self.dir.join("preflight-calls.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == line)
            .count()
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
    fn sbx_kit_build(
        &self,
        target: &Target,
        input: &KitInput,
        req: &ExerciseReq,
    ) -> ExerciseOutcome {
        let id = kit_id(target);
        self.log(&format!("kit-build {id}"));
        if input.sha256.is_none() {
            return ExerciseOutcome {
                result: Ok(()),
                identity: BTreeMap::new(),
                ownership: None,
                cleanup: Cleanup::NotNeeded,
                not_exercised: Some("no verified diagnostic input".into()),
            };
        }
        let fault = self.fault(id).unwrap_or_default();
        // After one restart a "readonly-then-ok" builder is writable again.
        if fault.outcome == "readonly-then-ok" && self.count(&format!("restart {id}")) > 0 {
            return model(req, &Fault::default());
        }
        self.run(id, req)
    }
    fn sbx_builder_inspect(&self, target: &Target) -> Step<BuilderFacts> {
        let id = kit_id(target);
        self.log(&format!("inspect {id}"));
        let script = self.fault(id)?.builder.unwrap_or_default();
        if script.inspect_fails {
            return Err(Stop::new("sbx-not-signed-in", "scripted listing failure"));
        }
        let ident = self.inner.sbx_smoke_identity(target)?;
        let busy = script.busy_on_second_inspect && self.count(&format!("inspect {id}")) > 1;
        Ok(BuilderFacts {
            coordinated: !script.no_coordination, // Explicitly model a held service coordination primitive.
            target: target.clone(),
            account: "scripted".into(),
            cli_sha256: script.cli_sha256.unwrap_or(ident.sha256),
            cli_version: ident.version,
            builder: (!script.unidentifiable).then(|| "sbx-kit-builder".into()),
            state: "running".into(),
            active: if busy {
                vec!["sbx-kit-builder".into()]
            } else {
                script.active
            },
            unknown_rows: script.unknown_rows,
            storage: StorageState::Unknown,
            free_mb: None,
            evidence_sha256: "scripted".into(),
            unrelated: script.unrelated,
        })
    }
    fn sbx_builder_restart(
        &self,
        target: &Target,
        facts: &BuilderFacts,
        _req: &ExerciseReq,
    ) -> Step<BuilderFacts> {
        let id = kit_id(target);
        self.log(&format!("restart {id}"));
        if self.fault(id)?.builder.unwrap_or_default().restart_fails {
            return Err(Stop::new("sbx-builder-storage", "scripted stop refused"));
        }
        Ok(facts.clone())
    }
    fn reconcile(&self, intent: &Path, _budget: Duration) -> Cleanup {
        reconcile_model(intent)
    }
}
impl Hosts for ScriptedHosts {
    fn exercise(&self) -> Option<&dyn ExerciseOps> {
        Some(self)
    }
    fn sbx_smoke_admit(&self, t: &Target, d: &Path, i: &AtomicBool) -> Step<Admission> {
        let f = self.fault("linux.sbx.oci-export")?;
        if !f.outcome.is_empty() {
            return Err(Stop::new(
                f.code.as_deref().unwrap_or("sbx-oci-export-unsupported"),
                "selected builder cannot export OCI",
            ));
        }
        self.inner.sbx_smoke_admit(t, d, i)
    }
    fn sbx_smoke_reconcile(&self, j: &SbxSmokeJob) -> Step {
        self.inner.sbx_smoke_reconcile(j)
    }
    fn sbx_smoke_probe(&self, t: &Target, min: &str) -> Step<CliIdentity> {
        let id = if matches!(t, Target::Local) {
            "mac.sbx.identity"
        } else {
            "linux.sbx.identity"
        };
        let f = self.fault(id)?;
        if !f.outcome.is_empty() {
            return Err(Stop::new(
                f.code.as_deref().unwrap_or("sbx-not-signed-in"),
                "sbx-not-signed-in: selected account is not signed in; login manually on this host",
            ));
        }
        self.inner.sbx_smoke_probe(t, min)
    }
    fn sbx_smoke_identity(&self, t: &Target) -> Step<CliIdentity> {
        self.inner.sbx_smoke_identity(t)
    }
    fn sbx_smoke_start(
        &self,
        j: SbxSmokeJob,
    ) -> Step<std::thread::JoinHandle<Step<SbxSmokeRecord>>> {
        self.inner.sbx_smoke_start(j)
    }
    fn sbx_smoke_verify(&self, j: &SbxSmokeJob) -> Step<SbxSmokeRecord> {
        self.inner.sbx_smoke_verify(j)
    }
    fn sbx_qualification(&self) -> Step<crate::release::sbx::Qualification> {
        self.inner.sbx_qualification()
    }
    fn host(&self, n: &NativePlan, h: Option<&str>) -> Step<Box<dyn NativeHost>> {
        self.inner.host(n, h)
    }
}
