//! Same-workflow shipping bytes for coverage, bound to independent job outputs.
use super::args::Args;
use crate::evidence::{actions, digest};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::{path::Path, process::ExitCode};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: u32,
    source: String,
    tree: String,
    run_id: String,
    attempt: u64,
    job: String,
    build: String,
}

fn checked_record(dir: &Path, binary: &str, provenance: &str) -> Result<Record> {
    // Fixed paths: an archive's digest manifest must not redirect verification
    // to a different file while the consumer executes `awman`.
    for (file, expected) in [("awman", binary), ("source.json", provenance)] {
        ensure!(
            digest::is_sha256(expected),
            "missing independent {file} digest"
        );
        let path = dir.join(file);
        ensure!(
            std::fs::symlink_metadata(&path)?.is_file(),
            "{file} must be a regular file"
        );
        ensure!(
            digest::sha256_file(&path)? == expected,
            "shipping input {file} digest mismatch"
        );
    }
    serde_json::from_slice(&std::fs::read(dir.join("source.json"))?)
        .context("shipping input provenance")
}

fn validate(record: &Record, source: &Value, run_id: &str, attempt: u64) -> Result<()> {
    ensure!(source["clean"] == true, "coverage checkout must be clean");
    ensure!(record.schema == 1, "unsupported shipping input schema");
    ensure!(
        source["commit"].as_str() == Some(record.source.as_str())
            && source["tree"].as_str() == Some(record.tree.as_str()),
        "shipping input source/tree mismatch"
    );
    ensure!(
        record.run_id == run_id && record.attempt > 0 && record.attempt <= attempt,
        "shipping input workflow/attempt mismatch"
    );
    ensure!(
        record.job == "artifact-linux-x64-release" && record.build == "linux-x64-release",
        "shipping input producer/build mismatch"
    );
    Ok(())
}

pub fn run(root: &Path, args: &[String]) -> Result<ExitCode> {
    let args = Args::parse(args, &["dir", "binary-sha256", "provenance-sha256"], &[])?;
    ensure!(
        args.positional.is_empty(),
        "unexpected shipping input arguments"
    );
    let dir = Path::new(args.need("dir")?).canonicalize()?;
    let record = checked_record(
        &dir,
        args.need("binary-sha256")?,
        args.need("provenance-sha256")?,
    )?;
    let source = actions::source(root)?;
    ensure!(
        source["commit"].as_str() == Some(std::env::var("GITHUB_SHA")?.as_str()),
        "coverage checkout differs from requested Actions source"
    );
    validate(
        &record,
        &source,
        &std::env::var("GITHUB_RUN_ID")?,
        std::env::var("GITHUB_RUN_ATTEMPT")?.parse()?,
    )?;
    let binary = dir.join("awman");
    let path = binary.to_str().context("shipping path must be UTF-8")?;
    ensure!(
        !path.contains(['\n', '\r']),
        "shipping path cannot contain a newline"
    );
    println!("AWMAN_TEST_ARTIFACT={path}");
    println!("AWMAN_TEST_ARTIFACT_SHA256={}", args.need("binary-sha256")?);
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};
    use serde_json::json;

    fn record() -> Value {
        json!({"schema":1,"source":"a".repeat(40),"tree":"b".repeat(40),"run_id":"7",
            "attempt":1,"job":"artifact-linux-x64-release","build":"linux-x64-release"})
    }
    fn source() -> Value {
        json!({"commit":"a".repeat(40),"tree":"b".repeat(40),"clean":true})
    }

    #[test]
    fn source_producer_and_attempt_bindings_reject_substitution() {
        let good: Record = serde_json::from_value(record()).unwrap();
        validate(&good, &source(), "7", 2).unwrap(); // Explicit reuse of attempt1, not a new execution.
        for (key, value) in [
            ("schema", json!(2)),
            ("source", json!("c".repeat(40))),
            ("tree", json!("c".repeat(40))),
            ("run_id", json!("8")),
            ("attempt", json!(0)),
            ("attempt", json!(3)),
            ("job", json!("other")),
            ("build", json!("development")),
        ] {
            let mut changed = record();
            changed[key] = value;
            let changed: Record = serde_json::from_value(changed).unwrap();
            assert!(validate(&changed, &source(), "7", 2).is_err(), "{key}");
        }
        let mut dirty = source();
        dirty["clean"] = false.into();
        assert!(validate(&good, &dirty, "7", 2).is_err());
        let mut extra = record();
        extra["executable"] = "other".into();
        assert!(serde_json::from_value::<Record>(extra).is_err());
    }

    #[test]
    fn fixed_file_hashes_reject_tampered_bytes_and_a_self_vouching_manifest() {
        let s = TestSandbox::for_test(TestCase::component("ci::coverage_shipping::tests::fixed_file_hashes_reject_tampered_bytes_and_a_self_vouching_manifest"));
        let dir = s.work();
        let provenance = serde_json::to_vec(&record()).unwrap();
        std::fs::write(dir.join("awman"), b"shipping fixture bytes").unwrap();
        std::fs::write(dir.join("source.json"), &provenance).unwrap();
        let binary_hash = digest::sha256(b"shipping fixture bytes");
        let source_hash = digest::sha256(&provenance);
        checked_record(&dir, &binary_hash, &source_hash).unwrap();
        std::fs::write(dir.join("other"), b"shipping fixture bytes").unwrap();
        std::fs::write(dir.join("awman"), b"substituted").unwrap();
        std::fs::write(dir.join("digests.json"), br#"{"binary":{"file":"other"}}"#).unwrap();
        assert!(checked_record(&dir, &binary_hash, &source_hash).is_err());
        std::fs::write(dir.join("awman"), b"shipping fixture bytes").unwrap();
        std::fs::write(dir.join("source.json"), b"substituted provenance").unwrap();
        assert!(checked_record(&dir, &binary_hash, &source_hash).is_err());
        assert!(checked_record(&dir, "", "").is_err());
        s.finish();
    }
}
