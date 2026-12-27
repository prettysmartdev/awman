//! Workflow security checks operate on YAML nodes, including resolved aliases.
//! Job dependencies may carry artifacts, outputs, or explicitly consumed verdicts;
//! a bare ordering edge needs a named rationale below.
use serde_yaml::Value;

fn text(v: &Value) -> String {
    serde_yaml::to_string(v).unwrap_or_default()
}
fn strings(v: &Value) -> Vec<&str> {
    if let Some(s) = v.as_str() {
        vec![s]
    } else {
        v.as_sequence()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    }
}
/// A release may choose its hosted OS with a finite literal mapping. An
/// arbitrary output/expression is not evidence that a runner is hosted.
fn hosted_mapping(labels: &str) -> bool {
    let Some(expr) = labels
        .trim()
        .strip_prefix("${{")
        .and_then(|s| s.strip_suffix("}}"))
    else {
        return false;
    };
    let hosted = [
        "ubuntu-22.04",
        "ubuntu-24.04",
        "ubuntu-24.04-arm",
        "macos-15",
        "windows-2025",
    ];
    let literal = |s: &str| {
        s.trim()
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .map(str::to_owned)
    };
    expr.split("||").all(|arm| {
        if let Some((cond, runner)) = arm.split_once("&&") {
            let Some(asset) = cond
                .trim()
                .strip_prefix("inputs.asset == ")
                .and_then(literal)
            else {
                return false;
            };
            [
                "awman-linux-amd64",
                "awman-linux-arm64",
                "awman-macos-arm64",
                "awman-windows-amd64.exe",
            ]
            .contains(&asset.as_str())
                && literal(runner).is_some_and(|s| hosted.contains(&s.as_str()))
        } else {
            literal(arm).is_some_and(|s| hosted.contains(&s.as_str()))
        }
    })
}
/// The image workflows build one job per architecture from a matrix. That is
/// admitted only when every value the matrix can give `runs-on` is a literal
/// hosted label.
fn hosted_matrix(job: &Value) -> bool {
    if job["runs-on"].as_str().map(str::trim) != Some("${{ matrix.platform.runner }}") {
        return false;
    }
    let hosted = ["ubuntu-24.04", "ubuntu-24.04-arm"];
    job["strategy"]["matrix"]["platform"]
        .as_sequence()
        .is_some_and(|rows| {
            !rows.is_empty()
                && rows
                    .iter()
                    .all(|row| row["runner"].as_str().is_some_and(|r| hosted.contains(&r)))
        })
}
/// Workflows that may write packages. They must not be startable from a pull
/// request or by another workflow, must not read secrets and must not run
/// local actions.
fn publishes_images(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(path),
        "images.yml" | "images-tag.yml"
    )
}
fn allowed_write(path: &str, job: &str, scope: &str) -> bool {
    matches!(
        (path.rsplit('/').next().unwrap_or(path), job, scope),
        ("release.yml", "produce", "id-token" | "attestations")
            | ("fixtures.yml", "publish", "contents")
            | ("fixtures.yml", "build", "id-token" | "attestations")
            | ("nightly.yml", "flake-hunt", "issues")
            // Default agent images (issue #204). Packages are written with the
            // job's own token, only by these jobs, and neither workflow has a
            // pull-request or workflow_call trigger (checked in `verify`).
            | (
                "images.yml",
                "publish",
                "packages" | "id-token" | "attestations"
            )
            | ("images.yml", "cleanup", "packages")
            | ("images.yml", "report", "issues")
            | ("images-tag.yml", "tag", "packages")
    )
}
fn permissions(path: &str, job: &str, value: &Value, out: &mut Vec<String>) {
    if let Some(map) = value.as_mapping() {
        for (scope, level) in map {
            let scope = scope.as_str().unwrap_or("");
            let level = level.as_str().unwrap_or("");
            if !["none", "read", "write"].contains(&level)
                || (level == "write" && !allowed_write(path, job, scope))
            {
                out.push(format!(
                    "{path}: job {job} has unreviewed permission {scope}={level}"
                ));
            }
        }
    } else if value.as_str() != Some("read-all") {
        out.push(format!(
            "{path}: job {job} requires explicit read-only or reviewed permission mapping"
        ));
    }
}
fn ordering_reason(path: &str, job: &str, need: &str) -> Option<&'static str> {
    match (path.rsplit('/').next().unwrap_or(path), job, need) {
        // These are admission edges. Their jobs build from the checked-out commit,
        // not a preceding job's compiler output.
        // Trends intentionally sample only completed runs; full must finish first.
        ("nightly.yml", "ci-trends", "full") => Some("completed-run sampling barrier"),
        // Old nightlies are removed only after tonight's tags have moved.
        ("images.yml", "cleanup", "publish") => Some("clean up after the nightly tags moved"),
        // The report reads the records that the whole run left behind.
        ("images.yml", "report", "verdict") => Some("report after every record is uploaded"),
        _ => None,
    }
}

pub fn verify(path: &str, input: &str) -> Vec<String> {
    let doc: Value = match serde_yaml::from_str(input) {
        Ok(v) => v,
        Err(e) => return vec![format!("{path}: invalid workflow YAML: {e}")],
    };
    let mut out = Vec::new();
    let triggers = &doc["on"];
    if triggers.get("pull_request_target").is_some()
        || strings(triggers).contains(&"pull_request_target")
    {
        out.push(format!("{path}: pull_request_target is forbidden"));
    }
    if publishes_images(path) {
        for trigger in [
            "pull_request",
            "workflow_call",
            "push",
            "merge_group",
            "workflow_run",
            "issue_comment",
        ] {
            if triggers.get(trigger).is_some() || strings(triggers).contains(&trigger) {
                out.push(format!(
                    "{path}: a workflow that may write packages must not have the {trigger} trigger"
                ));
            }
        }
    }
    permissions(path, "<workflow>", &doc["permissions"], &mut out);
    let Some(jobs) = doc["jobs"].as_mapping() else {
        out.push(format!("{path}: missing jobs mapping"));
        return out;
    };
    for (id, job) in jobs {
        let id = id.as_str().unwrap_or("<invalid>");
        let effective = job.get("permissions").unwrap_or(&doc["permissions"]);
        permissions(path, id, effective, &mut out);
        let body = text(job);
        let labels = text(&job["runs-on"]);
        let hardware = labels.contains("self-hosted")
            || (labels.contains("${{")
                && !(path.ends_with("release.yml")
                    && hosted_mapping(job["runs-on"].as_str().unwrap_or("")))
                && !((publishes_images(path) || path.ends_with("images-check.yml"))
                    && hosted_matrix(job)));
        if hardware {
            out.push(format!(
                "{path}: self-hosted/dynamic job {id} is forbidden; use explicit hosted labels"
            ));
        }
        if job.get("environment").is_some() {
            out.push(format!("{path}: job {id} must not require an environment"));
        }
        if path.ends_with("release.yml") || publishes_images(path) {
            if body.contains("secrets.")
                || body.contains("secrets[")
                || job.get("secrets").is_some()
            {
                out.push(format!("{path}: job {id} must not consume secrets"));
            }
            for step in job["steps"].as_sequence().into_iter().flatten() {
                if step["uses"].as_str().is_some_and(|s| s.starts_with("./")) {
                    out.push(format!("{path}: job {id} must not execute local actions"));
                }
            }
        }
        let download = body.contains("actions/download-artifact@")
            || body.contains("gh run download")
            || body.contains("*download");
        for need in strings(&job["needs"]) {
            if !jobs.contains_key(Value::String(need.into())) {
                out.push(format!("{path}: job {id} needs nonexistent job {need}"));
            }
            let consumes = download
                || body.contains(&format!("needs.{need}.outputs"))
                || body.contains(&format!("needs.{need}.result"))
                || body.contains("toJSON(needs)")
                || body.contains("toJson(needs)");
            if !consumes && ordering_reason(path, id, need).is_none() {
                out.push(format!("{path}: job {id} needs {need} without artifacts, outputs, verdict, or reviewed ordering reason"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unreviewed_write_scopes_and_privileged_trigger() {
        let errors = verify("w.yml", "on: [pull_request_target]\npermissions: write-all\njobs:\n  x:\n    permissions: {contents: write}\n").join("\n");
        assert!(errors.contains("pull_request_target"));
        assert!(errors.contains("explicit read-only"));
        assert!(errors.contains("contents=write"));
    }
    #[test]
    fn rejects_unprotected_hardware_and_unconsumed_dependencies() {
        let errors = verify("w.yml", "permissions: {contents: read}\njobs:\n  a: {}\n  x:\n    needs: [a, absent]\n    runs-on: [self-hosted, macOS]\n").join("\n");
        assert!(errors.contains("self-hosted/dynamic"));
        assert!(errors.contains("needs a without"));
        assert!(errors.contains("nonexistent job absent"));
    }
    #[test]
    fn consumed_outputs_and_verdicts_need_no_artifact_transfer() {
        assert!(verify("w.yml", "permissions: {contents: read}\njobs:\n  a: {}\n  x:\n    needs: a\n    if: ${{ needs.a.result == 'success' }}\n").is_empty());
    }
}

#[cfg(test)]
mod image_workflow_tests {
    use super::*;

    const BASE: &str = "permissions: {contents: read}\njobs:\n  publish:\n    runs-on: ubuntu-24.04\n    permissions: {contents: read, packages: write}\n";

    #[test]
    fn packages_write_is_admitted_only_in_the_image_publish_jobs() {
        assert!(verify(
            "images.yml",
            &format!("on: {{workflow_dispatch: {{}}}}\n{BASE}")
        )
        .is_empty());
        for other in ["ci.yml", "nightly.yml", "release.yml", "images-check.yml"] {
            let errors =
                verify(other, &format!("on: {{workflow_dispatch: {{}}}}\n{BASE}")).join("\n");
            assert!(errors.contains("packages=write"), "{other}: {errors}");
        }
        let build = BASE.replace("publish:", "agent:");
        let errors = verify(
            "images.yml",
            &format!("on: {{workflow_dispatch: {{}}}}\n{build}"),
        )
        .join("\n");
        assert!(
            errors.contains("job agent has unreviewed permission packages=write"),
            "{errors}"
        );
    }

    #[test]
    fn a_publishing_workflow_cannot_start_from_a_pull_request_or_read_secrets() {
        for trigger in ["pull_request", "workflow_call", "push"] {
            let errors =
                verify("images.yml", &format!("on: {{{trigger}: {{}}}}\n{BASE}")).join("\n");
            assert!(
                errors.contains(&format!("must not have the {trigger} trigger")),
                "{errors}"
            );
        }
        let secret = format!(
            "on: {{workflow_dispatch: {{}}}}\n{BASE}    env: {{T: \"${{{{ secrets.X }}}}\"}}\n"
        );
        assert!(
            verify("images-tag.yml", &secret.replace("publish:", "tag:"))
                .join("\n")
                .contains("must not consume secrets")
        );
    }

    #[test]
    fn a_matrix_runner_must_be_a_literal_hosted_label() {
        let job = |runner: &str| {
            format!("on: {{workflow_dispatch: {{}}}}\npermissions: {{contents: read}}\njobs:\n  base:\n    runs-on: ${{{{ matrix.platform.runner }}}}\n    strategy:\n      matrix:\n        platform:\n          - {{arch: amd64, runner: {runner}}}\n")
        };
        assert!(verify("images.yml", &job("ubuntu-24.04")).is_empty());
        assert!(verify("images-check.yml", &job("ubuntu-24.04-arm")).is_empty());
        assert!(verify("images.yml", &job("self-hosted"))
            .join("\n")
            .contains("self-hosted/dynamic"));
        assert!(verify("images.yml", &job("macos-15"))
            .join("\n")
            .contains("self-hosted/dynamic"));
        // The same matrix in any other workflow stays forbidden.
        assert!(verify("ci.yml", &job("ubuntu-24.04"))
            .join("\n")
            .contains("self-hosted/dynamic"));
    }
}

#[cfg(test)]
mod hosted_mapping_tests {
    use super::*;
    #[test]
    fn only_literal_hosted_choices_are_admitted() {
        assert!(hosted_mapping(
            "${{ inputs.asset == 'awman-macos-arm64' && 'macos-15' || 'ubuntu-22.04' }}"
        ));
        assert!(!hosted_mapping("${{ inputs.runner }}"));
        assert!(!hosted_mapping(
            "${{ inputs.asset == 'awman-macos-arm64' && 'self-hosted' || 'ubuntu-22.04' }}"
        ));
    }
}
