//! Add a documented public Docker Hub cache without replacing runner policy.
use super::args::Args;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::process::ExitCode;

const MIRROR: &str = "https://mirror.gcr.io";

fn configure(mut input: Value) -> Result<Value> {
    let config = input
        .as_object_mut()
        .context("Docker config must be an object")?;
    let existing = config.remove("registry-mirrors").unwrap_or(json!([]));
    let existing = existing
        .as_array()
        .context("registry-mirrors must be an array")?;
    let mut mirrors = vec![json!(MIRROR)];
    for value in existing {
        let url = value.as_str().context("registry mirror must be a string")?;
        if url.trim_end_matches('/') != MIRROR {
            mirrors.push(value.clone());
        }
    }
    config.insert("registry-mirrors".into(), Value::Array(mirrors));
    Ok(input)
}

pub fn run(args: &[String]) -> Result<ExitCode> {
    let a = Args::parse(args, &["in", "out", "mirrors"], &[])?;
    ensure!(a.positional.is_empty(), "unexpected positional arguments");
    let input = serde_json::from_slice(&std::fs::read(a.need("in")?)?)?;
    let output = if let Some(path) = a.get("mirrors") {
        let mirrors = serde_json::from_slice(&std::fs::read(path)?)?;
        restore_mirrors(input, mirrors)?
    } else {
        configure(input)?
    };
    std::fs::write(a.need("out")?, serde_json::to_vec_pretty(&output)?)?;
    Ok(ExitCode::SUCCESS)
}

fn restore_mirrors(mut input: Value, mirrors: Value) -> Result<Value> {
    // `docker info` can encode an empty mirror slice as null. This is an API
    // snapshot, not daemon policy: restore it explicitly as [] to clear ours.
    let mirrors = if mirrors.is_null() {
        json!([])
    } else {
        mirrors
    };
    ensure!(
        mirrors
            .as_array()
            .context("mirror snapshot must be an array")?
            .iter()
            .all(Value::is_string),
        "mirror snapshot entries must be strings"
    );
    input
        .as_object_mut()
        .context("Docker config must be an object")?
        .insert("registry-mirrors".into(), mirrors);
    Ok(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_existing_mirrors_and_security_and_storage_settings() {
        let original = json!({"registry-mirrors":["https://existing.example"],
            "tlsverify":true,"authorization-plugins":["policy"],
            "features":{"containerd-snapshotter":true},"data-root":"/owned/data"});
        let mut expected = original.clone();
        expected["registry-mirrors"] = json!([MIRROR, "https://existing.example"]);
        assert_eq!(configure(original).unwrap(), expected);
    }

    #[test]
    fn empty_config_is_supported_and_repeated_preparation_does_not_duplicate_the_cache() {
        let once = configure(json!({})).unwrap();
        assert_eq!(once, json!({"registry-mirrors":[MIRROR]}));
        assert_eq!(configure(once.clone()).unwrap(), once);
        assert_eq!(
            configure(json!({"registry-mirrors":["https://mirror.gcr.io/"]})).unwrap(),
            once
        );
    }

    #[test]
    fn invalid_policy_is_rejected_instead_of_silently_replacing_it() {
        for bad in [
            json!(null),
            json!([]),
            json!({"registry-mirrors":null}),
            json!({"registry-mirrors":"https://existing.example"}),
            json!({"registry-mirrors":[false]}),
        ] {
            assert!(configure(bad).is_err());
        }
    }

    #[test]
    fn restoration_explicitly_clears_the_cache_and_retains_original_policy() {
        let original = json!({"tlsverify":true,"labels":["runner=owned"]});
        let mut expected = original.clone();
        expected["registry-mirrors"] = json!([]);
        assert_eq!(
            restore_mirrors(original.clone(), json!([])).unwrap(),
            expected
        );
        assert_eq!(
            restore_mirrors(original.clone(), Value::Null).unwrap(),
            expected,
            "Docker's null snapshot means no configured mirrors"
        );
        expected["registry-mirrors"] = json!(["https://existing.example/"]);
        assert_eq!(
            restore_mirrors(original, json!(["https://existing.example/"])).unwrap(),
            expected
        );
        assert!(restore_mirrors(json!({}), json!([false])).is_err());
        assert!(restore_mirrors(json!({}), json!({})).is_err());
    }
}
