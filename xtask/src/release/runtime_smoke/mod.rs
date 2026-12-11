//! Required lightweight SBX obligations join the existing release seal.
mod cleanup;
pub(crate) mod fake;
pub(crate) mod timing;
pub(crate) use cleanup::cleanup_attempt;
pub(crate) mod sbx;
use super::timing::{Binding as TimingBinding, EventInput, Outcome};
use super::{
    error::{Step, Stop},
    plan::Plan,
    run::Ctx,
    util::{random_id, sha256_file},
};
use crate::manifest::release_policy::{SBX_SMOKE_LINUX, SBX_SMOKE_MAC, SBX_SMOKE_STEPS};
use sbx::{SbxSelection, SbxSmokeBinding, SbxSmokeJob, SbxSmokeRecord, Target};
use std::collections::BTreeMap;

pub(crate) fn validate_plan(plan: &Plan) -> Step {
    let bad = || Stop::new("manifest-stale", "invalid lightweight SBX release policy");
    for (id, asset, host, suite) in [
        (
            crate::manifest::release_policy::APPLE_NATIVE,
            "awman-macos-arm64",
            "local",
            "artifact-apple-smoke",
        ),
        (
            crate::manifest::release_policy::DOCKER_NATIVE,
            "awman-linux-amd64",
            "ssh",
            "artifact-docker-smoke",
        ),
    ] {
        let n = plan.native(id).ok_or_else(|| {
            Stop::new(
                "manifest-stale",
                format!("missing required runtime obligation {id}"),
            )
        })?;
        if n.asset != asset
            || n.host != host
            || n.suites != [suite]
            || !n.required
            || n.budget_seconds != 480
            || n.tests != crate::manifest::release_policy::native_tests(id)?
        {
            return Err(Stop::new(
                "manifest-stale",
                format!("invalid runtime selection {id}"),
            ));
        }
    }
    // Current plans declare Mac and conditional Linux. Keep the legacy Mac-only
    // shape parseable for pinned resumes, supersede cleanup and abandon.
    if !matches!(plan.sbx_smoke.len(), 1 | 2) {
        return Err(bad());
    }
    for (id, asset, triple, host, selection) in [
        (
            SBX_SMOKE_MAC,
            "awman-macos-arm64",
            "aarch64-apple-darwin",
            "local",
            "always",
        ),
        (
            SBX_SMOKE_LINUX,
            "awman-linux-amd64",
            "x86_64-unknown-linux-gnu",
            "ssh",
            "explicit-linux-host",
        ),
    ] {
        let Some(p) = plan.sbx_smoke.iter().find(|p| p.id == id) else {
            if id == SBX_SMOKE_LINUX && plan.sbx_smoke.len() == 1 {
                continue;
            }
            return Err(bad());
        };
        if p.asset != asset
            || p.triple != triple
            || p.host != host
            || p.selection != selection
            || p.steps != SBX_SMOKE_STEPS
            || p.ready_agent != "claude"
            || p.min_cli_version != "0.54.0"
            || p.lifecycle_budget_seconds != 600
            || p.ready_budget_seconds != 420
            || p.budget_seconds != 1080
            || plan.asset(asset).is_none()
        {
            return Err(bad());
        }
    }
    Ok(())
}

pub(crate) fn selection(explicit: Option<&str>) -> Step<SbxSelection> {
    sbx::select(SBX_SMOKE_MAC, SBX_SMOKE_LINUX, explicit)
        .map_err(|e| Stop::new("sbx-selection-changed", e.to_string()))
}

/// Refuse an unsatisfiable selection before probing any host.
pub(crate) fn selection_in_plan(plan: &Plan, selected: &SbxSelection, commit: &str) -> Step {
    if let Some(h) = selected.hosts.iter().find(|h| h.host == "ssh") {
        if !plan.sbx_smoke.iter().any(|p| p.id == h.id) {
            return Err(Stop::new("manifest-stale", format!(
                "the release plan at {} predates Linux SBX selection; LINUX_HOST={} cannot select sbx.linux-x64 for it",
                &commit[..commit.len().min(12)], h.destination.as_deref().unwrap_or_default()
            )).with_remedy("run make release without LINUX_HOST (a saved host serves KVM and Docker), or release a commit whose ci/gates.toml declares sbx.linux-x64"));
        }
    }
    Ok(())
}

pub(crate) fn linux_sbx_not_selected_line(sel: &SbxSelection) -> Option<&'static str> {
    (!sel.hosts.iter().any(|h| h.host == "ssh")).then_some(
        "  sbx.linux-x64: NOT SELECTED (no explicit LINUX_HOST when this attempt was pinned)\n",
    )
}

fn resume_command(
    j: &super::journal::Journal,
    linux_host: Option<&str>,
    supersede: bool,
) -> String {
    let mut cmd = format!("make release VERSION={}", j.version);
    if let Some(host) = linux_host {
        cmd.push_str(&format!(" LINUX_HOST={host}"));
    }
    if j.rehearsal {
        cmd.push_str(" REHEARSE=1");
    }
    if let Some(repo) = &j.disposable_repo {
        cmd.push_str(&format!(" REHEARSAL_REPO={repo}"));
    }
    if supersede {
        cmd.push_str(" SUPERSEDE=1");
    }
    cmd
}

fn selection_admits(
    j: &super::journal::Journal,
    s: &SbxSelection,
    explicit: Option<&str>,
    passed: &std::collections::BTreeSet<String>,
) -> Step {
    let current = selection(explicit)?;
    s.admits(&current, passed).map_err(|message| {
        let host = s.hosts.iter().find(|h| h.host == "ssh").and_then(|h| h.destination.as_deref());
        let cmd = resume_command(j, host, false);
        let sealed = j.release.seal_sha256.is_some();
        let remedy = match (host, explicit, sealed) {
            (None, Some(_), true) => format!("run {cmd}; a sealed selection cannot change, publish it or choose a new version"),
            (None, Some(now), false) => format!("run {cmd} (the saved host still serves KVM and Docker); to add Linux SBX start a new attempt: {}", resume_command(j, Some(now), true)),
            (Some(_), Some(_), true) => format!("run {cmd}; a sealed selection cannot change"),
            (Some(_), Some(now), false) => format!("run {cmd}; to move to {now} start a new attempt: {}", resume_command(j, Some(now), true)),
            _ => format!("run {cmd}"),
        };
        let message = match (host, explicit) {
            (None, Some(now)) => format!("this attempt was pinned with SBX on the Mac only; LINUX_HOST={now} would add the Linux SBX check"),
            (Some(h), None) => format!("this attempt selected Linux SBX on {h} and sbx.linux-x64 has not passed; omitting LINUX_HOST would drop a required check"),
            (Some(h), Some(now)) => format!("this attempt selected Linux SBX on {h}; LINUX_HOST={now} would substitute another host"),
            _ => message,
        };
        Stop::new("sbx-selection-changed", message).with_remedy(remedy)
    })
}

fn frozen<'a>(ctx: &'a Ctx<'_>) -> Step<&'a SbxSelection> {
    let s = ctx.j.sbx_selection.as_ref().ok_or_else(|| {
        Stop::new(
            "state-corrupt",
            "attempt has no frozen SBX selection; supersede the old attempt",
        )
    })?;
    let legacy_linux_host = s
        .hosts
        .iter()
        .find(|h| h.host == "ssh")
        .and_then(|h| h.destination.as_deref());
    if legacy_linux_host.is_some() && legacy_linux_host != ctx.j.linux_host.as_deref() {
        return Err(Stop::new(
            "state-corrupt",
            "frozen SBX destination differs from the KVM/Docker host",
        ));
    }
    selection_in_plan(&ctx.plan, s, &ctx.j.commit)?;
    if *s
        != sbx::select(SBX_SMOKE_MAC, SBX_SMOKE_LINUX, legacy_linux_host)
            .map_err(|e| Stop::new("state-corrupt", e.to_string()))?
    {
        return Err(Stop::new("state-corrupt", "invalid frozen SBX selection"));
    }
    Ok(s)
}
fn target(h: &sbx::SbxHostSelection) -> Target {
    match &h.destination {
        Some(destination) => Target::Ssh {
            destination: destination.clone(),
        },
        None => Target::Local,
    }
}
pub(crate) fn selection_check(ctx: &Ctx, explicit: Option<&str>) -> Step {
    let s = frozen(ctx)?;
    // Only verified complete evidence permits omission of an already completed Linux host.
    let mut passed = std::collections::BTreeSet::new();
    for (id, r) in &ctx.j.sbx_smoke {
        if r.outcome == "passed" {
            if ctx.j.release.seal_sha256.is_none() {
                verify_one(ctx, id)?;
            }
            passed.insert(id.clone());
        }
    }
    selection_admits(&ctx.j, s, explicit, &passed)
}
pub(crate) fn preflight(
    w: &super::world::World,
    plan: &Plan,
    selected: &SbxSelection,
    records: &BTreeMap<String, SbxSmokeRecord>,
) -> Step {
    for h in &selected.hosts {
        if records
            .get(&h.id)
            .is_some_and(|r| r.outcome == "passed" || r.outcome == "failed")
        {
            continue;
        }
        let p = plan
            .sbx_smoke
            .iter()
            .find(|p| p.id == h.id)
            .ok_or_else(|| Stop::new("manifest-stale", "SBX selection missing from plan"))?;
        println!(
            "release SBX selection: {} on {}",
            h.id,
            h.destination.as_deref().unwrap_or("this Mac")
        );
        w.hosts
            .sbx_smoke_probe(&target(h), &p.min_cli_version)
            .map_err(|s| Stop {
                message: format!("{}: {}", h.id, s.message),
                ..s
            })?;
    }
    Ok(())
}

/// Only explicit frozen SSH selections exercise export. Doctor calls preflight
/// alone. Keep admission outside readiness evidence and the immutable seal.
pub(crate) fn admit(
    w: &super::world::World,
    store: &super::journal::Store,
    selected: &SbxSelection,
    records: &BTreeMap<String, SbxSmokeRecord>,
    command: &str,
) -> Step {
    for h in &selected.hosts {
        if h.host != "ssh"
            || records
                .get(&h.id)
                .is_some_and(|r| matches!(r.outcome.as_str(), "passed" | "failed"))
        {
            continue;
        }
        let dir = store.path(&format!("sbx-admission/{}", h.id));
        // Attribute the disposable export inside this attempt's admission
        // interval (requirement set v3); a kill records nothing, like SIGKILL.
        let recorder = store.timing_recorder();
        let span = recorder.as_ref().map(|r| {
            let mut input =
                EventInput::interval("admission", "admission.sbx-export", Default::default())
                    .datum("obligation", h.id.clone())
                    .datum("destination", h.destination.clone().unwrap_or_default());
            input.parent_span_id = r.open_span("admission");
            r.begin(w.clock.now(), input)
        });
        let admitted = w.sbx_smoke_admit(&target(h), &dir);
        if let (Some(r), Some(span)) = (&recorder, &span) {
            match &admitted {
                Ok(a) => r.end(
                    w.clock.now(),
                    span,
                    Outcome::Succeeded,
                    serde_json::Map::from_iter([
                        ("modelled".to_string(), a.modelled.into()),
                        ("cleanup_verified".to_string(), a.cleanup_verified.into()),
                    ]),
                ),
                Err(s) if s.kind == super::error::Kind::Killed => {}
                Err(s) => r.end_with_reason(
                    w.clock.now(),
                    span,
                    super::timing::lifecycle::outcome_of(s.kind),
                    Some(&s.code),
                    Default::default(),
                ),
            }
        }
        let record = admitted.map_err(|s| {
            let detail = s.message.clone();
            let recovery = if matches!(s.code.as_str(), "sbx-smoke-failed" | "sbx-smoke-invalid") {
                format!("inspect retained evidence at {}; start a new unsealed attempt: {command} SUPERSEDE=1", dir.display())
            } else {
                format!("repair the named prerequisite on {}, then run {command}; owned resources must reconcile before retry", h.destination.as_deref().unwrap_or_default())
            };
            Stop { message: format!("{}: {} (logs {})", h.id, detail, dir.display()),
                remedy: recovery, ..s }
        })?;
        if w.sbx_transport.is_some() && (record.modelled || !record.cleanup_verified) {
            return Err(Stop::new(
                "sbx-smoke-invalid",
                "production export admission lacks verified cleanup",
            ));
        }
        store.log(
            "preflight",
            &format!(
                "{} OCI admission sha256={} modelled={} cleanup_verified={} logs={}",
                h.id,
                crate::evidence::digest::input_digest(&record)?,
                record.modelled,
                record.cleanup_verified,
                dir.display()
            ),
        );
    }
    Ok(())
}

pub(crate) fn supersede_admission(w: &super::world::World, store: &super::journal::Store) -> Step {
    let dir = store.path("sbx-admission/sbx.linux-x64");
    if !dir.exists() {
        return Ok(());
    }
    if let Some(t) = &w.sbx_transport {
        sbx::reconcile_admission(&dir, &t.ssh).map_err(|e| {
            Stop::new(
                "sbx-smoke-failed",
                format!("admission supersede cleanup: {e:#}"),
            )
        })?;
    }
    std::fs::rename(
        &dir,
        dir.with_file_name(format!("sbx.linux-x64-superseded-{}", random_id()?)),
    )
    .map_err(anyhow::Error::from)?;
    Ok(())
}
pub(crate) fn job(ctx: &Ctx, id: &str) -> Step<Option<SbxSmokeJob>> {
    let selected = frozen(ctx)?;
    let h = selected
        .hosts
        .iter()
        .find(|h| h.id == id)
        .ok_or_else(|| Stop::new("sbx-smoke-invalid", "unselected SBX obligation"))?;
    let p = ctx
        .plan
        .sbx_smoke
        .iter()
        .find(|p| p.id == id)
        .ok_or_else(|| Stop::new("manifest-stale", "missing SBX plan"))?;
    let Some(b) = ctx.j.builds.get(&p.asset).filter(|b| b.validated.is_some()) else {
        return Ok(None);
    };
    let sha = b
        .sha256
        .clone()
        .ok_or_else(|| Stop::new("sbx-smoke-invalid", "asset has no digest"))?;
    if b.attestation
        .as_ref()
        .is_none_or(|a| a.subject_sha256 != sha || a.source_digest != ctx.j.commit || !a.hosted)
    {
        return Err(Stop::new(
            "sbx-smoke-invalid",
            "SBX asset lacks matching attestation",
        ));
    }
    let asset_path = ctx.store.path(&format!("assets/{}", p.asset));
    if sha256_file(&asset_path)? != sha {
        return Err(Stop::new("retained-bytes-missing", "SBX asset changed"));
    }
    let binding = SbxSmokeBinding {
        schema: sbx::BINDING_SCHEMA,
        obligation: id.into(),
        triple: p.triple.clone(),
        commit: ctx.j.commit.clone(),
        tree: ctx.j.tree.clone(),
        manifest_sha256: ctx.j.manifest_sha256.clone(),
        plan_sha256: ctx.j.plan_sha256.clone(),
        policy_sha256: ctx.j.policy_sha256.clone(),
        asset: p.asset.clone(),
        asset_sha256: sha,
        selection_sha256: selected.sha256.clone(),
        destination: h.destination.clone(),
        steps: p.steps.clone(),
        ready_agent: p.ready_agent.clone(),
        min_cli_version: p.min_cli_version.clone(),
        lifecycle_budget_seconds: p.lifecycle_budget_seconds,
        ready_budget_seconds: p.ready_budget_seconds,
        budget_seconds: p.budget_seconds,
    };
    Ok(Some(SbxSmokeJob::new(
        binding,
        target(h),
        asset_path,
        ctx.store.path(&format!("sbx-smoke/{id}")),
        ctx.w.interrupted.clone(),
    )))
}
fn verify_one(ctx: &Ctx, id: &str) -> Step {
    let j = job(ctx, id)?.ok_or_else(|| Stop::new("sbx-smoke-invalid", "missing SBX asset"))?;
    // Only Linux acceptance changed with the current schema; Mac evidence
    // of the earlier schema still verifies under its unchanged rules.
    if ctx.w.production && matches!(j.target, Target::Ssh { .. }) {
        let path = j.out_dir.join("report.json");
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(schema) = raw["schema"].as_u64().filter(|n| *n < sbx::SCHEMA as u64) {
                    return Err(recovery(ctx, Stop::new("sbx-smoke-invalid", format!("{id}: retained evidence (schema {schema}) predates the current acceptance policy")), true));
                }
            }
        }
    }
    let record = ctx.w.hosts.sbx_smoke_verify(&j)?;
    if ctx.j.sbx_smoke.get(id) != Some(&record) {
        return Err(Stop::new(
            "sbx-smoke-invalid",
            format!("{id}: journal differs from raw SBX evidence"),
        ));
    }
    Ok(())
}

fn recovery(ctx: &Ctx, stop: Stop, supersede: bool) -> Stop {
    let selected = frozen(ctx).ok();
    let host = selected
        .as_ref()
        .and_then(|s| s.hosts.iter().find(|h| h.host == "ssh"))
        .and_then(|h| h.destination.as_deref());
    let sealed = ctx.j.release.seal_sha256.is_some();
    let command = resume_command(&ctx.j, host, supersede && !sealed);
    let remedy = if sealed {
        format!("a sealed identity cannot change; publish it or choose a new version; retained evidence: {}", ctx.store.path("sbx-smoke").display())
    } else if supersede {
        format!(
            "inspect retained evidence at {}; start a new unsealed attempt: {command}",
            ctx.store.path("sbx-smoke").display()
        )
    } else {
        format!(
            "repair the named prerequisite, then run {command}; retained evidence: {}",
            ctx.store.path("sbx-smoke").display()
        )
    };
    stop.with_remedy(remedy)
}
fn outcome(id: &str, r: &SbxSmokeRecord) -> Step {
    if r.outcome == "passed" {
        return Ok(());
    }
    let code = if r.outcome == "failed" {
        "sbx-smoke-failed"
    } else {
        "sbx-smoke-blocked"
    };
    Err(Stop::new(
        code,
        format!(
            "{id}: {} [{}] {}",
            r.outcome.to_uppercase(),
            r.reason_code.as_deref().unwrap_or("unknown"),
            r.reason.as_deref().unwrap_or("")
        ),
    ))
}
pub(crate) fn verify(ctx: &Ctx) -> Step {
    if ctx.j.sbx_smoke.len() != frozen(ctx)?.hosts.len() {
        return Err(Stop::new(
            "sbx-smoke-invalid",
            "missing or unexpected SBX obligation",
        ));
    }
    for h in &frozen(ctx)?.hosts {
        verify_one(ctx, &h.id)?;
        outcome(&h.id, &ctx.j.sbx_smoke[&h.id])?;
        let r = &ctx.j.sbx_smoke[&h.id];
        let span = ctx.timing_begin(
            EventInput::interval("seal", "seal.sbx-identity", TimingBinding::check(&h.id))
                .datum("recorded_cli_sha256", serde_json::json!(r.cli_sha256)),
        );
        let current = ctx.w.hosts.sbx_smoke_identity(&target(h));
        let matched = current.as_ref().is_ok_and(|c| {
            r.cli_sha256.as_ref() == Some(&c.sha256) && r.cli_version.as_ref() == Some(&c.version)
        });
        let data = serde_json::Map::from_iter([
            (
                "recorded_cli_sha256".into(),
                serde_json::json!(r.cli_sha256),
            ),
            (
                "current_cli_sha256".into(),
                serde_json::json!(current.as_ref().ok().map(|c| &c.sha256)),
            ),
        ]);
        if !current
            .as_ref()
            .err()
            .is_some_and(|e| e.kind == super::error::Kind::Killed)
        {
            ctx.timing_end_with(
                span.as_deref(),
                if matched {
                    Outcome::Succeeded
                } else {
                    Outcome::Blocked
                },
                if matched {
                    None
                } else {
                    Some("sbx-smoke-blocked")
                },
                data,
            );
        }
        let _current = current?;
        if !matched {
            return Err(Stop::new(
                "sbx-smoke-blocked",
                format!(
                    "{}: CLI identity changed; resume to run a fresh check",
                    h.id
                ),
            ));
        }
    }
    Ok(())
}
pub(crate) fn resume(ctx: &mut Ctx) -> Step {
    let hosts = frozen(ctx)?.hosts.clone();
    if ctx.j.release.seal_sha256.is_some() {
        return Ok(());
    }
    for h in &hosts {
        if ctx
            .j
            .sbx_smoke
            .get(&h.id)
            .is_none_or(|r| r.outcome != "passed")
        {
            continue;
        }
        verify_one(ctx, &h.id)?;
        let cli = ctx.w.hosts.sbx_smoke_identity(&target(h))?;
        let r = &ctx.j.sbx_smoke[&h.id];
        if r.cli_version.as_ref() != Some(&cli.version)
            || r.cli_sha256.as_ref() != Some(&cli.sha256)
        {
            let j = job(ctx, &h.id)?.expect("verified job");
            std::fs::rename(
                &j.out_dir,
                ctx.store
                    .path(&format!("sbx-smoke/{}-previous-{}", h.id, random_id()?)),
            )
            .map_err(anyhow::Error::from)?;
            ctx.j.sbx_smoke.remove(&h.id);
            for p in ["native", "seal", "confirm"] {
                ctx.j.phases.remove(p);
            }
            ctx.save()?;
        } else {
            ctx.timing_event(
                EventInput::reuse("native", "check.reuse", TimingBinding::check(&h.id))
                    .datum(
                        "reused_from_event_id",
                        serde_json::json!(timing::previous_check_end(ctx, &h.id)),
                    )
                    .datum("raw_sha256", r.report_sha256.clone()),
            );
        }
    }
    preflight(ctx.w, &ctx.plan, frozen(ctx)?, &ctx.j.sbx_smoke)
        .map_err(|s| recovery(ctx, s, false))?;
    admit(
        ctx.w,
        &ctx.store,
        frozen(ctx)?,
        &ctx.j.sbx_smoke,
        &resume_command(&ctx.j, ctx.j.linux_host.as_deref(), false),
    )
}

pub(crate) fn tick(ctx: &mut Ctx) -> Step {
    let hosts = frozen(ctx)?.hosts.clone();
    for h in hosts {
        let id = &h.id;
        if ctx
            .j
            .sbx_smoke
            .get(id)
            .is_some_and(|r| r.outcome == "passed")
            || ctx
                .deferred
                .iter()
                .any(|d| d.message.starts_with(&format!("{id}:")))
        {
            continue;
        }
        if let Some(r) = ctx.j.sbx_smoke.get(id).filter(|r| r.outcome == "failed") {
            ctx.deferred
                .push(recovery(ctx, outcome(id, r).unwrap_err(), true));
            continue;
        }
        if let Some(worker) = ctx.sbx_workers.get(id) {
            if !worker.is_finished() {
                continue;
            }
            let result_span = ctx.timing_begin(
                EventInput::interval("native", "check.result", TimingBinding::check(id))
                    .with_parent(timing::open(ctx, id, "check").as_deref()),
            );
            let result = ctx
                .sbx_workers
                .remove(id)
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err(Stop::new("sbx-smoke-invalid", "SBX worker panicked")));
            timing::import(ctx, &ctx.store.path(&format!("sbx-smoke/{id}")), id);
            let measured_outcome = match &result {
                Ok(r) if r.outcome == "passed" => Outcome::Succeeded,
                Ok(r) if r.outcome == "blocked" => Outcome::Blocked,
                Err(e)
                    if matches!(
                        e.kind,
                        super::error::Kind::Killed | super::error::Kind::Interrupted
                    ) =>
                {
                    Outcome::Interrupted
                }
                _ => Outcome::Failed,
            };
            let result_data = match &result {
                Ok(r) => serde_json::Map::from_iter([
                    ("raw_sha256".into(), serde_json::json!(r.report_sha256)),
                    ("service_cli_sha256".into(), serde_json::json!(r.cli_sha256)),
                    (
                        "host_identity_sha256".into(),
                        serde_json::json!(r.host.get("hostname_sha256")),
                    ),
                ]),
                Err(e) => {
                    serde_json::Map::from_iter([("reason".into(), serde_json::json!(e.code))])
                }
            };
            ctx.timing_end(result_span.as_deref(), measured_outcome, result_data);
            match result {
                Ok(r) => {
                    ctx.timing("native", "result", &format!("{id} {}", r.outcome));
                    let result = outcome(id, &r);
                    ctx.j.sbx_smoke.insert(id.clone(), r);
                    ctx.save()?;
                    if let Err(e) = result {
                        let terminal = e.code == "sbx-smoke-failed";
                        ctx.deferred.push(recovery(ctx, e, terminal));
                    }
                }
                Err(e)
                    if matches!(
                        e.kind,
                        super::error::Kind::Killed | super::error::Kind::Interrupted
                    ) =>
                {
                    release_slot(ctx, id, Outcome::Interrupted);
                    return Err(e);
                }
                Err(e) => ctx.deferred.push(Stop {
                    message: format!("{id}: {}", e.message),
                    ..e
                }),
            }
            release_slot(ctx, id, measured_outcome);
            continue;
        }
        let p = ctx
            .plan
            .sbx_smoke
            .iter()
            .find(|p| p.id == *id)
            .expect("frozen plan");
        let binding = TimingBinding {
            check_id: Some(id.clone()),
            asset: Some(p.asset.clone()),
            host_id: Some(h.host.clone()),
            check_attempt: Some(timing::next_attempt(ctx, id)),
            asset_sha256: ctx.j.builds.get(&p.asset).and_then(|b| b.sha256.clone()),
            commit: Some(ctx.j.commit.clone()),
            tree: Some(ctx.j.tree.clone()),
            manifest_sha256: Some(ctx.j.manifest_sha256.clone()),
            plan_sha256: Some(ctx.j.plan_sha256.clone()),
            policy_sha256: Some(ctx.j.policy_sha256.clone()),
            ..Default::default()
        };
        let inputs_ready = ctx
            .j
            .builds
            .get(&p.asset)
            .is_some_and(|b| b.validated.is_some());
        if inputs_ready && !timing::seen(ctx, id, "check.inputs-ready") {
            ctx.timing_event(
                EventInput::instant("native", "check.inputs-ready")
                    .with_binding(binding.clone())
                    .datum("kit", "not-applicable")
                    .datum(
                        "selected_sbx_hosts",
                        serde_json::json!(frozen(ctx)?
                            .hosts
                            .iter()
                            .map(|h| &h.id)
                            .collect::<Vec<_>>()),
                    )
                    .datum("selection_sha256", frozen(ctx)?.sha256.clone())
                    .datum(
                        "selection_origin",
                        if h.host == "ssh" {
                            "explicit-linux-argument"
                        } else {
                            "mandatory-mac"
                        },
                    ),
            );
        }
        // Two VM consumers per host. Linux SBX additionally waits for Docker.
        let active = ctx
            .hosts
            .keys()
            .filter(|n| {
                ctx.plan.native(n).is_some_and(|p| p.host == h.host)
                    && !ctx
                        .j
                        .native
                        .get(*n)
                        .is_some_and(|r| matches!(r.outcome.as_str(), "passed" | "failed"))
                    && !ctx
                        .deferred
                        .iter()
                        .any(|d| d.message.starts_with(&format!("{n}:")))
            })
            .count()
            + ctx
                .sbx_workers
                .keys()
                .filter(|id| {
                    ctx.plan
                        .sbx_smoke
                        .iter()
                        .any(|other| &other.id == *id && other.host == h.host)
                })
                .count();
        let docker = crate::manifest::release_policy::DOCKER_NATIVE;
        let dependency_wait = h.host == "ssh"
            && ctx.plan.native(docker).is_some()
            && !ctx
                .j
                .native
                .get(docker)
                .is_some_and(|r| matches!(r.outcome.as_str(), "passed" | "failed"))
            && !ctx
                .deferred
                .iter()
                .any(|d| d.message.starts_with(&format!("{docker}:")));
        if inputs_ready {
            if dependency_wait {
                timing::wait(ctx, id, "check.dependency-wait", binding.clone());
            } else {
                // Observe a zero-length wait when Docker finished before inputs arrived.
                if h.host == "ssh" && !timing::seen(ctx, id, "check.dependency-wait") {
                    timing::wait(ctx, id, "check.dependency-wait", binding.clone());
                }
                timing::close(ctx, id, "check.dependency-wait", Outcome::Succeeded);
                timing::wait(ctx, id, "check.slot-wait", binding.clone());
            }
        }
        if active >= 2 || dependency_wait {
            continue;
        }
        let Some(j) = job(ctx, id)? else { continue };
        timing::close(ctx, id, "check.slot-wait", Outcome::Succeeded);
        let lane = timing::slot(ctx, &h.host);
        ctx.timing_begin(
            EventInput::interval("native", "check", binding.clone())
                .with_lane(&lane)
                .datum("host_label", h.host.clone())
                .datum("deadline_seconds", 1080_u64)
                .datum("deadline_kind", "ceiling")
                .datum(
                    "lifecycle_deadline_seconds",
                    if h.host == "local" {
                        serde_json::json!(600)
                    } else {
                        serde_json::Value::Null
                    },
                )
                .datum("ready_deadline_seconds", 420_u64)
                .datum("fixture_state", "not-applicable")
                .datum("image_state", "unknown")
                .datum("template_state", "unknown")
                .datum("selection_sha256", frozen(ctx)?.sha256.clone()),
        );
        ctx.timing_event(
            EventInput::instant("native", "check.start")
                .with_binding(binding)
                .with_parent(timing::open(ctx, id, "check").as_deref())
                .datum("stage", "worker-dispatch"),
        );
        ctx.timing(
            "native",
            "start",
            &format!("{id} on {} (1080 s deadline)", h.host),
        );
        match ctx.w.hosts.sbx_smoke_start(j) {
            Ok(worker) => {
                ctx.sbx_workers.insert(id.clone(), worker);
            }
            Err(e) => {
                release_slot(ctx, id, Outcome::Failed);
                ctx.deferred.push(Stop {
                    message: format!("{id}: {}", e.message),
                    ..e
                });
            }
        }
    }
    Ok(())
}
pub(crate) fn complete(ctx: &Ctx) -> bool {
    frozen(ctx).is_ok_and(|s| {
        s.hosts.iter().all(|h| {
            ctx.j
                .sbx_smoke
                .get(&h.id)
                .is_some_and(|r| r.outcome == "passed")
        })
    })
}
pub(crate) fn pending(ctx: &Ctx) -> bool {
    frozen(ctx).is_ok_and(|s| {
        s.hosts.iter().any(|h| {
            !ctx.j
                .sbx_smoke
                .get(&h.id)
                .is_some_and(|r| r.outcome == "passed" || r.outcome == "failed")
                && !ctx
                    .deferred
                    .iter()
                    .any(|d| d.message.starts_with(&format!("{}:", h.id)))
        })
    })
}
// Stop and join the bounded worker pipelines before returning an interrupted invocation.
pub(crate) fn drain(ctx: &mut Ctx) {
    if !ctx.sbx_workers.is_empty() {
        ctx.w
            .interrupted
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for (id, worker) in std::mem::take(&mut ctx.sbx_workers) {
            let _ = worker.join();
            timing::import(ctx, &ctx.store.path(&format!("sbx-smoke/{id}")), &id);
            release_slot(ctx, &id, Outcome::Interrupted);
        }
    }
}

pub(crate) mod rehearsal;

fn release_slot(ctx: &Ctx<'_>, id: &str, outcome: Outcome) {
    ctx.timing_event(
        EventInput::instant("native", "check.slot-released")
            .with_binding(TimingBinding::check(id))
            .with_parent(timing::open(ctx, id, "check").as_deref())
            .with_outcome(outcome),
    );
    timing::close(ctx, id, "check", outcome);
}

#[cfg(test)]
mod selection_tests {
    use super::*;
    use crate::release::{
        forge_dir::{self, Dir, Fault},
        journal::{Journal, StateRoot, Store},
        run::{self, Options},
        util::{read_json, write_json},
    };
    use awman_test_support::TestSandbox;
    use serde_json::Value;
    use std::sync::{atomic::AtomicBool, Arc};

    const VERSION: &str = "v0.15.0";
    const HOST: &str = "build@kvm1";
    const CURRENT: &str =
        include_str!("../../../tests/release_contract/fixtures/release-plan.json");
    const LEGACY: &str =
        include_str!("../../../tests/release_contract/fixtures/release-plan-mac-only-legacy.json");

    struct Attempt {
        _sandbox: TestSandbox,
        dir: Dir,
        w: crate::release::world::World,
    }
    impl Attempt {
        fn new(id: &str, legacy: bool) -> Self {
            let sandbox = TestSandbox::named(id);
            let path = sandbox.work().join("world");
            forge_dir::seed(
                &path,
                VERSION,
                serde_json::from_str(if legacy { LEGACY } else { CURRENT }).unwrap(),
            );
            let dir = Dir { path };
            dir.with(|s| {
                s.source
                    .config
                    .insert("awman.release.linuxHost".into(), HOST.into());
                s.faults.push(Fault {
                    op: "checkpoint:seal".into(),
                    nth: 1,
                    effect: "crash".into(),
                });
            });
            let w = forge_dir::world(&dir.path, Arc::new(AtomicBool::new(false)));
            Self {
                _sandbox: sandbox,
                dir,
                w,
            }
        }
        fn run(&self, explicit: Option<&str>, supersede: bool, doctor: bool) -> Step {
            run::run(
                &self.w,
                &StateRoot::new(self.dir.path.join("state"))?,
                &Options {
                    linux_host: explicit.map(str::to_owned),
                    supersede,
                    preflight_only: doctor,
                    ..Default::default()
                },
            )
        }
        fn ctx(&self) -> Ctx<'_> {
            let store = Store::open(&self.dir.path.join("state").join(VERSION)).unwrap();
            let j = store.load().unwrap().unwrap();
            let (plan, _) = Plan::parse(&std::fs::read(store.path("plan.json")).unwrap()).unwrap();
            Ctx {
                w: &self.w,
                store,
                j,
                plan,
                repo: self.w.forge.repo().unwrap(),
                linux_host: Some(HOST.into()),
                previous_owners: vec![],
                deferred: vec![],
                retried: Default::default(),
                controller_sha256: "c".repeat(64),
                hosts: BTreeMap::new(),
                invoked: std::time::Instant::now(),
                sbx_workers: BTreeMap::new(),
                progress: None,
                fresh: false,
            }
        }
        fn calls(&self, prefix: &str) -> usize {
            self.dir
                .load()
                .calls
                .iter()
                .filter(|s| s.starts_with(prefix))
                .count()
        }
    }

    #[test]
    fn current_and_historical_plan_shapes_stay_pinned_and_bad_declarations_fail() {
        let (current, _) = Plan::parse(CURRENT.as_bytes()).unwrap();
        let (legacy, _) = Plan::parse(LEGACY.as_bytes()).unwrap();
        assert_eq!(current.sbx_smoke.len(), 2);
        assert_eq!(legacy.sbx_smoke.len(), 1);
        let mut historical = current.clone();
        historical.policy_sha256 = "a".repeat(64);
        historical.manifest_sha256 = "b".repeat(64);
        Plan::parse(&serde_json::to_vec(&historical).unwrap()).unwrap();
        for bad in 0..5 {
            let mut plan = current.clone();
            match bad {
                0 => plan.sbx_smoke.clear(),
                1 => plan.sbx_smoke.push(plan.sbx_smoke[0].clone()),
                2 => plan.sbx_smoke[0] = plan.sbx_smoke[1].clone(),
                3 => plan.sbx_smoke[0].selection = "wrong".into(),
                _ => plan.sbx_smoke[0].asset = "awman-linux-arm64".into(),
            }
            assert_eq!(
                Plan::parse(&serde_json::to_vec(&plan).unwrap())
                    .unwrap_err()
                    .code,
                "manifest-stale"
            );
        }
    }

    #[test]
    fn rows_one_and_two_keep_saved_only_mac_selection_and_block_expansion() {
        let a = Attempt::new("selection::mac_resume", false);
        assert_eq!(a.run(None, false, false).unwrap_err().code, "killed");
        let mut ctx = a.ctx();
        assert_eq!(frozen(&ctx).unwrap().hosts.len(), 1);
        selection_check(&ctx, None).unwrap();
        let e = selection_check(&ctx, Some(HOST)).unwrap_err();
        assert_eq!(e.code, "sbx-selection-changed");
        assert_eq!(e.message, format!("this attempt was pinned with SBX on the Mac only; LINUX_HOST={HOST} would add the Linux SBX check"));
        assert_eq!(e.remedy, format!("run make release VERSION={VERSION} (the saved host still serves KVM and Docker); to add Linux SBX start a new attempt: make release VERSION={VERSION} LINUX_HOST={HOST} SUPERSEDE=1"));
        ctx.j.release.seal_sha256 = Some("a".repeat(64));
        assert_eq!(selection_check(&ctx, Some(HOST)).unwrap_err().remedy, format!("run make release VERSION={VERSION}; a sealed selection cannot change, publish it or choose a new version"));
        assert_eq!(a.calls("sbx-smoke-run sbx.linux-x64"), 0);
    }

    #[test]
    fn rows_three_through_six_verify_complete_omission_and_refuse_drop_or_substitution() {
        let a = Attempt::new("selection::linux_resume", false);
        assert_eq!(a.run(Some(HOST), false, false).unwrap_err().code, "killed");
        let mut ctx = a.ctx();
        selection_check(&ctx, Some(HOST)).unwrap();
        selection_check(&ctx, None).unwrap();
        verify(&ctx).unwrap();
        let e = selection_check(&ctx, Some("build@other")).unwrap_err();
        assert_eq!(e.code, "sbx-selection-changed");
        assert_eq!(e.message, format!("this attempt selected Linux SBX on {HOST}; LINUX_HOST=build@other would substitute another host"));
        assert_eq!(e.remedy, format!("run make release VERSION={VERSION} LINUX_HOST={HOST}; to move to build@other start a new attempt: make release VERSION={VERSION} LINUX_HOST=build@other SUPERSEDE=1"));
        ctx.j.release.seal_sha256 = Some("a".repeat(64));
        assert_eq!(selection_check(&ctx, Some("build@other")).unwrap_err().remedy, format!("run make release VERSION={VERSION} LINUX_HOST={HOST}; a sealed selection cannot change"));
        ctx.j.release.seal_sha256 = None;
        let record = ctx.j.sbx_smoke.remove(SBX_SMOKE_LINUX).unwrap();
        for outcome in [None, Some("blocked"), Some("failed"), Some("interrupted")] {
            if let Some(outcome) = outcome {
                let mut r = record.clone();
                r.outcome = outcome.into();
                ctx.j.sbx_smoke.insert(SBX_SMOKE_LINUX.into(), r);
            }
            let e = selection_check(&ctx, None).unwrap_err();
            assert_eq!(e.code, "sbx-selection-changed");
            assert_eq!(e.message, format!("this attempt selected Linux SBX on {HOST} and sbx.linux-x64 has not passed; omitting LINUX_HOST would drop a required check"));
            assert_eq!(
                e.remedy,
                format!("run make release VERSION={VERSION} LINUX_HOST={HOST}")
            );
        }
        ctx.j.sbx_smoke.insert(SBX_SMOKE_LINUX.into(), record);
        ctx.j.linux_host = Some("build@other".into());
        assert_eq!(
            selection_check(&ctx, Some(HOST)).unwrap_err().code,
            "state-corrupt"
        );
    }

    #[test]
    fn legacy_mac_plan_resumes_without_widening_and_explicit_admission_never_probes() {
        let a = Attempt::new("selection::legacy_mac", true);
        a.dir.with(|s| {
            s.script
                .sbx_smoke_unavailable
                .insert(SBX_SMOKE_MAC.into(), "must not probe".into());
        });
        for doctor in [false, true] {
            assert_eq!(
                a.run(Some(HOST), false, doctor).unwrap_err().code,
                "manifest-stale"
            );
        }
        assert_eq!(a.calls("dispatch "), 0);
        a.dir.with(|s| {
            s.script.sbx_smoke_unavailable.clear();
        });
        assert_eq!(a.run(None, false, false).unwrap_err().code, "killed");
        let ctx = a.ctx();
        assert_eq!(ctx.plan.sbx_smoke.len(), 1);
        selection_check(&ctx, None).unwrap();
        assert_eq!(
            selection_check(&ctx, Some(HOST)).unwrap_err().code,
            "sbx-selection-changed"
        );
        drop(ctx);
        a.run(None, false, false).unwrap();
        assert_eq!(a.calls("sbx-smoke-run sbx.linux-x64"), 0);
    }

    #[test]
    fn selected_linux_raw_evidence_is_required_and_tampering_never_licenses_omission() {
        let a = Attempt::new("selection::evidence", false);
        assert_eq!(a.run(Some(HOST), false, false).unwrap_err().code, "killed");
        let mut ctx = a.ctx();
        let original = ctx.j.sbx_smoke.remove(SBX_SMOKE_LINUX).unwrap();
        assert_eq!(verify(&ctx).unwrap_err().code, "sbx-smoke-invalid");
        ctx.j.sbx_smoke.insert(SBX_SMOKE_LINUX.into(), original);
        let file = ctx.store.path("sbx-smoke/sbx.linux-x64/raw.json");
        let raw: Value = read_json(&file).unwrap();
        for edit in [
            "steps",
            "source",
            "asset",
            "selection",
            "schema",
            "outcome",
            "deadline",
        ] {
            let mut damaged = raw.clone();
            match edit {
                "steps" => {
                    damaged["steps"].as_array_mut().unwrap().pop();
                }
                "source" => damaged["binding"]["commit"] = "f".repeat(40).into(),
                "asset" => damaged["binding"]["asset_sha256"] = "f".repeat(64).into(),
                "selection" => damaged["binding"]["selection_sha256"] = "f".repeat(64).into(),
                "schema" => damaged["binding"]["schema"] = 0.into(),
                "deadline" => {
                    damaged["outcome"] = "failed".into();
                    damaged["reason"] = "deadline".into();
                }
                _ => damaged["outcome"] = "blocked".into(),
            }
            write_json(&file, &damaged).unwrap();
            assert_eq!(
                verify(&ctx).unwrap_err().code,
                "sbx-smoke-invalid",
                "{edit}"
            );
            assert_eq!(
                selection_check(&ctx, None).unwrap_err().code,
                "sbx-smoke-invalid",
                "{edit}"
            );
        }
        write_json(&file, &raw).unwrap();
        verify(&ctx).unwrap();
        assert_eq!(a.calls("sbx-smoke-run sbx.linux-x64"), 1);
        assert_eq!(a.calls("upload "), 0);
    }

    #[test]
    fn legacy_linux_complete_omission_keeps_pinned_bytes_and_reverifies_cli_identity() {
        let a = Attempt::new("selection::legacy_linux", false);
        a.dir.with(|s| {
            let plan = s.plans.get_mut("default").unwrap();
            plan["policy_sha256"] = "a".repeat(64).into();
            plan["manifest_sha256"] = "b".repeat(64).into();
        });
        assert_eq!(a.run(Some(HOST), false, false).unwrap_err().code, "killed");
        let before = a.ctx();
        let pinned = before.j.plan_sha256.clone();
        let selection = before.j.sbx_selection.clone();
        let record = before.j.sbx_smoke[SBX_SMOKE_LINUX].clone();
        drop(before);
        a.dir.with(|s| {
            s.source
                .config
                .insert("awman.release.linuxHost".into(), "build@other".into());
        });
        assert_eq!(
            a.run(None, false, false).unwrap_err().code,
            "linux-host-changed"
        );
        a.dir.with(|s| {
            s.source
                .config
                .insert("awman.release.linuxHost".into(), HOST.into());
        });
        a.run(None, false, false).unwrap();
        let ctx = a.ctx();
        assert_eq!(ctx.j.plan_sha256, pinned);
        assert_eq!(ctx.j.sbx_selection, selection);
        assert_eq!(ctx.j.sbx_smoke[SBX_SMOKE_LINUX], record);
        assert_eq!(a.calls("sbx-smoke-run sbx.linux-x64"), 1);
        let evidence: Value = read_json(&ctx.store.path("evidence/release-evidence.json")).unwrap();
        assert_eq!(evidence["gates"][SBX_SMOKE_LINUX], "passed");
        assert_eq!(
            evidence["sbx_selection"],
            serde_json::to_value(selection).unwrap()
        );
    }

    fn rejected_linux_outcome(id: &str, outcome: &str, reason: &str, code: &str) {
        let a = Attempt::new(id, false);
        a.dir.with(|s| {
            s.script.sbx_smoke.insert(
                SBX_SMOKE_LINUX.into(),
                crate::release::forge_dir::NativeScript {
                    outcome: Some(outcome.into()),
                    reason_code: Some(reason.into()),
                    ..Default::default()
                },
            );
        });
        assert_eq!(a.run(Some(HOST), false, false).unwrap_err().code, code);
        let ctx = a.ctx();
        assert_eq!(verify(&ctx).unwrap_err().code, code);
        assert_eq!(a.calls("upload "), 0);
        assert_eq!(
            selection_check(&ctx, None).unwrap_err().code,
            "sbx-selection-changed"
        );
    }

    #[test]
    fn authentic_linux_blocked_evidence_cannot_seal() {
        rejected_linux_outcome(
            "selection::blocked",
            "blocked",
            "sbx-not-signed-in",
            "sbx-smoke-blocked",
        );
    }

    #[test]
    fn authentic_linux_product_failure_cannot_seal() {
        rejected_linux_outcome(
            "selection::failed",
            "failed",
            "readiness",
            "sbx-smoke-failed",
        );
    }

    #[test]
    fn authentic_linux_timeout_cannot_seal() {
        rejected_linux_outcome(
            "selection::deadline",
            "failed",
            "deadline",
            "sbx-smoke-failed",
        );
    }

    #[test]
    fn completed_linux_obligation_still_expires_at_the_seal() {
        let a = Attempt::new("selection::expired", false);
        assert_eq!(a.run(Some(HOST), false, false).unwrap_err().code, "killed");
        a.dir.with(|s| s.clock += awman_time::Duration::days(15));
        assert_eq!(
            a.run(None, false, false).unwrap_err().code,
            "evidence-expired"
        );
        assert_eq!(a.calls("upload "), 0);
        assert_eq!(a.calls("sbx-smoke-run sbx.linux-x64"), 1);
    }

    #[test]
    fn unfinished_drop_precedes_missing_saved_host_and_supersede_reconciles_the_frozen_target() {
        let a = Attempt::new("selection::unfinished", false);
        a.dir.with(|s| {
            s.faults.clear();
            s.faults.push(Fault {
                op: format!("sbx_smoke:{SBX_SMOKE_LINUX}"),
                nth: 1,
                effect: "crash".into(),
            });
        });
        assert_eq!(a.run(Some(HOST), false, false).unwrap_err().code, "killed");
        a.dir.with(|s| {
            s.source.config.remove("awman.release.linuxHost");
        });
        let e = a.run(None, false, false).unwrap_err();
        assert_eq!(e.code, "sbx-selection-changed");
        assert_eq!(
            e.remedy,
            format!("run make release VERSION={VERSION} LINUX_HOST={HOST}")
        );
        a.dir.with(|s| {
            s.source
                .config
                .insert("awman.release.linuxHost".into(), HOST.into());
        });
        a.run(None, true, false).unwrap();
        assert_eq!(a.calls("sbx-smoke-reconcile sbx.linux-x64"), 1);
        assert_eq!(a.calls("sbx-smoke-run sbx.linux-x64"), 1);
        assert_eq!(frozen(&a.ctx()).unwrap().hosts.len(), 1);
    }

    #[test]
    fn supersede_changes_only_unsealed_selection_and_claim_carries_frozen_host() {
        let a = Attempt::new("selection::supersede", false);
        assert_eq!(a.run(Some(HOST), false, false).unwrap_err().code, "killed");
        let ctx = a.ctx();
        let claim = a.w.forge.read_claim(&ctx.claim_key()).unwrap().unwrap();
        let doc: Value = serde_json::from_slice(&claim.files["claim.json"]).unwrap();
        assert_eq!(doc["linux_host"], HOST);
        assert_eq!(
            doc["sbx_selection"],
            serde_json::to_value(&ctx.j.sbx_selection).unwrap()
        );
        drop(ctx);
        a.run(None, true, false).unwrap();
        let ctx = a.ctx();
        assert_eq!(ctx.j.generation, 2);
        assert_eq!(frozen(&ctx).unwrap().hosts.len(), 1);
        drop(ctx);
        assert_eq!(
            a.run(Some(HOST), true, false).unwrap_err().code,
            "supersede-refused"
        );
        let archived = std::fs::read_dir(a.dir.path.join("state"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with("superseded-"));
        assert!(archived);
    }

    #[test]
    fn recovery_command_keeps_rehearsal_identity() {
        let a = Attempt::new("selection::recovery", false);
        assert_eq!(a.run(None, false, false).unwrap_err().code, "killed");
        let mut j: Journal = a.ctx().j;
        j.rehearsal = true;
        j.disposable_repo = Some("example/disposable".into());
        assert_eq!(resume_command(&j, Some(HOST), true), format!("make release VERSION={VERSION} LINUX_HOST={HOST} REHEARSE=1 REHEARSAL_REPO=example/disposable SUPERSEDE=1"));
    }
    #[test]
    fn linux_dispatch_waits_for_docker_and_counts_native_and_sbx_workers() {
        let a = Attempt::new("scheduling::linux_capacity", false);
        assert_eq!(a.run(Some(HOST), false, false).unwrap_err().code, "killed");
        let mut ctx = a.ctx();
        ctx.j.sbx_smoke.remove(SBX_SMOKE_LINUX);
        let docker = crate::manifest::release_policy::DOCKER_NATIVE;
        let completed = ctx.j.native.remove(docker).unwrap();
        tick(&mut ctx).unwrap();
        assert!(
            ctx.sbx_workers.is_empty(),
            "Docker is a dependency even with a free slot"
        );
        ctx.j.native.insert(docker.into(), completed);
        let native = ctx.plan.native("native.linux-x64").unwrap().clone();
        ctx.j.native.remove(&native.id);
        ctx.hosts.insert(
            native.id.clone(),
            ctx.w.hosts.host(&native, Some(HOST)).unwrap(),
        );
        let mut extra = ctx
            .plan
            .sbx_smoke
            .iter()
            .find(|p| p.id == SBX_SMOKE_LINUX)
            .unwrap()
            .clone();
        extra.id = "capacity-fixture".into();
        ctx.plan.sbx_smoke.push(extra);
        let (release, waiting) = std::sync::mpsc::channel::<()>();
        ctx.sbx_workers.insert(
            "capacity-fixture".into(),
            std::thread::spawn(move || {
                let _ = waiting.recv();
                Err(Stop::new("interrupted", "fixture worker stopped"))
            }),
        );
        tick(&mut ctx).unwrap();
        assert!(
            !ctx.sbx_workers.contains_key(SBX_SMOKE_LINUX),
            "two existing SSH consumers occupy both slots"
        );
        drop(release);
        ctx.sbx_workers
            .remove("capacity-fixture")
            .unwrap()
            .join()
            .unwrap()
            .unwrap_err();
        tick(&mut ctx).unwrap();
        assert!(
            ctx.sbx_workers.contains_key(SBX_SMOKE_LINUX),
            "Docker is complete and one slot is now free"
        );
        ctx.sbx_workers
            .remove(SBX_SMOKE_LINUX)
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
    }
}
