//! `seal` and `confirm` (design 3.7, 7.4, 7.16).
//!
//! Before the seal, only an owned draft is created or adopted and only an
//! owned incomplete upload stub is replaced. The seal freezes asset IDs and
//! digests; afterwards no file is replaced and nothing is rebuilt.
//!
//! Every substep is timed into the release timing ledger under the driver's
//! phase span (`parent`). Timing only observes: it never skips, repeats or
//! reorders an operation, and never replaces its result.

use crate::release::error::{stop, Kind, Step, Stop};
use crate::release::evidence::{draft_marker, release_evidence, sha256sums, Seal};
use crate::release::forge::{AssetInfo, ReleaseInfo};
use crate::release::journal::SealedAsset;
use crate::release::run::Ctx;
use crate::release::timing::{
    lifecycle, load_ledgers, Binding, Data, Edge, Event, EventInput, Outcome, SpanId,
};
use crate::release::util::{sha256_file, write_atomic};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "seal_timing_tests.rs"]
mod timing_tests;

#[cfg(test)]
#[path = "seal_upload_tests.rs"]
mod upload_tests;

// Publication tests reuse the seal's fault-world harness above.
#[cfg(test)]
#[path = "publish_tests.rs"]
mod publish_tests;

/// Release-asset states GitHub uses for an upload that never completed
/// (`starter` while a transfer is open or abandoned; `open` in the REST
/// schema). Every other state, including a missing one, is not proof of an
/// incomplete upload and never authorises a deletion.
const INCOMPLETE_ASSET_STATES: [&str; 2] = ["starter", "open"];

/// Name and tag of the draft: the version, or a disjoint rehearsal name.
pub fn draft_tag(ctx: &Ctx) -> String {
    if ctx.j.rehearsal {
        format!("rehearsal-{}", ctx.j.nonce)
    } else {
        ctx.j.tag_name()
    }
}

// ── timing helpers shared with `publish.rs` ─────────────────────────────

/// Begin one substep interval under the driver's phase span.
pub(super) fn timed(ctx: &Ctx, parent: Option<&str>, input: EventInput) -> Option<SpanId> {
    ctx.timing_begin(input.with_parent(parent))
}

/// End a substep with the operation's observed result. A killed driver
/// records nothing, exactly like SIGKILL.
pub(super) fn timed_end<T>(ctx: &Ctx, span: Option<&str>, result: &Step<T>, data: Data) {
    match result {
        Ok(_) => ctx.timing_end(span, Outcome::Succeeded, data),
        Err(s) if s.kind == Kind::Killed => {}
        Err(s) => ctx.timing_end_with(span, lifecycle::outcome_of(s.kind), Some(&s.code), data),
    }
}

/// `timed_end` for a remote write: after a transport failure the service may
/// or may not have accepted it, so the outcome is unknown.
fn timed_end_write<T>(ctx: &Ctx, span: Option<&str>, result: &Step<T>, data: Data) {
    match result {
        Err(s) if s.code == "network" => {
            ctx.timing_end_with(span, Outcome::Unknown, Some(&s.code), data)
        }
        _ => timed_end(ctx, span, result, data),
    }
}

/// One whole operation as a single substep.
pub(super) fn measure<T>(
    ctx: &mut Ctx,
    parent: Option<&str>,
    input: EventInput,
    op: impl FnOnce(&mut Ctx) -> Step<T>,
) -> Step<T> {
    let span = timed(ctx, parent, input);
    let result = op(ctx);
    timed_end(ctx, span.as_deref(), &result, Data::new());
    result
}

pub(super) fn data<const N: usize>(pairs: [(&str, Value); N]) -> Data {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// The size of a local file as a `bytes` field; unknown stays absent.
pub(super) fn size_data(path: &Path) -> Data {
    std::fs::metadata(path)
        .map(|m| data([("bytes", m.len().into())]))
        .unwrap_or_default()
}

/// This attempt's already-recorded events. Only used to label resumed work;
/// no release decision depends on the ledger.
fn recorded(ctx: &Ctx) -> Vec<Event> {
    let Some(attempt) = ctx.timing_recorder().map(|r| r.identity().attempt_id) else {
        return Vec::new();
    };
    load_ledgers(&[ctx.store.timing_path()])
        .map(|l| l.events)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.attempt_id == attempt)
        .collect()
}

/// The span of an upload of `name` to this draft whose acceptance was never
/// observed (response lost, or the driver stopped before it ended) and that
/// no later reconciliation has since accounted for.
fn unacknowledged_upload(events: &[Event], draft: u64, name: &str) -> Option<SpanId> {
    let of_file: Vec<&Event> = events
        .iter()
        .filter(|e| {
            matches!(e.name(), "seal.upload" | "seal.reconcile-file")
                && e.input.binding.release_id == Some(draft)
                && e.input.binding.asset.as_deref() == Some(name)
        })
        .collect();
    if of_file
        .iter()
        .any(|e| e.input.outcome == Some(Outcome::Succeeded))
    {
        return None;
    }
    of_file
        .iter()
        .filter(|e| e.name() == "seal.upload" && e.input.edge == Edge::Begin)
        .filter(|begin| {
            of_file
                .iter()
                .find(|e| e.input.edge == Edge::End && e.input.span_id == begin.input.span_id)
                .is_none_or(|end| {
                    matches!(
                        end.input.outcome,
                        Some(Outcome::Unknown | Outcome::Interrupted)
                    )
                })
        })
        .max_by_key(|e| e.observed_at)
        .and_then(|e| e.input.span_id.clone())
}

/// A resumed attempt keeps its original prompt timing: reference it. When the
/// ledger does not hold it, record nothing; missing stays missing.
pub fn confirm_reused(ctx: &Ctx) {
    let Some(seal) = ctx.j.release.confirmed_seal.as_deref() else {
        return;
    };
    let original = recorded(ctx).into_iter().find(|e| {
        e.name() == "confirm.prompt"
            && e.input.edge == Edge::End
            && e.input.outcome == Some(Outcome::Succeeded)
            && e.input.binding.seal_sha256.as_deref() == Some(seal)
    });
    if let Some(e) = original {
        ctx.timing_event(
            EventInput::reuse("confirm", "confirm.prompt", e.input.binding)
                .datum("reused_from_event_id", e.event_id)
                .datum("reason", "retained-confirmed-seal"),
        );
    }
}

fn file_binding(release_id: Option<u64>, name: &str, sha: Option<&str>) -> Binding {
    Binding {
        release_id,
        asset: Some(name.into()),
        asset_sha256: sha.map(str::to_string),
        ..Default::default()
    }
}

/// One draft list, create or delete API call, timed as `seal.draft-api`.
/// `found` names what a successful call returned.
fn draft_api<T>(
    ctx: &Ctx,
    parent: Option<&str>,
    method: &str,
    binding: Binding,
    call: impl FnOnce() -> Step<T>,
    found: impl FnOnce(&T) -> Data,
) -> Step<T> {
    let span = timed(
        ctx,
        parent,
        EventInput::interval("seal", "seal.draft-api", binding).datum("method", method),
    );
    let result = call();
    let end = result.as_ref().map(found).unwrap_or_default();
    if method.starts_with("create") || method.starts_with("delete") {
        timed_end_write(ctx, span.as_deref(), &result, end);
    } else {
        timed_end(ctx, span.as_deref(), &result, end);
    }
    result
}

/// Evidence older than the validity window cannot authorize sealing,
/// tagging or publication; hash verification never resets its age.
pub fn expiry(ctx: &Ctx) -> Step {
    let days = ctx.plan.validity_days() as i64;
    let now = ctx.w.clock.now();
    // Every required item must carry its completion time: an unknown age
    // never authorizes anything (an empty set is not "fresh").
    let mut times: Vec<(String, Option<awman_time::DateTime<awman_time::Utc>>)> =
        vec![("ci.release".into(), ctx.j.ci.completed)];
    for a in &ctx.plan.assets {
        let t = ctx.j.builds.get(&a.asset).and_then(|b| b.validated);
        times.push((format!("build.{}", a.asset), t));
    }
    for n in &ctx.plan.native {
        times.push((
            n.id.clone(),
            ctx.j.native.get(&n.id).and_then(|r| r.finished),
        ));
    }
    if let Some(selection) = &ctx.j.sbx_selection {
        for h in &selection.hosts {
            times.push((
                h.id.clone(),
                ctx.j.sbx_smoke.get(&h.id).and_then(|r| r.finished),
            ));
        }
    }
    if let Some((what, _)) = times.iter().find(|(_, t)| t.is_none()) {
        stop!(
            "evidence-expired",
            "{what} evidence has no recorded completion time, so its age is unknown"
        );
    }
    let times: Vec<(String, awman_time::DateTime<awman_time::Utc>)> = times
        .into_iter()
        .filter_map(|(w, t)| t.map(|t| (w, t)))
        .collect();
    if let Some((what, t)) = times.iter().min_by_key(|(_, t)| *t) {
        if now - *t > awman_time::Duration::days(days) {
            stop!(
                "evidence-expired",
                "{what} evidence from {} is older than {days} days",
                t.date_naive()
            );
        }
    }
    Ok(())
}

/// Hash one local release file, timed as `seal.hash`.
fn local_hash(
    ctx: &Ctx,
    parent: Option<&str>,
    name: &str,
    sha: Option<&str>,
    path: &Path,
    hash: impl FnOnce(&Path) -> Step<String>,
) -> Step<String> {
    let span = timed(
        ctx,
        parent,
        EventInput::interval("seal", "seal.hash", file_binding(None, name, sha))
            .with_data(size_data(path))
            .datum("reason", "local-file"),
    );
    let result = hash(path);
    timed_end(ctx, span.as_deref(), &result, Data::new());
    result
}

fn files(ctx: &Ctx, parent: Option<&str>) -> Step<Vec<(String, PathBuf, String)>> {
    let mut out = Vec::new();
    for a in &ctx.plan.assets {
        let b = ctx
            .j
            .builds
            .get(&a.asset)
            .ok_or_else(|| Stop::new("state-corrupt", format!("{} has no build", a.asset)))?;
        let path = ctx.store.path(&format!("assets/{}", a.asset));
        let sha = b.sha256.clone().unwrap_or_default();
        local_hash(ctx, parent, &a.asset, Some(&sha), &path, |path| {
            if sha256_file(path).ok().as_deref() != Some(sha.as_str()) {
                stop!(
                    "retained-bytes-missing",
                    "local copy of {} differs from its verified digest",
                    a.asset
                );
            }
            Ok(sha.clone())
        })?;
        out.push((a.asset.clone(), path, sha));
    }
    for name in [&ctx.plan.checksums, &ctx.plan.evidence] {
        let path = ctx.store.path(&format!("evidence/{name}"));
        let sha = local_hash(ctx, parent, name, None, &path, |path| {
            Ok(sha256_file(path)?)
        })?;
        out.push((name.clone(), path, sha));
    }
    Ok(out)
}

fn find_draft(ctx: &mut Ctx, parent: Option<&str>) -> Step<ReleaseInfo> {
    let tag = draft_tag(ctx);
    let marker = draft_marker(&ctx.j.operation);
    let releases = draft_api(
        ctx,
        parent,
        "list-releases",
        Binding::default(),
        || ctx.w.forge.releases(),
        |_| Data::new(),
    )?;
    let mut ours: Vec<_> = releases
        .iter()
        .filter(|r| r.draft && r.tag == tag && r.body.contains(&marker))
        .cloned()
        .collect();
    ours.sort_by_key(|r| r.id);
    if let Some(foreign) = releases
        .iter()
        .find(|r| r.tag == tag && !ours.iter().any(|o| o.id == r.id))
    {
        stop!(
            "draft-foreign",
            "{} release {} for {tag} does not belong to this attempt; it is never deleted or reused",
            if foreign.draft { "draft" } else { "published" },
            foreign.id
        );
    }
    if let Some(d) = ours.first() {
        if ours.len() > 1 {
            ctx.store.log(
                "seal",
                &format!(
                    "adopted draft {}; extra owned drafts {:?} are left untouched",
                    d.id,
                    &ours[1..].iter().map(|r| r.id).collect::<Vec<_>>()
                ),
            );
        }
        return Ok(d.clone());
    }
    let notes = ctx
        .w
        .source
        .file_at(
            &ctx.j.commit,
            &format!("docs/releases/{}.md", ctx.j.version),
        )?
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let body = format!("{notes}\n\n{marker}\n");
    let created = draft_api(
        ctx,
        parent,
        "create-draft",
        Binding::default(),
        || ctx.w.forge.create_draft(&tag, &tag, &ctx.j.commit, &body),
        |d| data([("release_id", d.id.into())]),
    );
    match created {
        Ok(d) => Ok(d),
        // A lost response may still have created it: the marker finds it.
        Err(e) if e.code == "network" => {
            let owned = |r: &ReleaseInfo| r.draft && r.tag == tag && r.body.contains(&marker);
            let again = draft_api(
                ctx,
                parent,
                "relist-after-lost-create",
                Binding::default(),
                || ctx.w.forge.releases(),
                |all| match all.iter().find(|r| owned(r)) {
                    Some(d) => data([
                        ("release_id", d.id.into()),
                        ("disposition", "recovered-after-lost-response".into()),
                    ]),
                    None => Data::new(),
                },
            )?;
            again.into_iter().find(|r| owned(r)).ok_or(e)
        }
        Err(e) => Err(e),
    }
}

/// One local file to reconcile onto the owned draft.
struct DraftFile<'a> {
    draft: &'a ReleaseInfo,
    name: &'a str,
    path: &'a Path,
    sha: &'a str,
    /// An earlier upload of this file whose response was never observed.
    unacknowledged: Option<SpanId>,
    /// Local size of the verified bytes.
    bytes: u64,
    /// The attempt already recorded a seal: nothing may be replaced.
    sealed: bool,
}

/// Upload missing files; keep identical ones; replace only owned stubs.
fn reconcile(ctx: &Ctx, parent: Option<&str>, file: &DraftFile) -> Step<AssetInfo> {
    let span = timed(
        ctx,
        parent,
        EventInput::interval(
            "seal",
            "seal.reconcile-file",
            file_binding(Some(file.draft.id), file.name, Some(file.sha)),
        )
        .with_data(size_data(file.path)),
    );
    let result = reconcile_file(ctx, span.as_deref(), file);
    let end = match &result {
        Ok((_, disposition)) => data([("disposition", (*disposition).into())]),
        Err(_) => Data::new(),
    };
    timed_end(ctx, span.as_deref(), &result, end);
    result.map(|(asset, _)| asset)
}

fn reconcile_file(
    ctx: &Ctx,
    span: Option<&str>,
    file: &DraftFile,
) -> Step<(AssetInfo, &'static str)> {
    let &DraftFile {
        draft,
        name,
        path,
        sha,
        bytes,
        sealed,
        ref unacknowledged,
    } = file;
    let named: Vec<&AssetInfo> = draft.assets.iter().filter(|a| a.name == name).collect();
    if named.len() > 1 {
        stop!(
            "upload-conflict",
            "draft {} holds {} assets named {name} ({:?}); none is adopted or deleted",
            draft.id,
            named.len(),
            named.iter().map(|a| a.id).collect::<Vec<_>>()
        );
    }
    if let Some(a) = named.first() {
        if a.state == "uploaded" {
            // A completed asset is adopted only by name, size and digest.
            if a.size != bytes {
                stop!(
                    "upload-conflict",
                    "draft asset {name} ({}) holds {} bytes, not the verified {bytes}",
                    a.id,
                    a.size
                );
            }
            if same_bytes(ctx, span, draft.id, a, sha)? {
                let disposition = if unacknowledged.is_some() {
                    "recovered-after-lost-response"
                } else {
                    "retained"
                };
                return Ok(((*a).clone(), disposition));
            }
            stop!(
                "upload-conflict",
                "draft asset {name} ({}) has bytes other than {}",
                a.id,
                &sha[..12]
            );
        }
        if sealed {
            stop!(
                "seal-mismatch",
                "sealed draft asset {name} ({}) is no longer complete; sealed bytes are never repaired",
                a.id
            );
        }
        // Only a positively recognised incomplete upload is replaced. A
        // missing or unknown state is not evidence that an upload failed:
        // the asset may be complete, so nothing is deleted.
        if !INCOMPLETE_ASSET_STATES.contains(&a.state.as_str()) {
            stop!(
                "upload-conflict",
                "draft asset {name} ({}) reports state {:?}, which is not a known incomplete upload; it is never deleted",
                a.id,
                a.state
            );
        }
        ctx.store.log(
            "seal",
            &format!("removing owned incomplete upload {name} ({})", a.id),
        );
        draft_api(
            ctx,
            span,
            "delete-incomplete-asset",
            Binding {
                release_asset_id: Some(a.id),
                ..file_binding(Some(draft.id), name, None)
            },
            || ctx.w.forge.delete_asset(a.id),
            |_| Data::new(),
        )?;
    } else if sealed {
        stop!(
            "seal-mismatch",
            "{name} is missing from sealed draft {}; sealed bytes are never repaired",
            draft.id
        );
    }
    let deadline = ctx.w.forge.transfer_deadline();
    let mut input = EventInput::interval(
        "seal",
        "seal.upload",
        file_binding(Some(draft.id), name, Some(sha)),
    )
    .with_data(size_data(path));
    if let Some(d) = deadline {
        input = input.datum("transfer_deadline_ms", d.as_millis() as u64);
    }
    if let Some(previous) = unacknowledged {
        input = input.datum("retry_of", previous.clone());
    }
    // `gh` reports no byte progress: name, size, deadline and elapsed only.
    ctx.event(&format!(
        "{name}: uploading {bytes} bytes{}",
        deadline
            .map(|d| format!(" (transfer deadline {} s)", d.as_secs()))
            .unwrap_or_default()
    ));
    let started = std::time::Instant::now();
    let upload = timed(ctx, span, input);
    let result = ctx.w.forge.upload_asset(draft.id, name, path);
    let end = match &result {
        Ok(a) => data([("release_asset_id", a.id.into())]),
        Err(_) => Data::new(),
    };
    timed_end_write(ctx, upload.as_deref(), &result, end);
    match result {
        Ok(a) if a.name != name || a.size != bytes || a.state != "uploaded" => stop!(
            "upload-conflict",
            "GitHub acknowledged {name} as asset {} named {} with {} bytes ({}), not {bytes} \
             verified bytes; it is never adopted",
            a.id,
            a.name,
            a.size,
            a.state
        ),
        Ok(a) => {
            ctx.event(&format!(
                "{name}: uploaded {bytes} bytes in {:.1} s",
                started.elapsed().as_secs_f64()
            ));
            Ok((a, "uploaded"))
        }
        Err(e) if e.code == "network" => {
            // Response lost after storage: reconcile on the next pass.
            Err(Stop::new(
                "network",
                format!("upload of {name}: {}", e.message),
            ))
        }
        Err(e) => Err(e),
    }
}

/// Compare a draft asset with the verified digest, timed as `seal.readback`:
/// the API digest when GitHub reports one, otherwise a download and hash (the
/// only readback that transfers bytes).
fn same_bytes(
    ctx: &Ctx,
    parent: Option<&str>,
    release_id: u64,
    a: &AssetInfo,
    sha: &str,
) -> Step<bool> {
    let binding = Binding {
        release_asset_id: Some(a.id),
        ..file_binding(Some(release_id), &a.name, Some(sha))
    };
    let method = if a.digest.is_some() {
        "api-digest"
    } else {
        "download-and-hash"
    };
    let span = timed(
        ctx,
        parent,
        EventInput::interval("seal", "seal.readback", binding.clone())
            .datum("readback_method", method),
    );
    let mut transferred = Data::new();
    let result = match &a.digest {
        Some(d) => Ok(d == sha),
        None => downloaded_bytes_match(ctx, span.as_deref(), binding, a.id, sha, &mut transferred),
    };
    match &result {
        // The comparison ran and the draft holds other bytes.
        Ok(false) => ctx.timing_end_with(
            span.as_deref(),
            Outcome::Failed,
            Some("upload-conflict"),
            transferred,
        ),
        _ => timed_end(ctx, span.as_deref(), &result, transferred),
    }
    result
}

fn downloaded_bytes_match(
    ctx: &Ctx,
    parent: Option<&str>,
    binding: Binding,
    asset_id: u64,
    sha: &str,
    transferred: &mut Data,
) -> Step<bool> {
    let tmp = ctx.store.path(&format!("evidence/.check-{asset_id}"));
    ctx.w.forge.download_asset(asset_id, &tmp)?;
    *transferred = size_data(&tmp);
    let span = timed(
        ctx,
        parent,
        EventInput::interval("seal", "seal.hash", binding)
            .with_data(transferred.clone())
            .datum("reason", "readback"),
    );
    let hashed: Step<String> = sha256_file(&tmp).map_err(Stop::from);
    timed_end(ctx, span.as_deref(), &hashed, Data::new());
    let same = hashed? == sha;
    let _ = std::fs::remove_file(&tmp);
    Ok(same)
}

pub fn seal(ctx: &mut Ctx, parent: Option<&str>) -> Step {
    let policy = |reason: &str| {
        EventInput::interval("seal", "seal.policy", Binding::default()).datum("reason", reason)
    };
    let reauthenticate = |reason: &str| {
        EventInput::interval("seal", "seal.reauthenticate", Binding::default())
            .datum("reason", reason)
    };
    measure(
        ctx,
        parent,
        policy("publication-policy"),
        super::publish::policy,
    )?;
    if ctx.plan.native.iter().any(|n| {
        ctx.j
            .native
            .get(&n.id)
            .is_none_or(|r| r.outcome != "passed")
    }) {
        stop!(
            "native-blocked",
            "a required native check has no passing result; nothing is sealed"
        );
    }
    if ctx.j.ci.verified_sha256.is_none()
        || ctx.plan.assets.iter().any(|a| {
            ctx.j
                .builds
                .get(&a.asset)
                .is_none_or(|b| b.validated.is_none())
        })
    {
        stop!(
            "state-corrupt",
            "hosted evidence is incomplete; nothing is sealed"
        );
    }
    // Raw SBX proof and the live CLI identity of each selected host.
    measure(ctx, parent, reauthenticate("sbx-raw-results"), |ctx| {
        crate::release::runtime_smoke::verify(ctx)
    })?;
    measure(ctx, parent, policy("evidence-expiry"), |ctx| expiry(ctx))?;
    ctx.event("rechecking retained CI and build evidence");
    measure(
        ctx,
        parent,
        reauthenticate("hosted-records"),
        super::hosted::verify_hosted_records,
    )?;
    ctx.event("rechecking native results");
    measure(ctx, parent, reauthenticate("native-results"), |ctx| {
        super::hosted::verify_native_records(ctx)
    })?;
    measure(
        ctx,
        parent,
        EventInput::interval("seal", "seal.generate", Binding::default()),
        generate,
    )?;
    let draft = find_draft(ctx, parent)?;
    ctx.event(&format!("reconciling draft {}", draft.id));
    if ctx.j.release.draft_id != Some(draft.id) {
        ctx.j.release.draft_id = Some(draft.id);
        ctx.save()?;
    }
    let expected = files(ctx, parent)?;
    if let Some(extra) = draft
        .assets
        .iter()
        .find(|a| !expected.iter().any(|(n, _, _)| n == &a.name))
    {
        stop!(
            "upload-conflict",
            "draft {} has an unexpected asset {}; it is never deleted",
            draft.id,
            extra.name
        );
    }
    let earlier = recorded(ctx);
    for (name, path, sha) in &expected {
        let bytes = std::fs::metadata(path).map_err(anyhow::Error::from)?.len();
        ctx.event(&format!("{name}: reconciling {bytes} bytes"));
        let file = DraftFile {
            draft: &draft,
            name,
            path,
            sha,
            unacknowledged: unacknowledged_upload(&earlier, draft.id, name),
            bytes,
            sealed: ctx.j.release.seal_sha256.is_some(),
        };
        let asset = reconcile(ctx, parent, &file)?;
        ctx.event(&format!(
            "{name}: upload reconciled as asset {} ({bytes} bytes)",
            asset.id
        ));
    }
    // Re-read the draft from GitHub and freeze exactly what it holds.
    let draft = draft_api(
        ctx,
        parent,
        "relist-before-freeze",
        Binding {
            release_id: Some(draft.id),
            ..Default::default()
        },
        || ctx.w.forge.releases(),
        |_| Data::new(),
    )?
    .into_iter()
    .find(|r| r.id == draft.id)
    .ok_or_else(|| Stop::new("draft-foreign", format!("draft {} disappeared", draft.id)))?;
    if !draft.draft {
        stop!(
            "draft-foreign",
            "release {} was published outside this attempt before its seal; published bytes are never repaired",
            draft.id
        );
    }
    let mut sealed = Vec::new();
    for (name, path, sha) in &expected {
        ctx.event(&format!("{name}: verifying draft bytes"));
        let named: Vec<&AssetInfo> = draft.assets.iter().filter(|a| &a.name == name).collect();
        if named.len() > 1 {
            stop!(
                "upload-conflict",
                "draft {} holds {} assets named {name}; none is sealed",
                draft.id,
                named.len()
            );
        }
        let a = named
            .into_iter()
            .find(|a| a.state == "uploaded")
            .ok_or_else(|| {
                Stop::new(
                    "network",
                    format!("{name} is not yet complete on draft {}", draft.id),
                )
            })?;
        let bytes = std::fs::metadata(path).map_err(anyhow::Error::from)?.len();
        if a.size != bytes {
            stop!(
                "upload-conflict",
                "draft asset {name} holds {} bytes, not the verified {bytes}",
                a.size
            );
        }
        if !same_bytes(ctx, parent, draft.id, a, sha)? {
            stop!(
                "upload-conflict",
                "draft asset {name} differs from the verified bytes"
            );
        }
        sealed.push(SealedAsset {
            name: name.clone(),
            asset_id: a.id,
            sha256: sha.clone(),
            size: a.size,
        });
    }
    sealed.sort_by(|a, b| a.name.cmp(&b.name));
    let seal = Seal {
        schema: 1,
        version: ctx.j.version.clone(),
        repository_id: ctx.j.repository_id,
        commit: ctx.j.commit.clone(),
        tree: ctx.j.tree.clone(),
        plan_sha256: ctx.j.plan_sha256.clone(),
        policy_sha256: ctx.j.policy_sha256.clone(),
        release_id: draft.id,
        assets: sealed,
    };
    let frozen = EventInput::interval(
        "seal",
        "seal.freeze",
        Binding {
            release_id: Some(seal.release_id),
            seal_sha256: Some(seal.digest()),
            ..Default::default()
        },
    )
    .datum("inventory", json!(seal.assets));
    measure(ctx, parent, frozen, |ctx| freeze(ctx, &seal))
}

/// `SHA256SUMS` and the release evidence, generated before hashing and upload.
fn generate(ctx: &mut Ctx) -> Step {
    let sums: BTreeMap<String, String> = ctx
        .j
        .builds
        .iter()
        .map(|(n, b)| (n.clone(), b.sha256.clone().unwrap_or_default()))
        .collect();
    write_atomic(
        &ctx.store.path(&format!("evidence/{}", ctx.plan.checksums)),
        sha256sums(&sums).as_bytes(),
    )?;
    let mut ev =
        serde_json::to_vec_pretty(&release_evidence(&ctx.j)).map_err(anyhow::Error::from)?;
    ev.push(b'\n');
    write_atomic(
        &ctx.store.path(&format!("evidence/{}", ctx.plan.evidence)),
        &ev,
    )?;
    Ok(())
}

/// Write the seal locally and to the remote claim; a recorded seal never
/// changes.
fn freeze(ctx: &mut Ctx, seal: &Seal) -> Step {
    let digest = seal.digest();
    if let Some(prev) = &ctx.j.release.seal_sha256 {
        if prev != &digest {
            stop!(
                "seal-mismatch",
                "the draft no longer matches seal {}",
                &prev[..12]
            );
        }
    }
    write_atomic(&ctx.store.path("evidence/seal.json"), &seal.bytes())?;
    ctx.j.release.seal_sha256 = Some(digest);
    ctx.save()?;
    ctx.update_claim(Some(&seal.bytes()))
}

pub fn load_seal(ctx: &Ctx) -> Step<Seal> {
    let seal: Seal = crate::release::util::read_json(&ctx.store.path("evidence/seal.json"))
        .map_err(|e| Stop::new("state-corrupt", format!("{e:#}")))?;
    if Some(seal.digest()) != ctx.j.release.seal_sha256 {
        stop!(
            "seal-mismatch",
            "evidence/seal.json does not match the recorded seal digest"
        );
    }
    Ok(seal)
}

pub fn confirm(ctx: &mut Ctx, parent: Option<&str>) -> Step {
    let seal = load_seal(ctx)?;
    let digest = seal.digest();
    if ctx.j.release.confirmed_seal.as_deref() == Some(digest.as_str()) {
        confirm_reused(ctx);
        return Ok(());
    }
    ctx.event("PUBLICATION CONFIRMATION: review the sealed release before proceeding");
    let main = ctx
        .w
        .forge
        .get_ref(&format!("heads/{}", ctx.repo.default_branch))?
        .unwrap_or_default();
    let landing = match ctx.w.forge.compare(&main, &ctx.j.commit)? {
        crate::release::forge::Ancestry::Ahead => "fast-forward main to the release commit",
        crate::release::forge::Ancestry::Diverged => {
            "merge commit on main (the tag stays on the release commit)"
        }
        _ => "already on main",
    };
    let mut s = format!(
        "\n========== PUBLICATION CONFIRMATION ==========\nRelease {} — ready to publish\n  commit   {}\n  tree     {}\n  landing  {landing}\n  seal     sha256:{digest}\n",
        ctx.j.version, ctx.j.commit, ctx.j.tree
    );
    s.push_str(&format!(
        "  KVM/Docker host: {}\n",
        ctx.j.linux_host.as_deref().unwrap_or("not recorded")
    ));
    for a in &seal.assets {
        let att = ctx
            .j
            .builds
            .get(&a.name)
            .and_then(|b| b.attestation.as_ref())
            .map(|_| "attested")
            .unwrap_or("");
        s.push_str(&format!("  {:<28} {} {att}\n", a.name, a.sha256));
    }
    s.push_str(&format!(
        "  CI       run {} ({}{} attempt {})\n",
        ctx.j.ci.dispatch.run_id.unwrap_or(0),
        if ctx.j.ci.reused { "reused" } else { "new" },
        if ctx.j.ci.auto_retried {
            ", auto-retried"
        } else {
            ""
        },
        ctx.j.ci.run_attempt
    ));
    for (id, n) in &ctx.j.native {
        s.push_str(&format!("  {id:<20} {}", n.outcome.to_uppercase()));
        if let Some(q) = &n.sbx {
            s.push_str(&format!(
                " (sbx {}, operator label {})",
                q["cli_version"].as_str().unwrap_or("?"),
                q["operator_label"].as_str().unwrap_or("?")
            ));
        }
        if let Some(service) = &n.service {
            s.push_str(&format!(
                " (service {}, CLI {}, version {}, digest {})",
                service["kind"].as_str().unwrap_or("?"),
                service["cli_path"].as_str().unwrap_or("?"),
                service["server_version"]
                    .as_str()
                    .or_else(|| service["service_version"].as_str())
                    .unwrap_or("?"),
                service["cli_sha256"].as_str().unwrap_or("?")
            ));
        }
        s.push('\n');
    }
    for (id, r) in &ctx.j.sbx_smoke {
        s.push_str(&format!(
            "  {id}: {} (sbx {}, digest {})\n",
            r.outcome.to_uppercase(),
            r.cli_version.as_deref().unwrap_or("?"),
            r.cli_sha256.as_deref().unwrap_or("?")
        ));
    }
    if let Some(line) = ctx
        .j
        .sbx_selection
        .as_ref()
        .and_then(crate::release::runtime_smoke::linux_sbx_not_selected_line)
    {
        s.push_str(line);
    }
    s.push_str(crate::release::runtime_smoke::sbx::LIMITS);
    s.push('\n');
    for line in crate::release::status::advisories(ctx.w, &ctx.plan.ci.workflow) {
        s.push_str(&format!("  {line}\n"));
    }
    let (minutes, missed) = ctx.j.target(ctx.w.clock.now());
    s.push_str(&format!(
        "  elapsed  {minutes} min{}\n",
        if missed {
            " - hour target MISSED (publication can still finish)"
        } else {
            ""
        }
    ));
    // Only the prompt itself is human wait: the summary and its advisory
    // reads are already done. The kind of prompt is not observable here.
    let prompt = timed(
        ctx,
        parent,
        EventInput::interval(
            "confirm",
            "confirm.prompt",
            Binding {
                seal_sha256: Some(digest.clone()),
                ..Default::default()
            },
        )
        .datum("confirmation_mode", ctx.w.prompt.mode()),
    );
    let confirmed = ctx.w.prompt.confirm(&s);
    let answer: Step = if confirmed {
        Ok(())
    } else {
        Err(Stop::new(
            "not-confirmed",
            format!("publication of {} was not confirmed", ctx.j.version),
        ))
    };
    let answered = if confirmed { "confirmed" } else { "declined" };
    timed_end(
        ctx,
        prompt.as_deref(),
        &answer,
        data([("answer", answered.into())]),
    );
    answer?;
    ctx.j.release.confirmed_seal = Some(digest);
    ctx.save()
}
