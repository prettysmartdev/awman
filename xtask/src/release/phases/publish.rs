//! `land`, `tag`, `publish`, `verify`, `cleanup` (design 3.1, 3.9, 7.4,
//! 7.5, 7.13, 7.16). Landing, tagging and publishing are the only
//! irreversible steps; each first re-reads the claim, the sealed draft,
//! evidence validity and publication policy.
//!
//! Each operation and verification substep is timed into the release timing
//! ledger. The release's timing finish is `receipt.created`, recorded only
//! after the first receipt is written, hashed and saved in the journal.

use super::seal::{data, draft_tag, expiry, load_seal, measure, size_data, timed, timed_end};
use crate::release::error::{stop, Step, Stop};
use crate::release::evidence::{
    draft_marker, parse_sha256sums, receipt_images, tag_message, tag_seal, Receipt, ReceiptAsset,
    Seal,
};
use crate::release::forge::{Ancestry, Merge, RefWrite, ReleaseInfo};
use crate::release::plan::Plan;
use crate::release::run::Ctx;
use crate::release::timing::{lifecycle, Binding, Data, EventInput, Outcome};
use crate::release::util::{sha256_file, write_json};
use serde_json::json;
use std::path::Path;

fn main_ref(ctx: &Ctx) -> String {
    format!("heads/{}", ctx.repo.default_branch)
}

fn draft(ctx: &Ctx) -> Step<ReleaseInfo> {
    let id = ctx
        .j
        .release
        .draft_id
        .ok_or_else(|| Stop::new("state-corrupt", "no draft recorded"))?;
    let release = ctx
        .w
        .forge
        .releases()?
        .into_iter()
        .find(|r| r.id == id)
        .ok_or_else(|| {
            Stop::new(
                "seal-mismatch",
                format!("sealed release {id} no longer exists"),
            )
        })?;
    // The release ID alone does not authenticate it: a release keeps its ID
    // and asset IDs when its tag or notes are edited. Every irreversible step
    // and every public verification reads it through here.
    let tag = draft_tag(ctx);
    if release.tag != tag {
        stop!(
            "seal-mismatch",
            "release {id} is now attached to tag {:?}, not {tag}; it is never published or verified under {tag}",
            release.tag
        );
    }
    if !release.body.contains(&draft_marker(&ctx.j.operation)) {
        stop!(
            "seal-mismatch",
            "release {id} no longer carries this attempt's ownership marker"
        );
    }
    Ok(release)
}

/// Whether the release is already published, as GitHub says now.
pub(super) fn is_public(ctx: &Ctx) -> Step<bool> {
    Ok(!draft(ctx)?.draft)
}

/// The release holds exactly the sealed assets: the same unique names, IDs
/// and sizes, every one completely uploaded, and no API digest that differs
/// from the seal. Anything extra, missing, renamed, duplicated or incomplete
/// is a mismatch; nothing is deleted or replaced.
fn exact_inventory(release: &ReleaseInfo, seal: &Seal) -> Step {
    let mut names: Vec<&str> = release.assets.iter().map(|a| a.name.as_str()).collect();
    names.sort_unstable();
    if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
        stop!(
            "seal-mismatch",
            "release {} holds more than one asset named {}",
            release.id,
            w[0]
        );
    }
    let mut have: Vec<_> = release
        .assets
        .iter()
        .map(|a| (a.name.clone(), a.id, a.size))
        .collect();
    let mut want: Vec<_> = seal
        .assets
        .iter()
        .map(|a| (a.name.clone(), a.asset_id, a.size))
        .collect();
    have.sort();
    want.sort();
    if have != want {
        stop!(
            "seal-mismatch",
            "release {} assets differ from the seal",
            release.id
        );
    }
    for a in &release.assets {
        if a.state != "uploaded" {
            stop!(
                "seal-mismatch",
                "release asset {} ({}) is in state {:?}, not uploaded",
                a.name,
                a.id,
                a.state
            );
        }
        let sealed = seal
            .assets
            .iter()
            .find(|s| s.asset_id == a.id)
            .map(|s| s.sha256.as_str());
        if a.digest.is_some() && a.digest.as_deref() != sealed {
            stop!(
                "seal-mismatch",
                "release asset {} digest differs from the seal",
                a.name
            );
        }
    }
    Ok(())
}

/// A change of publication policy on main since the attempt was pinned
/// blocks (design 7.16). Unrelated source movement does not.
///
/// The tip is fetched into the local clone first (another developer's push
/// is visible to the API before it is a local object), and the comparison
/// is bound to exactly the fetched OID. No earlier landing result exempts a
/// tip from the check: a merge commit can carry a concurrent policy change.
pub(super) fn policy(ctx: &mut Ctx) -> Step {
    let mut main = String::new();
    let mut settled = false;
    for _ in 0..3 {
        main = ctx.w.forge.get_ref(&main_ref(ctx))?.unwrap_or_default();
        if main == ctx.j.base_main
            || main == ctx.j.commit
            || ctx.j.release.policy_checked_main.as_deref() == Some(main.as_str())
        {
            return Ok(());
        }
        // A fetch failure is infrastructure, never a policy verdict.
        if ctx.w.source.fetch(&ctx.repo.default_branch)? == main {
            settled = true;
            break;
        }
    }
    if !settled {
        stop!(
            "timeout",
            "{} kept moving while its publication policy was being read",
            ctx.repo.default_branch
        );
    }
    let read_plan = |commit: &str, dir: &str| -> Step<Plan> {
        let dir = ctx.store.path(dir);
        let checkout = ctx.w.source.checkout(commit, &dir);
        let plan = checkout.and_then(|d| {
            ctx.w.tools.release_plan(&d).map_err(|e| {
                Stop::new(
                    "policy-changed",
                    format!(
                        "cannot read the publication policy at {}: {}",
                        &commit[..12.min(commit.len())],
                        e.message
                    ),
                )
            })
        });
        ctx.w.source.remove_checkout(&dir);
        Plan::parse(&plan?).map(|(p, _)| p)
    };
    let current = read_plan(&main, "policy-main")?;
    let base = read_plan(&ctx.j.base_main.clone(), "policy-base")?;
    match (current, base) {
        // Unchanged since admission, or exactly the policy R itself pins (R
        // landed, or a merge carrying R's own policy change).
        (now, then)
            if now.policy_sha256 == then.policy_sha256
                || now.policy_sha256 == ctx.j.policy_sha256 =>
        {
            // Policy at a given commit never changes: remember the verdict.
            ctx.j.release.policy_checked_main = Some(main);
            ctx.save()
        }
        (now, _) => Err(Stop::new(
            "policy-changed",
            format!(
                "main {} changed the publication policy (now {})",
                &main[..12],
                &now.policy_sha256[..12]
            ),
        )
        .with_remedy(if ctx.j.release.tag || ctx.j.release.seal_sha256.is_some() {
            "the release is sealed; its bytes cannot change - publish a new version under the new policy".to_string()
        } else {
            "run make release SUPERSEDE=1 to revalidate under the changed policy".to_string()
        })),
    }
}

/// Re-read everything an irreversible step depends on.
pub(super) fn guard(ctx: &mut Ctx, step: &str) -> Step<ReleaseInfo> {
    if ctx.j.rehearsal {
        stop!(
            "rehearsal-refused",
            "a rehearsal attempt never runs `{step}`"
        );
    }
    let seal = load_seal(ctx)?;
    if ctx.j.release.confirmed_seal.as_deref() != Some(seal.digest().as_str()) {
        stop!(
            "not-confirmed",
            "seal {} was not confirmed",
            &seal.digest()[..12]
        );
    }
    let claim = ctx
        .w
        .forge
        .read_claim(&ctx.claim_key())?
        .ok_or_else(|| Stop::new("state-foreign", "the release claim disappeared"))?;
    let doc: crate::release::evidence::ClaimDoc = serde_json::from_slice(
        claim
            .files
            .get("claim.json")
            .map(Vec::as_slice)
            .unwrap_or(b"{}"),
    )
    .map_err(|e| Stop::new("state-foreign", format!("claim: {e}")))?;
    if doc.owner.id != ctx.j.owner
        || doc.seal_sha256.as_deref() != Some(seal.digest().as_str())
        || doc.commit != ctx.j.commit
    {
        stop!(
            "state-foreign",
            "the claim no longer names this owner, commit and seal"
        );
    }
    let d = draft(ctx)?;
    exact_inventory(&d, &seal)?;
    // Expiry applies to every irreversible step that is still to happen,
    // including publication after the tag exists (design 7.16). Only the
    // read-only verification of an already published release skips it,
    // and that never runs through this guard.
    expiry(ctx).map_err(|e| {
        if ctx.j.release.tag {
            e.with_remedy(format!(
                "tag {} exists but its evidence expired before publication; the draft stays unpublished — publish a new version",
                ctx.j.version
            ))
        } else {
            e
        }
    })?;
    policy(ctx)?;
    Ok(d)
}

/// One irreversible step, or its reconciliation with what already happened,
/// timed as a whole. `op` reports how the step was satisfied, and leaves
/// `unanswered` set while a remote write has had no response.
fn operation(
    ctx: &mut Ctx,
    parent: Option<&str>,
    phase: &str,
    event: &str,
    op: fn(&mut Ctx, &mut bool) -> Step<Data>,
) -> Step {
    let binding = Binding {
        release_id: ctx.j.release.draft_id,
        seal_sha256: ctx.j.release.seal_sha256.clone(),
        ..Default::default()
    };
    let span = timed(ctx, parent, EventInput::interval(phase, event, binding));
    let mut unanswered = false;
    let result = op(ctx, &mut unanswered);
    match &result {
        Err(s) if unanswered && s.code == "network" => ctx.timing_end_with(
            span.as_deref(),
            Outcome::Unknown,
            Some(&s.code),
            Data::new(),
        ),
        _ => timed_end(
            ctx,
            span.as_deref(),
            &result,
            result.as_ref().ok().cloned().unwrap_or_default(),
        ),
    }
    result.map(|_| ())
}

fn satisfied(disposition: &str) -> Data {
    data([("disposition", disposition.into())])
}

pub fn land(ctx: &mut Ctx, parent: Option<&str>) -> Step {
    operation(ctx, parent, "land", "publish.land", land_main)
}

fn land_main(ctx: &mut Ctx, unanswered: &mut bool) -> Step<Data> {
    guard(ctx, "land")?;
    let performed = |method: &str| {
        let mut d = satisfied("performed");
        d.insert("method".into(), method.into());
        d
    };
    for _ in 0..3 {
        let main = ctx.w.forge.get_ref(&main_ref(ctx))?.unwrap_or_default();
        match ctx.w.forge.compare(&main, &ctx.j.commit)? {
            Ancestry::Identical | Ancestry::Behind => {
                ctx.j.release.landed_main = Some(main);
                ctx.save()?;
                policy(ctx)?;
                return Ok(satisfied("retained"));
            }
            Ancestry::Ahead => {
                *unanswered = true;
                let written = ctx.w.forge.fast_forward(&main_ref(ctx), &ctx.j.commit)?;
                *unanswered = false;
                if let RefWrite::Done(_) = written {
                    ctx.j.release.landed_main = Some(ctx.j.commit.clone());
                    ctx.save()?;
                    policy(ctx)?;
                    return Ok(performed("fast-forward"));
                }
            }
            Ancestry::Diverged => {
                let msg = format!("Merge release {} ({})", ctx.j.version, &ctx.j.commit[..12]);
                *unanswered = true;
                let merged = ctx
                    .w
                    .forge
                    .merge(&ctx.repo.default_branch, &ctx.j.commit, &msg)?;
                *unanswered = false;
                match merged {
                    Merge::Merged(oid) => {
                        // Only R and its assets are release-validated.
                        ctx.store.log(
                            "land",
                            &format!("merge commit {oid} lands {}", ctx.j.commit),
                        );
                        // The merge may have absorbed a concurrent policy
                        // change on main: recheck the landed tip itself.
                        ctx.j.release.landed_main = Some(oid);
                        ctx.save()?;
                        policy(ctx)?;
                        return Ok(performed("merge"));
                    }
                    Merge::UpToDate => {}
                    Merge::Conflict => stop!(
                        "land-conflict",
                        "{} conflicts with {} on {}",
                        &ctx.j.commit[..12],
                        &main[..12],
                        ctx.repo.default_branch
                    ),
                }
            }
        }
    }
    stop!(
        "land-conflict",
        "{} kept moving while landing {}",
        ctx.repo.default_branch,
        &ctx.j.commit[..12]
    )
}

fn tag_matches(ctx: &Ctx, seal: &str) -> Step<Option<bool>> {
    Ok(ctx.w.forge.tag(&ctx.j.tag_name())?.map(|t| {
        t.annotated && t.commit == ctx.j.commit && tag_seal(&t.message).as_deref() == Some(seal)
    }))
}

pub fn tag(ctx: &mut Ctx, parent: Option<&str>) -> Step {
    operation(ctx, parent, "tag", "publish.tag", tag_main)
}

fn tag_main(ctx: &mut Ctx, unanswered: &mut bool) -> Step<Data> {
    let seal = load_seal(ctx)?.digest();
    match tag_matches(ctx, &seal)? {
        Some(true) => {
            ctx.j.release.tag = true;
            ctx.save()?;
            return Ok(satisfied("retained"));
        }
        Some(false) => stop!(
            "tag-foreign",
            "tag {} exists with another commit or seal",
            ctx.j.version
        ),
        None => {}
    }
    guard(ctx, "tag")?;
    let main = ctx.w.forge.get_ref(&main_ref(ctx))?.unwrap_or_default();
    if !matches!(
        ctx.w.forge.compare(&main, &ctx.j.commit)?,
        Ancestry::Identical | Ancestry::Behind
    ) {
        stop!(
            "land-conflict",
            "{} is not on {}; landing must finish before tagging",
            &ctx.j.commit[..12],
            ctx.repo.default_branch
        );
    }
    *unanswered = true;
    let created = ctx.w.forge.create_tag(
        &ctx.j.tag_name(),
        &ctx.j.commit,
        &tag_message(&ctx.j.version, &seal),
    );
    *unanswered = created.is_err();
    match (created, tag_matches(ctx, &seal)?) {
        (created, Some(true)) => {
            ctx.j.release.tag = true;
            ctx.save()?;
            Ok(satisfied(match created {
                Ok(_) => "performed",
                Err(_) => "recovered-after-lost-response",
            }))
        }
        (_, Some(false)) => stop!(
            "tag-foreign",
            "tag {} was created by someone else",
            ctx.j.version
        ),
        (Err(e), None) => Err(e),
        (Ok(_), None) => stop!(
            "network",
            "tag {} is not visible after creation",
            ctx.j.version
        ),
    }
}

pub fn publish(ctx: &mut Ctx, parent: Option<&str>) -> Step {
    operation(ctx, parent, "publish", "publish.promote", promote)
}

fn promote(ctx: &mut Ctx, unanswered: &mut bool) -> Step<Data> {
    let seal = load_seal(ctx)?.digest();
    if tag_matches(ctx, &seal)? != Some(true) {
        stop!(
            "tag-foreign",
            "tag {} does not name the release commit and seal",
            ctx.j.version
        );
    }
    if !draft(ctx)?.draft {
        ctx.j.release.published = true;
        ctx.save()?;
        return Ok(satisfied("retained"));
    }
    guard(ctx, "publish")?;
    let id = ctx.j.release.draft_id.unwrap_or_default();
    let mut disposition = "performed";
    let published = ctx.w.forge.publish(id);
    *unanswered = published.is_err();
    if let Err(e) = published {
        // The re-read, not the response, says whether it was published.
        if draft(ctx)?.draft {
            return Err(Stop::new("publish-failed", e.message));
        }
        disposition = "recovered-after-lost-response";
    }
    if draft(ctx)?.draft {
        stop!("publish-failed", "release {id} is still a draft");
    }
    ctx.j.release.published = true;
    ctx.save()?;
    Ok(satisfied(disposition))
}

/// One sealed file as seen from the public release.
fn public_binding(release_id: u64, asset_id: Option<u64>, name: &str, sha: &str) -> Binding {
    Binding {
        release_id: Some(release_id),
        release_asset_id: asset_id,
        asset: Some(name.into()),
        asset_sha256: Some(sha.into()),
        ..Default::default()
    }
}

/// One anonymous download, with up to two backed-off retries. Every attempt
/// and every wait is its own interval.
fn download_public(
    ctx: &Ctx,
    parent: Option<&str>,
    binding: Binding,
    url: &str,
    dest: &Path,
) -> Step {
    let mut last = None;
    for attempt in 0..3 {
        let span = timed(
            ctx,
            parent,
            EventInput::interval("verify", "verify.public-download", binding.clone())
                .datum("retry_index", attempt)
                .datum("anonymous", true)
                // Without any query, which may carry a signed token.
                .datum("url", url.split(['?', '#']).next().unwrap_or_default()),
        );
        let result = ctx.w.forge.download_public(url, dest);
        let transferred = match &result {
            Ok(()) => size_data(dest),
            Err(_) => Data::new(),
        };
        timed_end(ctx, span.as_deref(), &result, transferred);
        match result {
            Ok(()) => {
                last = None;
                break;
            }
            Err(e) => {
                let wait = timed(
                    ctx,
                    parent,
                    EventInput::interval("verify", "retry.wait", binding.clone())
                        .datum("retry_index", attempt)
                        .datum("reason", e.code.clone()),
                );
                last = Some(e);
                ctx.w.clock.sleep(10 * (attempt + 1));
                ctx.timing_end(wait.as_deref(), Outcome::Succeeded, Data::new());
            }
        }
    }
    match last {
        Some(e) => Err(Stop::new("verify-unavailable", e.message)),
        None => Ok(()),
    }
}

/// The published release and tag still name the sealed commit.
fn public_identity(ctx: &mut Ctx, seal: &Seal) -> Step<ReleaseInfo> {
    let release = draft(ctx)?;
    if release.draft {
        stop!("publish-failed", "release {} is not published", release.id);
    }
    if tag_matches(ctx, &seal.digest())? != Some(true) {
        stop!(
            "tag-foreign",
            "tag {} no longer names the release commit and seal",
            ctx.j.version
        );
    }
    // Recovery after publication reaches verification without `guard`: the
    // public inventory is compared with the seal here, before any receipt.
    exact_inventory(&release, seal)?;
    Ok(release)
}

/// Anonymous download of every sealed file; digests against the seal and
/// `SHA256SUMS`; attestations; tag target. Never changes release assets.
pub fn verify(ctx: &mut Ctx, parent: Option<&str>) -> Step {
    let seal = load_seal(ctx)?;
    let receipt_path = ctx.store.path("evidence/receipt.json");
    let identity = EventInput::interval(
        "verify",
        "verify.identity",
        Binding {
            release_id: Some(seal.release_id),
            seal_sha256: Some(seal.digest()),
            commit: Some(ctx.j.commit.clone()),
            ..Default::default()
        },
    );
    let release = measure(ctx, parent, identity, |ctx| public_identity(ctx, &seal))?;
    let dir = ctx.store.path("verify");
    crate::release::util::private_dir(&dir)?;
    let mut assets = Vec::new();
    let mut verified = Vec::new();
    let mut downloaded = std::collections::BTreeMap::new();
    for s in &seal.assets {
        let url = release
            .assets
            .iter()
            .find(|a| a.id == s.asset_id)
            .map(|a| a.url.clone())
            .ok_or_else(|| {
                Stop::new(
                    "seal-mismatch",
                    format!("published release lacks {}", s.name),
                )
            })?;
        let dest = dir.join(&s.name);
        let binding = public_binding(release.id, Some(s.asset_id), &s.name, &s.sha256);
        download_public(ctx, parent, binding.clone(), &url, &dest)?;
        let span = timed(
            ctx,
            parent,
            EventInput::interval("verify", "verify.hash", binding).with_data(size_data(&dest)),
        );
        let hashed = sha256_file(&dest).map_err(Stop::from).and_then(|got| {
            if got != s.sha256 {
                stop!(
                    "verify-mismatch",
                    "public {} is {} but the sealed bytes are {}",
                    s.name,
                    &got[..12],
                    &s.sha256[..12]
                );
            }
            Ok(got)
        });
        timed_end(ctx, span.as_deref(), &hashed, Data::new());
        let got = hashed?;
        downloaded.insert(s.name.clone(), dest);
        verified.push(json!({"name": s.name, "release_asset_id": s.asset_id, "sha256": got}));
        assets.push(ReceiptAsset {
            name: s.name.clone(),
            url,
            sha256: got,
        });
    }
    let checksums = EventInput::interval("verify", "verify.checksums", Binding::default());
    let sums = measure(ctx, parent, checksums, |ctx| {
        let sums = std::fs::read_to_string(&downloaded[&ctx.plan.checksums])
            .map_err(anyhow::Error::from)?;
        parse_sha256sums(&sums)
            .ok_or_else(|| Stop::new("verify-mismatch", "public SHA256SUMS is malformed"))
    })?;
    for a in &ctx.plan.assets {
        let path = &downloaded[&a.asset];
        let sealed = seal.assets.iter().find(|s| s.name == a.asset);
        let binding = Binding {
            release_id: Some(release.id),
            release_asset_id: sealed.map(|s| s.asset_id),
            asset: Some(a.asset.clone()),
            asset_sha256: sealed.map(|s| s.sha256.clone()),
            ..Default::default()
        };
        let span = timed(
            ctx,
            parent,
            EventInput::interval("verify", "verify.checksums", binding.clone()),
        );
        let listed: Step = sha256_file(path).map_err(Stop::from).and_then(|got| {
            if sums.get(&a.asset) != Some(&got) {
                stop!(
                    "verify-mismatch",
                    "public {} does not match SHA256SUMS",
                    a.asset
                );
            }
            Ok(())
        });
        timed_end(ctx, span.as_deref(), &listed, Data::new());
        listed?;
        let span = timed(
            ctx,
            parent,
            EventInput::interval("verify", "verify.attestation", binding),
        );
        let attested =
            ctx.w
                .forge
                .verify_attestation(path, &ctx.plan.release_workflow, &ctx.j.commit);
        timed_end(ctx, span.as_deref(), &attested, Data::new());
        attested?;
    }
    super::images::verify(ctx, parent, &seal)?;
    let receipt = Receipt {
        schema: 1,
        outcome: "verified".into(),
        version: ctx.j.version.clone(),
        release_id: release.id,
        tag: ctx.j.tag_name(),
        commit: ctx.j.commit.clone(),
        seal_sha256: seal.digest(),
        assets,
        verified_at: ctx.w.clock.now(),
        images: receipt_images(&ctx.j, &seal),
        images_left_out: seal.images_left_out.clone(),
    };
    // Only the first receipt of an attempt is its finish; a later
    // re-verification is measured but never moves it.
    let first = ctx.j.release.receipt_sha256.is_none();
    let write = EventInput::interval(
        "verify",
        "verify.receipt-write",
        Binding {
            release_id: Some(release.id),
            seal_sha256: Some(receipt.seal_sha256.clone()),
            ..Default::default()
        },
    )
    .datum(
        "reason",
        if first {
            "first-receipt"
        } else {
            "re-verification"
        },
    );
    let receipt_sha256 = measure(ctx, parent, write, |ctx| {
        write_json(&receipt_path, &receipt)?;
        let sha = sha256_file(&receipt_path)?;
        ctx.j.release.receipt_sha256 = Some(sha.clone());
        ctx.save()?;
        Ok(sha)
    })?;
    if first {
        let binding = Binding {
            release_id: Some(release.id),
            seal_sha256: Some(receipt.seal_sha256),
            receipt_sha256: Some(receipt_sha256),
            ..lifecycle::binding_of(&ctx.j, Some(&ctx.controller_sha256))
        };
        ctx.timing_event(
            EventInput::instant("verify", "receipt.created")
                .with_binding(binding)
                .with_outcome(Outcome::Succeeded)
                .datum("tag", receipt.tag)
                .datum("inventory", verified),
        );
    }
    Ok(())
}

/// Remove disposable local copies; keep the journal, evidence, logs and
/// the receipt. A rehearsal also deletes its draft, branch and claim.
pub fn cleanup(ctx: &mut Ctx) -> Step {
    for d in ["kits", "verify"] {
        let _ = std::fs::remove_dir_all(ctx.store.path(d));
    }
    if let Ok(entries) = std::fs::read_dir(ctx.store.path("assets")) {
        for e in entries.flatten() {
            if e.path().is_dir() {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    ctx.w.source.remove_checkout(&ctx.store.path("src"));
    if ctx.j.rehearsal {
        if let Some(id) = ctx.j.release.draft_id {
            ctx.w.forge.delete_release(id)?;
        }
        ctx.w.forge.delete_branch(&ctx.j.push_ref)?;
        ctx.w.forge.delete_claim(&ctx.claim_key())?;
    }
    Ok(())
}
