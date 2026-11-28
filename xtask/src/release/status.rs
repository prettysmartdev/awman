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
    let mut out = Vec::new();
    match w.forge.get_ref(&format!("heads/{branch}")) {
        Ok(Some(main)) => {
            let latest = w
                .forge
                .runs(ci_workflow, &main)
                .map(|r| r.into_iter().max_by_key(|r| r.id));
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

/// `Ok(())` when the receipt is bound to the recorded seal; otherwise why not.
pub fn receipt_state(store: &Store, j: &Journal) -> Result<(), String> {
    let seal: Seal = super::util::read_json(&store.path("evidence/seal.json"))
        .map_err(|_| "no seal recorded".to_string())?;
    if Some(seal.digest()) != j.release.seal_sha256 {
        return Err("evidence/seal.json differs from the recorded seal".into());
    }
    check_receipt(&store.path("evidence/receipt.json"), j, &seal).map(|_| ())
}

pub fn render(j: &Journal, w: Option<&World>, receipt: Result<(), String>) -> String {
    let mut s = format!(
        "release {}{}  commit {}  generation {}\n",
        j.version,
        if j.rehearsal { " (rehearsal)" } else { "" },
        &j.commit[..12],
        j.generation
    );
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
        s.push_str(&format!(
            "first error in {p}: [{}] {}\n  recovery: {}\n",
            e.code, e.message, e.remedy
        ));
    }
    match receipt {
        Ok(()) => s.push_str("verified: evidence/receipt.json is bound to the seal\n"),
        Err(why) if j.release.published => s.push_str(&format!(
            "published but NOT yet verified ({why}): run make release to finish public verification\n"
        )),
        Err(_) => {}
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
    for (id, n) in &j.native {
        s.push_str(&format!(
            "  {id:<20} {} {}",
            n.outcome.to_uppercase(),
            n.reason.as_deref().unwrap_or("")
        ));
        if let Some(q) = &n.sbx {
            s.push_str(&format!(
                " (sbx {}, operator label {})",
                q["cli_version"].as_str().unwrap_or("?"),
                q["operator_label"].as_str().unwrap_or("?")
            ));
        }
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
    if let Some(selection) = &j.sbx_selection {
        for h in &selection.hosts {
            let r = j.sbx_smoke.get(&h.id);
            s.push_str(&format!(
                "  {} on {}: {} {}\n",
                h.id,
                h.destination.as_deref().unwrap_or("this Mac"),
                r.map(|r| r.outcome.to_uppercase()).unwrap_or_else(|| {
                    match j.phases.get("native").map(|p| p.status) {
                        Some(Status::Running) => "RUNNING".into(),
                        Some(Status::Blocked) => "BLOCKED".into(),
                        Some(Status::Failed) => "FAILED".into(),
                        _ => "PENDING".into(),
                    }
                }),
                r.and_then(|r| r.reason.as_deref()).unwrap_or("")
            ));
        }
        if !selection.hosts.iter().any(|h| h.host == "ssh") {
            s.push_str("  sbx.linux-x64: NOT SELECTED (LINUX_HOST was not explicit)\n");
        }
        s.push_str(super::runtime_smoke::sbx::LIMITS);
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

pub fn show(dir: &Path, w: Option<&World>) -> anyhow::Result<std::process::ExitCode> {
    let store = Store::view(dir);
    match store.load() {
        Ok(Some(j)) => {
            print!("{}", render(&j, w, receipt_state(&store, &j)));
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
