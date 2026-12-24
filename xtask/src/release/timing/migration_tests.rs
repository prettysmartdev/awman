//! Contract-boundary regressions; these tests run in the registered unit-xtask suite.
use super::ledger::{decode_event, load_ledgers};
use super::schema::*;
use super::stats::{analyze, field};
use super::validate::{testkit, validate, ValidationOptions};
use awman_test_support::TestSandbox;
use std::path::Path;

fn named(mut tr: testkit::Trace, name: &str) -> testkit::Trace {
    for e in &mut tr.events {
        e.sample_id = name.into();
        e.attempt_id = format!("{name}-attempt");
        e.invocation_id = format!("{name}-invocation");
        e.event_id = format!("{name}-{}", e.sequence);
        e.input.span_id = e.input.span_id.as_ref().map(|id| format!("{name}-{id}"));
        e.input.parent_span_id = e
            .input
            .parent_span_id
            .as_ref()
            .map(|id| format!("{name}-{id}"));
    }
    tr
}

/// Serialize a synthetic fixture with real checkpoint bytes so it traverses
/// the filesystem loader, rather than bypassing integrity validation.
fn write_trace(path: &Path, trace: &testkit::Trace) -> Vec<u8> {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut bytes = Vec::new();
    for (lines, e) in trace.events.iter().enumerate() {
        let mut e = e.clone();
        if e.name() == "ledger.checkpoint" {
            e.input
                .data
                .insert("event_count".into(), (lines as u64).into());
            e.input.data.insert(
                "prefix_sha256".into(),
                crate::release::util::sha256(&bytes).into(),
            );
        }
        serde_json::to_writer(&mut bytes, &e).unwrap();
        bytes.push(b'\n');
    }
    std::fs::write(path, &bytes).unwrap();
    bytes
}

#[test]
fn schema_two_and_pre_schema_fixtures_load_without_rewriting_or_inventing_a_finish() {
    let sandbox = TestSandbox::named("timing-history-readers");
    for (name, bytes) in [
        ("old", include_str!("fixtures/schema-2.jsonl")),
        ("pre", include_str!("fixtures/pre-schema.jsonl")),
    ] {
        let dir = sandbox.root().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("timings.jsonl"), bytes).unwrap();
    }
    let ledger = load_ledgers(&[sandbox.root().into()]).unwrap();
    assert!(ledger.complete);
    assert!(ledger.diagnostics.is_empty(), "{:?}", ledger.diagnostics);
    assert_eq!(ledger.events.len(), 1);
    assert_eq!(ledger.events[0].schema, 2);
    assert_eq!(
        ledger.events[0].context.selection,
        Some(SbxSelection::MacOnly)
    );
    assert_eq!(ledger.legacy.len(), 3);
    let analysis = analyze(&ledger, &ValidationOptions::default());
    assert_eq!(analysis.samples.len(), 2);
    for sample in &analysis.samples {
        assert!(sample.historical && !sample.percentile_eligible);
        assert!(!sample.endpoint_valid);
        assert_eq!(sample.durations[field::DECISION_TO_VERIFIED].ms, None);
    }
    assert_eq!(
        std::fs::read_to_string(sandbox.root().join("old/timings.jsonl")).unwrap(),
        include_str!("fixtures/schema-2.jsonl")
    );
    assert_eq!(
        std::fs::read_to_string(sandbox.root().join("pre/timings.jsonl")).unwrap(),
        include_str!("fixtures/pre-schema.jsonl")
    );
}

#[test]
fn malformed_future_and_schema_substitution_are_refused_with_diagnostics() {
    let sandbox = TestSandbox::named("timing-invalid-schema");
    let good = serde_json::to_value(&testkit::current_verified().events[0]).unwrap();
    let mut malformed = Vec::new();
    let mut future = good.clone();
    future["schema"] = 4.into();
    malformed.push(future);
    let mut retired = good.clone();
    retired["context"]["selection"] = "mac-only".into();
    malformed.push(retired);
    let mut old_as_current =
        serde_json::to_value(&testkit::verified(SbxSelection::MacOnly).events[0]).unwrap();
    old_as_current["schema"] = 3.into();
    malformed.push(old_as_current);
    let mut current_as_old = good.clone();
    current_as_old["schema"] = 2.into();
    current_as_old["context"]["selection"] = "mac-only".into();
    malformed.push(current_as_old);
    let mut event = good.clone();
    event["event"] = "admission.sbx-export".into();
    malformed.push(event);
    let mut event = good.clone();
    event["binding"]["check_id"] = "sbx.linux-x64".into();
    malformed.push(event);
    let mut event = good.clone();
    event["context"]["condition"] = "lukewarm".into();
    malformed.push(event);
    let mut event = good.clone();
    event["schema"] = "3".into();
    malformed.push(event);
    malformed
        .push(serde_json::json!({"at":"not a date","phase":"verify","event":"finish","detail":""}));
    for (n, value) in malformed.into_iter().enumerate() {
        assert!(decode_event(value.clone()).is_err());
        let path = sandbox.root().join(format!("invalid-{n}.jsonl"));
        std::fs::write(&path, format!("{value}\n")).unwrap();
        let ledger = load_ledgers(&[path]).unwrap();
        assert!(!ledger.complete);
        assert!(ledger.events.is_empty() && ledger.legacy.is_empty());
        assert!(ledger
            .diagnostics
            .iter()
            .any(|d| d.code == reason::UNKNOWN_SCHEMA));
        assert!(ledger
            .diagnostics
            .iter()
            .any(|d| d.code == reason::LEDGER_HISTORY_LOST));
    }
}

#[test]
fn current_four_check_trace_has_no_selection_or_sbx_fields_in_the_report() {
    let trace = testkit::current_verified();
    for event in &trace.events {
        assert_eq!(event.schema, EVENT_SCHEMA);
        let json = serde_json::to_value(event).unwrap();
        assert!(json["context"].get("selection").is_none());
        assert!(!json.to_string().contains("sbx"));
        decode_event(json).unwrap();
    }
    let analysis = analyze(&trace.ledger(), &ValidationOptions::default());
    let sample = &analysis.samples[0];
    assert_eq!(sample.breakdown, Verdict::Complete, "{:?}", sample.reasons);
    assert!(sample.percentile_eligible && sample.endpoint_valid && !sample.historical);
    assert_eq!(
        sample.critical_path.verdict,
        Verdict::Complete,
        "{:?}",
        sample.critical_path.diagnostics
    );
    assert_eq!(analysis.schema, 2);
    assert_eq!(analysis.rollups.len(), 1);
    assert!(analysis.historical_selection_rollups.is_empty());
    assert_eq!(
        sample.components["checks"]
            .iter()
            .filter(|s| s.label.starts_with("check "))
            .count(),
        4
    );
    let json = serde_json::to_string(sample).unwrap();
    assert!(
        !json.contains("selection") && !json.contains("sbx"),
        "{json}"
    );
    let text = crate::release::timing_report::render_text(&analysis);
    assert!(
        !text.contains("SBX") && !text.contains("selection"),
        "{text}"
    );
    assert!(text.contains("UNMEASURED"));
    assert!(sample
        .critical_path
        .segments
        .first()
        .unwrap()
        .label
        .starts_with("decision"));
    assert!(sample
        .critical_path
        .segments
        .last()
        .unwrap()
        .label
        .starts_with("receipt.created"));
}

#[test]
fn mixed_state_root_keeps_old_selections_separate_and_cross_contract_lineage_historical() {
    let sandbox = TestSandbox::named("timing-mixed-state-root");
    let current = named(testkit::current_verified(), "current");
    let mac = named(testkit::verified(SbxSelection::MacOnly), "mac");
    let linux = named(testkit::verified(SbxSelection::LinuxSelected), "linux");
    let old = named(testkit::verified(SbxSelection::MacOnly), "mixed");
    // Keep a complete archived attempt; it is superseded by an independent
    // schema-3 generation under the same durable decision identity.
    let mut successor = named(testkit::current_verified(), "successor");
    for e in &mut successor.events {
        e.sample_id = "mixed".into();
        e.supersedes_attempt_id = Some("mixed-attempt".into());
        e.observed_at += awman_time::Duration::hours(1);
        if e.name() != "decision" {
            if let Some(stamp) = e.input.stamp.as_mut() {
                stamp.at = stamp.at.map(|at| at + awman_time::Duration::hours(1));
            }
        }
    }
    let mut retained = Vec::new();
    for (dir, trace) in [
        ("v-current", &current),
        ("v-mac", &mac),
        ("v-linux", &linux),
        ("superseded-mixed", &old),
        ("v-mixed", &successor),
    ] {
        let path = sandbox.root().join(dir).join("timings.jsonl");
        retained.push((path.clone(), write_trace(&path, trace)));
    }
    let ledger = load_ledgers(&[sandbox.root().into()]).unwrap();
    assert!(
        ledger.complete && ledger.diagnostics.is_empty(),
        "{:?}",
        ledger.diagnostics
    );
    let analysis = analyze(&ledger, &ValidationOptions::default());
    assert_eq!(analysis.samples.len(), 4);
    assert_eq!(analysis.cohorts.len(), 4);
    assert_eq!(analysis.rollups.len(), 1);
    assert_eq!(analysis.rollups[0].n, 1);
    assert_eq!(analysis.historical_selection_rollups.len(), 2);
    for (id, selection) in [
        ("mac", SbxSelection::MacOnly),
        ("linux", SbxSelection::LinuxSelected),
    ] {
        let s = analysis.samples.iter().find(|s| s.sample_id == id).unwrap();
        assert!(s.historical);
        assert_eq!(s.cohort.requirement_set, "release-current-v3");
        assert_eq!(s.cohort.selection, Some(selection));
    }
    let mixed = analysis
        .samples
        .iter()
        .find(|s| s.sample_id == "mixed")
        .unwrap();
    assert!(mixed.historical && !mixed.percentile_eligible);
    assert_eq!(mixed.cohort.requirement_set, "mixed/historical");
    assert!(mixed
        .reasons
        .iter()
        .any(|r| r.code == reason::MIXED_REQUIREMENTS));
    assert_eq!(mixed.attempts.len(), 2);
    assert_eq!(
        mixed.attempts[0].cohort.requirement_set,
        "release-current-v3"
    );
    assert_eq!(mixed.attempts[1].cohort.requirement_set, REQUIREMENT_SET);
    assert_eq!(
        mixed.attempts[0].cohort.selection,
        Some(SbxSelection::MacOnly)
    );
    assert!(mixed.attempts[1].cohort.selection.is_none());
    let text = crate::release::timing_report::render_text(&analysis);
    assert!(
        text.contains("historical SBX: mac-only")
            && text.contains("historical SBX: linux-selected")
    );
    assert!(text.contains("mixed/historical"));
    for (path, bytes) in retained {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    // A missing archived generation remains diagnostic evidence, not a clean
    // current lineage or a fabricated decision-to-publication measurement.
    std::fs::remove_file(sandbox.root().join("superseded-mixed/timings.jsonl")).unwrap();
    let ledger = load_ledgers(&[sandbox.root().into()]).unwrap();
    let validation = validate(&ledger, &ValidationOptions::default());
    let mixed = validation
        .samples
        .iter()
        .find(|s| s.sample_id == "mixed")
        .unwrap();
    assert!(!mixed.percentile_eligible);
    assert!(mixed
        .reasons
        .iter()
        .any(|r| r.code == reason::LEDGER_HISTORY_LOST));
}

#[test]
fn current_cohorts_and_rollups_respect_conditions_environments_kinds_and_thresholds() {
    let mut reports = Vec::new();
    for n in 0..10 {
        let mut trace = named(testkit::current_verified(), &format!("sample-{n}"));
        for event in &mut trace.events {
            event.context.condition = Condition::Warm;
        }
        reports.extend(analyze(&trace.ledger(), &ValidationOptions::default()).samples);
    }
    let strict = super::stats::cohort_stats(&reports[..9]);
    assert_eq!(strict[0].n, 9);
    assert_eq!((strict[0].p50_ms, strict[0].p95_ms), (None, None));
    assert_eq!(strict[0].percentile_status, Acceptance::Unmeasured);
    let strict = super::stats::cohort_stats(&reports);
    assert_eq!(strict[0].n, 10);
    assert!(strict[0].p50_ms.is_some() && strict[0].p95_ms.is_some());
    let rollup = super::stats::rollups(&reports);
    assert_eq!((rollup[0].p50_ms, rollup[0].p95_ms), (None, None));
    assert_eq!(rollup[0].percentile_status, Acceptance::Unmeasured);
    assert!(rollup[0]
        .reasons
        .iter()
        .any(|r| r.code == reason::INSUFFICIENT_COLD_SAMPLES));
    assert!(!rollup[0]
        .reasons
        .iter()
        .any(|r| r.code == reason::INSUFFICIENT_SAMPLES));
    for report in reports.iter_mut().take(3) {
        report.cohort.condition = Condition::Cold;
    }
    let rollup = super::stats::rollups(&reports);
    assert_eq!(rollup[0].n, 10);
    assert!(rollup[0].p50_ms.is_some() && rollup[0].p95_ms.is_some());
    assert_eq!(rollup[0].percentile_status, Acceptance::Pass);
    for kind in [
        CohortKind::RehearsalRepo,
        CohortKind::Prepublication,
        CohortKind::FaultWorld,
    ] {
        let mut trace = named(testkit::current_verified(), &kind.kebab());
        for event in &mut trace.events {
            event.context.kind = kind;
        }
        let samples = analyze(&trace.ledger(), &ValidationOptions::default()).samples;
        if !kind.publication() {
            assert!(!samples[0].percentile_eligible);
        }
        reports.extend(samples);
    }
    let mut environment = reports[0].clone();
    environment.cohort.environment_id = "other-hosts".into();
    reports.push(environment);
    let strict = super::stats::cohort_stats(&reports);
    assert_eq!(strict.len(), 6);
    let rollups = super::stats::rollups(&reports);
    assert_eq!(rollups.len(), 5);
    assert!(rollups
        .iter()
        .filter(|r| !r.key.kind.publication())
        .all(|r| r.n == 0 && r.p95_ms.is_none()));
}

#[test]
fn schema_two_v2_keeps_its_original_inventory_without_requiring_a_v3_export() {
    let mut trace = testkit::verified_full(
        SbxSelection::LinuxSelected,
        0,
        testkit::ExportFixture::Absent,
    );
    for event in &mut trace.events {
        event.context.requirement_set = "release-current-v2".into();
        if event.name() == "attempt.pinned" {
            event.input.data["inventory"]["requirement_set"] = "release-current-v2".into();
        }
    }
    let analysis = analyze(&trace.ledger(), &ValidationOptions::default());
    let sample = &analysis.samples[0];
    assert_eq!(sample.cohort.requirement_set, "release-current-v2");
    assert_eq!(sample.cohort.selection, Some(SbxSelection::LinuxSelected));
    assert_eq!(sample.breakdown, Verdict::Complete, "{:?}", sample.reasons);
    assert!(sample.historical && !sample.percentile_eligible);
    assert!(analysis.rollups.is_empty());
    assert_eq!(analysis.historical_selection_rollups.len(), 1);
}

#[test]
fn current_policy_refuses_shortened_duplicate_or_retired_inventory() {
    for corruption in ["short", "duplicate", "dependency", "kit", "asset", "sealed"] {
        let mut trace = testkit::current_verified();
        let pinned = trace
            .events
            .iter_mut()
            .find(|e| e.name() == "attempt.pinned")
            .unwrap();
        let inventory = &mut pinned.input.data["inventory"];
        match corruption {
            "short" => {
                inventory["checks"].as_array_mut().unwrap().pop();
            }
            "duplicate" => {
                inventory["checks"][0] = inventory["checks"][1].clone();
            }
            "dependency" => {
                inventory["check_dependencies"]["native.linux-x64"] =
                    serde_json::json!(["native.linux-x64-docker"]);
            }
            "kit" => {
                inventory["kits"]["awman-macos-arm64"][0] = "native.macos-arm64-apple".into();
            }
            "asset" => {
                inventory["check_assets"]["native.linux-x64"] = "awman-macos-arm64".into();
            }
            "sealed" => {
                inventory["sealed_files"][0] = inventory["sealed_files"][1].clone();
            }
            _ => unreachable!(),
        }
        let analysis = analyze(&trace.ledger(), &ValidationOptions::default());
        let sample = &analysis.samples[0];
        assert!(!sample.percentile_eligible, "{corruption}");
        assert_ne!(sample.breakdown, Verdict::Complete, "{corruption}");
        assert!(
            sample
                .reasons
                .iter()
                .any(|r| r.code == reason::REQUIRED_BINDING_MISSING),
            "{corruption}: {:?}",
            sample.reasons
        );
    }
}

#[test]
fn current_recorders_cannot_append_to_historical_or_future_ledgers() {
    use super::recorder::{tests::config, Recorder, HEALTH_FILE};
    let sandbox = TestSandbox::named("timing-history-is-read-only");
    let now = testkit::t(0);
    for (name, bytes) in [
        ("schema-two", include_str!("fixtures/schema-2.jsonl")),
        ("pre-schema", include_str!("fixtures/pre-schema.jsonl")),
        ("future", "{\"schema\":4,\"event\":\"future\"}\n"),
    ] {
        let dir = sandbox.root().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("timings.jsonl");
        std::fs::write(&path, bytes).unwrap();
        assert!(Recorder::open(config(path.clone(), name)).is_err());
        assert!(!dir.join(HEALTH_FILE).exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        let provisional = sandbox
            .root()
            .join(format!("provisional-{name}/timings.jsonl"));
        let recorder = Recorder::open(config(provisional, name)).unwrap();
        recorder.attach(&path, Identity::default(), now);
        assert!(recorder.health().loss_count > 0);
        assert_eq!(std::fs::read_to_string(path).unwrap(), bytes);
        assert!(!dir.join(HEALTH_FILE).exists());
    }
}

#[test]
fn schema_three_writer_rejects_retired_events_context_and_inventory() {
    use super::recorder::{tests::config, Recorder};
    let sandbox = TestSandbox::named("timing-schema-three-only");
    let path = sandbox.root().join("current/timings.jsonl");
    let recorder = Recorder::open(config(path.clone(), "current")).unwrap();
    let now = testkit::t(0);
    for input in [
        EventInput::interval("admission", "admission.sbx-export", Binding::default()),
        EventInput::instant("native", "check.start")
            .with_binding(Binding::check("sbx.macos-arm64")),
        EventInput::interval("seal", "seal.reauthenticate", Binding::default())
            .datum("reason", "sbx-raw-results"),
        EventInput::instant("pin", "attempt.pinned").datum(
            "inventory",
            serde_json::to_value(testkit::inventory(SbxSelection::MacOnly)).unwrap(),
        ),
    ] {
        assert!(recorder.record(now, input).is_none());
    }
    let mut identity = recorder.identity();
    identity.context.requirement_set = "release-current-v3".into();
    identity.context.selection = Some(SbxSelection::MacOnly);
    recorder.bind(identity, now);
    assert!(recorder
        .record(now, EventInput::instant("admission", "decision"))
        .is_none());
    assert!(!path.exists());
    assert!(recorder.health().loss_count >= 6);
}

#[test]
fn historical_preparation_stays_unchanged_and_disqualifies_a_current_lineage() {
    use super::decision::{close_preparation, Decision};
    let sandbox = TestSandbox::named("timing-old-decision-helper");
    let dir = sandbox.root().join("timing-invocations/prep-historical");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("timings.jsonl");
    let bytes = include_str!("fixtures/schema-2.jsonl");
    std::fs::write(&path, bytes).unwrap();
    close_preparation(
        sandbox.root(),
        &Decision {
            schema: 1,
            version: "v1.2.3".into(),
            decided_at_raw: testkit::T0.into(),
            decided_at: testkit::t(0),
            recorded_at: testkit::t(0),
            source: "helper".into(),
            sample_id: "historical".into(),
            head: None,
            mode: "production".into(),
        },
        testkit::t(5),
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
    // An attributed helper from an older contract must not be silently
    // relabelled just because there was no pinned predecessor attempt.
    let mut trace = testkit::current_verified();
    let mut historical = trace
        .events
        .iter()
        .find(|e| e.name() == "decision")
        .unwrap()
        .clone();
    historical.schema = 2;
    historical.attempt_id.clear();
    historical.invocation_id = format!("prep-{}", trace.sample);
    historical.event_id = "old-helper-decision".into();
    historical.context.requirement_set = "release-current-v3".into();
    historical.context.selection = Some(SbxSelection::MacOnly);
    trace.events.push(historical);
    let analysis = analyze(&trace.ledger(), &ValidationOptions::default());
    let sample = &analysis.samples[0];
    assert_eq!(sample.cohort.requirement_set, "mixed/historical");
    assert!(sample.historical && !sample.percentile_eligible);
}

#[test]
fn an_undecodable_helper_ledger_is_left_for_diagnostics_without_stopping_the_release() {
    use super::decision::{close_preparation, Decision};
    let sandbox = TestSandbox::named("timing-undecodable-decision-helper");
    let dir = sandbox.root().join("timing-invocations/prep-undecodable");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("timings.jsonl");
    for bytes in [
        "{\"schema\":99,\"event\":\"future\"}\n",
        "{\"schema\":2,\"name\":\"decision\",\"context\":{\"selection\":\"not-a-selection\"}}\n",
        "{\"phase\":\"prep\"}\n",
    ] {
        std::fs::write(&path, bytes).unwrap();
        close_preparation(
            sandbox.root(),
            &Decision {
                schema: 1,
                version: "v1.2.3".into(),
                decided_at_raw: testkit::T0.into(),
                decided_at: testkit::t(0),
                recorded_at: testkit::t(0),
                source: "helper".into(),
                sample_id: "undecodable".into(),
                head: None,
                mode: "production".into(),
            },
            testkit::t(5),
        )
        .unwrap_or_else(|e| panic!("{bytes}: {e}"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        let loaded = super::load_ledgers(std::slice::from_ref(&path)).unwrap();
        assert!(!loaded.damaged_files.is_empty(), "{bytes}");
    }
}

#[test]
fn a_current_invocation_without_a_receipt_never_invents_a_verified_finish() {
    let mut trace = testkit::current_verified();
    trace.events.retain(|e| e.name() != "receipt.created");
    let analysis = analyze(&trace.ledger(), &ValidationOptions::default());
    let sample = &analysis.samples[0];
    assert_ne!(sample.outcome, "verified");
    assert!(!sample.endpoint_valid && !sample.percentile_eligible);
    assert_eq!(sample.durations[field::DECISION_TO_VERIFIED].ms, None);
    assert_eq!(sample.durations[field::ADMISSION_TO_VERIFIED].ms, None);
    assert_ne!(sample.critical_path.verdict, Verdict::Complete);
    assert!(analysis
        .rollups
        .iter()
        .all(|r| r.n == 0 && r.p95_ms.is_none()));
}
