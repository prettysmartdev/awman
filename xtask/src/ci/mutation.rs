//! Partition the existing daily sample without changing which mutants or tests
//! are selected. A completed diagnostic may report survivors; missing outcomes
//! or a failed baseline are never complete evidence.

use super::args::Args;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::ExitCode,
};

pub const PARTITIONS: usize = 128;
const DAILY_SHARDS: usize = 40;

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let result = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    ensure!(
        result.status.success(),
        "reading mutation source identity failed"
    );
    Ok(String::from_utf8(result.stdout)?.trim().into())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Plan {
    source: String,
    tree: String,
    run: String,
    attempt: String,
    daily_shard: usize,
    mutants: Vec<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Partition {
    plan: Plan,
    partition: usize,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_slice(&std::fs::read(path)?)
        .with_context(|| format!("reading {}", path.display()))
}

fn write(path: &Path, value: &impl Serialize) -> Result<()> {
    std::fs::write(path, serde_json::to_vec_pretty(value)?)?;
    Ok(())
}

fn identities(values: &[Value]) -> Result<BTreeSet<String>> {
    // The list command and outcomes serialize struct fields in different
    // orders. Object order is not part of a mutant's identity, including when
    // another workspace dependency enables serde_json's preserve_order feature.
    fn canonical(value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), canonical(value)))
                    .collect::<BTreeMap<_, _>>()
                    .into_iter()
                    .collect(),
            ),
            Value::Array(values) => Value::Array(values.iter().map(canonical).collect()),
            other => other.clone(),
        }
    }
    let mut set = BTreeSet::new();
    for value in values {
        ensure!(
            value["file"].is_string() && value["replacement"].is_string(),
            "invalid mutant identity"
        );
        ensure!(
            set.insert(serde_json::to_string(&canonical(value))?),
            "duplicate mutant"
        );
    }
    Ok(set)
}

fn selection(plan: &Plan, partition: usize) -> Result<Vec<Value>> {
    ensure!(
        plan.daily_shard < DAILY_SHARDS && partition < PARTITIONS,
        "invalid mutation shard"
    );
    Ok(plan
        .mutants
        .iter()
        .skip(partition)
        .step_by(PARTITIONS)
        .cloned()
        .collect())
}

fn verify(expected: &[Value], inventory: &[Value], outcomes: &Value) -> Result<usize> {
    let expected = identities(expected)?;
    ensure!(
        identities(inventory)? == expected,
        "mutation inventory differs from its plan"
    );
    let rows = outcomes["outcomes"]
        .as_array()
        .context("missing mutation outcomes")?;
    let mut baseline = 0;
    let mut found = Vec::new();
    let mut missed = 0;
    for row in rows {
        if row["scenario"] == "Baseline" {
            baseline += 1;
            ensure!(
                row["summary"] == "Success",
                "mutation baseline did not pass"
            );
            for phase in ["Build", "Test"] {
                ensure!(
                    row["phase_results"].as_array().is_some_and(|phases| phases
                        .iter()
                        .any(|p| p["phase"] == phase && p["process_status"] == "Success")),
                    "baseline lacks successful {phase}"
                );
            }
        } else {
            let mutant = row["scenario"]
                .get("Mutant")
                .context("invalid mutation scenario")?;
            match row["summary"].as_str() {
                Some("MissedMutant") => missed += 1,
                Some("CaughtMutant" | "Unviable") => {}
                _ => bail!("mutant did not complete: {}", row["summary"]),
            }
            ensure!(
                row["phase_results"]
                    .as_array()
                    .is_some_and(|p| !p.is_empty()),
                "mutant lacks execution evidence"
            );
            found.push(mutant.clone());
        }
    }
    ensure!(baseline == 1, "expected one passing mutation baseline");
    ensure!(
        identities(&found)? == expected,
        "missing, duplicate or unexpected mutation outcomes"
    );
    ensure!(
        outcomes["total_mutants"].as_u64() == Some(expected.len() as u64),
        "mutation outcome count differs from plan"
    );
    Ok(missed)
}

pub fn run(root: &Path, args: &[String]) -> Result<ExitCode> {
    let (command, rest) = args.split_first().context("mutation subcommand required")?;
    let a = Args::parse(
        rest,
        &[
            "inventory",
            "daily-shard",
            "out",
            "plan",
            "partition",
            "expected",
            "results",
            "dir",
        ],
        &[],
    )?;
    match command.as_str() {
        "plan" => {
            let mutants: Vec<Value> = read(Path::new(a.need("inventory")?))?;
            ensure!(!mutants.is_empty(), "empty daily mutation inventory");
            identities(&mutants)?;
            let daily_shard = a.need("daily-shard")?.parse()?;
            ensure!(daily_shard < DAILY_SHARDS, "invalid daily mutation shard");
            let plan = Plan {
                source: git(root, &["rev-parse", "HEAD"])?,
                tree: git(root, &["rev-parse", "HEAD^{tree}"])?,
                run: std::env::var("GITHUB_RUN_ID")?,
                attempt: std::env::var("GITHUB_RUN_ATTEMPT")?,
                daily_shard,
                mutants,
            };
            write(Path::new(a.need("out")?), &plan)?;
        }
        "partition" => {
            let plan: Plan = read(Path::new(a.need("plan")?))?;
            let partition = a.need("partition")?.parse()?;
            selection(&plan, partition)?;
            ensure!(
                plan.source == git(root, &["rev-parse", "HEAD"])?
                    && plan.tree == git(root, &["rev-parse", "HEAD^{tree}"])?,
                "mutation plan names another source"
            );
            ensure!(
                plan.run == std::env::var("GITHUB_RUN_ID")?
                    && plan.attempt == std::env::var("GITHUB_RUN_ATTEMPT")?,
                "mutation plan names another run or attempt"
            );
            println!(
                "shard={}/{}",
                plan.daily_shard + DAILY_SHARDS * partition,
                DAILY_SHARDS * PARTITIONS
            );
            write(Path::new(a.need("out")?), &Partition { plan, partition })?;
        }
        "check" => {
            let expected: Partition = read(Path::new(a.need("expected")?))?;
            let dir = Path::new(a.need("results")?);
            let missed = verify(
                &selection(&expected.plan, expected.partition)?,
                &read::<Vec<Value>>(&dir.join("mutants.json"))?,
                &read::<Value>(&dir.join("outcomes.json"))?,
            )?;
            println!(
                "partition {} completed; {missed} surviving mutants remain findings",
                expected.partition
            );
        }
        "reconcile" => {
            let plan: Plan = read(Path::new(a.need("plan")?))?;
            let mut partitions = BTreeSet::new();
            let mut all = Vec::new();
            let mut missed = 0;
            for entry in std::fs::read_dir(a.need("dir")?)? {
                let dir = entry?.path();
                let part: Partition = read(&dir.join("expected.json"))?;
                ensure!(part.plan == plan, "mutation partition names another plan");
                ensure!(
                    partitions.insert(part.partition),
                    "duplicate mutation partition"
                );
                let expected = selection(&plan, part.partition)?;
                missed += verify(
                    &expected,
                    &read::<Vec<Value>>(&dir.join("mutants.out/mutants.json"))?,
                    &read::<Value>(&dir.join("mutants.out/outcomes.json"))?,
                )?;
                all.extend(expected);
            }
            ensure!(
                partitions == (0..PARTITIONS).collect(),
                "missing mutation partitions"
            );
            ensure!(
                identities(&all)? == identities(&plan.mutants)?,
                "daily mutation inventory is incomplete"
            );
            let report = format!("{} selected mutants completed across {PARTITIONS} partitions; {missed} surviving mutants remain findings.\n", all.len());
            std::fs::write(a.need("out")?, &report)?;
            print!("{report}");
        }
        _ => bail!("unknown mutation subcommand {command}"),
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mutant(n: usize) -> Value {
        json!({"file": format!("src/data/{n}.rs"), "replacement": "false"})
    }
    fn outcomes(values: &[Value]) -> Value {
        let mut rows = vec![
            json!({"scenario":"Baseline","summary":"Success","phase_results":[{"phase":"Build","process_status":"Success"},{"phase":"Test","process_status":"Success"}]}),
        ];
        rows.extend(values.iter().map(|m| json!({"scenario":{"Mutant":m},"summary":"MissedMutant","phase_results":[{"phase":"Test","process_status":"Success"}]})));
        json!({"outcomes":rows,"total_mutants":values.len()})
    }

    #[test]
    fn partitions_preserve_every_daily_sample_without_overlap() {
        for daily_shard in 0..DAILY_SHARDS {
            let source: Vec<_> = (0..5_123)
                .filter(|i| i % DAILY_SHARDS == daily_shard)
                .map(mutant)
                .collect();
            let plan = Plan {
                source: "s".into(),
                tree: "t".into(),
                run: "r".into(),
                attempt: "1".into(),
                daily_shard,
                mutants: source.clone(),
            };
            let mut selected = Vec::new();
            for partition in 0..PARTITIONS {
                let items = selection(&plan, partition).unwrap();
                let nested: Vec<_> = (0..5_123)
                    .filter(|i| {
                        i % (DAILY_SHARDS * PARTITIONS) == daily_shard + DAILY_SHARDS * partition
                    })
                    .map(mutant)
                    .collect();
                assert_eq!(items, nested);
                selected.extend(items);
            }
            assert_eq!(identities(&selected).unwrap(), identities(&source).unwrap());
        }
    }

    #[test]
    fn survivors_are_retained_but_incomplete_or_duplicate_outcomes_fail() {
        let items = vec![mutant(1), mutant(2)];
        let complete = outcomes(&items);
        assert_eq!(verify(&items, &items, &complete).unwrap(), 2);
        let mut missing = complete.clone();
        missing["outcomes"].as_array_mut().unwrap().pop();
        assert!(verify(&items, &items, &missing).is_err());
        let mut duplicate = complete.clone();
        duplicate["outcomes"]
            .as_array_mut()
            .unwrap()
            .push(complete["outcomes"][1].clone());
        assert!(verify(&items, &items, &duplicate).is_err());
        assert!(verify(&items, &[mutant(1)], &complete).is_err());
    }

    #[test]
    fn failed_baselines_and_unfinished_mutants_never_satisfy_the_plan() {
        let items = vec![mutant(1)];
        for summary in ["Failure", "Timeout", "Success"] {
            let mut bad = outcomes(&items);
            bad["outcomes"][1]["summary"] = json!(summary);
            assert!(verify(&items, &items, &bad).is_err());
        }
        let mut bad = outcomes(&items);
        bad["outcomes"][0]["phase_results"] = json!([]);
        assert!(verify(&items, &items, &bad).is_err());
    }
}
