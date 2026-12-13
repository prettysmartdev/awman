//! Flake report over repeated runs of the same archive. A test that both passed
//! and failed across runs is intermittent; one that failed every time is simply
//! broken. Either makes the nightly red and the report becomes the issue body.

use super::{args::Args, verdict};
use crate::evidence::{actions, junit, schema::Outcome};
use anyhow::Result;
use anyhow::{ensure, Context};
use serde_json::Value;
use std::collections::BTreeSet;
use std::{collections::BTreeMap, path::Path, process::ExitCode};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tally {
    pub passed: u32,
    pub failed: u32,
    pub blocked: u32,
    pub skipped: u32,
    pub runs_failed: Vec<String>,
}

/// `(run name, test, outcome)` -> verdict per test.
pub fn tally(samples: &[(String, String, Outcome)]) -> BTreeMap<String, Tally> {
    let mut out: BTreeMap<String, Tally> = BTreeMap::new();
    for (run, test, outcome) in samples {
        let t = out.entry(test.clone()).or_default();
        match outcome {
            Outcome::Passed => t.passed += 1,
            other => {
                match other {
                    Outcome::Blocked => t.blocked += 1,
                    Outcome::Skipped => t.skipped += 1,
                    _ => t.failed += 1,
                }
                t.runs_failed.push(run.clone());
            }
        }
    }
    out
}

pub fn report(tally: &BTreeMap<String, Tally>, seeds: &str, runs: usize) -> (String, bool) {
    let flaky: Vec<_> = tally
        .iter()
        .filter(|(_, t)| t.passed > 0 && t.failed + t.blocked + t.skipped > 0)
        .collect();
    let broken: Vec<_> = tally
        .iter()
        .filter(|(_, t)| t.passed == 0 && t.failed + t.blocked + t.skipped > 0)
        .collect();
    let mut md = format!(
        "## Flake hunt: {runs} repeated run(s)\n\nShuffle seeds:\n\n```\n{}\n```\n\n",
        seeds.trim()
    );
    if flaky.is_empty() && broken.is_empty() {
        md.push_str("No intermittent or failing tests.\n");
    }
    for (title, list) in [
        ("Intermittent (passed and nonpassing)", &flaky),
        ("Nonpassing in every observed run", &broken),
    ] {
        if list.is_empty() {
            continue;
        }
        md.push_str(&format!("### {title}\n\n"));
        for (test, t) in list.iter() {
            md.push_str(&format!(
                "- `{test}`: {} passed, {} failed, {} blocked, {} skipped (nonpassing in {})\n",
                t.passed,
                t.failed,
                t.blocked,
                t.skipped,
                t.runs_failed.join(", ")
            ));
        }
        md.push('\n');
    }
    (md, flaky.is_empty() && broken.is_empty())
}

pub fn run(args: &[String]) -> Result<ExitCode> {
    let a = Args::parse(args, &["in", "out", "runs"], &[])?;
    let count: usize = a.need("runs")?.parse()?;
    ensure!(count > 0, "--runs must be positive");
    let root = crate::gates::root();
    let m = crate::manifest::load(&root)?;
    let suites = m
        .suites
        .iter()
        .filter(|(id, s)| {
            ["unit", "component", "boundary"].contains(&s.tier.as_str())
                && s.kind == "nextest"
                && crate::test::suite_runs_on_build(&m, id, "linux-x64-default")
        })
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    let source = actions::source(&root)?;
    let dir = Path::new(a.need("in")?);
    std::fs::create_dir_all(dir)?;
    let mut samples = Vec::new();
    let mut errors = Vec::new();
    let mut seeds = String::new();
    let mut complete = 0;
    let mut inventory = None;
    for index in 1..=count {
        let run = format!("run{index}");
        let path = dir.join(&run);
        let result = (|| -> Result<()> {
            let raw: Value = serde_json::from_slice(&std::fs::read(path.join("run.json"))?)?;
            let seed = std::fs::read_to_string(path.join("seed.txt"))?;
            ensure!(
                seed.trim()
                    == format!(
                        "run {index} seed {}",
                        raw["shuffle_seed"]
                            .as_u64()
                            .context("missing shuffle seed")?
                    ),
                "seed disagrees with run.json"
            );
            seeds.push_str(&seed);
            let producer = &raw["producer"];
            ensure!(
                producer["run_id"].as_str() == std::env::var("GITHUB_RUN_ID").ok().as_deref()
                    && producer["attempt"].as_str()
                        == std::env::var("GITHUB_RUN_ATTEMPT").ok().as_deref()
                    && producer["job"] == "flake-repeat",
                "wrong stress producer"
            );
            actions::check_run(
                &path,
                &suites,
                "linux-x64-default",
                None,
                &source,
                producer,
                &m,
            )?;
            let tests = read_results(&path, &run, &mut Vec::new())?;
            if let Some(first) = &inventory {
                ensure!(
                    first == &tests,
                    "test inventories differ across repetitions"
                );
            } else {
                inventory = Some(tests);
            }
            Ok(())
        })();
        // Read JUnit even for failed, blocked and interrupted repetitions.
        if let Err(error) = read_results(&path, &run, &mut samples) {
            errors.push(format!("{run}: {error:#}"));
        }
        match result {
            Ok(()) => complete += 1,
            Err(error) => errors.push(format!("{run}: incomplete or nonpassing: {error:#}")),
        }
    }
    let (mut md, ok) = report(&tally(&samples), &seeds, count);
    if !errors.is_empty() {
        md = md.replace("No intermittent or failing tests.\n", "");
        md.push_str(&format!(
            "### Completeness: {complete}/{count} complete passing repetitions\n\n"
        ));
        for error in &errors {
            md.push_str(&format!("- {error}\n"));
        }
    }
    std::fs::write(a.need("out")?, &md)?;
    print!("{md}");
    verdict(ok && errors.is_empty() && complete == count && !samples.is_empty())
}

fn read_results(
    dir: &Path,
    run: &str,
    samples: &mut Vec<(String, String, Outcome)>,
) -> Result<BTreeSet<String>> {
    let mut tests = BTreeSet::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "xml") {
            for result in junit::parse(&std::fs::read_to_string(path)?)? {
                ensure!(
                    tests.insert(result.test.clone()),
                    "duplicate raw JUnit test {}",
                    result.test
                );
                samples.push((run.to_string(), result.test, result.outcome));
            }
        }
    }
    ensure!(!tests.is_empty(), "no raw JUnit results");
    Ok(tests)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(run: &str, test: &str, o: Outcome) -> (String, String, Outcome) {
        (run.into(), test.into(), o)
    }

    #[test]
    fn mixed_outcomes_are_intermittent_and_red() {
        let t = tally(&[
            s("run1", "a", Outcome::Passed),
            s("run2", "a", Outcome::Failed),
            s("run1", "b", Outcome::Passed),
            s("run2", "b", Outcome::Passed),
        ]);
        let (md, ok) = report(&t, "run 1 seed 7", 2);
        assert!(!ok);
        assert!(md.contains("Intermittent") && md.contains("`a`") && !md.contains("`b`"));
        assert!(md.contains("seed 7"));
    }

    #[test]
    fn consistent_failure_is_reported_and_clean_runs_are_green() {
        let t = tally(&[
            s("run1", "c", Outcome::Failed),
            s("run2", "c", Outcome::Failed),
        ]);
        let (md, ok) = report(&t, "", 2);
        assert!(!ok && md.contains("Nonpassing in every observed run"));
        let (_, ok) = report(&tally(&[s("run1", "d", Outcome::Passed)]), "", 1);
        assert!(ok);
    }

    #[test]
    fn empty_and_preparation_only_hunts_are_errors_not_passes() {
        for preparations in [0, 5] {
            let d = tempfile::tempdir().unwrap();
            for repetition in 1..=preparations {
                let dir = d.path().join(format!("run{repetition}"));
                std::fs::create_dir(&dir).unwrap();
                std::fs::write(dir.join("preparation.txt"), "job_status=failure\n").unwrap();
            }
            let out = d.path().join("r.md");
            let result = run(&[
                "--in".into(),
                d.path().to_string_lossy().into_owned(),
                "--out".into(),
                out.to_string_lossy().into_owned(),
                "--runs".into(),
                "5".into(),
            ])
            .unwrap();
            assert_eq!(result, ExitCode::FAILURE);
            let report = std::fs::read_to_string(out).unwrap();
            assert!(report.contains("0/5 complete passing repetitions"));
            assert!(report.contains("run5: incomplete or nonpassing"));
            assert!(!report.contains("No intermittent or failing tests"));
        }
    }

    #[test]
    fn blocked_and_skipped_results_cannot_make_a_clean_report() {
        let (_, ok) = report(
            &tally(&[
                s("run1", "blocked", Outcome::Blocked),
                s("run1", "skipped", Outcome::Skipped),
            ]),
            "",
            1,
        );
        assert!(!ok);
    }

    #[test]
    fn raw_junit_is_read_even_without_an_evidence_json_summary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("junit.xml"), r#"<testsuites><testsuite><testcase classname="p::test" name="broken"><failure>LEAK: owned process survived</failure></testcase><testcase classname="p::test" name="blocked"><failure>BLOCKED[docker]: absent grant</failure></testcase></testsuite></testsuites>"#).unwrap();
        let mut samples = Vec::new();
        read_results(dir.path(), "run1", &mut samples).unwrap();
        assert_eq!(samples.len(), 2);
        assert!(samples.iter().any(|s| s.2 == Outcome::Blocked));
        assert!(samples.iter().any(|s| s.2 == Outcome::Failed));
        assert!(!report(&tally(&samples), "", 5).1);
    }
}
