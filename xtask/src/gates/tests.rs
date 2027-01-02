use super::*;
use crate::manifest::{self, Manifest};
use awman_time::NaiveDate;
use std::collections::BTreeMap;
pub fn manifest() -> Manifest {
    manifest::parse(include_bytes!("../../../ci/gates.toml")).unwrap()
}
pub fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 11).unwrap()
}
pub fn request(event: &str, paths: &[&str]) -> plan::Request {
    plan::Request {
        repository_id: "42".into(),
        event: event.into(),
        head_sha: "a".repeat(40),
        base_sha: Some("b".repeat(40)),
        paths: paths.iter().map(|s| s.to_string()).collect(),
        diff_complete: true,
        admitted_platforms: Default::default(),
        suite_durations_ms: Default::default(),
        suite_test_counts: Default::default(),
        main_durations_ms: Default::default(),
    }
}
fn error(m: &Manifest) -> String {
    manifest::validate::validate(m, today())
        .unwrap_err()
        .to_string()
}
#[test]
fn target_manifest_is_structurally_valid() {
    manifest::validate::validate(&manifest(), today()).unwrap();
}
#[test]
fn unknown_keys_and_schema_fail() {
    let text = String::from_utf8(include_bytes!("../../../ci/gates.toml").to_vec()).unwrap();
    assert!(manifest::parse(format!("unknown = 1\n{text}").as_bytes()).is_err());
    assert!(
        manifest::parse(text.replacen("schema = 2", "schema = 3", 1).as_bytes())
            .unwrap_err()
            .to_string()
            .contains("unsupported")
    );
}
#[test]
fn manifest_version_is_exact_bytes() {
    let a = include_bytes!("../../../ci/gates.toml");
    let mut b = a.to_vec();
    b.push(b'\n');
    assert_ne!(
        manifest::parse(a).unwrap().version(),
        manifest::parse(&b).unwrap().version()
    );
}
#[test]
fn removed_required_suite_is_red() {
    let mut m = manifest();
    m.suites.remove("component-engine");
    assert!(error(&m).contains("removed required suite component-engine"));
}
#[test]
fn removed_gate_membership_is_red() {
    let mut m = manifest();
    for c in &mut m.gates.get_mut("pr").unwrap().cells {
        c.suites.retain(|s| s != "component-engine");
    }
    assert!(error(&m).contains("required"));
}
#[test]
fn dropped_release_critical_id_is_red() {
    let mut m = manifest();
    m.release_critical
        .retain(|s| s.id != "artifact.linux-offline-session");
    assert!(error(&m).contains("dropped release-critical scenario ID"));
}
#[test]
fn removed_runner_capability_is_red() {
    let mut m = manifest();
    m.platforms
        .get_mut("linux-x64")
        .unwrap()
        .provides
        .retain(|s| s != "docker");
    assert!(error(&m).contains("required capability docker removed"));
}
#[test]
fn removed_tier_capability_is_red() {
    let mut m = manifest();
    m.tiers
        .get_mut("guest")
        .unwrap()
        .guarantees
        .retain(|s| s != "hypervisor");
    assert!(error(&m).contains("capability hypervisor removed from tier"));
}
#[test]
fn expired_quarantine_is_red_in_plan() {
    let mut m = manifest();
    m.quarantine.push(manifest::Quarantine {
        test: "case".into(),
        owner: "@owner".into(),
        issue: "https://example.org/1".into(),
        expires: "2026-11-11".into(),
    });
    let e = plan::create(
        &m,
        "pr",
        request("pull_request", &["src/data/config.rs"]),
        today(),
    )
    .unwrap_err();
    assert!(e.to_string().contains("expired quarantine"));
}
#[test]
fn future_quarantine_does_not_deselect_test() {
    let mut m = manifest();
    m.quarantine.push(manifest::Quarantine {
        test: "case".into(),
        owner: "@owner".into(),
        issue: "https://example.org/1".into(),
        expires: "2026-12-01".into(),
    });
    let p = plan::create(&m, "main", request("push", &[]), today()).unwrap();
    assert_eq!(p.quarantine, vec!["case"]);
    assert!(p.cells.iter().all(|c| c.selected));
}
#[test]
fn required_hardware_override_is_red() {
    let mut m = manifest();
    m.overrides.push(manifest::Override {
        gate: "native-diagnostic".into(),
        cell: "guest-boot@macos-arm64-ci-guest-builtin".into(),
        reason: "unavailable".into(),
        expires: "2026-12-01".into(),
        approved_by: "@owner".into(),
    });
    assert!(error(&m).contains("override forbidden"));
}
#[test]
fn unknown_and_shared_paths_force_full_run() {
    for path in [
        "README.md",
        "new/unknown.rs",
        "Cargo.toml",
        "crates/awman-test-support/src/lib.rs",
        "xtask/src/main.rs",
        "tests/component/support/mod.rs",
    ] {
        let p = plan::create(&manifest(), "pr", request("pull_request", &[path]), today()).unwrap();
        assert!(p.cells.iter().all(|c| c.selected), "{path}");
        assert!(p.cells.iter().any(|c| c.reason.contains("fallback")));
    }
}
#[test]
fn known_path_selects_dependencies_and_keeps_policy_suites() {
    let mut m = manifest();
    for s in m.suites.values_mut() {
        s.always = false;
    }
    let p = plan::create(
        &m,
        "pr",
        request("pull_request", &["src/data/config.rs"]),
        today(),
    )
    .unwrap();
    assert!(p
        .cells
        .iter()
        .filter(|c| m
            .suites
            .get(&c.cell.suite)
            .is_some_and(|s| s.tier == "unit" || c.cell.suite.starts_with("component-parity-")))
        .all(|c| c.selected));
    assert!(p
        .cells
        .iter()
        .filter(|c| c.cell.suite == "component-data")
        .all(|c| c.selected));
    assert!(
        p.cells.iter().all(|c| c.selected),
        "source changes select all dependent suites"
    );
}
#[test]
fn merge_queue_main_and_empty_diff_are_full() {
    for (gate, event) in [
        ("pr", "merge_group"),
        ("main", "push"),
        ("pr", "pull_request"),
    ] {
        let p = plan::create(&manifest(), gate, request(event, &[]), today()).unwrap();
        assert!(p.cells.iter().all(|c| c.selected));
    }
}
#[test]
fn incomplete_diff_and_missing_base_fail() {
    let mut r = request("pull_request", &[]);
    r.diff_complete = false;
    assert!(plan::create(&manifest(), "pr", r.clone(), today())
        .unwrap_err()
        .to_string()
        .contains("truncated"));
    r.diff_complete = true;
    r.base_sha = None;
    assert!(plan::create(&manifest(), "pr", r, today())
        .unwrap_err()
        .to_string()
        .contains("base SHA"));
}
#[test]
fn dispatched_main_gate_needs_no_changed_path_base() {
    assert!(plan::diff_complete_for("workflow_dispatch", None));
    assert!(plan::diff_complete_for("workflow_call", None));
    assert!(!plan::diff_complete_for("pull_request", None));
    let mut r = request("workflow_dispatch", &[]);
    r.base_sha = None;
    r.diff_complete = plan::diff_complete_for(&r.event, r.base_sha.as_deref());
    let p = plan::create(&manifest(), "main", r, today()).unwrap();
    assert!(p.cells.iter().all(|c| c.selected));
}
#[test]
fn malformed_paths_fail() {
    assert!(plan::create(
        &manifest(),
        "pr",
        request("pull_request", &["../secret"]),
        today()
    )
    .is_err());
}
#[test]
fn glob_segments_are_explicit() {
    assert!(selection::matches("src/**", "src/a/b.rs"));
    assert!(!selection::matches("src/*", "src/a/b.rs"));
    assert!(selection::matches("crates/*/build.rs", "crates/a/build.rs"));
    assert!(selection::matches(
        "tests/**/support/**",
        "tests/support/x.rs"
    ));
}
#[test]
fn inheritance_cycle_and_self_hosted_pr_fail() {
    let mut m = manifest();
    m.gates.get_mut("pr").unwrap().includes.push("main".into());
    assert!(error(&m).contains("cycle"));
    let mut m = manifest();
    m.platforms.get_mut("linux-x64").unwrap().trust = "operator".into();
    assert!(error(&m).contains("cannot schedule self-hosted"));
}
#[test]
fn renamed_job_missing_timeout_and_unpinned_action_are_red() {
    let m = manifest();
    let w = &m.workflows[".github/workflows/ci.yml"];
    let text = "jobs:\n  plan-renamed:\n    steps:\n      - uses: actions/checkout@v4\n";
    let errors = render::workflows::verify_text("ci.yml", text, w).join("\n");
    assert!(errors.contains("missing or renamed required job plan"));
    assert!(errors.contains("timeout-minutes"));
    assert!(errors.contains("not pinned"));
}
#[test]
fn make_target_drift_is_red() {
    assert!(check::make_findings("check:\n\tcargo test\n")
        .iter()
        .any(|s| s.contains("check must invoke cargo xtask lint all")));
    assert!(check::make_findings(include_str!("../../../Makefile")).is_empty());
}
#[test]
fn rendered_outputs_are_deterministic_and_zero_retry() {
    let m = manifest();
    assert_eq!(render::outputs(&m).unwrap(), render::outputs(&m).unwrap());
    let text = render::nextest::render(&m).unwrap();
    assert!(text.contains("retries = 0"));
    toml::from_str::<toml::Value>(&text).unwrap();
    assert!(render::docs::render(&m).contains("gates:begin contract"));
}
#[test]
fn pending_pins_are_clear_and_real_nextest_hashes_valid() {
    let mut m = manifest();
    m.previous_release
        .get_mut("aarch64-apple-darwin")
        .unwrap()
        .sha256 = None;
    let errors = manifest::validate::pins(&m);
    assert!(errors.iter().any(|s| s.contains("previous release")));
    assert!(!errors.iter().any(|s| s.contains("tool nextest:")));
}
#[test]
fn unregistered_test_file_is_red() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("tests")).unwrap();
    std::fs::create_dir_all(dir.path().join("crates")).unwrap();
    std::fs::write(
        dir.path().join("tests/unregistered.rs"),
        "#[test] fn lost() {}\n",
    )
    .unwrap();
    let meta = discovery::Metadata {
        packages: vec![],
        workspace_members: vec![],
    };
    let d = discovery::audit(dir.path(), &manifest(), &meta).unwrap();
    assert!(d
        .findings
        .iter()
        .any(|f| f.contains("unregistered test file") && f.contains("unregistered.rs")));
}
#[test]
fn module_walk_includes_host_cfg_hidden_modules() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.rs"), "#[cfg(windows)] mod hidden;\n").unwrap();
    std::fs::write(
        dir.path().join("hidden.rs"),
        "#[test] fn windows_contract() { assert!(true); }\n",
    )
    .unwrap();
    let d = discovery::walk(&dir.path().join("main.rs"), "pkg", "target").unwrap();
    assert_eq!(d.reachable.len(), 2);
    assert!(d.tests.iter().any(|t| t.contains("windows_contract")));
}
#[test]
fn unsupported_include_fails_discovery() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("main.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/tests.rs\"));",
    )
    .unwrap();
    let d = discovery::walk(&dir.path().join("main.rs"), "pkg", "target").unwrap();
    assert!(d.findings.iter().any(|f| f.contains("unsupported include")));
}
#[test]
fn compiled_partition_detects_empty_missing_and_overlap() {
    let tests = vec!["a".into(), "b".into()];
    let mut suites = BTreeMap::from([("one".into(), vec!["a".into()])]);
    assert!(discovery::partition(&tests, &suites)
        .unwrap_err()
        .to_string()
        .contains("0 suites"));
    suites.insert("two".into(), tests.clone());
    assert!(discovery::partition(&tests, &suites)
        .unwrap_err()
        .to_string()
        .contains("2 suites"));
    suites.insert("two".into(), vec!["b".into()]);
    discovery::partition(&tests, &suites).unwrap();
}
#[test]
fn early_return_and_quiet_conditional_skips_are_red() {
    for body in [
        "if !available() { return; } assert!(true);",
        "if available() { assert!(works()); }",
        "if let Ok(value) = operation() { assert!(value); }",
        "operation().ok();",
    ] {
        let f: syn::ItemFn = syn::parse_str(&format!("#[test] fn case() {{ {body} }}")).unwrap();
        assert!(
            crate::lint::hygiene::test_findings(&f)
                .iter()
                .any(|f| f.contains("H5")),
            "{body}"
        );
    }
}
#[test]
fn renamed_helper_skips_are_red() {
    let source = "fn helper() { if !available() { return; } assert!(true); } use helper as renamed; #[test] fn contract() { renamed(); }";
    assert!(
        crate::lint::hygiene::helper_findings(&syn::parse_file(source).unwrap().items, true)
            .iter()
            .any(|s| s.contains("helper"))
    );
}
#[test]
fn measured_shards_and_recovery_history_are_bound_to_plan() {
    let m = manifest();
    let mut r = request("push", &[]);
    r.suite_durations_ms
        .insert("component-data".into(), 250_000);
    r.suite_test_counts.insert("component-data".into(), 20);
    let p = plan::create(&m, "main", r.clone(), today()).unwrap();
    assert!(p
        .cells
        .iter()
        .filter(|c| c.cell.suite == "component-data")
        .all(|c| c.shards == 3));
    assert!(p.tests.iter().any(|c| c.shards == 3));
    r.main_durations_ms = vec![1_200_001; 3];
    let recovery = plan::create(&m, "main", r.clone(), today()).unwrap();
    assert_eq!(recovery.request.main_durations_ms, r.main_durations_ms);
    r.event = "pull_request".into();
    assert!(plan::create(&m, "pr", r, today()).is_ok());
}
#[test]
fn hosted_gates_do_not_require_hardware_but_diagnostics_do() {
    let m = manifest();
    let main = plan::create(&m, "main", request("push", &[]), today()).unwrap();
    assert!(main.tests.iter().all(|r| !r.self_hosted));
    assert!(main.builds.iter().all(|b| b.blocked_reason.is_none()));
    let candidate = plan::create(&m, "native-diagnostic", request("local", &[]), today()).unwrap();
    let guest: Vec<_> = candidate
        .tests
        .iter()
        .filter(|r| r.tier == "guest")
        .collect();
    assert!(!guest.is_empty());
    assert!(guest.iter().all(|r| r.blocked_reason.is_some()));
    assert!(
        plan::create(&m, "main", request("pull_request", &[]), today())
            .unwrap_err()
            .to_string()
            .contains("hosted PR gate")
    );
}
#[test]
fn relative_path_modules_resolve_from_source_directory() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("shared")).unwrap();
    std::fs::write(d.path().join("main.rs"), "mod domain;").unwrap();
    std::fs::write(
        d.path().join("domain.rs"),
        "#[path = \"shared/cases.rs\"] mod cases;",
    )
    .unwrap();
    std::fs::write(
        d.path().join("shared/cases.rs"),
        "#[test] fn contract() { assert!(true); }",
    )
    .unwrap();
    let discovered = discovery::walk(&d.path().join("main.rs"), "p", "t").unwrap();
    assert!(discovered.tests.contains("p::t domain::cases::contract"));
}
#[test]
fn manifest_cannot_erase_job_or_tier_promises() {
    let mut m = manifest();
    m.workflows
        .get_mut(".github/workflows/ci.yml")
        .unwrap()
        .jobs
        .retain(|j| j != "plan");
    assert!(error(&m).contains("removed required workflow job expectation plan"));
    let mut m = manifest();
    m.tiers
        .get_mut("component")
        .unwrap()
        .guarantees
        .retain(|c| c != "loopback");
    assert!(error(&m).contains("capability loopback removed from tier component"));
}

#[test]
fn scenario_test_removal_changes_the_independent_contract() {
    let mut m = manifest();
    assert!(check::scenario_findings(&root(), &m).is_empty());
    m.release_critical[0].tests.pop();
    assert!(!check::scenario_findings(&root(), &m).is_empty());
}

#[test]
fn release_manifest_has_no_publisher_or_self_hosted_builder() {
    let m = manifest();
    assert!(m
        .builds
        .values()
        .filter(|b| b.kind == "release")
        .all(|b| b.builder == "hosted" && m.platforms[&b.platform].trust == "hosted"));
    assert!(!m.gates.contains_key("candidate"));
    assert!(!m.gates.contains_key("promote"));
}

#[test]
fn step_timeouts_cannot_satisfy_a_missing_job_timeout() {
    let w = crate::manifest::Workflow {
        jobs: vec!["test".into()],
        commands: vec![],
        timeout_minutes: 60,
    };
    let errors = render::workflows::verify_text(
        "w.yml",
        "jobs:\n  test:\n    steps:\n      - run: true\n        timeout-minutes: 5\n",
        &w,
    );
    assert!(errors.iter().any(|e| e.contains("missing timeout-minutes")));
}

#[test]
fn all_source_layers_and_root_select_their_dependents() {
    for path in [
        "src/lib.rs",
        "src/data/config/env.rs",
        "src/engine/git/mod.rs",
        "src/command/dispatch/mod.rs",
        "src/frontend/api/mod.rs",
    ] {
        let p = plan::create(&manifest(), "pr", request("pull_request", &[path]), today()).unwrap();
        assert!(
            p.cells.iter().all(|c| c.selected),
            "dependent suites missing for {path}"
        );
    }
}

#[test]
fn fixtures_workflow_builds_from_the_reviewed_image_digest() {
    let workflow = std::fs::read_to_string(root().join(".github/workflows/fixtures.yml")).unwrap();
    assert!(workflow.contains("fixtures publish-plan"));
    assert!(workflow.contains("BASE_IMAGE=$(cat ci/fixture-base-image.txt)"));
    let yaml: serde_yaml::Value = serde_yaml::from_str(&workflow).unwrap();
    assert_eq!(
        yaml["jobs"]["build"]["strategy"]["matrix"]["arch"],
        serde_yaml::to_value(["arm64", "amd64"]).unwrap()
    );
    assert!(workflow.contains("docker pull --platform \"linux/$ARCH\" \"$BASE_IMAGE\""));
    assert!(workflow.contains("docker image save --output base.tar \"$BASE_IMAGE\""));
    assert!(workflow
        .contains("recipe=guest-oci-base; [ \"$ARCH\" = amd64 ] && recipe=guest-oci-base-amd64"));
    assert!(workflow.contains(
        "fixtures build \"$recipe\" --base base.tar --sha256 \"$BASE_SHA256\" --out built"
    ));
    assert!(workflow.contains("fixture-oci-amd64.tar"));
    assert!(!workflow.contains("base_url"));
    assert!(!workflow.contains("startsWith(github.ref, 'refs/heads/release/v')"));
    assert!(workflow.contains("Refusing to replace an existing fixture release"));
}

#[test]
fn empty_prefix_suite_is_detected_without_a_compiled_inventory() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("component.rs");
    std::fs::write(&source, "#[test] fn unrelated() { assert!(true); }").unwrap();
    let mut m = manifest();
    m.suites.retain(|id, _| id == "component-parity-builtin");
    let metadata = discovery::Metadata {
        workspace_members: vec!["fixture".into()],
        packages: vec![discovery::Package {
            id: "fixture".into(),
            name: "awman-cli".into(),
            targets: vec![discovery::Target {
                name: "component".into(),
                kind: vec!["test".into()],
                src_path: source.clone(),
                required_features: vec![],
                test: true,
            }],
        }],
    };
    let missing = discovery::audit(root.path(), &m, &metadata).unwrap();
    assert!(missing
        .findings
        .iter()
        .any(|f| f.contains("empty required suite component-parity-builtin")));
    std::fs::write(
        source,
        "mod parity { mod builtin { #[test] fn actual() { assert!(true); } } }",
    )
    .unwrap();
    let present = discovery::audit(root.path(), &m, &metadata).unwrap();
    assert!(!present
        .findings
        .iter()
        .any(|f| f.contains("empty required suite component-parity-builtin")));
}

#[test]
fn nightly_is_hosted_and_native_diagnostics_stay_operator_owned() {
    let m = manifest();
    let nightly = plan::create(&m, "nightly", request("schedule", &[]), today()).unwrap();
    assert!(nightly.tests.iter().all(|job| !job.self_hosted));
    assert!(nightly
        .builds
        .iter()
        .all(|build| build.blocked_reason.is_none()));
    assert_eq!(
        m.gates["native-diagnostic"].execution.as_deref(),
        Some("operator")
    );
}

#[test]
fn rendered_ci_rejects_hardware_cells_in_main_or_nightly() {
    for gate in ["main", "nightly"] {
        let mut m = manifest();
        m.gates
            .get_mut(gate)
            .unwrap()
            .cells
            .push(manifest::CellGroup {
                suites: vec!["guest-boot".into()],
                builds: vec!["macos-arm64-ci-guest-builtin".into()],
                platform: None,
            });
        let error = render::workflows::ci_builds(&m).unwrap_err().to_string();
        assert!(error.contains("self-hosted cell"), "{gate}: {error}");
    }
}
fn fake_checkout(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("ci")).unwrap();
    std::fs::create_dir_all(dir.join("xtask/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(dir.join("ci/gates.toml"), "").unwrap();
}
#[test]
fn root_prefers_runtime_manifest_dir_over_a_stale_build_path() {
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path().join("host-worktree");
    fake_checkout(&checkout);
    let stale = dir.path().join("workspace/xtask");
    let found = resolve_root(Some(checkout.join("xtask")), None, &stale);
    assert_eq!(found, checkout);
}
#[test]
fn root_falls_back_to_the_nearest_checkout_above_the_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let checkout = dir.path().join("repo");
    fake_checkout(&checkout);
    let stale = dir.path().join("gone/xtask");
    let found = resolve_root(
        Some(dir.path().join("not-a-checkout/xtask")),
        Some(checkout.join("xtask/src")),
        &stale,
    );
    assert_eq!(found, checkout);
}
#[test]
fn root_uses_the_build_path_only_when_nothing_else_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let compiled = dir.path().join("built/xtask");
    let found = resolve_root(None, Some(dir.path().to_path_buf()), &compiled);
    assert_eq!(found, dir.path().join("built"));
}
#[test]
fn root_resolves_this_checkout() {
    let found = root();
    assert!(found.join("ci/gates.toml").is_file(), "{}", found.display());
}

#[test]
fn release_plan_freezes_assets_smoke_and_native_test_inventory() {
    let m = manifest();
    let p = super::release_plan::create(&m).unwrap();
    assert_eq!(p["schema"], 2);
    assert_eq!(p["gate"], "release");
    assert_eq!(p["assets"].as_array().unwrap().len(), 4);
    assert_eq!(p["native"].as_array().unwrap().len(), 4);
    assert!(p.get("sbx_smoke").is_none());
    let (plan, _) = crate::release::plan::Plan::parse(&serde_json::to_vec(&p).unwrap()).unwrap();
    let native = [
        "native.linux-x64",
        "native.linux-x64-docker",
        "native.macos-arm64",
        "native.macos-arm64-apple",
    ];
    assert_eq!(
        plan.native
            .iter()
            .map(|n| n.id.as_str())
            .collect::<Vec<_>>(),
        native
    );
    let inventory = crate::release::timing::expected_path(&plan);
    assert_eq!(inventory.checks, native);
    assert!(inventory.check_dependencies.is_empty());
    for n in &plan.native {
        assert_eq!(inventory.check_hosts[&n.id], n.host);
        assert_eq!(inventory.check_assets[&n.id], n.asset);
    }
    for asset in p["assets"].as_array().unwrap() {
        assert_eq!(asset["builder"], "hosted");
        assert_eq!(
            asset["smoke_suites"],
            serde_json::json!([
                "artifact-smoke",
                "artifact-entrypoints",
                "artifact-switches"
            ])
        );
        assert!(!asset["runs_on"].to_string().contains("self-hosted"));
        assert!(!asset["cargo"].to_string().contains("guest-drivers"));
    }
    let linux = p["native"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "native.linux-x64")
        .unwrap();
    assert_eq!(
        linux["tests"],
        serde_json::json!([
            "awman-cli::artifact signed_boot::linux_artifact_runs_an_offline_session"
        ])
    );
    assert_eq!(linux["fixtures"][0]["arch"], "amd64");
    let fixture = &m.fixtures["guest-oci-base-amd64"];
    assert_eq!(
        linux["fixtures"][0]["sha256"],
        serde_json::to_value(&fixture.sha256).unwrap()
    );
    assert_eq!(
        linux["fixtures"][0]["url"],
        serde_json::to_value(&fixture.source).unwrap()
    );
    assert_eq!(
        linux["fixtures"][0]["pending"],
        serde_json::to_value(&fixture.pending).unwrap()
    );
    assert!(p["native"]
        .as_array()
        .unwrap()
        .iter()
        .all(|n| n["required"] == true));
}

#[test]
fn release_policy_refuses_added_cells_removed_obligations_and_waivers() {
    let mut m = manifest();
    m.gates
        .get_mut("release")
        .unwrap()
        .includes
        .push("pr".into());
    assert!(manifest::validate::validate(&m, today()).is_err());
    let mut m = manifest();
    m.release
        .native
        .get_mut("native.linux-x64")
        .unwrap()
        .required = false;
    assert!(error(&m).contains("required native"));
    let mut m = manifest();
    m.gates.get_mut("release").unwrap().cells[0]
        .suites
        .retain(|s| s != "component-security");
    assert!(error(&m).contains("release cell set"));
}

#[test]
fn coverage_migration_refuses_missing_rows_and_invalid_destinations() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("ci")).unwrap();
    let baseline = include_bytes!("../../../ci/release-coverage-baseline.json");
    let mut ledger: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../ci/release-coverage-migration.json"
    ))
    .unwrap();
    std::fs::write(
        tmp.path().join("ci/release-coverage-baseline.json"),
        baseline,
    )
    .unwrap();
    let write = |v: &serde_json::Value| {
        std::fs::write(
            tmp.path().join("ci/release-coverage-migration.json"),
            serde_json::to_vec(v).unwrap(),
        )
        .unwrap()
    };
    write(&ledger);
    super::migration::verify(tmp.path(), &manifest()).unwrap();
    let row = ledger["cells"].as_array_mut().unwrap().pop().unwrap();
    write(&ledger);
    assert!(super::migration::verify(tmp.path(), &manifest())
        .unwrap_err()
        .to_string()
        .contains("incomplete"));
    ledger["cells"].as_array_mut().unwrap().push(row);
    ledger["cells"][0]["new_selector"]["gate"] = serde_json::json!("removed-gate");
    write(&ledger);
    assert!(super::migration::verify(tmp.path(), &manifest()).is_err());
}

#[test]
fn publication_policy_changes_invalidate_evidence_but_nightly_budget_does_not() {
    let mut m = manifest();
    let original = manifest::release_policy::digest(&m).unwrap();
    m.gates.get_mut("nightly").unwrap().budget_minutes = Some(90);
    assert_eq!(original, manifest::release_policy::digest(&m).unwrap());
    m.suites.get_mut("component-security").unwrap().filter = Some("test(=replacement)".into());
    assert_ne!(original, manifest::release_policy::digest(&m).unwrap());
}

/// Service records for a partial rerun: attempt 1 lost cell 1's runner while
/// cell 0 passed; attempt 2 reran only cell 1. Each retained shard is
/// authenticated against its own producing job, never its siblings.
#[test]
fn release_verify_credits_each_shard_to_its_own_producer_across_attempts() {
    use super::release_verify::producer_job;
    use serde_json::{json, Value};
    let title = "Test unit on linux-x64";
    let job = |id: u64, cell: usize, attempt: u64, conclusion: &str| -> Value {
        json!({"id":id, "run_id":42, "run_attempt":attempt, "status":"completed",
            "conclusion":conclusion, "name":format!("CI / {title} (cell {cell})")})
    };
    let attempt1 = vec![job(10, 0, 1, "success"), job(11, 1, 1, "failure")];
    let attempt2 = vec![job(10, 0, 1, "success"), job(21, 1, 2, "success")];

    // Mixed attempts give complete effective coverage with distinct producers.
    assert_eq!(producer_job(&attempt1, title, 0, 42, 1, 2).unwrap(), 10);
    assert_eq!(producer_job(&attempt2, title, 1, 42, 2, 2).unwrap(), 21);

    // A retained artifact whose own producing job failed is rejected, even
    // though the same cell later passed.
    assert!(producer_job(&attempt1, title, 1, 42, 1, 2).is_err());
    // Producer attempts must lie within the verified run.
    assert!(producer_job(&attempt2, title, 1, 42, 3, 2).is_err());
    assert!(producer_job(&attempt1, title, 0, 42, 0, 2).is_err());
    // A record from another run or attempt cannot be borrowed.
    assert!(producer_job(&attempt1, title, 0, 41, 1, 2).is_err());
    assert!(producer_job(&attempt2, title, 0, 42, 2, 2).is_err());
    // The exact cell must exist exactly once and have completed.
    assert!(producer_job(&attempt1, title, 2, 42, 1, 2).is_err());
    assert!(producer_job(&attempt1, "Test unit on windows-x64", 0, 42, 1, 2).is_err());
    let duplicated = vec![job(10, 0, 1, "success"), job(12, 0, 1, "success")];
    assert!(producer_job(&duplicated, title, 0, 42, 1, 2).is_err());
    let mut running = job(10, 0, 1, "success");
    running["status"] = json!("in_progress");
    assert!(producer_job(&[running], title, 0, 42, 1, 2).is_err());
    for conclusion in ["skipped", "cancelled", "timed_out"] {
        assert!(producer_job(&[job(10, 0, 1, conclusion)], title, 0, 42, 1, 1).is_err());
    }
}
#[test]
fn hosted_soak_gets_only_its_explicitly_required_network_resources() {
    let m = manifest();
    let p = plan::create(&m, "nightly", request("workflow_dispatch", &[]), today()).unwrap();
    let public = p
        .tests
        .iter()
        .find(|t| t.suites.split(',').any(|s| s == "soak-public-registry"))
        .unwrap();
    assert!(public
        .host_resources
        .split(',')
        .any(|r| r == "public-network"));
    let private = p
        .tests
        .iter()
        .find(|t| t.suites.split(',').any(|s| s == "soak-private-registry"))
        .unwrap();
    assert_eq!(private.host_resources, "public-network");
    for cell in p
        .tests
        .iter()
        .filter(|t| t.tier == "unit" || t.tier == "component")
    {
        assert!(!cell.host_resources.contains("public-network"));
    }
}

#[test]
fn stress_archive_is_independent_of_native_gate_outcomes_and_keeps_all_five_runs() {
    let outputs: BTreeMap<_, _> = render::workflows::outputs(&manifest())
        .unwrap()
        .into_iter()
        .collect();
    let ci: serde_yaml::Value = serde_yaml::from_str(&outputs[".github/workflows/ci.yml"]).unwrap();
    let nightly: serde_yaml::Value =
        serde_yaml::from_str(&outputs[".github/workflows/nightly.yml"]).unwrap();
    let repetition = &nightly["jobs"]["flake-repeat"];
    assert_eq!(
        repetition["needs"].as_str(),
        Some("flake-archive"),
        "a cancelled native job must not be an ancestor of Linux repetitions"
    );
    let producer = &nightly["jobs"]["flake-archive"];
    assert!(
        producer["needs"].is_null(),
        "archive production must be independent of full"
    );
    assert!(
        producer["if"].is_null(),
        "normal cancellation must stop the archive job"
    );
    let admission = repetition["if"].as_str().unwrap();
    assert!(admission.contains("!cancelled()"));
    assert!(admission.contains("needs.flake-archive.result == 'success'"));
    assert!(!admission.contains("needs.full"));
    assert_eq!(
        repetition["strategy"]["matrix"]["run"],
        serde_yaml::to_value([1, 2, 3, 4, 5]).unwrap()
    );
    let step = |job: &serde_yaml::Value, name: &str| -> serde_yaml::Value {
        job["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .find(|step| step["name"].as_str() == Some(name))
            .unwrap()
            .clone()
    };
    // Nightly has no checkout override input; CI must still accept its exact ref.
    assert_eq!(
        step(producer, "Check out the commit under test")["with"]["ref"].as_str(),
        Some("${{ github.sha }}")
    );
    assert_eq!(
        step(
            &ci["jobs"]["build-linux-x64-default"],
            "Check out the commit under test"
        )["with"]["ref"]
            .as_str(),
        Some("${{ inputs.ref || github.sha }}")
    );
    // The independent producer uses the full build path, not a reduced test archive.
    for name in [
        "Build the nextest archive and the debug binary",
        "Record digests",
    ] {
        assert_eq!(
            step(producer, name)["run"],
            step(&ci["jobs"]["build-linux-x64-default"], name)["run"]
        );
    }
    assert_eq!(
        step(producer, "Upload the archive")["with"]["name"].as_str(),
        Some("test-archive-nightly-flake-linux-x64-default")
    );
    let verifier = step(repetition, "Verify the downloaded archive");
    for (name, env) in [
        ("archive", "ARCHIVE_SHA256"),
        ("expected", "EXPECTED_SHA256"),
        ("binary", "BINARY_SHA256"),
    ] {
        let key = format!("{name}_sha256");
        assert!(admission.contains(&format!("needs.flake-archive.outputs.{key} != ''")));
        assert_eq!(
            producer["outputs"][&key].as_str(),
            Some(format!("${{{{ steps.digests.outputs.{key} }}}}").as_str())
        );
        assert_eq!(
            verifier["env"][env].as_str(),
            Some(format!("${{{{ needs.flake-archive.outputs.{key} }}}}").as_str())
        );
        assert!(verifier["run"]
            .as_str()
            .unwrap()
            .contains(&format!("--expect \"{name}=${env}\"")));
    }
}

#[cfg(unix)]
#[test]
fn mutation_day_follows_the_invocation_across_midnight_and_leap_year() {
    use awman_test_support::{TestCase, TestSandbox};
    let outputs: BTreeMap<_, _> = render::workflows::outputs(&manifest())
        .unwrap()
        .into_iter()
        .collect();
    let nightly: serde_yaml::Value =
        serde_yaml::from_str(&outputs[".github/workflows/nightly.yml"]).unwrap();
    let plan = &nightly["jobs"]["mutation-plan"];
    let freeze = plan["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|step| {
            step["name"].as_str() == Some("Freeze the daily sample once for all partitions")
        })
        .unwrap()["run"]
        .as_str()
        .unwrap();
    let doubles = r#"
gh() {
  test "$1" = api
  test "$2" = "repos/test/awman/actions/runs/42"
  printf '%s\n' "$TEST_CREATED_AT"
}
date() {
  if [ "${2:-}" = "--date=$TEST_CREATED_AT" ]; then
    printf '%s\n' "$TEST_INVOCATION_DAY"
  else
    printf '%s\n' "$TEST_WORKER_DAY"
  fi
}
cargo() {
  printf '%s\n' "$*" >> calls
  if [ "$1" = mutants ]; then printf '[]\n'; fi
}
"#;
    let script = format!("{doubles}\n{freeze}");
    for (created, invocation_day, worker_day, shard) in [
        ("2027-01-01T23:59:59Z", "001", "002", 1),
        ("2028-12-31T23:59:59Z", "366", "001", 6),
        ("2027-01-08T23:59:59Z", "008", "009", 8),
    ] {
        let sandbox = TestSandbox::for_test(TestCase::component(
            "gates::tests::mutation_day_follows_the_invocation_across_midnight_and_leap_year",
        ));
        let output = sandbox
            .command("bash")
            .args(["-e", "-o", "pipefail", "-c", &script])
            .env("GITHUB_REPOSITORY", "test/awman")
            .env("GITHUB_RUN_ID", "42")
            .env("TEST_CREATED_AT", created)
            .env("TEST_INVOCATION_DAY", invocation_day)
            .env("TEST_WORKER_DAY", worker_day)
            .run();
        output.assert_success();
        let calls = std::fs::read_to_string(sandbox.work().join("calls")).unwrap();
        assert!(
            calls.contains(&format!("--shard {shard}/40 --list --json")),
            "{calls}"
        );
        assert!(
            calls.contains(&format!("--daily-shard {shard} --out mutation-plan.json")),
            "{calls}"
        );
        assert_eq!(
            std::fs::read_to_string(sandbox.work().join("mutation-created-at.txt"))
                .unwrap()
                .trim(),
            created
        );
        sandbox.finish();
    }
}

#[test]
fn coverage_reuses_shipping_bytes_with_independent_source_and_digest_checks() {
    let outputs: BTreeMap<_, _> = render::workflows::outputs(&manifest())
        .unwrap()
        .into_iter()
        .collect();
    let nightly: serde_yaml::Value =
        serde_yaml::from_str(&outputs[".github/workflows/nightly.yml"]).unwrap();
    let coverage = &nightly["jobs"]["coverage"];
    assert_eq!(
        coverage["needs"].as_str(),
        Some("artifact-linux-x64-release")
    );
    assert_eq!(coverage["timeout-minutes"].as_i64(), Some(90));
    let producer = &nightly["jobs"]["artifact-linux-x64-release"];
    let stage = producer["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|step| step["id"].as_str() == Some("coverage-input"))
        .unwrap();
    let stage_command = stage["run"].as_str().unwrap();
    assert!(stage_command.contains("git diff --quiet HEAD --"));
    assert!(stage_command.contains("$GITHUB_RUN_ID"));
    assert!(stage_command.contains("$GITHUB_RUN_ATTEMPT"));
    let steps = coverage["steps"].as_sequence().unwrap();
    let verify = steps
        .iter()
        .find(|step| step["name"].as_str() == Some("Verify shipping bytes and source before use"))
        .unwrap();
    for (name, env) in [
        ("binary", "BINARY_SHA256"),
        ("provenance", "PROVENANCE_SHA256"),
    ] {
        assert_eq!(
            producer["outputs"][format!("coverage_{name}_sha256")].as_str(),
            Some(format!("${{{{ steps.coverage-input.outputs.{name}_sha256 }}}}").as_str())
        );
        assert_eq!(
            verify["env"][env].as_str(),
            Some(
                format!(
                    "${{{{ needs.artifact-linux-x64-release.outputs.coverage_{name}_sha256 }}}}"
                )
                .as_str()
            )
        );
        assert!(verify["run"]
            .as_str()
            .unwrap()
            .contains(&format!("--{name}-sha256 \"${env}\"")));
    }
    let command = verify["run"].as_str().unwrap();
    assert!(command.find("coverage-shipping --dir").unwrap() < command.find("chmod").unwrap());
    assert!(steps.iter().any(|s| s["run"]
        .as_str()
        .is_some_and(|c| c.contains("cargo xtask test coverage"))));
    assert!(!steps
        .iter()
        .any(|s| s["run"].as_str().is_some_and(|c| c.contains("cargo build"))));
}
