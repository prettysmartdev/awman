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
    timing::{EventInput, Outcome, Recorder},
    util::{private_dir, write_json},
    world::{ExerciseOps, ExerciseOutcome, ExerciseReq, World},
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
            identity: BTreeMap::new(),
            how: How::Inspected,
            deadline_seconds: spec.budget.operation,
            cleanup_deadline_seconds: spec.budget.cleanup,
            started,
            elapsed_ms: 0,
            outcome: CheckOutcome::Passed,
            code: None,
            original_error: None,
            ownership: None,
            cleanup: Cleanup::NotNeeded,
            proves: "inspected prerequisites for the selected unfinished obligation".into(),
            does_not_prove:
                "exact-new-asset native obligations, future hosted capacity or publication".into(),
        };
        // Readiness cache (section 2.5): Admission reads; every exercising mode refreshes;
        // Inspect neither reads nor writes. A retained, unreconciled intent is
        // never cached away: the check runs and reconciles first.
        let cache_key = req
            .cache
            .filter(|_| req.mode.exercises())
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
                "{}; exact-new-asset native obligations or publication",
                hit.does_not_prove
            );
            c.identity
                .insert("cached_record_sha256".into(), hit.record_sha256.clone());
            w.interrupted()
        } else {
            w.interrupted().and_then(|_| run_one(w, req, &spec, &mut c))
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
/// The diagnostic input a reusable exercise ran with: part of its cache key.
fn diagnostic_input(r: &Request<'_>, s: &CheckSpec) -> Option<String> {
    let native = s.native.as_deref().and_then(|id| r.scope.plan.native(id));
    match s.id {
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
    let capabilities = s.native.iter().cloned().collect();
    cache::key_for(
        s.id,
        &s.host,
        prior,
        r.plan_sha256,
        capabilities,
        diagnostic_input(r, s).as_deref(),
    )
}
fn run_one(w: &World, r: &Request<'_>, s: &CheckSpec, c: &mut CheckRecord) -> Step {
    let real = RealOps::default();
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
    if s.operation() && dir.join("intent.json").exists() && !dir.join("done.json").exists() {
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
                .any(|id| r.scope.plan.native(id).is_some_and(|n| n.host == "ssh")),
        ),
        "github.workflows" => {
            let plan = r.scope.plan;
            let mut workflows = vec![plan.ci.workflow.as_str(), &plan.release_workflow];
            if !plan.images.is_empty() {
                use crate::release::phases::images::{TAG_WORKFLOW, WORKFLOW};
                workflows.extend([WORKFLOW, TAG_WORKFLOW]);
            }
            for wf in workflows {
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
        "github.image-packages" => {
            c.proves = "each image package exists and is public".into();
            c.does_not_prove =
                "that the images workflow may write to the packages, or their future state".into();
            super::images::check(w, r.scope.plan, r.version)
        }
        "source.kit-manifest" => r.scope.plan.validate(),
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
            } else if host == "ssh" {
                c.identity.insert("boot_id".into(), "modelled-boot".into());
                c.identity
                    .insert("account".into(), "modelled-account".into());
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
        // The legacy boundary already required inert proof of cleanup.
        // Never dispatch a retired operation to the active reconcilers.
        if crate::release::legacy::retired_preflight(&path)
            || !path.join("intent.json").exists()
            || path.join("done.json").exists()
        {
            continue;
        }
        if let Cleanup::Unverified { detail } =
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
        run_with_dispatch(w, root, mode, natives, None, false)
    }
    fn run_with_dispatch(
        w: &World,
        root: &Path,
        mode: Mode,
        natives: bool,
        cache: Option<&Path>,
        dispatch: bool,
    ) -> Step<PreflightReport> {
        let p = Plan::parse(&w.tools.release_plan(root).unwrap()).unwrap().0;
        let repo = w.forge.repo().unwrap();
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
                    linux_host: Some("build@selected"),
                    rehearsal: true,
                    publishes_images: false,
                },
                version: "v0.15.0",
                commit: "commit",
                plan_sha256: "plan",
                source_dir: &src,
                fixture_cache: &root.join("fixtures"),
                dir: &root.join("preflight"),
                cache,
                command: "make release VERSION=v0.15.0 LINUX_HOST=build@selected",
                recorder: None,
            },
        )
    }
    fn report(s: &TestSandbox) -> PreflightReport {
        crate::release::util::read_json(&s.root().join("preflight/report.json")).unwrap()
    }
    #[test]
    fn inspect_never_allocates_or_calls_export_and_labels_unexercised_operations() {
        let s = sandbox();
        let w = seeded(&s);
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
        for c in r.checks.iter().filter(|c| c.how == How::Exercised) {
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
    fn interruption_before_or_after_allocation_has_truthful_cleanup() {
        for (fault, expected) in [
            ("interrupt-before", Cleanup::NotNeeded),
            ("interrupt-after", Cleanup::Verified),
        ] {
            let s = sandbox();
            let w = seeded(&s);
            crate::release::util::write_json(
                &s.root().join("preflight.json"),
                &serde_json::json!({"mac.apple.lifecycle":{"outcome":fault}}),
            )
            .unwrap();
            assert_eq!(
                run(&w, s.root(), Mode::Exercise, true).unwrap_err().code,
                "interrupted"
            );
            let r = report(&s);
            let last = r.checks.last().unwrap();
            assert_eq!(last.cleanup, expected);
            assert_eq!(last.outcome, CheckOutcome::Interrupted);
            assert!(!s
                .root()
                .join("preflight/mac.apple.lifecycle/allocated")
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
            &serde_json::json!({"mac.apple.lifecycle":{"outcome":"cleanup-unverified"}}),
        )
        .unwrap();
        assert_eq!(
            run(&w, s.root(), Mode::Exercise, true).unwrap_err().code,
            "preflight-cleanup-unverified"
        );
        let path = s.root().join("preflight/mac.apple.lifecycle/intent.json");
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            run(&w, s.root(), Mode::Exercise, true).unwrap_err().code,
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
        let report = run_with_dispatch(&w, s.root(), Mode::Admission, false, None, true).unwrap();
        let c = report
            .checks
            .iter()
            .find(|c| c.id == "source.fixture-configs")
            .unwrap();
        assert_eq!(c.outcome, CheckOutcome::Skipped);
        assert!(
            matches!(&c.how, How::NotExercised { reason } if reason.contains("component-data") && reason.contains("30 s"))
        );
        let exercised = run_with_dispatch(&w, s.root(), Mode::Exercise, false, None, true).unwrap();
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
    fn kvm(r: &PreflightReport) -> &CheckRecord {
        r.checks
            .iter()
            .find(|c| c.id == "linux.kvm.access")
            .unwrap()
    }
    fn calls(s: &TestSandbox) -> usize {
        std::fs::read_to_string(s.root().join("preflight-calls.log"))
            .unwrap()
            .lines()
            .filter(|l| *l == "linux.kvm.access")
            .count()
    }
    // ── Readiness cache (WI 0140 section 2.5) ──
    #[test]
    fn cached_readiness_is_reused_only_by_admission_and_never_becomes_evidence() {
        let s = sandbox();
        let w = seeded(&s);
        let cache_file = s.root().join("state/readiness-cache.json");
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        let admit = |w: &World| {
            run_with_dispatch(w, s.root(), Mode::Admission, true, Some(&cache_file), false)
        };
        let first = admit(&w).unwrap();
        assert_eq!(kvm(&first).how, How::Exercised);
        assert!(cache_file.is_file());
        let second = admit(&w).unwrap();
        assert!(matches!(kvm(&second).how, How::ExercisedCached { .. }));
        assert!(kvm(&second).does_not_prove.contains("exact-new-asset"));
        assert_eq!(calls(&s), 1);
        // Identity checks are never cached; they ran live both times.
        assert!(second
            .checks
            .iter()
            .any(|c| c.id == "linux.host" && c.how == How::Inspected));
        // Doctor EXERCISE never reads the cache and refreshes it.
        run_with_dispatch(&w, s.root(), Mode::Exercise, true, Some(&cache_file), false).unwrap();
        assert_eq!(calls(&s), 2);
        // A readiness hit never creates or satisfies native evidence.
        // Any failure on the host invalidates its cached facts.
        let cache = &cache_file;
        cache::invalidate_host(cache, &kvm(&first).host).unwrap();
        let after = admit(&w).unwrap();
        assert_eq!(kvm(&after).how, How::Exercised);
        assert_eq!(calls(&s), 3);
        s.finish();
    }
}
