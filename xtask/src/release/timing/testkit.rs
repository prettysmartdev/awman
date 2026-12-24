//! A synthetic, fully instrumented verified release trace (synthetic
//! seconds, MODELLED-free for structure tests; not a measurement).
use super::*;
use crate::release::timing::ledger::Ledger;
use serde_json::json;

pub const T0: &str = "2026-11-28T10:00:00Z";

pub fn t(sec: i64) -> DateTime<Utc> {
    T0.parse::<DateTime<Utc>>().unwrap() + awman_time::Duration::seconds(sec)
}

pub fn inventory(selection: SbxSelection) -> ExpectedPath {
    let (plan, _) =
        crate::release::plan::Plan::parse(&crate::release::plan::tests::fixture_bytes()).unwrap();
    // Historical timing fixtures keep the original inventory.
    let mut e = expected_path(&plan);
    e.requirement_set = "release-current-v3".into();
    e.selection = Some(selection);
    for (id, host, asset) in [
        ("sbx.macos-arm64", "local", "awman-macos-arm64"),
        ("sbx.linux-x64", "ssh", "awman-linux-amd64"),
    ] {
        if host == "ssh" {
            if selection != SbxSelection::LinuxSelected {
                continue;
            }
            e.check_dependencies
                .insert(id.into(), vec!["native.linux-x64-docker".into()]);
        }
        e.checks.push(id.into());
        e.check_hosts.insert(id.into(), host.into());
        e.check_assets.insert(id.into(), asset.into());
    }
    e
}

/// Builder of schema-2 events for one lineage.
pub struct Trace {
    pub events: Vec<Event>,
    pub sample: String,
    pub attempt: String,
    pub supersedes: Option<String>,
    pub invocation: String,
    pub seq: BTreeMap<String, u64>,
    pub context: CohortKey,
    /// How `opening` records the Linux export admission.
    pub export: ExportFixture,
    spans: u64,
}

/// The Linux export-admission interval a synthetic trace carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFixture {
    /// Succeeded, inside the admission interval (the controller shape).
    Bound,
    /// Never emitted.
    Absent,
    /// Ended with a failure.
    Failed,
    /// Succeeded with no admission parent.
    Unbound,
}

impl Trace {
    pub fn new(selection: SbxSelection, condition: Condition) -> Trace {
        Trace {
            events: Vec::new(),
            sample: "S1".into(),
            attempt: "A1".into(),
            supersedes: None,
            invocation: "I1".into(),
            seq: BTreeMap::new(),
            context: CohortKey {
                kind: CohortKind::Production,
                selection: Some(selection),
                condition,
                requirement_set: "release-current-v3".into(),
                environment_id: "env-a".into(),
            },
            export: ExportFixture::Bound,
            spans: 0,
        }
    }

    pub fn push(&mut self, at: i64, mut input: EventInput) -> EventId {
        let seq = self.seq.entry(self.invocation.clone()).or_default();
        let id = format!("{}-{:06}", self.invocation, *seq);
        if input.stamp.is_none() {
            input.stamp = Some(Stamp {
                at: Some(t(at)),
                monotonic_ns: None,
                clock_id: format!("controller:{}", self.invocation),
                source: Source::ControllerMonotonic,
                measurement: Measurement::Measured,
                precision_ms: 1,
                uncertainty_ms: None,
                source_ref: None,
            });
        }
        let observed = input
            .stamp
            .as_ref()
            .and_then(|s| s.at)
            .unwrap_or(t(at))
            .max(t(at));
        self.events.push(Event {
            schema: if self.context.requirement_set == REQUIREMENT_SET {
                EVENT_SCHEMA
            } else {
                2
            },
            event_id: id.clone(),
            sequence: *seq,
            sample_id: self.sample.clone(),
            attempt_id: self.attempt.clone(),
            invocation_id: self.invocation.clone(),
            supersedes_attempt_id: self.supersedes.clone(),
            context: self.context.clone(),
            observed_at: observed,
            observed_monotonic_ns: 0,
            input,
        });
        *seq += 1;
        id
    }

    pub fn instant(&mut self, at: i64, phase: &str, event: &str, binding: Binding) -> EventId {
        self.push(at, EventInput::instant(phase, event).with_binding(binding))
    }

    /// A closed interval [a, b] with a terminal outcome.
    #[allow(clippy::too_many_arguments)]
    pub fn span(
        &mut self,
        a: i64,
        b: i64,
        phase: &str,
        event: &str,
        binding: Binding,
        outcome: Outcome,
        data: Data,
    ) -> SpanId {
        self.spans += 1;
        let span = format!("{}-s{}", self.invocation, self.spans);
        let mut begin = EventInput::interval(phase, event, binding.clone()).with_data(data);
        begin.span_id = Some(span.clone());
        self.push(a, begin.clone());
        let mut end = begin;
        end.edge = Edge::End;
        end.outcome = Some(outcome);
        end.data = Data::new();
        self.push(b, end);
        span
    }

    pub fn pass(&mut self, a: i64, b: i64, phase: &str, event: &str, binding: Binding) -> SpanId {
        self.span(a, b, phase, event, binding, Outcome::Succeeded, Data::new())
    }

    pub fn role(&mut self, a: i64, b: i64, asset: &str, kit: Option<&str>, role: &str) {
        let mut bnd = Binding::asset(asset);
        bnd.kit_id = kit.map(str::to_string);
        let mut d = Data::new();
        d.insert("role".into(), role.into());
        self.span(a, b, "collect", "hosted.step", bnd, Outcome::Succeeded, d);
    }

    pub fn ledger(&self) -> Ledger {
        ledger_of(&self.events)
    }
}

/// An in-memory ledger whose final checkpoint is verified.
pub fn ledger_of(events: &[Event]) -> Ledger {
    let mut l = Ledger {
        complete: true,
        ..Default::default()
    };
    let file = std::path::PathBuf::from("mem/timings.jsonl");
    for (i, e) in events.iter().enumerate() {
        l.origins
            .entry(e.event_id.clone())
            .or_default()
            .push((file.clone(), i as u64 + 1));
        if e.name() == "ledger.checkpoint" {
            l.verified_checkpoints.insert(e.event_id.clone());
        }
        l.events.push(e.clone());
    }
    l.paths.push(file);
    l
}

pub fn host(check: &str, inv: &ExpectedPath) -> Binding {
    let mut b = Binding::check(check);
    b.host_id = Some(if inv.check_hosts[check] == "ssh" {
        "kvm".into()
    } else {
        "mac".into()
    });
    b.asset_sha256 = Some(asset_sha(&inv.check_assets[check]));
    b.kit_metadata_sha256 = Some(format!("kit-{check}"));
    b
}

/// The synthetic digest of an asset's validated bytes.
pub fn asset_sha(asset: &str) -> String {
    format!("sha-{asset}")
}

/// One executed hosted job with its API queue record (queued at `q`).
pub fn job(tr: &mut Trace, q: i64, a: i64, b: i64, binding: Binding) {
    tr.instant(q, "collect", "hosted.job.queued", binding.clone());
    tr.pass(q, a, "collect", "hosted.job.queue", binding.clone());
    tr.pass(a, b, "collect", "hosted.job", binding);
}

/// A hosted job binding with run, attempt and job identity.
pub fn job_binding(asset: Option<&str>, role: &str, run: u64, id: u64) -> Binding {
    Binding {
        job_role: Some(role.into()),
        run_id: Some(run),
        run_attempt: Some(1),
        job_id: Some(id),
        ..asset.map(Binding::asset).unwrap_or_default()
    }
}

/// Lifecycle up to the start of hosted work: decision at 0, invocation
/// at 5, admission 10–20, pin/push/dispatch.
pub fn opening(tr: &mut Trace, inv: &ExpectedPath) {
    tr.push(
        0,
        EventInput::instant("admission", "decision").datum("decision_source", "DECIDED_AT"),
    );
    let mut b = EventInput::interval("invocation", "invocation", Binding::default());
    b.span_id = Some(format!("{}-inv", tr.invocation));
    tr.push(5, b);
    tr.instant(5, "admission", "sample.context", Binding::default());
    tr.instant(9, "admission", "attempt.opened", Binding::default());
    let admission = tr.pass(10, 20, "admission", "admission", Binding::default());
    if inv.selection == Some(SbxSelection::LinuxSelected) {
        match tr.export {
            ExportFixture::Bound => {
                export_admission(tr, Some(&admission), 12, 18, Outcome::Succeeded)
            }
            ExportFixture::Failed => {
                export_admission(tr, Some(&admission), 12, 18, Outcome::Failed)
            }
            ExportFixture::Unbound => export_admission(tr, None, 12, 18, Outcome::Succeeded),
            ExportFixture::Absent => {}
        }
    }
    tr.push(
        21,
        EventInput::instant("pin", "attempt.pinned").datum("inventory", json!(inv)),
    );
    tr.pass(21, 22, "pin", "phase", Binding::default());
    tr.pass(22, 23, "push", "phase", Binding::default());
}

/// The Linux disposable export, timed under `admission` as the
/// controller emits it (`runtime_smoke::admit`).
pub fn export_admission(
    tr: &mut Trace,
    admission: Option<&SpanId>,
    a: i64,
    b: i64,
    outcome: Outcome,
) {
    use super::super::legacy::SBX_SMOKE_LINUX;
    tr.spans += 1;
    let span = format!("{}-s{}-export", tr.invocation, tr.spans);
    let mut begin = EventInput::interval("admission", "admission.sbx-export", Binding::default())
        .datum("obligation", SBX_SMOKE_LINUX)
        .datum("destination", "build@kvm1");
    begin.span_id = Some(span);
    begin.parent_span_id = admission.cloned();
    tr.push(a, begin.clone());
    let mut end = begin;
    end.edge = Edge::End;
    end.outcome = Some(outcome);
    end.data = Data::new();
    tr.push(b, end);
}

pub fn close_invocation(tr: &mut Trace, at: i64, outcome: Outcome) {
    let mut e = EventInput::interval("invocation", "invocation", Binding::default());
    e.edge = Edge::End;
    e.span_id = Some(format!("{}-inv", tr.invocation));
    e.outcome = Some(outcome);
    tr.push(at, e);
}

pub fn checkpoint(tr: &mut Trace, at: i64) {
    tr.push(
        at,
        EventInput::instant("measurement", "ledger.checkpoint").datum("loss_count", 0),
    );
}

/// A complete synthetic verified release (synthetic seconds).
/// Hosted: dispatch 23–25, produce 30–600 (macOS slower: 30–900),
/// validate after produce, inputs released; checks on two hosts;
/// seal, confirm, land, tag, publish, verify, receipt.
pub fn verified(selection: SbxSelection) -> Trace {
    verified_with(selection, 0)
}

/// Like `verified`, with every Linux-host check started `linux_delay` s later.
pub fn verified_with(selection: SbxSelection, linux_delay: i64) -> Trace {
    verified_full(selection, linux_delay, ExportFixture::Bound)
}

/// Like `verified_with`, with the given Linux export admission.
pub fn verified_full(selection: SbxSelection, linux_delay: i64, export: ExportFixture) -> Trace {
    let inv = inventory(selection);
    let mut tr = Trace::new(selection, Condition::Cold);
    tr.export = export;
    opening(&mut tr, &inv);
    tr.pass(23, 30, "dispatch", "phase", Binding::default());
    let ci = Binding {
        job_role: Some("ci".into()),
        ..Default::default()
    };
    tr.pass(23, 24, "dispatch", "hosted.dispatch", ci.clone());
    job(&mut tr, 30, 40, 700, job_binding(None, "ci", 1, 1));
    let mut released = BTreeMap::new();
    let mut cursor = 0; // controller collection is serial
    for (n, asset) in inv.assets.iter().enumerate() {
        let n = n as i64;
        tr.pass(
            24 + n / 2,
            25 + n / 2,
            "dispatch",
            "hosted.dispatch",
            Binding::asset(asset),
        );
        let slow = asset.contains("macos");
        let produce_end = if slow { 800 } else { 500 };
        let run = 100 + n as u64;
        job(
            &mut tr,
            26,
            35,
            produce_end,
            job_binding(Some(asset), "produce", run, run * 10),
        );
        for role in PRODUCE_ROLES {
            tr.role(40, 300, asset, None, role);
        }
        for kit in inv.kits.get(asset).into_iter().flatten() {
            let roles = if inv.primary_kits.get(asset) == Some(kit) {
                PRIMARY_KIT_ROLES
            } else {
                ADDITIONAL_KIT_ROLES
            };
            for role in roles {
                tr.role(300, 400, asset, Some(kit), role);
            }
        }
        let v = job_binding(Some(asset), "validate", run, run * 10 + 1);
        let validate_end = produce_end + 60;
        tr.pass(
            produce_end - 1,
            produce_end,
            "collect",
            "hosted.job.dependency-wait",
            v.clone(),
        );
        job(&mut tr, produce_end, produce_end + 10, validate_end, v);
        for role in VALIDATE_ROLES {
            tr.role(produce_end + 15, validate_end - 5, asset, None, role);
        }
        let start = cursor.max(validate_end + 1);
        for (i, name) in [
            "artifact.download",
            "artifact.hash",
            "artifact.authenticate",
            "artifact.record-verify",
        ]
        .iter()
        .enumerate()
        {
            tr.pass(
                start + i as i64,
                start + i as i64 + 1,
                "collect",
                name,
                Binding::asset(asset),
            );
        }
        let mut end = start + 4;
        for kit in inv.kits.get(asset).into_iter().flatten() {
            let mut k = Binding::asset(asset);
            k.kit_id = Some(kit.clone());
            for name in [
                "artifact.download",
                "artifact.authenticate",
                "artifact.unpack",
            ] {
                tr.pass(end, end + 1, "collect", name, k.clone());
                end += 1;
            }
        }
        let available = Binding {
            asset_sha256: Some(asset_sha(asset)),
            ..Binding::asset(asset)
        };
        tr.instant(end, "collect", "artifact.available", available);
        tr.instant(
            end,
            "collect",
            "asset.inputs-released",
            Binding::asset(asset),
        );
        released.insert(asset.clone(), end);
        cursor = end + 1;
    }
    // Checks: two slots per host; Linux SBX after Docker.
    let mut schedule: Vec<(String, i64, i64, &str)> = Vec::new();
    for check in &inv.checks {
        let ready = released[&inv.check_assets[check]];
        let (a, b, slot) = match check.as_str() {
            "native.macos-arm64" => (ready, ready + 40, "0"),
            "native.macos-arm64-apple" => (ready, ready + 60, "1"),
            "sbx.macos-arm64" => (ready + 40, ready + 80, "0"),
            "native.linux-x64-docker" => (ready, ready + 60, "0"),
            "native.linux-x64" => (ready, ready + 80, "1"),
            "sbx.linux-x64" => (ready + 60, ready + 90, "0"),
            other => panic!("{other}"),
        };
        let shift = if inv.check_hosts[check] == "ssh" {
            linux_delay
        } else {
            0
        };
        let (a, b) = (a + shift, b + shift);
        schedule.push((check.clone(), a, b, slot));
    }
    let mut barrier = 0;
    for (check, a, b, slot) in &schedule {
        let ready = released[&inv.check_assets[check]];
        let bnd = host(check, &inv);
        tr.instant(ready, "native", "check.inputs-ready", bnd.clone());
        if inv.check_dependencies.contains_key(check) {
            tr.pass(ready, *a, "native", "check.dependency-wait", bnd.clone());
        }
        tr.pass(ready, *a, "native", "check.slot-wait", bnd.clone());
        tr.spans += 1;
        let span = format!("{}-s{}", tr.invocation, tr.spans);
        let mut cb = EventInput::interval("native", "check", bnd.clone()).with_lane(slot);
        cb.span_id = Some(span.clone());
        tr.push(*a, cb.clone());
        cb.edge = Edge::End;
        cb.outcome = Some(Outcome::Succeeded);
        tr.push(*b, cb);
        let pk = |tr: &mut Trace, x: i64, y: i64, name: &str| {
            tr.spans += 1;
            let id = format!("{}-s{}", tr.invocation, tr.spans);
            let mut bi = EventInput::interval("native", name, bnd.clone()).with_parent(Some(&span));
            bi.span_id = Some(id);
            tr.push(x, bi.clone());
            bi.edge = Edge::End;
            bi.outcome = Some(Outcome::Succeeded);
            tr.push(y, bi);
        };
        tr.instant(*a + 1, "native", "check.start", bnd.clone());
        pk(&mut tr, *a + 1, *a + 10, "check.ready");
        pk(&mut tr, *a + 10, *b - 5, "check.run");
        pk(&mut tr, *b - 5, *b - 2, "check.cleanup");
        pk(&mut tr, *b - 2, *b, "check.result");
        tr.instant(*b, "native", "check.slot-released", bnd.clone());
        barrier = barrier.max(*b);
    }
    tr.pass(30, barrier + 1, "collect", "phase", Binding::default());
    tr.pass(
        barrier + 1,
        barrier + 2,
        "native",
        "phase",
        Binding::default(),
    );
    let s0 = barrier + 2;
    tr.pass(s0, s0 + 100, "seal", "phase", Binding::default());
    for name in ["seal.policy", "seal.generate", "seal.draft-api"] {
        tr.pass(s0 + 1, s0 + 2, "seal", name, Binding::default());
    }
    for why in ["sbx-raw-results", "hosted-records", "native-results"] {
        let mut d = Data::new();
        d.insert("reason".into(), why.into());
        tr.span(
            s0 + 1,
            s0 + 2,
            "seal",
            "seal.reauthenticate",
            Binding::default(),
            Outcome::Succeeded,
            d,
        );
    }
    let natives = inv.kits.values().flatten().collect::<Vec<_>>();
    for check in inv.checks.iter().filter(|c| !natives.contains(c)) {
        tr.pass(
            s0 + 1,
            s0 + 2,
            "seal",
            "seal.sbx-identity",
            Binding::check(check),
        );
    }
    for file in &inv.sealed_files {
        for name in ["seal.hash", "seal.reconcile-file", "seal.readback"] {
            tr.pass(s0 + 3, s0 + 4, "seal", name, Binding::asset(file));
        }
    }
    let sealed = Binding {
        seal_sha256: Some("seal-digest".into()),
        ..Default::default()
    };
    tr.pass(s0 + 90, s0 + 99, "seal", "seal.freeze", sealed.clone());
    let c0 = s0 + 100;
    tr.pass(c0, c0 + 30, "confirm", "phase", Binding::default());
    tr.pass(
        c0 + 1,
        c0 + 29,
        "confirm",
        "confirm.prompt",
        Binding::default(),
    );
    tr.pass(c0 + 30, c0 + 31, "land", "phase", Binding::default());
    tr.pass(c0 + 30, c0 + 31, "land", "publish.land", Binding::default());
    tr.pass(c0 + 31, c0 + 32, "tag", "phase", Binding::default());
    tr.pass(c0 + 31, c0 + 32, "tag", "publish.tag", Binding::default());
    tr.pass(c0 + 32, c0 + 33, "publish", "phase", Binding::default());
    tr.pass(
        c0 + 32,
        c0 + 33,
        "publish",
        "publish.promote",
        Binding::default(),
    );
    let v0 = c0 + 33;
    for file in &inv.sealed_files {
        for name in ["verify.public-download", "verify.hash"] {
            tr.pass(v0 + 1, v0 + 2, "verify", name, Binding::asset(file));
        }
    }
    for asset in &inv.assets {
        tr.pass(
            v0 + 2,
            v0 + 3,
            "verify",
            "verify.attestation",
            Binding::asset(asset),
        );
    }
    for name in [
        "verify.checksums",
        "verify.identity",
        "verify.receipt-write",
    ] {
        tr.pass(v0 + 3, v0 + 4, "verify", name, Binding::default());
    }
    tr.instant(
        v0 + 5,
        "verify",
        "receipt.created",
        Binding {
            receipt_sha256: Some("receipt-digest".into()),
            ..sealed
        },
    );
    tr.pass(v0, v0 + 6, "verify", "phase", Binding::default());
    close_invocation(&mut tr, v0 + 7, Outcome::Succeeded);
    checkpoint(&mut tr, v0 + 8);
    tr
}

/// Synthetic schema-3 fixture with exactly the reduced production inventory.
pub fn current_verified() -> Trace {
    let mut tr = verified(SbxSelection::MacOnly);
    let (plan, _) =
        crate::release::plan::Plan::parse(&crate::release::plan::tests::fixture_bytes()).unwrap();
    let inventory = expected_path(&plan);
    let removed: BTreeSet<_> = tr
        .events
        .iter()
        .filter(|e| {
            e.input
                .binding
                .check_id
                .as_deref()
                .is_some_and(|id| id.starts_with("sbx."))
                || e.data_str("reason") == Some("sbx-raw-results")
                || shape(e.name()).is_none()
        })
        .filter_map(|e| e.input.span_id.clone())
        .collect();
    tr.events.retain(|e| {
        shape(e.name()).is_some()
            && e.input
                .binding
                .check_id
                .as_deref()
                .is_none_or(|id| !id.starts_with("sbx."))
            && e.input
                .span_id
                .as_ref()
                .is_none_or(|id| !removed.contains(id))
    });
    tr.context.selection = None;
    tr.context.requirement_set = REQUIREMENT_SET.into();
    for (n, event) in tr.events.iter_mut().enumerate() {
        event.schema = EVENT_SCHEMA;
        event.sequence = n as u64;
        event.event_id = format!("I1-{n:06}");
        event.context = tr.context.clone();
        if event.name() == "attempt.pinned" {
            event.input.data.insert(
                "inventory".into(),
                serde_json::to_value(&inventory).unwrap(),
            );
        }
    }
    tr.seq.insert("I1".into(), tr.events.len() as u64);
    tr
}

pub fn finish_at(tr: &Trace) -> i64 {
    let at = tr
        .events
        .iter()
        .find(|e| e.name() == "receipt.created")
        .unwrap()
        .at()
        .unwrap();
    (at - t(0)).num_seconds()
}
