//! The observed causal path (design 4): the longest dependency chain over
//! overlapping intervals, from the release decision to the finish.
//!
//! Inputs are the validated sample's closed intervals and milestones plus
//! the catalogue/policy edges: the controller's serial lane; per asset
//! dispatch -> produce -> validate -> controller artifact checks ->
//! `asset.inputs-released`; CI jobs; per check inputs-ready, previous
//! occupant of the same (host, slot) token, Docker-before-Linux-SBX (historical
//! selections only), and the seal barrier over all hosted evidence and checks. Observed time
//! is authoritative: `F(v) = end(v)`, the lag before `v` is
//! `start(v) - max F(pred)`, and a start earlier than a mandatory
//! predecessor beyond tolerance is invalid, never negative lag. A wait is
//! never added on top of the blocker's overlapping execution: the path
//! follows the blocker, then only the remaining lag. Parent envelopes are
//! refined by their children plus labelled residuals, never added on top.

use super::schema::*;
use super::validate::{Interval, ValidatedSample};
use awman_time::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurationValue {
    pub ms: Option<u64>,
    pub lower_ms: Option<u64>,
    pub upper_ms: Option<u64>,
    pub source: Measurement,
}

impl DurationValue {
    pub fn exact(ms: u64, source: Measurement) -> Self {
        DurationValue {
            ms: Some(ms),
            lower_ms: Some(ms),
            upper_ms: Some(ms),
            source,
        }
    }
    pub fn unknown() -> Self {
        DurationValue {
            ms: None,
            lower_ms: None,
            upper_ms: None,
            source: Measurement::Estimated,
        }
    }
    /// Unknown exact value with known bounds.
    pub fn bounded(lower: Option<u64>, upper: Option<u64>, source: Measurement) -> Self {
        DurationValue {
            ms: None,
            lower_ms: lower,
            upper_ms: upper,
            source,
        }
    }
    pub fn between(a: DateTime<Utc>, b: DateTime<Utc>, source: Measurement) -> Self {
        DurationValue::exact(ms_between(a, b), source)
    }
}

pub(crate) fn ms_between(a: DateTime<Utc>, b: DateTime<Utc>) -> u64 {
    u64::try_from((b - a).num_milliseconds()).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriticalSegment {
    pub label: String,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub duration: DurationValue,
    pub event_ids: Vec<EventId>,
    pub binding: Binding,
    pub source: Source,
    pub measurement: Measurement,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriticalPath {
    pub verdict: Verdict,
    pub total: DurationValue,
    pub segments: Vec<CriticalSegment>,
    pub diagnostics: Vec<Diagnostic>,
    pub unattributed_ms: u64,
}

/// Lag labels (what the waiting operation waited on).
pub mod wait {
    pub const PREPARATION: &str = "preparation (decision to admission)";
    pub const SUPERSEDED: &str = "superseded attempt time";
    pub const CONTROLLER: &str = "controller lag";
    pub const PAUSE: &str = "controller stopped (pause)";
    pub const HOSTED_QUEUE: &str = "hosted queue (dispatch to start)";
    pub const PRODUCE_QUEUE: &str = "produce queue (dispatch to start)";
    pub const VALIDATE_QUEUE: &str = "validate queue (produce end to start)";
    pub const OBSERVATION: &str = "controller observation latency";
    pub const HOST: &str = "host slot/dependency wait remainder";
    pub const BARRIER: &str = "seal barrier lag";
    pub const UNATTRIBUTED: &str = "unattributed";
}

#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub label: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub preds: Vec<usize>,
    pub wait: &'static str,
    pub event_ids: Vec<EventId>,
    pub binding: Binding,
    pub source: Source,
    pub measurement: Measurement,
    pub uncertainty_ms: u64,
    pub children: Vec<Interval>,
    pub host_slot: Option<(String, String)>,
    pub check: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Graph {
    pub nodes: Vec<Node>,
    pub root: Option<usize>,
    pub sink: Option<usize>,
}

impl Graph {
    fn add(&mut self, n: Node) -> usize {
        self.nodes.push(n);
        self.nodes.len() - 1
    }
}

fn node_of(iv: &Interval, label: String, wait: &'static str, clip: DateTime<Utc>) -> Option<Node> {
    let (start, end) = (iv.start?, iv.finish?);
    if start > clip {
        return None;
    }
    Some(Node {
        label,
        start,
        end: end.min(clip),
        preds: Vec::new(),
        wait,
        event_ids: iv.event_ids(),
        binding: iv.binding.clone(),
        source: iv.source,
        measurement: iv.measurement,
        uncertainty_ms: iv.uncertainty_ms,
        children: Vec::new(),
        host_slot: None,
        check: iv.binding.check_id.clone(),
    })
}

fn milestone(e: &Event, label: String, wait: &'static str) -> Option<Node> {
    let at = e.at()?;
    let s = e.input.stamp.as_ref()?;
    Some(Node {
        label,
        start: at,
        end: at,
        preds: Vec::new(),
        wait,
        event_ids: vec![e.event_id.clone()],
        binding: e.input.binding.clone(),
        source: s.source,
        measurement: s.measurement,
        uncertainty_ms: s.uncertainty_ms.unwrap_or(0).max(s.precision_ms),
        children: Vec::new(),
        host_slot: None,
        check: e.input.binding.check_id.clone(),
    })
}

fn is_lane_event(iv: &Interval) -> bool {
    matches!(
        iv.source,
        Source::ControllerMonotonic | Source::ControllerUtc
    ) && (iv.event == "admission"
        || iv.event == "resume.recheck"
        || iv.event == "hosted.dispatch"
        || iv.event.starts_with("artifact.")
        || (iv.event == "phase" && iv.phase != "collect" && iv.phase != "native"))
}

/// Physical host identity of a check (aliases never add capacity).
fn host_key(s: &ValidatedSample, b: &Binding) -> String {
    b.host_id
        .clone()
        .or_else(|| {
            let check = b.check_id.as_ref()?;
            s.expected.as_ref()?.check_hosts.get(check).cloned()
        })
        .unwrap_or_else(|| "unknown-host".into())
}

/// Build the dependency graph of the final attempt.
pub(crate) fn build(s: &ValidatedSample) -> (Graph, Vec<Diagnostic>) {
    let mut g = Graph::default();
    let mut diags = Vec::new();
    let tol = s.tolerance_ms;
    let finish = s.finish.as_ref().map(|(at, _)| *at);
    let clip = finish.unwrap_or(DateTime::<Utc>::MAX_UTC);
    let ivs: Vec<&Interval> = s.final_intervals().filter(|i| i.closed()).collect();

    let decision_ev = s
        .events
        .iter()
        .filter(|e| e.name() == "decision")
        .min_by_key(|e| e.at());
    if let Some(n) = decision_ev.and_then(|e| milestone(e, "decision".into(), wait::UNATTRIBUTED)) {
        g.root = Some(g.add(n));
    }
    // Lineage admission (possibly in a superseded attempt), then the lane.
    let first_adm = s
        .intervals
        .iter()
        .filter(|i| i.event == "admission" && i.closed())
        .min_by_key(|i| i.start);
    let mut lane: Vec<usize> = Vec::new();
    let mut first_adm_node = None;
    if let Some(mut n) =
        first_adm.and_then(|i| node_of(i, "admission".into(), wait::PREPARATION, clip))
    {
        // Admission work (historically the disposable Linux SBX export) refines the node
        // instead of hiding inside it.
        n.children = s
            .intervals
            .iter()
            .filter(|c| {
                c.closed() && first_adm.is_some_and(|a| c.parent.as_deref() == Some(&a.span_id))
            })
            .cloned()
            .collect();
        let id = g.add(n);
        if let Some(r) = g.root {
            g.nodes[id].preds.push(r);
        }
        first_adm_node = Some((id, first_adm.map(|i| i.span_id.clone())));
    }
    // Lane candidates; envelopes that contain other lane work are refined
    // by that work instead of being nodes.
    let cands: Vec<&Interval> = ivs.iter().copied().filter(|i| is_lane_event(i)).collect();
    let contains = |outer: &Interval, inner: &Interval| {
        outer.span_id != inner.span_id
            && outer.start <= inner.start
            && inner.finish <= outer.finish
            && (outer.start, outer.finish) != (inner.start, inner.finish)
    };
    let refined: Vec<&Interval> = cands
        .iter()
        .copied()
        .filter(|o| o.event == "phase" && cands.iter().any(|i| contains(o, i)))
        .collect();
    // A refined envelope's own controller-timed work (seal uploads, draft
    // API calls, readbacks) joins the lane too, so replacing the envelope
    // never turns that work into unattributed controller lag.
    let residual = ivs.iter().copied().filter(|c| {
        !is_lane_event(c)
            && matches!(
                c.source,
                Source::ControllerMonotonic | Source::ControllerUtc
            )
            && refined
                .iter()
                .any(|o| c.parent.as_deref() == Some(o.span_id.as_str()))
    });
    let mut lane_ivs: Vec<&Interval> = cands
        .iter()
        .copied()
        .filter(|o| !refined.iter().any(|r| r.span_id == o.span_id))
        .chain(residual)
        .filter(|i| {
            first_adm_node
                .as_ref()
                .is_none_or(|(_, span)| span.as_ref() != Some(&i.span_id))
        })
        .collect();
    lane_ivs.sort_by(|a, b| (a.start, a.finish, &a.span_id).cmp(&(b.start, b.finish, &b.span_id)));
    let mut index: BTreeMap<SpanId, usize> = BTreeMap::new();
    if let Some((id, Some(span))) = &first_adm_node {
        lane.push(*id);
        index.insert(span.clone(), *id);
    }
    for iv in lane_ivs {
        let label = match iv.event.as_str() {
            "phase" => format!("phase {}", iv.phase),
            "admission" => "admission (this attempt)".into(),
            other => match (&iv.binding.asset, &iv.binding.kit_id, &iv.binding.job_role) {
                (_, Some(k), _) => format!("{other} {k}"),
                (Some(a), _, _) => format!("{other} {a}"),
                (_, _, Some(r)) => format!("{other} {r}"),
                _ => other.to_string(),
            },
        };
        let w = if iv.event == "admission" {
            wait::SUPERSEDED
        } else {
            wait::CONTROLLER
        };
        let Some(mut n) = node_of(iv, label, w, clip) else {
            continue;
        };
        n.children = s
            .final_intervals()
            .filter(|c| c.parent.as_deref() == Some(&iv.span_id) && c.closed())
            .cloned()
            .collect();
        // Serial controller lane: the latest earlier lane node.
        let prev = lane
            .iter()
            .copied()
            .filter(|p| g.nodes[*p].end <= n.start + awman_time::Duration::milliseconds(tol as i64))
            .max_by_key(|p| (g.nodes[*p].end, std::cmp::Reverse(*p)));
        match prev {
            Some(p) => n.preds.push(p),
            None => n.preds.extend(g.root),
        }
        let id = g.add(n);
        lane.push(id);
        index.insert(iv.span_id.clone(), id);
    }
    let lane_pred = |g: &Graph, at: DateTime<Utc>| {
        lane.iter()
            .copied()
            .filter(|p| g.nodes[*p].end <= at + awman_time::Duration::milliseconds(tol as i64))
            .max_by_key(|p| g.nodes[*p].end)
    };
    let find_lane = |g: &Graph, event: &str, f: &dyn Fn(&Binding) -> bool| -> Option<usize> {
        ivs.iter()
            .filter(|i| i.event == event && f(&i.binding))
            .filter_map(|i| index.get(&i.span_id).copied())
            .max_by_key(|n| g.nodes[*n].end)
    };

    // ── hosted ─────────────────────────────────────────────────────────
    let jobs = |role: &str, asset: Option<&str>| {
        let mut v: Vec<&Interval> = ivs
            .iter()
            .copied()
            .filter(|i| {
                i.event == "hosted.job"
                    && i.binding.job_role.as_deref() == Some(role)
                    && (asset.is_none() || i.binding.asset.as_deref() == asset)
            })
            .collect();
        v.sort_by_key(|i| i.start);
        v
    };
    let mut ci_nodes = Vec::new();
    let ci_dispatch = find_lane(&g, "hosted.dispatch", &|b| {
        b.job_role.as_deref() == Some("ci")
    });
    for job in jobs("ci", None) {
        if let Some(mut n) = node_of(
            job,
            format!(
                "hosted.job ci {}",
                job.binding
                    .job_id
                    .map(|j| j.to_string())
                    .unwrap_or_default()
            ),
            wait::HOSTED_QUEUE,
            clip,
        ) {
            n.preds
                .extend(ci_dispatch.or_else(|| lane_pred(&g, n.start)));
            ci_nodes.push(g.add(n));
        }
    }
    let assets: Vec<String> = s
        .expected
        .as_ref()
        .map(|e| e.assets.clone())
        .unwrap_or_else(|| {
            let set: BTreeSet<String> =
                ivs.iter().filter_map(|i| i.binding.asset.clone()).collect();
            set.into_iter().collect()
        });
    let mut released: BTreeMap<String, usize> = BTreeMap::new();
    for asset in &assets {
        let a = asset.as_str();
        let dispatch = find_lane(&g, "hosted.dispatch", &|b| {
            b.asset.as_deref() == Some(a) && b.kit_id.is_none()
        });
        let mut last = dispatch;
        for (role, w) in [
            ("produce", wait::PRODUCE_QUEUE),
            ("validate", wait::VALIDATE_QUEUE),
        ] {
            for job in jobs(role, Some(a)) {
                if let Some(mut n) = node_of(job, format!("hosted.job {role} {a}"), w, clip) {
                    n.preds.extend(last.or_else(|| lane_pred(&g, n.start)));
                    n.children = s
                        .final_intervals()
                        .filter(|c| {
                            c.event == "hosted.step"
                                && c.closed()
                                && (c.parent.as_deref() == Some(&job.span_id)
                                    || (c.binding.job_id.is_some()
                                        && c.binding.job_id == job.binding.job_id))
                        })
                        .cloned()
                        .collect();
                    last = Some(g.add(n));
                }
            }
        }
        let validated = last;
        let mut artifact_nodes = Vec::new();
        for iv in ivs
            .iter()
            .filter(|i| i.event.starts_with("artifact.") && i.binding.asset.as_deref() == Some(a))
        {
            if let Some(&id) = index.get(&iv.span_id) {
                if let Some(v) = validated {
                    if !g.nodes[id].preds.contains(&v) {
                        g.nodes[id].preds.push(v);
                    }
                }
                g.nodes[id].wait = wait::OBSERVATION;
                artifact_nodes.push(id);
            }
        }
        if let Some(e) = s
            .final_events()
            .filter(|e| {
                e.name() == "asset.inputs-released" && e.input.binding.asset.as_deref() == Some(a)
            })
            .min_by_key(|e| e.at())
        {
            if let Some(mut n) = milestone(e, format!("inputs released {a}"), wait::OBSERVATION) {
                if n.start <= clip {
                    // Inputs are the artifact operations begun by the
                    // release instant. Retained assets are re-hashed on every
                    // later poll; those re-verifications begin after the
                    // release and are not its inputs. An operation that began
                    // before and ended after still fails dependency order.
                    let start = n.start;
                    n.preds.extend(
                        artifact_nodes
                            .iter()
                            .copied()
                            .filter(|&id| g.nodes[id].start <= start),
                    );
                    n.preds.extend(validated);
                    released.insert(asset.clone(), g.add(n));
                }
            }
        }
    }

    // ── real-host checks ───────────────────────────────────────────────
    let mut check_ivs: Vec<&Interval> =
        ivs.iter().copied().filter(|i| i.event == "check").collect();
    check_ivs.sort_by(|a, b| (a.start, &a.span_id).cmp(&(b.start, &b.span_id)));
    let mut last_check: BTreeMap<String, usize> = BTreeMap::new();
    let mut check_nodes: Vec<usize> = Vec::new();
    for iv in check_ivs {
        let Some(check) = iv.binding.check_id.clone() else {
            continue;
        };
        let Some(mut n) = node_of(iv, format!("check {check}"), wait::HOST, clip) else {
            continue;
        };
        n.host_slot = Some((
            host_key(s, &iv.binding),
            iv.lane.clone().unwrap_or_else(|| "?".into()),
        ));
        n.children = s
            .final_intervals()
            .filter(|c| c.parent.as_deref() == Some(&iv.span_id) && c.closed())
            .cloned()
            .collect();
        // Inputs: the first inputs-ready milestone, after the asset release.
        let asset = s
            .expected
            .as_ref()
            .and_then(|e| e.check_assets.get(&check).cloned())
            .or_else(|| iv.binding.asset.clone());
        let ready = s
            .final_events()
            .filter(|e| {
                e.name() == "check.inputs-ready"
                    && e.input.binding.check_id.as_deref() == Some(&check)
            })
            .min_by_key(|e| e.at())
            .and_then(|e| milestone(e, format!("inputs ready {check}"), wait::OBSERVATION));
        let release = asset.as_ref().and_then(|a| released.get(a).copied());
        match ready {
            Some(mut r) if r.start <= clip => {
                r.preds.extend(release);
                let rid = g.add(r);
                n.preds.push(rid);
            }
            _ => n.preds.extend(release),
        }
        if let Some(prev) = last_check.get(&check) {
            n.preds.push(*prev); // retry of the same check
        }
        let slot = n.host_slot.clone();
        let occupant = check_nodes
            .iter()
            .copied()
            .filter(|c| {
                g.nodes[*c].host_slot == slot && slot.as_ref().is_some_and(|(_, l)| l != "?")
            })
            .filter(|c| g.nodes[*c].end <= n.start + awman_time::Duration::milliseconds(tol as i64))
            .max_by_key(|c| g.nodes[*c].end);
        n.preds.extend(occupant);
        for dep in s
            .expected
            .as_ref()
            .and_then(|e| e.check_dependencies.get(&check).cloned())
            .unwrap_or_default()
        {
            match last_check.get(&dep) {
                Some(d) => n.preds.push(*d),
                None => diags.push(
                    Diagnostic::new(
                        reason::DEPENDENCY_ORDER,
                        format!("{check} started before its dependency {dep} was observed"),
                    )
                    .events(iv.event_ids()),
                ),
            }
        }
        let id = g.add(n);
        check_nodes.push(id);
        last_check.insert(check, id);
    }

    // ── seal barrier and finish ────────────────────────────────────────
    let barrier: Vec<usize> = last_check
        .values()
        .copied()
        .chain(released.values().copied())
        .chain(ci_nodes.iter().copied())
        .collect();
    // The barrier binds the seal envelope, or, when that envelope was refined
    // into its own work, the first lane node inside it: never dropped.
    let seal_phase = refined.iter().find(|o| o.phase == "seal");
    let seal = lane
        .iter()
        .copied()
        .find(|n| g.nodes[*n].label == "phase seal")
        .or_else(|| {
            let (from, to) = seal_phase?.start.zip(seal_phase?.finish)?;
            lane.iter()
                .copied()
                .filter(|n| {
                    let n = &g.nodes[*n];
                    n.start >= from && n.end <= to
                })
                .min_by_key(|n| (g.nodes[*n].start, *n))
        });
    if let Some(seal) = seal {
        for b in &barrier {
            if !g.nodes[seal].preds.contains(b) {
                g.nodes[seal].preds.push(*b);
            }
        }
        g.nodes[seal].wait = wait::BARRIER;
    }
    if let Some((at, id)) = &s.finish {
        let fin_ev = s.events.iter().find(|e| &e.event_id == id);
        if let Some(mut n) =
            fin_ev.and_then(|e| milestone(e, e.name().to_string(), wait::CONTROLLER))
        {
            n.start = *at;
            n.end = *at;
            n.preds.extend(lane_pred(&g, *at));
            if seal.is_none() {
                n.preds.extend(barrier.iter().copied());
            }
            g.sink = Some(g.add(n));
        }
    }

    // Structural validation of every edge.
    for (v, n) in g.nodes.iter().enumerate() {
        for &u in &n.preds {
            let p = &g.nodes[u];
            let slack = tol + p.uncertainty_ms.max(n.uncertainty_ms);
            let early = (p.end - n.start).num_milliseconds();
            if early > slack as i64 {
                diags.push(
                    Diagnostic::new(
                        reason::DEPENDENCY_ORDER,
                        format!(
                            "{} started {early} ms before its predecessor {} ended",
                            n.label, p.label
                        ),
                    )
                    .events(n.event_ids.iter().chain(p.event_ids.iter()).cloned()),
                );
            }
            if u == v {
                diags.push(Diagnostic::new(
                    reason::DEPENDENCY_ORDER,
                    format!("{} depends on itself", n.label),
                ));
            }
        }
    }
    (g, diags)
}

/// Two half-open allocations per physical host, one per slot token.
fn host_capacity(s: &ValidatedSample) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let mut by_host: BTreeMap<String, Vec<&Interval>> = BTreeMap::new();
    for iv in s
        .intervals
        .iter()
        .filter(|i| i.event == "check" && i.closed())
    {
        by_host
            .entry(host_key(s, &iv.binding))
            .or_default()
            .push(iv);
    }
    for (host, list) in by_host {
        let mut edges: Vec<(DateTime<Utc>, i32)> = Vec::new();
        for iv in &list {
            if iv.start < iv.finish {
                edges.push((iv.start.unwrap_or_default(), 1));
                edges.push((iv.finish.unwrap_or_default(), -1));
            }
        }
        edges.sort(); // a release (-1) sorts before an allocation at the same instant
        let mut live = 0;
        for (_, d) in edges {
            live += d;
            if live > 2 {
                out.push(Diagnostic::new(
                    reason::HOST_CAPACITY,
                    format!("more than two concurrent checks on host {host}"),
                ));
                break;
            }
        }
        for (i, a) in list.iter().enumerate() {
            for b in &list[i + 1..] {
                if a.lane.is_some() && a.lane == b.lane && a.start < b.finish && b.start < a.finish
                {
                    out.push(
                        Diagnostic::new(
                            reason::HOST_CAPACITY,
                            format!(
                                "two checks share slot {} on host {host}",
                                a.lane.as_deref().unwrap_or("?")
                            ),
                        )
                        .events(a.event_ids().into_iter().chain(b.event_ids())),
                    );
                }
            }
        }
    }
    out
}

/// Structural problems found while building the graph, for `validate`.
pub(crate) fn structural(s: &ValidatedSample) -> Vec<Diagnostic> {
    let mut out = host_capacity(s);
    if s.decision.is_some() {
        out.extend(build(s).1);
    }
    out
}

fn pauses(s: &ValidatedSample) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut out = Vec::new();
    for w in s.invocations.windows(2) {
        let stop = w[0].end.unwrap_or(w[0].last_observed);
        if let Some(next) = w[1].begin {
            if next > stop {
                out.push((stop, next));
            }
        }
    }
    out
}

fn segment(
    label: String,
    a: DateTime<Utc>,
    b: DateTime<Utc>,
    n: &Node,
    reason: Option<String>,
) -> CriticalSegment {
    CriticalSegment {
        label,
        start: Some(a),
        end: Some(b),
        duration: DurationValue::between(a, b, n.measurement),
        event_ids: n.event_ids.clone(),
        binding: n.binding.clone(),
        source: n.source,
        measurement: n.measurement,
        reason,
    }
}

/// Split `[a, b]` of node `n` into its children plus labelled residuals.
fn refine(n: &Node, a: DateTime<Utc>, b: DateTime<Utc>, out: &mut Vec<CriticalSegment>) {
    let mut kids: Vec<&Interval> = n.children.iter().filter(|c| c.closed()).collect();
    kids.sort_by_key(|c| (c.start, c.finish));
    if kids.is_empty() {
        out.push(segment(n.label.clone(), a, b, n, None));
        return;
    }
    let mut cursor = a;
    for c in kids {
        let (cs, ce) = (
            c.start.unwrap_or(a).max(cursor),
            c.finish.unwrap_or(a).min(b),
        );
        if ce <= cursor {
            continue;
        }
        if cs > cursor {
            out.push(segment(
                format!("{} (unattributed residual)", n.label),
                cursor,
                cs,
                n,
                Some(wait::UNATTRIBUTED.into()),
            ));
        }
        let label = match c.role() {
            Some(role) => format!("{} / {role}", n.label),
            None => format!("{} / {}", n.label, c.event),
        };
        out.push(CriticalSegment {
            label,
            start: Some(cs),
            end: Some(ce),
            duration: DurationValue::between(cs, ce, c.measurement),
            event_ids: c.event_ids(),
            binding: c.binding.clone(),
            source: c.source,
            measurement: c.measurement,
            reason: None,
        });
        cursor = ce;
    }
    if cursor < b {
        out.push(segment(
            format!("{} (unattributed residual)", n.label),
            cursor,
            b,
            n,
            Some(wait::UNATTRIBUTED.into()),
        ));
    }
}

pub fn critical_path(sample: &ValidatedSample) -> CriticalPath {
    let (g, mut diagnostics) = build(sample);
    let (Some(root), Some(sink)) = (g.root, g.sink) else {
        diagnostics.push(Diagnostic::new(
            if sample.finish.is_none() {
                reason::RECEIPT_MISSING
            } else {
                reason::DECISION_MISSING
            },
            "no decision-to-finish path: endpoints are missing",
        ));
        return CriticalPath {
            verdict: if sample.breakdown == Verdict::Invalid {
                Verdict::Invalid
            } else {
                Verdict::Incomplete
            },
            total: DurationValue::unknown(),
            segments: Vec::new(),
            diagnostics,
            unattributed_ms: 0,
        };
    };
    let pauses = pauses(sample);
    let mut rev: Vec<CriticalSegment> = Vec::new();
    let mut visited = BTreeSet::new();
    let mut v = sink;
    let mut reached_root = false;
    loop {
        if !visited.insert(v) {
            diagnostics.push(Diagnostic::new(
                reason::DEPENDENCY_ORDER,
                "dependency cycle",
            ));
            break;
        }
        let n = &g.nodes[v];
        // Latest predecessor completion; deterministic event-ID tie-break.
        let u = n.preds.iter().copied().max_by(|a, b| {
            let (na, nb) = (&g.nodes[*a], &g.nodes[*b]);
            na.end
                .cmp(&nb.end)
                .then_with(|| nb.event_ids.first().cmp(&na.event_ids.first()))
        });
        let floor = u.map(|u| g.nodes[u].end).unwrap_or(n.start);
        let work_start = n.start.max(floor).min(n.end);
        let mut work = Vec::new();
        if n.end > work_start {
            refine(n, work_start, n.end, &mut work);
        } else if v == sink || v == root {
            work.push(segment(n.label.clone(), n.end, n.end, n, None));
        }
        rev.extend(work.into_iter().rev());
        if v == root {
            reached_root = true;
            break;
        }
        let Some(u) = u else {
            // No recorded predecessor: explicit attribution debt to decision.
            let d = g.nodes[root].end;
            if n.start > d {
                rev.push(segment(
                    format!("before {} (no recorded predecessor)", n.label),
                    d,
                    n.start,
                    n,
                    Some(wait::UNATTRIBUTED.into()),
                ));
            }
            reached_root = true;
            break;
        };
        if n.start > floor {
            let in_pause = pauses.iter().any(|(a, b)| *a <= floor && n.start <= *b);
            let overlaps = pauses.iter().any(|(a, b)| *a < n.start && floor < *b);
            let label = if in_pause { wait::PAUSE } else { n.wait };
            rev.push(segment(
                format!("{label} before {}", n.label),
                floor,
                n.start,
                n,
                Some(if overlaps && !in_pause {
                    format!("{label}; overlaps a controller pause")
                } else {
                    label.to_string()
                }),
            ));
        }
        v = u;
    }
    rev.reverse();
    let unattributed_ms = rev
        .iter()
        .filter(|s| s.reason.as_deref() == Some(wait::UNATTRIBUTED))
        .filter_map(|s| s.duration.ms)
        .sum();
    let measurement = rev
        .iter()
        .map(|s| s.measurement)
        .max()
        .unwrap_or(Measurement::Measured);
    let start = g.nodes[root].end;
    let end = g.nodes[sink].end;
    let total_ms = ms_between(start, end);
    let covered: u64 = rev.iter().filter_map(|s| s.duration.ms).sum();
    if reached_root && covered != total_ms {
        diagnostics.push(Diagnostic::new(
            reason::DEPENDENCY_ORDER,
            format!("critical path covers {covered} ms of {total_ms} ms elapsed"),
        ));
    }
    let u = rev
        .iter()
        .map(|s| s.duration.upper_ms.unwrap_or(0) - s.duration.ms.unwrap_or(0))
        .max()
        .unwrap_or(0)
        + g.nodes[root].uncertainty_ms
        + g.nodes[sink].uncertainty_ms;
    let total = DurationValue {
        ms: Some(total_ms),
        lower_ms: Some(total_ms.saturating_sub(u)),
        upper_ms: Some(total_ms + u),
        source: measurement,
    };
    let verdict = match sample.breakdown {
        Verdict::Invalid => Verdict::Invalid,
        _ if diagnostics
            .iter()
            .any(|d| reason::INVALIDATING.contains(&d.code.as_str())) =>
        {
            Verdict::Invalid
        }
        b => b,
    };
    CriticalPath {
        verdict,
        total,
        segments: rev,
        diagnostics,
        unattributed_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::super::validate::testkit::*;
    use super::super::validate::{validate, ValidationOptions};
    use super::*;

    fn path(tr: &Trace) -> (ValidatedSample, CriticalPath) {
        let v = validate(&tr.ledger(), &ValidationOptions::default());
        let s = v.samples.into_iter().next().unwrap();
        let p = critical_path(&s);
        (s, p)
    }

    fn labels(p: &CriticalPath) -> Vec<&str> {
        p.segments.iter().map(|s| s.label.as_str()).collect()
    }

    /// Re-time the synthetic host schedule to the design-4 oracle.
    fn oracle(sel: SbxSelection) -> Trace {
        verified(sel)
    }

    #[test]
    fn refining_the_seal_envelope_keeps_its_own_work_and_the_barrier() {
        // A real seal re-authenticates hosted records (artifact.* lane work)
        // inside the seal phase, next to its own uploads and readbacks.
        let mut tr = verified(SbxSelection::MacOnly);
        let seal = tr
            .events
            .iter()
            .find(|e| e.name() == "phase" && e.input.phase == "seal")
            .and_then(|e| e.input.span_id.clone());
        let s0 = tr
            .events
            .iter()
            .find(|e| e.input.span_id == seal)
            .and_then(|e| e.at())
            .unwrap();
        for e in &mut tr.events {
            if e.name().starts_with("seal.") {
                e.input.parent_span_id = seal.clone();
            }
        }
        let at = (s0 - t(0)).num_seconds();
        tr.pass(at + 5, at + 6, "seal", "artifact.hash", Binding::asset("x"));
        let (_, p) = path(&tr);
        let l = labels(&p);
        assert!(l.contains(&"seal.freeze"), "{l:#?}");
        assert!(
            l.iter().any(|x| x.starts_with("seal barrier lag")),
            "{l:#?}"
        );
        assert!(
            !l.contains(&"phase seal"),
            "the envelope itself was refined"
        );
    }

    #[test]
    fn the_path_accounts_for_all_elapsed_time_and_follows_the_slowest_hosted_chain() {
        let tr = verified(SbxSelection::MacOnly);
        let (s, p) = path(&tr);
        assert_eq!(s.breakdown, Verdict::Complete, "{:#?}", s.reasons);
        assert_eq!(p.verdict, Verdict::Complete, "{:#?}", p.diagnostics);
        assert_eq!(p.total.ms, Some(finish_at(&tr) as u64 * 1000));
        let covered: u64 = p.segments.iter().filter_map(|s| s.duration.ms).sum();
        assert_eq!(covered, p.total.ms.unwrap());
        let l = labels(&p);
        // macOS produce (35–800) and validate dominate over Linux/Windows.
        assert!(
            l.contains(&"hosted.job produce awman-macos-arm64"),
            "{l:#?}"
        );
        assert!(l.contains(&"hosted.job validate awman-macos-arm64"));
        assert!(!l.iter().any(|x| x.contains("produce awman-linux-arm64")));
        assert!(l.iter().any(|x| x.starts_with("produce queue")));
        assert!(l.iter().any(|x| x.starts_with("preparation")));
        assert!(l.last().unwrap().contains("receipt.created"));
        // The check envelope is refined by its children, not added on top.
        assert!(l.iter().any(|x| x.contains("/ check.run")), "{l:#?}");
    }

    #[test]
    fn mac_two_slot_oracle_does_not_add_the_slot_wait_again() {
        // Inputs at r; boot slot0 r..r+40, Apple slot1 r..r+60, SBX waits
        // then slot0 r+40..r+80: the Mac tail ends at r+80, not r+140.
        let tr = oracle(SbxSelection::MacOnly);
        let (_, p) = path(&tr);
        let check_segs: Vec<_> = p
            .segments
            .iter()
            .filter(|s| s.label.starts_with("check "))
            .collect();
        let names: BTreeSet<_> = check_segs
            .iter()
            .map(|s| s.binding.check_id.clone().unwrap())
            .collect();
        assert_eq!(
            names,
            BTreeSet::from([
                "native.macos-arm64".to_string(),
                "sbx.macos-arm64".to_string()
            ]),
            "SBX follows the slot's previous occupant: {:#?}",
            labels(&p)
        );
        assert!(
            !labels(&p).iter().any(|l| l.starts_with(wait::HOST)),
            "no wait remains after the blocker"
        );
    }

    #[test]
    fn a_linux_sbx_trace_under_a_mac_only_pin_is_incomplete() {
        let mut tr = verified_with(SbxSelection::LinuxSelected, 300);
        for e in &mut tr.events {
            e.context.selection = Some(SbxSelection::MacOnly);
            if e.name() == "attempt.pinned" {
                e.input.data.insert(
                    "inventory".into(),
                    serde_json::to_value(inventory(SbxSelection::MacOnly)).unwrap(),
                );
            }
        }
        let (_, p) = path(&tr);
        assert_ne!(p.verdict, Verdict::Complete);
    }

    #[test]
    fn a_linux_selected_pin_without_linux_sbx_events_is_incomplete() {
        let mut tr = verified_with(SbxSelection::LinuxSelected, 300);
        tr.events
            .retain(|e| e.input.binding.check_id.as_deref() != Some("sbx.linux-x64"));
        for (sequence, e) in tr.events.iter_mut().enumerate() {
            e.sequence = sequence as u64;
        }
        let (s, p) = path(&tr);
        assert_eq!(p.verdict, Verdict::Incomplete);
        assert!(
            s.reasons
                .iter()
                .any(|d| d.code == reason::REQUIRED_EVENT_MISSING
                    && d.message.contains("sbx.linux-x64")),
            "{:#?}",
            s.reasons
        );
    }

    #[test]
    fn docker_gates_linux_sbx_even_when_another_slot_is_free() {
        let tr = verified_with(SbxSelection::LinuxSelected, 300);
        let (s, p) = path(&tr);
        assert_eq!(
            p.verdict,
            Verdict::Complete,
            "{:#?} {:#?}",
            s.reasons,
            p.diagnostics
        );
        let checks: Vec<String> = p
            .segments
            .iter()
            .filter(|s| s.label.starts_with("check ") && !s.label.contains(" / "))
            .filter_map(|s| s.binding.check_id.clone())
            .collect();
        let l = labels(&p);
        assert!(
            l.iter()
                .any(|x| x.starts_with("check native.linux-x64-docker")),
            "{l:#?}"
        );
        assert!(l.iter().any(|x| x.starts_with("check sbx.linux-x64")));
        assert_eq!(
            checks
                .iter()
                .filter(|c| c.contains("linux"))
                .collect::<Vec<_>>(),
            ["native.linux-x64-docker", "sbx.linux-x64"],
            "the Linux boot on the other slot is off the path"
        );
        // Starting Linux SBX before Docker finished is a dependency error.
        let mut tr = verified_with(SbxSelection::LinuxSelected, 300);
        for e in &mut tr.events {
            if e.input.binding.check_id.as_deref() == Some("sbx.linux-x64")
                && e.name() == "check"
                && e.input.edge == Edge::Begin
            {
                let st = e.input.stamp.as_mut().unwrap();
                st.at = Some(st.at.unwrap() - awman_time::Duration::seconds(50));
            }
        }
        let (s, _) = path(&tr);
        assert!(s.has_reason(reason::DEPENDENCY_ORDER), "{:#?}", s.reasons);
        assert_eq!(s.breakdown, Verdict::Invalid);
    }

    #[test]
    fn a_third_concurrent_check_on_one_host_is_a_capacity_violation() {
        let mut tr = verified(SbxSelection::MacOnly);
        for e in &mut tr.events {
            if e.name() == "check" && e.input.binding.check_id.as_deref() == Some("sbx.macos-arm64")
            {
                e.input.lane = Some("2".into());
                if e.input.edge == Edge::Begin {
                    let st = e.input.stamp.as_mut().unwrap();
                    st.at = Some(st.at.unwrap() - awman_time::Duration::seconds(30));
                }
            }
        }
        let (s, _) = path(&tr);
        assert!(s.has_reason(reason::HOST_CAPACITY), "{:#?}", s.reasons);
    }

    #[test]
    fn overlapping_hosted_jobs_and_both_kits_stay_off_the_sum() {
        let tr = verified(SbxSelection::MacOnly);
        let (s, p) = path(&tr);
        // Sum-of-work of all hosted jobs far exceeds the wall path.
        let sum: u64 = s
            .intervals
            .iter()
            .filter(|i| i.event == "hosted.job")
            .filter_map(|i| i.duration_ms())
            .sum();
        assert!(sum > p.total.ms.unwrap());
        // Both macOS kits were authenticated by the controller on the path
        // segment that precedes the macOS input release.
        let kits: BTreeSet<_> = p
            .segments
            .iter()
            .filter_map(|s| s.binding.kit_id.clone())
            .collect();
        assert!(
            kits.contains("native.macos-arm64") && kits.contains("native.macos-arm64-apple"),
            "{kits:?}"
        );
    }

    #[test]
    fn no_finish_means_no_path_and_no_duration() {
        let mut tr = verified(SbxSelection::MacOnly);
        tr.events.retain(|e| e.name() != "receipt.created");
        let (s, p) = path(&tr);
        assert!(s.finish.is_none());
        assert_eq!(p.total.ms, None);
        assert!(p.segments.is_empty());
        assert_ne!(p.verdict, Verdict::Complete);
    }
}
