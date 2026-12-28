//! `make release-status`: read-only phase table, first error and its
//! recovery, and advisory signals. Takes no lock and changes nothing.

use super::evidence::{check_receipt, Seal};
use super::journal::{Journal, Status, Store, PHASES};
use super::world::World;
use std::path::Path;

/// Advisory lines (they never block, design 3.7): the latest CI run at the
/// tip of the default branch and the latest nightly run with its age.
/// Unknown or unavailable state is shown as such, never omitted.
pub fn advisories(w: &World, ci_workflow: &str) -> Vec<String> {
    let now = w.clock.now();
    let describe = |r: Option<super::forge::RunInfo>| match r {
        Some(r) => format!(
            "{} {} ({} h ago, run {})",
            r.conclusion.clone().unwrap_or(r.status.clone()),
            r.updated.date_naive(),
            (now - r.updated).num_hours(),
            r.id
        ),
        None => "none recorded".into(),
    };
    let branch = w
        .forge
        .repo()
        .map(|r| r.default_branch)
        .unwrap_or_else(|_| "main".into());
    let mut out = vec!["advisory (not release evidence):".into()];
    match w.forge.get_ref(&format!("heads/{branch}")) {
        Ok(Some(main)) => {
            let latest = w
                .forge
                .runs(ci_workflow, &main)
                .map(|r| r.into_iter().max_by_key(|r| r.id));
            if let Ok(Some(run)) = &latest {
                let inventory = w.forge.artifacts(run.id);
                match inventory {
                    Ok(artifacts) => {
                        let expected = crate::manifest::load(&crate::gates::root());
                        if let Ok(m) = expected {
                            if let Ok(cells) = crate::manifest::validate::cells(&m, "main") {
                                let builds = cells
                                    .into_iter()
                                    .map(|c| c.build)
                                    .collect::<std::collections::BTreeSet<_>>();
                                for build in builds {
                                    let name = format!("test-inventory-main--{build}");
                                    if !artifacts.iter().any(|a| a.name == name && !a.expired) {
                                        out.push(format!("advisory inventory missing: {name} in main run {} ({}; not exact-release CI evidence)", run.id, run.conclusion.as_deref().unwrap_or(&run.status)));
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => out.push(format!(
                        "advisory inventory unavailable: main run {} ({})",
                        run.id, e.code
                    )),
                }
            }
            out.push(format!(
                "advisory: latest CI at {branch} {}: {} (does not block)",
                &main[..12.min(main.len())],
                latest
                    .map(describe)
                    .unwrap_or_else(|e| format!("unavailable ({})", e.code))
            ));
        }
        Ok(None) => out.push(format!("advisory: {branch} is unknown (does not block)")),
        Err(e) => out.push(format!(
            "advisory: CI at {branch} unavailable ({}) (does not block)",
            e.code
        )),
    }
    out.push(format!(
        "advisory: latest nightly on {branch}: {} (does not block)",
        w.forge
            .latest_run("nightly.yml", &branch)
            .map(describe)
            .unwrap_or_else(|e| format!("unavailable ({})", e.code))
    ));
    out
}

/// The images of the pinned plan, so that one without a record is shown too.
fn planned_images(store: &Store) -> Vec<String> {
    super::util::read_json::<super::plan::Plan>(&store.path("plan.json"))
        .map(|p| p.images.into_iter().map(|i| i.name).collect())
        .unwrap_or_default()
}

/// `Ok(())` when the receipt is bound to the recorded seal; otherwise why not.
pub fn receipt_state(store: &Store, j: &Journal) -> Result<(), String> {
    let seal: Seal = super::util::read_json(&store.path("evidence/seal.json"))
        .map_err(|_| "no seal recorded".to_string())?;
    if Some(seal.digest()) != j.release.seal_sha256 {
        return Err("evidence/seal.json differs from the recorded seal".into());
    }
    check_receipt(&store.path("evidence/receipt.json"), j, &seal).map(|_| ())
}

pub fn render(
    j: &Journal,
    images: &[String],
    w: Option<&World>,
    receipt: Result<(), String>,
) -> String {
    let mut s = format!(
        "release {}{}  commit {}  generation {}\n",
        j.version,
        if j.rehearsal { " (rehearsal)" } else { "" },
        &j.commit[..12],
        j.generation
    );
    s.push_str(&format!(
        "release CI (exact commit): {} (run {})\n",
        if j.ci.verified_sha256.is_some() {
            "verified evidence"
        } else {
            "unfinished"
        },
        j.ci.dispatch
            .run_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "not dispatched".into())
    ));
    s.push_str(&format!(
        "  KVM/Docker host: {}\n",
        j.linux_host.as_deref().unwrap_or("not recorded")
    ));
    for p in PHASES {
        let rec = j.phases.get(*p).cloned().unwrap_or_default();
        let status = match rec.status {
            Status::Pending => "pending",
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "FAILED",
            Status::Blocked => "BLOCKED",
        };
        let took = match (rec.started, rec.finished) {
            (Some(a), Some(b)) => format!("{} s", (b - a).num_seconds()),
            _ => String::new(),
        };
        s.push_str(&format!("  {p:<10} {status:<8} {took}\n"));
    }
    if let Some((p, e)) = PHASES
        .iter()
        .filter_map(|p| {
            j.phases
                .get(*p)
                .and_then(|r| r.error.clone())
                .map(|e| (p, e))
        })
        .next()
    {
        let recovery = format!(
            "{}; {}: {}",
            e.remedy.split("make release").next().unwrap_or(&e.remedy),
            if super::error::needs_supersede(&e.code) && j.release.seal_sha256.is_none() {
                "start one new attempt after correcting source/kit evidence"
            } else {
                "resume with"
            },
            super::run::journal_command(
                j,
                super::error::needs_supersede(&e.code) && j.release.seal_sha256.is_none()
            )
        );
        s.push_str(&format!(
            "first error in {p}: [{}] {}\n  recovery: {recovery}\n",
            e.code, e.message
        ));
    }
    let receipt_ok = receipt.is_ok();
    match receipt {
        Ok(()) => s.push_str("verified: evidence/receipt.json is bound to the seal\n"),
        Err(why) if j.release.published => s.push_str(&format!(
            "published but NOT yet verified ({why}): resume with: {}\n",
            super::run::journal_command(j, false)
        )),
        Err(_) => {}
    }
    let verified = receipt_ok && j.publishes_images();
    let run = |d: Option<&super::journal::Dispatch>| {
        d.and_then(|d| d.run_id)
            .map(|id| format!("run {id}"))
            .unwrap_or_else(|| "not dispatched".into())
    };
    let recorded = j.images.keys().filter(|n| !images.contains(n));
    for name in images.iter().chain(recorded) {
        if let Some(l) = j.images_left_out.iter().find(|l| &l.name == name) {
            s.push_str(&format!(
                "  image {name}: LEFT OUT by WITHOUT_IMAGES ({}); after the release, {} adds it\n",
                l.reason,
                super::phases::images::late_command(&j.version, name)
            ));
            continue;
        }
        let Some(r) = j.images.get(name) else {
            let build = run(j.images_run.as_ref().map(|r| &r.dispatch));
            s.push_str(&format!("  image {name}: pending ({build})\n"));
            continue;
        };
        let state = if !r.pushed {
            "built (rehearsal: not pushed)"
        } else if verified {
            "verified"
        } else if j.images_tagged.contains(name) {
            "tagged"
        } else {
            "pushed; version tag pending"
        };
        s.push_str(&format!(
            "  image {name}: {state} {}@{}\n",
            r.repository, r.index
        ));
    }
    if let Some(check) = &j.images_tag_check {
        let passed = check.passed_seal.is_some() && check.passed_seal == j.release.seal_sha256;
        s.push_str(&format!(
            "  image tagging dry run: {} ({})\n",
            if passed { "passed" } else { "not passed" },
            run(Some(&check.dispatch))
        ));
    }
    for id in [
        crate::manifest::release_policy::APPLE_NATIVE,
        crate::manifest::release_policy::DOCKER_NATIVE,
    ] {
        if !j.native.contains_key(id) {
            let status = match j.phases.get("native").map(|p| p.status) {
                Some(Status::Running) => "RUNNING",
                Some(Status::Blocked) => "BLOCKED",
                Some(Status::Failed) => "FAILED",
                _ => "PENDING",
            };
            s.push_str(&format!(
                "  {id}: {status} (no complete verified result yet)\n"
            ));
        }
    }
    for (id, n) in &j.native_stage {
        if j.native.contains_key(id) {
            continue;
        }
        s.push_str(&format!(
            "  native {id}: {} on {} since {} (allocation {})",
            if n.stage == "done" {
                "result awaiting verification"
            } else {
                &n.stage
            },
            n.host.as_deref().unwrap_or("recorded host"),
            n.since
                .map(|d| d.to_rfc3339())
                .unwrap_or_else(|| "unavailable".into()),
            n.allocation
                .as_deref()
                .map(|a| &a[..a.len().min(12)])
                .unwrap_or("retained intent")
        ));
        for blob in &n.blobs {
            s.push_str(&format!(
                "; {} {:.1} MB ({})",
                blob.role,
                blob.bytes as f64 / 1_000_000.0,
                if blob.reused { "cached" } else { "sent" }
            ));
        }
        s.push('\n');
    }
    for (id, n) in &j.native {
        s.push_str(&format!(
            "  {id:<20} {} {}",
            n.outcome.to_uppercase(),
            n.reason.as_deref().unwrap_or("")
        ));
        if let Some(service) = &n.service {
            s.push_str(&format!(
                " (service {}, CLI {}, version {}, digest {})",
                service["kind"].as_str().unwrap_or("?"),
                service["cli_path"].as_str().unwrap_or("?"),
                service["server_version"]
                    .as_str()
                    .or_else(|| service["service_version"].as_str())
                    .unwrap_or("?"),
                service["cli_sha256"].as_str().unwrap_or("?")
            ));
        }
        s.push('\n');
    }
    let active: f64 = j.invocations.iter().map(|i| i.monotonic_seconds).sum();
    s.push_str(&format!(
        "controller: {} invocation(s), {active:.0} s of controller time (monotonic)\n",
        j.invocations.len()
    ));
    if let Some(w) = w {
        let (minutes, missed) = j.target(w.clock.now());
        s.push_str(&format!(
            "elapsed: {minutes} min since {}{}\n",
            if j.decided_at.is_some() {
                "the recorded decision"
            } else {
                "admission"
            },
            if missed { " - hour target MISSED" } else { "" }
        ));
        for line in advisories(w, "ci.yml") {
            s.push_str(&line);
            s.push('\n');
        }
    }
    s
}

pub fn show(
    dir: &Path,
    w: Option<&World>,
    version: &str,
    mode: &str,
) -> anyhow::Result<std::process::ExitCode> {
    let store = Store::view(dir);
    match legacy_status(&store, w, version, mode) {
        Ok(Some(line)) => {
            println!("{line}");
            println!("{}", timing_line(dir, None));
            return Ok(std::process::ExitCode::SUCCESS);
        }
        Err(e) => return Ok(e.report()),
        Ok(None) => {}
    }
    match store.load() {
        Ok(Some(j)) => {
            print!(
                "{}",
                render(&j, &planned_images(&store), w, receipt_state(&store, &j))
            );
            print!("{}", readiness(&store));
            println!(
                "{}",
                timing_line(dir, j.timing.as_ref().map(|m| m.sample_id.as_str()))
            );
            Ok(std::process::ExitCode::SUCCESS)
        }
        Ok(None) => {
            println!("no release attempt recorded in {}", dir.display());
            Ok(std::process::ExitCode::SUCCESS)
        }
        Err(stop) => Ok(stop.report()),
    }
}

/// `timing: <verdict> (<reasons>); …` for the attempt directory, with the
/// report command. Read-only; a measurement result never changes status.
pub fn timing_line(dir: &Path, sample_id: Option<&str>) -> String {
    if let Some(id) = sample_id {
        let root = dir.parent().unwrap_or(dir);
        return format!(
            "{}\n  timing report: cargo xtask release timings --ledger {}",
            super::timing_report::lineage_summary(root, id),
            root.display()
        );
    }
    let summary = match super::timing::load_ledgers(&[dir.join(super::timing::LEDGER_FILE)]) {
        Ok(ledger) => {
            let mut a =
                super::timing::analyze(&ledger, &super::timing::ValidationOptions::default());
            // The journal names this attempt's lineage; other lineages in
            // the same directory (refused admissions) are not its status.
            if let Some(id) = sample_id {
                if a.samples.iter().any(|s| s.sample_id == id) {
                    a.samples.retain(|s| s.sample_id == id);
                }
            }
            super::timing::summary(&a)
        }
        Err(_) => "timing: UNMEASURED (no timing ledger recorded)".into(),
    };
    format!(
        "{summary}\n  timing report: cargo xtask release timings --ledger {}",
        dir.display()
    )
}

fn readiness(store: &Store) -> String {
    let Ok(report) = super::util::read_json::<super::preflight::record::PreflightReport>(
        &store.path("preflight/report.json"),
    ) else {
        return String::new();
    };
    let mut out = String::from("environment readiness (never candidate evidence):\n");
    for c in report.checks {
        let how = match c.how {
            super::preflight::record::How::ExercisedCached {
                observed, expires, ..
            } => format!("exercised (cached, observed {observed}, expires {expires})"),
            super::preflight::record::How::Exercised => "exercised".into(),
            super::preflight::record::How::Inspected => "inspected".into(),
            super::preflight::record::How::NotExercised { reason } => {
                format!("NOT EXERCISED: {reason}")
            }
        };
        out.push_str(&format!(
            "  {} on {}: {how} {:?}\n",
            c.id,
            c.host.destination.as_deref().unwrap_or(&c.host.role),
            c.outcome
        ));
    }
    out
}

fn legacy_status(
    store: &Store,
    w: Option<&World>,
    version: &str,
    mode: &str,
) -> super::error::Step<Option<String>> {
    let (doc, local) = match store.load()? {
        Some(j) if j.schema == 1 => {
            let d = super::evidence::ClaimDoc::identity(&j);
            (d, Some(j))
        }
        Some(j) => {
            super::run::check_retained_evidence(store, &j)?;
            return Ok(None);
        }
        None => {
            let Some(w) = w else { return Ok(None) };
            let Some((_, doc)) = super::run::retained_claim(w, store, version, mode)? else {
                return Ok(None);
            };
            if doc.schema != 1 {
                return Ok(Some(format!(
                    "no local journal, remote schema 2 claim for {} generation {} commit {}",
                    doc.version, doc.generation, doc.commit
                )));
            }
            (doc, None)
        }
    };
    let tag = if doc.mode == "disposable" {
        format!("rehearsal-{}-{}", doc.version, doc.nonce)
    } else {
        doc.version.clone()
    };
    // An unreachable forge is unknown publication state, never "not published".
    let published_remote = w.and_then(|w| {
        w.forge
            .releases()
            .ok()
            .map(|rs| rs.iter().any(|r| r.tag == tag && !r.draft))
    });
    let tagged_remote = w.and_then(|w| w.forge.tag(&tag).ok().map(|t| t.is_some()));
    let status =
        if local.as_ref().is_some_and(|j| j.release.published) || published_remote == Some(true) {
            "published"
        } else if local.as_ref().is_some_and(|j| j.release.tag) || tagged_remote == Some(true) {
            "tagged"
        } else if doc.seal_sha256.is_some()
            || store.path("evidence/seal.json").exists()
            || local.as_ref().is_some_and(|j| j.done("seal"))
        {
            "sealed"
        } else if published_remote.is_none() || tagged_remote.is_none() {
            "unsealed locally, tag and publication state unavailable"
        } else {
            "unsealed"
        };
    let remedy = if status.starts_with("unsealed locally") {
        "restore GitHub access and rerun status; SUPERSEDE=1 refuses a tagged or published attempt"
    } else if status != "unsealed" {
        "finish or reverify with original pinned tooling, or choose a new version"
    } else if super::legacy::ownership(store).is_err() {
        "reconcile cleanup with the original pinned tooling"
    } else {
        "cannot resume, use SUPERSEDE=1 with the original DECIDED_AT"
    };
    let decision = doc
        .decided_at_raw
        .or_else(|| doc.decided_at.map(|d| d.to_rfc3339()))
        .unwrap_or_else(|| "unavailable".into());
    Ok(Some(format!(
        "legacy schema 1 (read-only) {} generation {} commit {} owner {} {status}\nDECIDED_AT={decision}\n{remedy}",
        doc.version, doc.generation, doc.commit, doc.owner.id
    )))
}

#[cfg(test)]
mod timing_tests {
    use super::*;
    use awman_test_support::TestSandbox;

    #[test]
    fn status_reports_unmeasured_and_legacy_timing_without_claiming_completeness() {
        let s = TestSandbox::named("release::status::timing_line");
        let line = timing_line(s.root(), None);
        assert!(line.starts_with("timing: UNMEASURED"), "{line}");
        assert!(line.contains("cargo xtask release timings --ledger"));
        std::fs::write(
            s.root().join(super::super::timing::LEDGER_FILE),
            "{\"at\":\"2026-10-01T10:00:00+00:00\",\"phase\":\"preflight\",\"event\":\"start\",\"detail\":\"\"}\n",
        )
        .unwrap();
        let line = timing_line(s.root(), None);
        assert!(
            line.starts_with("timing: INCOMPLETE (legacy-ledger"),
            "{line}"
        );
    }
}
