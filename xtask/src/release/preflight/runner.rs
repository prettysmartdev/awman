//! One readiness implementation for doctor, new admission and unfinished resumes.
use super::{
    cache,
    catalog::{self, CheckSpec, Scope},
    exercise::{self, RealOps},
    fixtures,
    record::*,
};
use crate::release::{
    error::{Kind, Step, Stop},
    forge::RepoInfo,
    runtime_smoke::sbx::Target,
    timing::{EventInput, Outcome, Recorder},
    util::{private_dir, write_json},
    world::{ExerciseOps, ExerciseOutcome, ExerciseReq, KitInput, World},
};
use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};
pub struct Request<'a> {
    pub mode: Mode,
    pub repo: &'a RepoInfo,
    pub scope: Scope<'a>,
    pub version: &'a str,
    pub commit: &'a str,
    pub plan_sha256: &'a str,
    pub source_dir: &'a Path,
    pub fixture_cache: &'a Path,
    pub dir: &'a Path,
    pub cache: Option<&'a Path>,
    /// State root holding `builder-repair.lock` and `builder-repairs/`.
    /// `None` refuses every builder repair.
    pub state_root: Option<&'a Path>,
    pub command: &'a str,
    pub recorder: Option<Recorder>,
}
/// Report is atomically rewritten after each check, including the failed check.
/// Inspection writes only diagnostic scratch, never an attempt, lease or service resource.
pub fn run_checks(w: &World, req: &Request<'_>) -> Step<PreflightReport> {
    private_dir(req.dir)?;
    // A diagnostic lock is used only for exercised operations. Inspect never
    // creates one. OS ownership releases it on crash; no stale PID unlock rule.
    let _exercise_lock = if req.mode.exercises() {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(req.dir.join("exercise.lock"))
            .map_err(anyhow::Error::from)?;
        lock.try_lock().map_err(|e| {
            Stop::new(
                "state-corrupt",
                format!("another exercise owns {}: {e}", req.dir.display()),
            )
        })?;
        Some(lock)
    } else {
        None
    };
    if req.dir.join("report.json").exists() {
        let history = req.dir.join("reports");
        private_dir(&history)?;
        std::fs::copy(
            req.dir.join("report.json"),
            history.join(format!("{}.json", exercise::unique())),
        )
        .map_err(anyhow::Error::from)?;
    }
    let mut report = PreflightReport {
        schema: REPORT_SCHEMA,
        mode: req.mode,
        version: req.version.into(),
        commit: req.commit.into(),
        plan_sha256: req.plan_sha256.into(),
        selection_sha256: req.scope.selection.sha256.clone(),
        linux_host: req.scope.linux_host.map(str::to_owned),
        started: w.clock.now(),
        finished: None,
        checks: Vec::new(),
    };
    write_json(&req.dir.join("report.json"), &report)?;
    for spec in catalog::select(&req.scope, req.mode) {
        let started = w.clock.now();
        let clock = Instant::now();
        let span = req.recorder.as_ref().map(|r| {
            let mut input =
                EventInput::interval("preflight", "preflight.check", Default::default())
                    .datum("id", spec.id);
            input.parent_span_id = r
                .open_span("admission")
                .or_else(|| r.open_span("resume.recheck"));
            r.begin(started, input)
        });
        let mut c = CheckRecord {
            schema: REPORT_SCHEMA,
            id: spec.id.into(),
            host: spec.host.clone(),
            identity: BTreeMap::from([(
                "selection_sha256".into(),
                req.scope.selection.sha256.clone(),
            )]),
            how: How::Inspected,
            deadline_seconds: spec.budget.operation,
            cleanup_deadline_seconds: spec.budget.cleanup,
            started,
            elapsed_ms: 0,
            outcome: CheckOutcome::Passed,
            code: None,
            original_error: None,
            repair: None,
            ownership: None,
            cleanup: Cleanup::NotNeeded,
            proves: "inspected prerequisites for the selected unfinished obligation".into(),
            does_not_prove:
                "exact-new-asset native/SBX obligations, future hosted capacity or publication"
                    .into(),
        };
        // Readiness cache (section 2.5): Admission reads; every exercising mode refreshes;
        // Inspect neither reads nor writes. A retained, unreconciled intent is
        // never cached away: the check runs and reconciles first.
        let cache_key = req
            .cache
            .filter(|_| req.mode.exercises())
            .filter(|_| {
                // The current SBX probe establishes login, but exposes no stable
                // authenticated service account identity. Never reuse a builder
                // operation across an unidentifiable account switch.
                !w.production
                    || !spec.id.ends_with("sbx.kit-build")
                    || report.checks.iter().any(|c| {
                        c.id.ends_with("sbx.identity")
                            && c.host == spec.host
                            && c.identity
                                .get("service_identity")
                                .is_some_and(|s| !s.is_empty())
                    })
            })
            .and_then(|_| cache_key(req, &spec, &report.checks));
        let retained = {
            let d = req.dir.join(spec.id);
            d.join("intent.json").exists() && !d.join("done.json").exists()
        };
        let hit = match (req.mode, req.cache, &cache_key) {
            (Mode::Admission, Some(path), Some(key)) if !retained => {
                cache::lookup(path, key, w.clock.now())
            }
            _ => None,
        };
        let result = if let Some(hit) = &hit {
            c.how = How::ExercisedCached {
                observed: hit.observed,
                expires: hit.expires(),
                key_sha256: hit.key_sha256.clone(),
            };
            c.proves = format!(
                "the same exercise passed for this exact host/account/CLI/selection identity at {} (cached until {}); environment readiness only, never candidate evidence",
                hit.observed, hit.expires()
            );
            c.does_not_prove = format!(
                "{}; exact-new-asset native/SBX obligations or publication",
                hit.does_not_prove
            );
            c.identity
                .insert("cached_record_sha256".into(), hit.record_sha256.clone());
            w.interrupted()
        } else {
            w.interrupted()
                .and_then(|_| run_one(w, req, &spec, &report.checks, &mut c))
        };
        if let (Some(path), true) = (req.cache, req.mode.exercises()) {
            match &result {
                Ok(())
                    if c.how == How::Exercised
                        && !matches!(c.cleanup, Cleanup::Unverified { .. }) =>
                {
                    if let Some(key) = &cache_key {
                        if let Some((ttl, _)) = cache::policy(spec.id) {
                            // A cache write failure only loses reuse; never a pass/fail input.
                            let mut stored = c.clone();
                            stored.outcome = CheckOutcome::Passed;
                            let _ = cache::store(path, key, &stored, ttl, w.clock.now());
                        }
                    }
                }
                Ok(()) if !matches!(c.cleanup, Cleanup::Unverified { .. }) => {}
                _ => {
                    let _ = cache::invalidate_host(path, &spec.host);
                }
            }
        }
        c.elapsed_ms = clock.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        if let Err(e) = &result {
            c.original_error.get_or_insert_with(|| safe(&e.message));
        }
        let mut result = result;
        if let Cleanup::Unverified { detail } = &c.cleanup {
            // A successful operation or interrupt never hides an uncertain resource.
            result = Err(Stop::new("preflight-cleanup-unverified", detail.clone()));
        }
        if let Err(s) = &result {
            c.outcome = match s.kind {
                Kind::Failed => CheckOutcome::Failed,
                Kind::Blocked => CheckOutcome::Blocked,
                _ => CheckOutcome::Interrupted,
            };
            c.code = Some(s.code.clone());
            if c.original_error.is_none() {
                c.original_error = Some(safe(&s.message));
            }
        }
        c.identity
            .retain(|k, v| safe(k) != "[redacted]" && safe(v) != "[redacted]");
        for v in c.identity.values_mut() {
            *v = safe(v);
        }
        if let Some(e) = &mut c.original_error {
            *e = safe(e);
        }
        if let Cleanup::Unverified { detail } = &mut c.cleanup {
            *detail = safe(detail);
        }
        if let (Some(r), Some(span)) = (&req.recorder, &span) {
            r.end(
                w.clock.now(),
                span,
                match &result {
                    Ok(_) => Outcome::Succeeded,
                    Err(e) => crate::release::timing::lifecycle::outcome_of(e.kind),
                },
                serde_json::Map::from_iter([
                    ("id".into(), spec.id.into()),
                    (
                        "how".into(),
                        serde_json::to_value(&c.how).unwrap_or_default(),
                    ),
                    (
                        "outcome".into(),
                        serde_json::to_value(c.outcome).unwrap_or_default(),
                    ),
                    ("cached".into(), hit.is_some().into()),
                ]),
            );
        }
        let how = match &c.how {
            How::Inspected => "inspected".into(),
            How::Exercised => "exercised".into(),
            How::ExercisedCached { .. } => "exercised (cached)".into(),
            How::NotExercised { reason } => format!("NOT EXERCISED: {reason}"),
        };
        println!(
            "preflight: {} on {}: {:?}; {}",
            c.id,
            safe(c.host.label()),
            c.outcome,
            how
        );
        report.checks.push(c);
        if result.is_err() {
            report.finished = Some(w.clock.now());
        }
        write_json(&req.dir.join("report.json"), &report)?;
        result.map_err(|s| Stop {
            message: format!(
                "{} on {}: {} (report {})",
                spec.id,
                safe(spec.host.label()),
                safe(&s.message),
                req.dir.join("report.json").display()
            ),
            remedy: format!("{}; then: {}", safe(&s.remedy), req.command),
            ..s
        })?;
    }
    report.finished = Some(w.clock.now());
    write_json(&req.dir.join("report.json"), &report)?;
    Ok(report)
}
fn target(spec: &CheckSpec) -> Target {
    match &spec.host.destination {
        Some(destination) => Target::Ssh {
            destination: destination.clone(),
        },
        None => Target::Local,
    }
}
fn consume(w: &World, c: &mut CheckRecord, out: ExerciseOutcome) -> Step {
    c.identity.extend(out.identity);
    c.ownership = out.ownership;
    c.cleanup = out.cleanup;
    if let Some(reason) = out.not_exercised {
        c.how = How::NotExercised { reason };
        c.outcome = CheckOutcome::Blocked;
        return out.result.and(Err(Stop::new(
            "pin-pending",
            "required environment exercise has no verified diagnostic input; qualify and cache the reviewed predecessor on this host/account",
        )));
    } else if out.result.is_err() && c.cleanup == Cleanup::NotNeeded {
        c.how = How::NotExercised {
            reason: "operation stopped before allocation".into(),
        };
    } else {
        c.how = How::Exercised;
        c.proves = match c.id.as_str() {
            "linux.kvm.access" => "KVM access, private scratch write/readback and cached pinned predecessor execution when present; does not boot a VM",
            "mac.apple.lifecycle" => "owned Apple container create/start/exec/remove for the selected account",
            _ => "environment readiness using diagnostic inputs; no candidate evidence",
        }.into();
    }
    if w.production && c.identity.get("modelled").is_some_and(|s| s == "true") {
        return Err(Stop::new(
            "state-corrupt",
            "modelled exercise cannot admit a production release",
        ));
    }
    out.result
}
/// The pinned predecessor for this SBX obligation's triple (the diagnostic
/// input of the kit-build exercise). Never the candidate.
fn kit_input(r: &Request<'_>, s: &CheckSpec) -> Step<KitInput> {
    let p = r
        .scope
        .plan
        .sbx_smoke
        .iter()
        .find(|p| Some(&p.id) == s.sbx.as_ref())
        .ok_or_else(|| Stop::new("manifest-stale", "selected SBX obligation absent from plan"))?;
    let want = format!("previous-release:{}", p.triple);
    let sha = r
        .scope
        .plan
        .native
        .iter()
        .flat_map(|n| n.downloads())
        .find(|d| d.id == want)
        .map(|d| d.sha256)
        .filter(|s| crate::release::util::is_sha256(s));
    Ok(KitInput {
        local: (s.host.destination.is_none())
            .then(|| sha.as_ref().map(|s| r.fixture_cache.join(s)))
            .flatten(),
        sha256: sha,
        agent: p.ready_agent.clone(),
    })
}
/// The diagnostic input a reusable exercise ran with: part of its cache key.
fn diagnostic_input(r: &Request<'_>, s: &CheckSpec) -> Option<String> {
    let native = s.native.as_deref().and_then(|id| r.scope.plan.native(id));
    match s.id {
        "mac.sbx.kit-build" | "linux.sbx.kit-build" => kit_input(r, s).ok()?.sha256,
        "linux.kvm.access" => native?
            .downloads()
            .into_iter()
            .find(|d| d.id.starts_with("previous-release:"))
            .map(|d| d.sha256),
        "mac.apple.lifecycle" => native?
            .downloads()
            .into_iter()
            .find(|d| !d.id.starts_with("previous-release:"))
            .map(|d| d.sha256),
        _ => None,
    }
}
fn cache_key(r: &Request<'_>, s: &CheckSpec, prior: &[CheckRecord]) -> Option<cache::CacheKey> {
    let capabilities = s.native.iter().chain(s.sbx.iter()).cloned().collect();
    cache::key_for(
        s.id,
        &s.host,
        prior,
        &r.scope.selection.sha256,
        capabilities,
        diagnostic_input(r, s).as_deref(),
    )
}
fn run_one(
    w: &World,
    r: &Request<'_>,
    s: &CheckSpec,
    prior: &[CheckRecord],
    c: &mut CheckRecord,
) -> Step {
    let real = RealOps {
        ssh: w
            .sbx_transport
            .as_ref()
            .map(|t| t.ssh.clone())
            .unwrap_or_else(|| "ssh".into()),
        remote_tmp: w
            .sbx_transport
            .as_ref()
            .map(|t| t.remote_tmp.clone())
            .unwrap_or_else(|| crate::release::runtime_smoke::sbx::REMOTE_TMP.into()),
    };
    let model = super::fake::ModelledOps;
    let ops: &dyn ExerciseOps =
        w.hosts
            .exercise()
            .unwrap_or(if w.production { &real } else { &model });
    let dir = r.dir.join(s.id);
    let req = ExerciseReq {
        dir: &dir,
        deadline: Duration::from_secs(s.budget.operation),
        cleanup_deadline: Duration::from_secs(s.budget.cleanup),
        interrupted: &w.interrupted,
    };
    if s.operation() && !r.mode.exercises() {
        c.how = How::NotExercised {
            reason: "read-only inspection; run with EXERCISE=1".into(),
        };
        c.outcome = CheckOutcome::Skipped;
        c.proves = "operation not exercised".into();
        return Ok(());
    }
    if s.operation() {
        c.how = How::NotExercised {
            reason: "operation prerequisites not yet established".into(),
        };
    }
    if s.operation()
        && s.id != "linux.sbx.oci-export"
        && dir.join("intent.json").exists()
        && !dir.join("done.json").exists()
    {
        c.cleanup = ops.reconcile(&dir.join("intent.json"), req.cleanup_deadline);
        if let Cleanup::Unverified { detail } = &c.cleanup {
            return Err(Stop::new("preflight-cleanup-unverified", detail.clone()));
        }
        write_json(
            &dir.join("done.json"),
            &serde_json::json!({"cleanup_verified":true}),
        )?;
    }
    // Never overwrite a previous uncertain intent; successful prior attempts live
    // in their own check-history directory, retaining original operation errors.
    if s.operation() && dir.join("done.json").exists() {
        let history = r
            .dir
            .join(format!("{}.previous-{}", s.id, exercise::unique()));
        std::fs::rename(&dir, history).map_err(anyhow::Error::from)?;
    }
    match s.id {
        "controller.tools" => super::tools(
            w,
            r.scope
                .remaining
                .natives
                .iter()
                .any(|id| r.scope.plan.native(id).is_some_and(|n| n.host == "ssh"))
                || r.scope.selection.hosts.iter().any(|h| {
                    h.host == "ssh"
                        && !r.scope.sbx_records.get(&h.id).is_some_and(|record| {
                            matches!(record.outcome.as_str(), "passed" | "failed")
                        })
                }),
        ),
        "github.workflows" => {
            for wf in [&r.scope.plan.ci.workflow, &r.scope.plan.release_workflow] {
                if !w.forge.workflow_active(wf)? {
                    return Err(Stop::new(
                        "workflow-missing",
                        format!("{wf} is not active on {}", r.repo.default_branch),
                    ));
                }
            }
            crate::release::workflows::closure(&r.source_dir.join(".github/workflows"))
        }
        "github.publication-policy" => {
            let rules = w.forge.blocking_rules(&r.repo.default_branch, r.version)?;
            if let Some(rule) = rules.first() {
                return Err(Stop::new(
                    "publication-policy-denied",
                    format!("{rule} would stop this login from landing or tagging"),
                ));
            }
            Ok(())
        }
        "source.kit-manifest" => {
            r.scope.plan.validate()?;
            crate::release::runtime_smoke::selection_in_plan(
                r.scope.plan,
                r.scope.selection,
                r.commit,
            )
        }
        "github.runner-capacity" => {
            let note = w.forge.runner_capacity().unwrap_or_else(|e| {
                format!(
                    "advisory inventory unavailable ({}); does not block",
                    e.code
                )
            });
            println!("advisory: {}", safe(&note));
            c.proves = safe(&note);
            Ok(())
        }
        "source.fixture-configs" => {
            if r.mode == Mode::Admission {
                c.how = How::NotExercised { reason: "source resolver compilation exceeded the 30 s admission cost threshold; registered component-data in local/PR and advisory main, plus hosted exact-asset fixture entrypoints, retain coverage; doctor EXERCISE=1 runs this source check explicitly".into() };
                c.outcome = CheckOutcome::Skipped;
                c.proves = "no source resolver execution claimed; exact-asset fixture entrypoints remain required before publication".into();
                return Ok(());
            }
            c.how = How::Exercised;
            c.proves = "native fixture configuration shape through the production resolver at source commit".into();
            if !w.production {
                c.identity.insert("modelled".into(), "true".into());
            }
            fixtures::check(w, r.source_dir, r.commit, &dir, req.deadline)
        }
        "mac.host" | "linux.host" => {
            let host = if s.id == "mac.host" { "local" } else { "ssh" };
            for id in &r.scope.remaining.natives {
                let n = r.scope.plan.native(id).ok_or_else(|| {
                    Stop::new("manifest-stale", "unfinished native absent from plan")
                })?;
                if n.host != host {
                    continue;
                }
                w.hosts.host(n, r.scope.linux_host)?.probe(n)?;
                if host == "local" {
                    crate::release::native::fetch_downloads(w.forge.as_ref(), r.fixture_cache, n)?;
                }
            }
            // Boot identity binds cached KVM readiness to this boot (section 2.5).
            if host == "ssh" && w.production {
                if let Some(dest) = s.host.destination.as_deref() {
                    c.identity.extend(real.linux_boot(dest, &req)?);
                }
            }
            Ok(())
        }
        "mac.apple.service" => {
            if w.production {
                c.identity.extend(real.apple_service(&req)?);
            }
            Ok(())
        }
        "linux.docker.engine" => {
            let n = r.scope.plan.native(s.native.as_deref().unwrap()).unwrap();
            w.hosts.host(n, r.scope.linux_host)?.probe(n)?;
            if w.production {
                c.identity.extend(
                    real.docker_engine(
                        s.host.destination.as_deref().ok_or_else(|| {
                            Stop::new("linux-host-missing", "Docker host missing")
                        })?,
                        &req,
                    )?,
                );
            }
            Ok(())
        }
        "mac.sbx.identity" | "linux.sbx.identity" => {
            let p = r
                .scope
                .plan
                .sbx_smoke
                .iter()
                .find(|p| Some(&p.id) == s.sbx.as_ref())
                .ok_or_else(|| {
                    Stop::new("manifest-stale", "selected SBX obligation absent from plan")
                })?;
            let ident = w.hosts.sbx_smoke_probe(&target(s), &p.min_cli_version)?;
            c.identity.extend([
                ("cli_path".into(), ident.path),
                ("cli_version".into(), ident.version),
                ("cli_sha256".into(), ident.sha256),
            ]);
            Ok(())
        }
        "linux.sbx.oci-export" => {
            c.how = How::Exercised;
            c.proves = "tiny OCI export using the selected account's existing Buildx builder; not SBX internal exporter or candidate readiness".into();
            let export_span = r.recorder.as_ref().map(|rec| {
                let mut e =
                    EventInput::interval("admission", "admission.sbx-export", Default::default())
                        .datum("obligation", s.sbx.clone().unwrap_or_default());
                e.parent_span_id = rec.open_span("admission");
                rec.begin(w.clock.now(), e)
            });
            let admitted = w.sbx_smoke_admit(&target(s), &dir);
            if let (Some(rec), Some(span)) = (&r.recorder, &export_span) {
                rec.end(
                    w.clock.now(),
                    span,
                    match &admitted {
                        Ok(_) => Outcome::Succeeded,
                        Err(e) => crate::release::timing::lifecycle::outcome_of(e.kind),
                    },
                    Default::default(),
                );
            }
            c.ownership = dir.join("intent.json").exists().then(|| Ownership {
                intent: format!("{}/intent.json", s.id),
                resources: vec!["see retained OCI admission intent".into()],
                pids: exercise::process_pids(&dir),
            });
            match admitted {
                Ok(a) => {
                    c.identity.insert("probe_sha256".into(), a.probe_sha256);
                    c.identity.insert("modelled".into(), a.modelled.to_string());
                    c.cleanup = if a.cleanup_verified {
                        Cleanup::Verified
                    } else {
                        Cleanup::Unverified {
                            detail: "OCI cleanup not verified".into(),
                        }
                    };
                    if w.production && a.modelled {
                        return Err(Stop::new(
                            "state-corrupt",
                            "modelled OCI export cannot admit production",
                        ));
                    }
                    Ok(())
                }
                Err(e) => {
                    c.original_error = Some(e.message.clone());
                    // Existing admission reconciles internally; independently reconcile
                    // again to retain explicit cleanup status even on its error path.
                    c.cleanup = if dir.join("intent.json").exists() {
                        crate::release::runtime_smoke::sbx::reconcile_admission(&dir, &real.ssh)
                            .map(|_| Cleanup::Verified)
                            .unwrap_or_else(|e| Cleanup::Unverified {
                                detail: e.to_string(),
                            })
                    } else {
                        Cleanup::NotNeeded
                    };
                    Err(e)
                }
            }
        }
        "mac.apple.lifecycle" => {
            let n = r.scope.plan.native(s.native.as_deref().unwrap()).unwrap();
            let image = n
                .downloads()
                .into_iter()
                .find(|d| !d.id.starts_with("previous-release:"))
                .ok_or_else(|| Stop::new("pin-pending", "Apple fixture absent"))?;
            let path = r.fixture_cache.join(&image.sha256);
            if w.production && crate::release::util::sha256_file(&path)? != image.sha256 {
                return Err(Stop::new("pin-unreachable", "Apple fixture digest differs"));
            }
            consume(w, c, ops.apple_lifecycle(&path, &req))
        }
        "linux.kvm.access" => {
            let destination = s
                .host
                .destination
                .as_deref()
                .ok_or_else(|| Stop::new("linux-host-missing", "Linux host missing"))?;
            let predecessor = r
                .scope
                .plan
                .native(s.native.as_deref().unwrap())
                .and_then(|n| {
                    n.downloads()
                        .into_iter()
                        .find(|d| d.id.starts_with("previous-release:"))
                });
            consume(
                w,
                c,
                ops.linux_access(
                    destination,
                    predecessor.as_ref().map(|d| d.sha256.as_str()),
                    &req,
                ),
            )
        }
        "mac.sbx.kit-build" | "linux.sbx.kit-build" => {
            let input = kit_input(r, s)?;
            if input.sha256.is_none() {
                c.how = How::NotExercised {
                    reason: "no verified diagnostic input".into(),
                };
                c.outcome = CheckOutcome::Blocked;
                c.proves =
                    "kit builder not exercised: the plan pins no predecessor for this triple"
                        .into();
                return Err(Stop::new("pin-pending", "selected kit builder requires a reviewed diagnostic predecessor for this target before dispatch"));
            }
            let t = target(s);
            let first = consume(w, c, ops.sbx_kit_build(&t, &input, &req));
            let Err(original) = first else {
                return Ok(());
            };
            if original.code != "sbx-builder-storage" {
                return Err(original);
            }
            c.original_error = Some(safe(&original.message));
            let host = safe(s.host.label());
            let account = s
                .host
                .account
                .clone()
                .unwrap_or_else(|| "this account".into());
            let manual = format!(
                "operator remedy on {host} as {account}: stop only the SBX kit builder ({}), never delete its cache or volume",
                crate::sbx_validation::release::kit_build::builder::NAME
            );
            // The first attempt's verified evidence moves aside; the single retry
            // gets a fresh owned directory with the normal reconcile rules.
            if dir.exists() && dir.join("done.json").exists() {
                let aside = r
                    .dir
                    .join(format!("{}.original-{}", s.id, exercise::unique()));
                std::fs::rename(&dir, aside).map_err(anyhow::Error::from)?;
            }
            let identity_id = if s.id.starts_with("mac.") {
                "mac.sbx.identity"
            } else {
                "linux.sbx.identity"
            };
            let identity = prior
                .iter()
                .rev()
                .find(|p| {
                    p.id == identity_id
                        && p.outcome == CheckOutcome::Passed
                        && p.host.destination == s.host.destination
                })
                .and_then(|p| {
                    Some((
                        p.identity.get("cli_sha256")?.clone(),
                        p.identity.get("cli_version")?.clone(),
                    ))
                });
            let input_repair = super::repair::RepairInput {
                mode: r.mode,
                state_root: r.state_root,
                host: &s.host,
                identity,
                owned: c
                    .ownership
                    .as_ref()
                    .map(|o| o.resources.iter().cloned().collect())
                    .unwrap_or_default(),
                now: w.clock.now(),
            };
            let mut retry = || ops.sbx_kit_build(&t, &input, &req);
            let repair_span = r.recorder.as_ref().map(|rec| {
                let mut e =
                    EventInput::interval("preflight", "preflight.repair", Default::default())
                        .datum("id", s.id);
                e.parent_span_id = rec.open_span("preflight.check");
                rec.begin(w.clock.now(), e)
            });
            let repaired =
                super::repair::repair_builder(ops, &t, c, &req, &input_repair, &mut retry);
            if let (Some(rec), Some(span)) = (&r.recorder, &repair_span) {
                let data = repaired.as_ref().map(|o| serde_json::json!({"action":o.record.action,"attempted":o.record.attempted,"result":o.record.result,"refused":o.record.refused})).unwrap_or_default();
                rec.end(
                    w.clock.now(),
                    span,
                    if repaired
                        .as_ref()
                        .is_some_and(|o| o.record.result == "restored")
                    {
                        Outcome::Succeeded
                    } else {
                        Outcome::Blocked
                    },
                    data.as_object().cloned().unwrap_or_default(),
                );
            }
            let Some(outcome) = repaired else {
                return Err(original);
            };
            let record = outcome.record.clone();
            c.repair = Some(record.clone());
            match outcome.retry {
                Some(out) => match consume(w, c, out) {
                    Ok(()) => Ok(()),
                    Err(e) if e.code == "sbx-builder-storage" => Err(Stop::new(
                        "sbx-builder-storage",
                        format!(
                            "still failing after one builder restart (no further automatic repair): {}; {manual}",
                            e.message
                        ),
                    )),
                    Err(e) => Err(e),
                },
                None if outcome.busy => Err(Stop::new(
                    "sbx-builder-busy",
                    format!(
                        "builder repair refused: {}; nothing was stopped",
                        record.refused.unwrap_or_default()
                    ),
                )),
                None => Err(Stop::new(
                    "sbx-builder-storage",
                    format!(
                        "{}; repair {}{}; {manual}",
                        original.message,
                        record.result,
                        record
                            .refused
                            .map(|r| format!(" ({r})"))
                            .unwrap_or_default()
                    ),
                )),
            }
        }
        _ => Err(Stop::new("state-corrupt", "unknown preflight check")),
    }
}

/// Before archiving an attempt, reconcile every retained admission intent,
/// including operations no longer selected by the successor generation.
pub(crate) fn reconcile_all(w: &World, dir: &Path) -> Step {
    if !dir.exists() {
        return Ok(());
    }
    let real = RealOps::default();
    let model = super::fake::ModelledOps;
    let ops = w
        .hosts
        .exercise()
        .unwrap_or(if w.production { &real } else { &model });
    for entry in std::fs::read_dir(dir).map_err(anyhow::Error::from)? {
        let entry = entry.map_err(anyhow::Error::from)?;
        let path = entry.path();
        if !path.join("intent.json").exists() || path.join("done.json").exists() {
            continue;
        }
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("linux.sbx.oci-export")
        {
            if let Some(t) = &w.sbx_transport {
                crate::release::runtime_smoke::sbx::reconcile_admission(&path, &t.ssh).map_err(
                    |e| {
                        Stop::new(
                            "preflight-cleanup-unverified",
                            format!("{}: {e:#}", path.display()),
                        )
                    },
                )?;
            }
        } else if let Cleanup::Unverified { detail } =
            ops.reconcile(&path.join("intent.json"), Duration::from_secs(120))
        {
            return Err(Stop::new("preflight-cleanup-unverified", detail));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::{
        forge_dir,
        plan::Plan,
        preflight::{fake::ScriptedHosts, Remaining},
    };
    use awman_test_support::{TestCase, TestSandbox};
    use std::sync::{atomic::AtomicBool, Arc};

    fn sandbox() -> TestSandbox {
        TestSandbox::for_test(TestCase::component("release::preflight::runner"))
    }
    fn seeded(s: &TestSandbox) -> World {
        let p: serde_json::Value =
            serde_json::from_slice(&crate::release::plan::tests::fixture_bytes()).unwrap();
        forge_dir::seed(s.root(), "v0.15.0", p);
        let mut w = forge_dir::world(s.root(), Arc::new(AtomicBool::new(false)));
        w.hosts = Box::new(ScriptedHosts::new(w.hosts, s.root()));
        w
    }
    fn run(w: &World, root: &Path, mode: Mode, natives: bool) -> Step<PreflightReport> {
        run_with(w, root, mode, natives, None, None)
    }
    fn run_with(
        w: &World,
        root: &Path,
        mode: Mode,
        natives: bool,
        cache: Option<&Path>,
        state_root: Option<&Path>,
    ) -> Step<PreflightReport> {
        run_with_dispatch(w, root, mode, natives, cache, state_root, false)
    }
    fn run_with_dispatch(
        w: &World,
        root: &Path,
        mode: Mode,
        natives: bool,
        cache: Option<&Path>,
        state_root: Option<&Path>,
        dispatch: bool,
    ) -> Step<PreflightReport> {
        let p = Plan::parse(&w.tools.release_plan(root).unwrap()).unwrap().0;
        let repo = w.forge.repo().unwrap();
        let selection = crate::release::runtime_smoke::selection(Some("build@selected")).unwrap();
        let records = BTreeMap::new();
        let remain = Remaining {
            phases: if dispatch {
                ["dispatch", "verify"].into()
            } else {
                ["verify"].into()
            },
            natives: if natives {
                p.native.iter().map(|n| n.id.as_str()).collect()
            } else {
                vec![]
            },
        };
        let src = root.join("src");
        run_checks(
            w,
            &Request {
                mode,
                repo: &repo,
                scope: Scope {
                    plan: &p,
                    remaining: &remain,
                    selection: &selection,
                    sbx_records: &records,
                    linux_host: Some("build@selected"),
                    rehearsal: true,
                },
                version: "v0.15.0",
                commit: "commit",
                plan_sha256: "plan",
                source_dir: &src,
                fixture_cache: &root.join("fixtures"),
                dir: &root.join("preflight"),
                cache,
                state_root,
                command: "make release VERSION=v0.15.0 LINUX_HOST=build@selected",
                recorder: None,
            },
        )
    }
    fn report(s: &TestSandbox) -> PreflightReport {
        crate::release::util::read_json(&s.root().join("preflight/report.json")).unwrap()
    }
    #[test]
    fn a_missing_selected_diagnostic_pin_blocks_exercise_and_admission() {
        for mode in [Mode::Exercise, Mode::Admission] {
            let s = sandbox();
            let w = seeded(&s);
            let path = s.root().join("world.json");
            // Edit the normal fault-world plan, not the controller's selection.
            let mut state: serde_json::Value = crate::release::util::read_json(&path).unwrap();
            for n in state["plans"]["default"]["native"].as_array_mut().unwrap() {
                if n["host"] == "ssh" {
                    n["previous_release"] = serde_json::Value::Null;
                }
            }
            write_json(&path, &state).unwrap();
            let e = run(&w, s.root(), mode, false).unwrap_err();
            assert_eq!(e.code, "pin-pending");
            assert!(e.message.contains("linux.sbx.kit-build"));
            assert_eq!(
                report(&s).checks.last().unwrap().outcome,
                CheckOutcome::Blocked
            );
            s.finish();
        }
    }
    #[test]
    fn inspect_never_allocates_or_calls_export_and_labels_unexercised_operations() {
        let s = sandbox();
        let w = seeded(&s);
        // An export fault must remain unobserved in read-only mode.
        std::fs::write(
            s.root().join("preflight.json"),
            r#"{"linux.sbx.oci-export":{"outcome":"blocked"}}"#,
        )
        .unwrap();
        let r = run(&w, s.root(), Mode::Inspect, true).unwrap();
        assert!(r
            .checks
            .iter()
            .any(|c| matches!(c.how, How::NotExercised { .. })));
        for c in &r.checks {
            assert!(c.ownership.is_none());
            assert_eq!(c.cleanup, Cleanup::NotNeeded);
        }
        assert!(!s.root().join("preflight/mac.apple.lifecycle").exists());
        assert!(!s.root().join("preflight/linux.sbx.oci-export").exists());
        assert!(!s.root().join("journal.json").exists());
        assert!(!s.root().join("owner-id").exists());
        assert!(r.summary().contains("0 exercised"));
        s.finish();
    }
    #[test]
    fn exercise_owns_resources_and_verifies_cleanup_without_candidate_evidence() {
        let s = sandbox();
        let w = seeded(&s);
        let r = run(&w, s.root(), Mode::Exercise, true).unwrap();
        for c in r
            .checks
            .iter()
            .filter(|c| c.how == How::Exercised && c.id != "linux.sbx.oci-export")
        {
            assert!(c.ownership.is_some(), "{}", c.id);
            assert_eq!(c.cleanup, Cleanup::Verified);
            assert!(s
                .root()
                .join(format!("preflight/{}/done.json", c.id))
                .exists());
            assert!(!s
                .root()
                .join(format!("preflight/{}/allocated", c.id))
                .exists());
            assert!(c.does_not_prove.contains("exact-new-asset"));
        }
        s.finish();
    }
    #[test]
    fn unsupported_export_and_absent_login_name_the_exact_selected_host_before_dispatch() {
        for (id, code) in [
            ("linux.sbx.oci-export", "sbx-oci-export-unsupported"),
            ("linux.sbx.identity", "sbx-not-signed-in"),
        ] {
            let s = sandbox();
            let w = seeded(&s);
            crate::release::util::write_json(
                &s.root().join("preflight.json"),
                &serde_json::json!({id:{"outcome":"blocked","code":code}}),
            )
            .unwrap();
            let e = run(&w, s.root(), Mode::Exercise, false).unwrap_err();
            assert_eq!(e.code, code);
            assert!(e.message.contains(id));
            assert!(e.message.contains("build@selected"));
            assert_eq!(
                report(&s).checks.last().unwrap().outcome,
                CheckOutcome::Blocked
            );
            assert!(!s.root().join("journal.json").exists());
            s.finish();
        }
    }
    #[test]
    fn interruption_before_or_after_allocation_has_truthful_cleanup() {
        for (fault, expected) in [
            ("interrupt-before", Cleanup::NotNeeded),
            ("interrupt-after", Cleanup::Verified),
        ] {
            let s = sandbox();
            let w = seeded(&s);
            crate::release::util::write_json(
                &s.root().join("preflight.json"),
                &serde_json::json!({"mac.sbx.kit-build":{"outcome":fault}}),
            )
            .unwrap();
            assert_eq!(
                run(&w, s.root(), Mode::Exercise, false).unwrap_err().code,
                "interrupted"
            );
            let r = report(&s);
            let last = r.checks.last().unwrap();
            assert_eq!(last.cleanup, expected);
            assert_eq!(last.outcome, CheckOutcome::Interrupted);
            assert!(!s
                .root()
                .join("preflight/mac.sbx.kit-build/allocated")
                .exists());
            s.finish();
        }
    }
    #[test]
    fn uncertain_cleanup_retains_intent_and_blocks_a_second_allocation() {
        let s = sandbox();
        let w = seeded(&s);
        crate::release::util::write_json(
            &s.root().join("preflight.json"),
            &serde_json::json!({"mac.sbx.kit-build":{"outcome":"cleanup-unverified"}}),
        )
        .unwrap();
        assert_eq!(
            run(&w, s.root(), Mode::Exercise, false).unwrap_err().code,
            "preflight-cleanup-unverified"
        );
        let path = s.root().join("preflight/mac.sbx.kit-build/intent.json");
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            run(&w, s.root(), Mode::Exercise, false).unwrap_err().code,
            "preflight-cleanup-unverified"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!path.with_file_name("done.json").exists());
        s.finish();
    }
    #[test]
    fn production_refuses_modelled_exercise() {
        let mut c = CheckRecord {
            schema: 1,
            id: "test".into(),
            host: HostRef {
                role: "mac".into(),
                destination: None,
                account: None,
            },
            identity: BTreeMap::new(),
            how: How::Inspected,
            deadline_seconds: 1,
            cleanup_deadline_seconds: 1,
            started: awman_time::Utc::now(),
            elapsed_ms: 0,
            outcome: CheckOutcome::Passed,
            code: None,
            original_error: None,
            repair: None,
            ownership: None,
            cleanup: Cleanup::NotNeeded,
            proves: String::new(),
            does_not_prove: String::new(),
        };
        let s = sandbox();
        let mut w = seeded(&s);
        w.production = true;
        let out = ExerciseOutcome {
            result: Ok(()),
            identity: BTreeMap::from([("modelled".into(), "true".into())]),
            ownership: None,
            cleanup: Cleanup::Verified,
            not_exercised: None,
        };
        assert_eq!(consume(&w, &mut c, out).unwrap_err().code, "state-corrupt");
        s.finish();
    }

    #[test]
    fn admission_omits_the_expensive_source_compile_without_claiming_it_ran() {
        let s = sandbox();
        let w = seeded(&s);
        let report =
            run_with_dispatch(&w, s.root(), Mode::Admission, false, None, None, true).unwrap();
        let c = report
            .checks
            .iter()
            .find(|c| c.id == "source.fixture-configs")
            .unwrap();
        assert_eq!(c.outcome, CheckOutcome::Skipped);
        assert!(
            matches!(&c.how, How::NotExercised { reason } if reason.contains("component-data") && reason.contains("30 s"))
        );
        let exercised =
            run_with_dispatch(&w, s.root(), Mode::Exercise, false, None, None, true).unwrap();
        assert_eq!(
            exercised
                .checks
                .iter()
                .find(|c| c.id == "source.fixture-configs")
                .unwrap()
                .how,
            How::Exercised
        );
        s.finish();
    }
    // ── Builder recovery (WI 0140 section 2.4) ──
    fn script(s: &TestSandbox, faults: serde_json::Value) {
        crate::release::util::write_json(&s.root().join("preflight.json"), &faults).unwrap();
    }
    fn calls(s: &TestSandbox, line: &str) -> usize {
        std::fs::read_to_string(s.root().join("preflight-calls.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| *l == line)
            .count()
    }
    fn kit(r: &PreflightReport) -> &CheckRecord {
        r.checks
            .iter()
            .find(|c| c.id == "mac.sbx.kit-build")
            .unwrap()
    }
    fn repair_run(s: &TestSandbox, w: &World, mode: Mode) -> Step<PreflightReport> {
        let state = s.root().join("state");
        run_with(w, s.root(), mode, false, None, Some(&state))
    }
    #[test]
    fn one_safe_builder_restart_restores_and_keeps_the_original_error() {
        let s = sandbox();
        let w = seeded(&s);
        script(
            &s,
            serde_json::json!({"mac.sbx.kit-build":{"outcome":"readonly-then-ok"}}),
        );
        let r = repair_run(&s, &w, Mode::ExerciseRepair).unwrap();
        let k = kit(&r);
        assert_eq!(k.outcome, CheckOutcome::Passed);
        assert_eq!(k.how, How::Exercised);
        assert!(k.original_error.as_deref().unwrap().contains("read-only"));
        let repair = k.repair.as_ref().unwrap();
        assert!(repair.attempted);
        assert_eq!(repair.result, "restored");
        assert_eq!(calls(&s, "restart mac.sbx.kit-build"), 1);
        assert_eq!(calls(&s, "kit-build mac.sbx.kit-build"), 2);
        // Two inspections bracket the stop; the evidence is retained.
        assert_eq!(calls(&s, "inspect mac.sbx.kit-build"), 2);
        assert!(s
            .root()
            .join("preflight/mac.sbx.kit-build.repair.json")
            .is_file());
        assert!(std::fs::read_dir(s.root().join("preflight"))
            .unwrap()
            .any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("mac.sbx.kit-build.original-")));
        s.finish();
    }
    #[test]
    fn a_continuing_storage_fault_restarts_once_then_blocks_and_is_not_repaired_again() {
        let s = sandbox();
        let w = seeded(&s);
        script(
            &s,
            serde_json::json!({"mac.sbx.kit-build":{"outcome":"readonly"}}),
        );
        let e = repair_run(&s, &w, Mode::ExerciseRepair).unwrap_err();
        assert_eq!(e.code, "sbx-builder-storage");
        assert!(e
            .message
            .contains("still failing after one builder restart"));
        assert_eq!(calls(&s, "restart mac.sbx.kit-build"), 1);
        assert_eq!(calls(&s, "kit-build mac.sbx.kit-build"), 2);
        let k = kit(&report(&s)).clone();
        assert_eq!(k.outcome, CheckOutcome::Blocked);
        assert_eq!(k.repair.unwrap().result, "still-failing");
        assert!(k.original_error.unwrap().contains("read-only"));
        // The 24 h history refuses a second automatic restart of the same builder.
        let e = repair_run(&s, &w, Mode::Admission).unwrap_err();
        assert_eq!(e.code, "sbx-builder-storage");
        assert_eq!(calls(&s, "restart mac.sbx.kit-build"), 1);
        let k = kit(&report(&s)).clone();
        assert!(!k.repair.as_ref().unwrap().attempted);
        assert!(k.repair.unwrap().refused.unwrap().contains("24 h"));
        s.finish();
    }
    #[test]
    fn an_unresolved_or_unreadable_repair_reservation_never_grants_another_restart() {
        let s = sandbox();
        let w = seeded(&s);
        script(
            &s,
            serde_json::json!({"mac.sbx.kit-build":{"outcome":"readonly-then-ok"}}),
        );
        repair_run(&s, &w, Mode::ExerciseRepair).unwrap();
        let history = std::fs::read_dir(s.root().join("state/builder-repairs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let entries: Vec<serde_json::Value> = crate::release::util::read_json(&history).unwrap();
        assert_eq!(
            entries[0]["result"], "pending",
            "reservation precedes the mutation result"
        );
        // Simulate losing the response/finish after the one remote mutation.
        write_json(&history, &vec![entries[0].clone()]).unwrap();
        script(
            &s,
            serde_json::json!({"mac.sbx.kit-build":{"outcome":"readonly"}}),
        );
        assert!(repair_run(&s, &w, Mode::Admission).is_err());
        assert_eq!(calls(&s, "restart mac.sbx.kit-build"), 1);
        assert!(kit(&report(&s))
            .repair
            .as_ref()
            .unwrap()
            .refused
            .as_ref()
            .unwrap()
            .contains("pending"));
        std::fs::write(&history, b"{truncated").unwrap();
        assert!(repair_run(&s, &w, Mode::Admission).is_err());
        assert_eq!(calls(&s, "restart mac.sbx.kit-build"), 1);
        assert!(kit(&report(&s))
            .repair
            .as_ref()
            .unwrap()
            .refused
            .as_ref()
            .unwrap()
            .contains("unreadable"));
        s.finish();
    }

    #[test]
    fn unsafe_or_unknown_builders_are_never_stopped() {
        for (builder, code, why) in [
            (
                serde_json::json!({"no_coordination":true}),
                "sbx-builder-storage",
                "coordination",
            ),
            (
                serde_json::json!({"active":["sbx-kit-builder"]}),
                "sbx-builder-busy",
                "busy",
            ),
            (
                serde_json::json!({"unknown_rows":1}),
                "sbx-builder-storage",
                "unknown state",
            ),
            (
                serde_json::json!({"unrelated":["someone-else"]}),
                "sbx-builder-storage",
                "unrelated sandbox",
            ),
            (
                serde_json::json!({"unidentifiable":true}),
                "sbx-builder-storage",
                "not identifiable",
            ),
            (
                serde_json::json!({"cli_sha256":"0".repeat(64)}),
                "sbx-builder-storage",
                "CLI identity",
            ),
            (
                serde_json::json!({"inspect_fails":true}),
                "sbx-builder-storage",
                "inspection failed",
            ),
            (
                serde_json::json!({"busy_on_second_inspect":true}),
                "sbx-builder-busy",
                "became busy",
            ),
        ] {
            let s = sandbox();
            let w = seeded(&s);
            script(
                &s,
                serde_json::json!({"mac.sbx.kit-build":{"outcome":"readonly-then-ok","builder":builder}}),
            );
            let e = repair_run(&s, &w, Mode::ExerciseRepair).unwrap_err();
            assert_eq!(e.code, code, "{why}");
            assert_eq!(calls(&s, "restart mac.sbx.kit-build"), 0, "{why}");
            assert_eq!(calls(&s, "kit-build mac.sbx.kit-build"), 1, "{why}");
            let k = kit(&report(&s)).clone();
            let repair = k.repair.unwrap();
            assert!(!repair.attempted, "{why}");
            assert!(repair.refused.unwrap().contains(why), "{why}");
            assert!(k.original_error.unwrap().contains("read-only"));
            s.finish();
        }
    }
    #[test]
    fn repair_needs_repair_mode_and_only_a_storage_signature() {
        // EXERCISE without REPAIR: refused before any inspection.
        let s = sandbox();
        let w = seeded(&s);
        script(
            &s,
            serde_json::json!({"mac.sbx.kit-build":{"outcome":"readonly-then-ok"}}),
        );
        let e = repair_run(&s, &w, Mode::Exercise).unwrap_err();
        assert_eq!(e.code, "sbx-builder-storage");
        assert_eq!(calls(&s, "inspect mac.sbx.kit-build"), 0);
        assert_eq!(calls(&s, "restart mac.sbx.kit-build"), 0);
        assert!(kit(&report(&s))
            .repair
            .as_ref()
            .unwrap()
            .refused
            .as_ref()
            .unwrap()
            .contains("REPAIR=1"));
        s.finish();
        // Any other failure is reported as is: no repair record, no retry.
        let s = sandbox();
        let w = seeded(&s);
        script(
            &s,
            serde_json::json!({"mac.sbx.kit-build":{"outcome":"failed","code":"sbx-smoke-blocked"}}),
        );
        assert_eq!(
            repair_run(&s, &w, Mode::Admission).unwrap_err().code,
            "sbx-smoke-blocked"
        );
        assert_eq!(calls(&s, "inspect mac.sbx.kit-build"), 0);
        assert_eq!(calls(&s, "kit-build mac.sbx.kit-build"), 1);
        assert!(kit(&report(&s)).repair.is_none());
        s.finish();
    }

    // ── Readiness cache (WI 0140 section 2.5) ──
    #[test]
    fn cached_readiness_is_reused_only_by_admission_and_never_becomes_evidence() {
        let s = sandbox();
        let w = seeded(&s);
        let cache_file = s.root().join("state/readiness-cache.json");
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        let admit =
            |w: &World| run_with(w, s.root(), Mode::Admission, false, Some(&cache_file), None);
        let first = admit(&w).unwrap();
        assert_eq!(kit(&first).how, How::Exercised);
        assert!(cache_file.is_file());
        let second = admit(&w).unwrap();
        assert!(matches!(kit(&second).how, How::ExercisedCached { .. }));
        assert!(kit(&second).does_not_prove.contains("exact-new-asset"));
        assert_eq!(calls(&s, "kit-build mac.sbx.kit-build"), 1);
        // Identity checks are never cached; they ran live both times.
        assert!(second
            .checks
            .iter()
            .any(|c| c.id == "mac.sbx.identity" && c.how == How::Inspected));
        // Doctor EXERCISE never reads the cache and refreshes it.
        run_with(&w, s.root(), Mode::Exercise, false, Some(&cache_file), None).unwrap();
        assert_eq!(calls(&s, "kit-build mac.sbx.kit-build"), 2);
        // A readiness hit never creates or satisfies native/SBX evidence.
        assert!(!s.root().join("journal.json").exists());
        assert!(!s.root().join("sbx-smoke").exists());
        // Any failure on the host invalidates its cached facts.
        // (A hit runs no exercise, so the failure is observed on the identity row.)
        script(
            &s,
            serde_json::json!({"mac.sbx.identity":{"outcome":"blocked","code":"sbx-not-signed-in"}}),
        );
        assert_eq!(admit(&w).unwrap_err().code, "sbx-not-signed-in");
        script(&s, serde_json::json!({}));
        let after = admit(&w).unwrap();
        assert_eq!(kit(&after).how, How::Exercised);
        assert_eq!(calls(&s, "kit-build mac.sbx.kit-build"), 3);
        s.finish();
    }
    #[test]
    fn a_missing_cached_predecessor_blocks_without_allocating() {
        let s = sandbox();
        let w = seeded(&s);
        let r = run(&w, s.root(), Mode::Inspect, false).unwrap();
        let mut c = r
            .checks
            .iter()
            .find(|c| c.id == "mac.sbx.kit-build")
            .unwrap()
            .clone();
        let dir = s.root().join("missing-input-exercise");
        let req = ExerciseReq {
            dir: &dir,
            deadline: Duration::from_secs(1),
            cleanup_deadline: Duration::from_secs(1),
            interrupted: &w.interrupted,
        };
        let out = RealOps::default().sbx_kit_build(
            &Target::Local,
            &KitInput {
                local: Some(s.root().join("missing")),
                sha256: Some("a".repeat(64)),
                agent: "claude".into(),
            },
            &req,
        );
        assert_eq!(consume(&w, &mut c, out).unwrap_err().code, "pin-pending");
        assert_eq!(c.outcome, CheckOutcome::Blocked);
        assert!(c.ownership.is_none());
        assert!(!dir.exists());
        s.finish();
    }
}
