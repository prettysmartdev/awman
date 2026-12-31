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
/// Workflows that may write packages; `publishing_rules` holds for them.
fn publishes_images(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(path),
        "images.yml" | "images-tag.yml"
    )
}
/// Whether an expression names the `secrets` context in any form:
/// `secrets.X`, `secrets['X']`, `toJSON(secrets)`. Contexts ignore case.
fn names_secrets(expression: &str) -> bool {
    expression
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|word| word.eq_ignore_ascii_case("secrets"))
}
/// Every scalar of the document that uses the `secrets` context. `if:` is an
/// expression also without `${{ }}`.
fn secret_uses(v: &Value, is_if: bool, out: &mut Vec<String>) {
    match v {
        Value::String(s) => {
            let inside = s
                .split("${{")
                .skip(1)
                .any(|part| names_secrets(part.split("}}").next().unwrap_or(part)));
            if inside || (is_if && names_secrets(s)) {
                out.push(s.trim().to_string());
            }
        }
        Value::Sequence(items) => items.iter().for_each(|i| secret_uses(i, false, out)),
        Value::Mapping(map) => {
            for (k, v) in map {
                secret_uses(k, false, out);
                secret_uses(v, k.as_str() == Some("if"), out);
            }
        }
        Value::Tagged(t) => secret_uses(&t.value, is_if, out),
        _ => {}
    }
}
/// The rules for a workflow with a job that may write packages. Everything
/// is an allowlist where it can be: what GitHub adds later is refused.
fn publishing_rules(path: &str, doc: &Value, out: &mut Vec<String>) {
    let on = &doc["on"];
    let triggers: Vec<String> = match on.as_mapping() {
        Some(map) => map
            .keys()
            .map(|k| k.as_str().unwrap_or("<invalid>").to_string())
            .collect(),
        None => strings(on).into_iter().map(str::to_string).collect(),
    };
    if triggers.is_empty() {
        out.push(format!(
            "{path}: a publishing workflow must name its triggers"
        ));
    }
    for t in triggers {
        if !["schedule", "workflow_dispatch"].contains(&t.as_str()) {
            out.push(format!(
                "{path}: a workflow that may write packages must not have the {t} trigger"
            ));
        }
    }
    let mut secrets = Vec::new();
    secret_uses(doc, false, &mut secrets);
    for s in secrets {
        out.push(format!("{path}: must not consume secrets: {s}"));
    }
    for (id, job) in doc["jobs"].as_mapping().into_iter().flatten() {
        let id = id.as_str().unwrap_or("<invalid>");
        for key in ["uses", "container", "services", "secrets"] {
            if job.get(key).is_some() {
                out.push(format!("{path}: job {id} must not have `{key}`"));
            }
        }
        for step in job["steps"].as_sequence().into_iter().flatten() {
            if step["run"].as_str().is_some_and(|r| r.contains("${{")) {
                out.push(format!(
                    "{path}: job {id} puts an expression into a script; pass it through `env`"
                ));
            }
            let uses = step["uses"].as_str().unwrap_or("").to_ascii_lowercase();
            if uses.starts_with("./") {
                out.push(format!("{path}: job {id} must not execute local actions"));
            }
            if uses.starts_with("docker://") {
                out.push(format!("{path}: job {id} must not run a container action"));
            }
            let keep = &step["with"]["persist-credentials"];
            if uses.starts_with("actions/checkout@")
                && !(keep.as_bool() == Some(false) || keep.as_str() == Some("false"))
            {
                out.push(format!(
                    "{path}: job {id} checks out without `persist-credentials: false`"
                ));
            }
        }
    }
}
fn allowed_write(path: &str, job: &str, scope: &str) -> bool {
    matches!(
        (path.rsplit('/').next().unwrap_or(path), job, scope),
        ("release.yml", "produce", "id-token" | "attestations")
            | ("fixtures.yml", "publish", "contents")
            | ("fixtures.yml", "build", "id-token" | "attestations")
            | ("nightly.yml", "flake-hunt", "issues")
            // Re-runs the failed jobs of a main CI run that never got a runner.
            // The job checks out nothing; its script is ci/rerun-unacquired.sh.
            | ("ci-retry.yml", "rerun", "actions")
            // Default agent images (issue #204). Packages are written with the
            // job's own token, only by these jobs, and neither workflow has a
            // trigger other than a schedule or a dispatch (`publishing_rules`).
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
        publishing_rules(path, &doc, &mut out);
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
        if path.ends_with("release.yml") {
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

    /// `BASE` with a dispatch trigger and `tail` added to its one job.
    fn image_errors(tail: &str) -> String {
        verify(
            "images.yml",
            &format!("on: {{workflow_dispatch: {{}}}}\n{BASE}{tail}"),
        )
        .join("\n")
    }

    #[test]
    fn a_publishing_workflow_starts_only_from_a_schedule_or_a_dispatch() {
        for trigger in [
            "pull_request",
            "pull_request_review",
            "pull_request_review_comment",
            "workflow_call",
            "workflow_run",
            "repository_dispatch",
            "push",
            "merge_group",
            "issues",
            "issue_comment",
            "discussion_comment",
            "release",
            "a_trigger_of_the_future",
        ] {
            for on in [
                format!("on: {{schedule: [], {trigger}: {{}}}}"),
                format!("on: [workflow_dispatch, {trigger}]"),
                format!("on: {trigger}"),
            ] {
                for path in ["images.yml", "images-tag.yml"] {
                    let errors = verify(path, &format!("{on}\n{BASE}")).join("\n");
                    assert!(
                        errors.contains(&format!("must not have the {trigger} trigger")),
                        "{on}: {errors}"
                    );
                }
            }
        }
        assert!(verify("images.yml", BASE)
            .join("\n")
            .contains("must name its triggers"));
        let both = format!("on: {{schedule: [], workflow_dispatch: {{}}}}\n{BASE}");
        assert!(verify("images.yml", &both).is_empty());
    }

    #[test]
    fn a_publishing_workflow_names_no_secret_in_any_form() {
        for expression in [
            "secrets.X",
            "secrets['X']",
            "toJSON(secrets)",
            "SECRETS.X",
            "github.token || secrets.X",
        ] {
            let errors = image_errors(&format!("    env: {{T: \"${{{{ {expression} }}}}\"}}\n"));
            assert!(
                errors.contains("must not consume secrets"),
                "{expression}: {errors}"
            );
        }
        // Outside the jobs, and in an `if` without braces.
        let top = format!(
            "on: {{workflow_dispatch: {{}}}}\nenv: {{T: \"${{{{ secrets.X }}}}\"}}\n{BASE}"
        );
        assert!(verify("images-tag.yml", &top.replace("publish:", "tag:"))
            .join("\n")
            .contains("must not consume secrets"));
        assert!(image_errors("    if: secrets.X != ''\n").contains("must not consume secrets"));
        // The word in a script or a name, and the job's own token, are fine.
        let fine = "    steps:\n      - name: no secrets here\n        env: {T: \"${{ github.token }}\"}\n        run: echo secrets\n";
        assert_eq!(image_errors(fine), "");
    }

    #[test]
    fn a_publishing_workflow_has_no_expression_in_a_script() {
        let errors = image_errors("    steps:\n      - run: echo ${{ inputs.version }}\n");
        assert!(errors.contains("pass it through `env`"), "{errors}");
        let through_env =
            "    steps:\n      - env: {V: \"${{ inputs.version }}\"}\n        run: echo \"$V\"\n";
        assert_eq!(image_errors(through_env), "");
    }

    #[test]
    fn a_publishing_job_runs_no_foreign_workflow_or_container() {
        for (tail, why) in [
            ("    uses: o/r/.github/workflows/x.yml@abc\n", "`uses`"),
            ("    container: x/y\n", "`container`"),
            ("    services: {db: {image: x}}\n", "`services`"),
            ("    secrets: inherit\n", "`secrets`"),
            ("    steps:\n      - uses: ./x\n", "local actions"),
            ("    steps:\n      - uses: docker://x\n", "container action"),
        ] {
            let errors = image_errors(tail);
            assert!(errors.contains(why), "{tail}: {errors}");
        }
    }

    #[test]
    fn a_publishing_checkout_keeps_no_credentials() {
        let step = |with: &str| format!("    steps:\n      - uses: actions/checkout@abc\n{with}");
        for bad in [
            "",
            "        with: {fetch-depth: 1}\n",
            "        with: {persist-credentials: true}\n",
        ] {
            assert!(image_errors(&step(bad)).contains("persist-credentials"));
        }
        assert_eq!(
            image_errors(&step("        with: {persist-credentials: false}\n")),
            ""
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
