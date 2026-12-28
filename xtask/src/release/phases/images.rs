//! Default agent images (issue #204) in the release. One `images.yml` run
//! builds them all and pushes them by digest, without a tag. Each image has
//! an attested `image.json` that `collect` verifies and the seal freezes.
//! After the Git tag exists, `images-tag.yml` gives the sealed digests their
//! version tag. What an anonymous reader gets from the registry is the proof,
//! never the conclusion of that run.
//!
//! An image that failed can be left out of the release, by an explicit choice
//! (`WITHOUT_IMAGES`) that the seal records; `late.rs` adds it afterwards.
//!
//! A plan without images (pinned before they existed) has no obligation
//! here. No rehearsal pushes, tags or reads the real packages.

use super::hosted::{self, Slot};
use super::seal::{data, load_seal, timed, timed_end};
use crate::release::error::{stop, Step, Stop};
use crate::release::evidence::{Seal, SealedImage};
use crate::release::forge::{ArtifactInfo, JobInfo, RunInfo};
use crate::release::journal::{ImageRecord, Journal, LeftOutImage};
use crate::release::plan::{ImagePlan, Plan};
use crate::release::run::Ctx;
use crate::release::timing::{Binding, Data, Edge, EventInput, Outcome, Stamp};
use crate::release::util::{is_sha256, read_json, sha256_file};
use crate::release::world::World;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(in crate::release) const WORKFLOW: &str = "images.yml";
pub(in crate::release) const TAG_WORKFLOW: &str = "images-tag.yml";
/// Upper bound for one tagging run: it writes a few manifests, no layers.
const TAG_LIMIT_MINUTES: i64 = 30;
/// Reads of one public reference before it counts as unavailable.
const READS: u64 = 3;
const READ_WAIT_SECONDS: u64 = 10;

/// `image.json` of one image, as `images.yml` writes it. The file itself
/// carries the build provenance attestation.
#[derive(Debug, Deserialize)]
struct ImageJson {
    schema: u32,
    mode: String,
    name: String,
    repository: String,
    commit: String,
    version: String,
    agent: Option<String>,
    agent_version: Option<String>,
    index: String,
    platforms: BTreeMap<String, String>,
    pushed: bool,
}

/// The `mode` input of `images.yml`. Only `release` pushes.
pub(super) fn mode(j: &Journal) -> &'static str {
    if j.publishes_images() {
        "release"
    } else {
        "rehearse"
    }
}

/// The planned images this release goes out with.
pub(super) fn wanted<'p>(plan: &'p Plan, j: &'p Journal) -> impl Iterator<Item = &'p ImagePlan> {
    let left_out = |i: &ImagePlan| j.images_left_out.iter().any(|l| l.name == i.name);
    plan.images.iter().filter(move |i| !left_out(i))
}

/// Every image of the plan has a verified record or was left out by choice.
/// Only an agent image of the plan can be left out.
pub(in crate::release) fn complete(plan: &Plan, j: &Journal) -> bool {
    let known = |l: &LeftOutImage| {
        (plan.images.iter())
            .any(|i| i.agent.is_some() && i.name == l.name && i.repository == l.repository)
    };
    j.images_left_out.iter().all(known)
        && j.images.len() == wanted(plan, j).count()
        && wanted(plan, j).all(|i| j.images.get(&i.name).is_some_and(|r| r.validated.is_some()))
}

/// What the seal freezes, in plan order.
pub(in crate::release) fn sealed(plan: &Plan, j: &Journal) -> Vec<SealedImage> {
    plan.images
        .iter()
        .filter_map(|i| Some(SealedImage::new(&i.name, j.images.get(&i.name)?)))
        .collect()
}

fn record_path(ctx: &Ctx, name: &str) -> PathBuf {
    ctx.store
        .path(&format!("evidence/images/{name}/image.json"))
}

fn record_matches(ctx: &Ctx, name: &str, r: &ImageRecord) -> bool {
    sha256_file(&record_path(ctx, name)).ok().as_deref() == Some(r.record_sha256.as_str())
}

/// The retained records still have their recorded digests.
pub(in crate::release) fn retained(ctx: &Ctx) -> bool {
    ctx.j
        .images
        .iter()
        .all(|(name, r)| record_matches(ctx, name, r))
}

pub(super) fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(is_sha256)
}

/// The release that an `image.json` must have been made for.
pub(super) struct Expected<'e> {
    pub commit: &'e str,
    pub version: &'e str,
    pub mode: &'e str,
}

fn check_record(e: &Expected, plan: &ImagePlan, r: &ImageJson) -> Step {
    let invalid = |m: &str| {
        Err(Stop::new(
            "image-evidence-invalid",
            format!("{}: image.json {m}", plan.name),
        ))
    };
    if r.schema != 1 || r.name != plan.name || r.repository != plan.repository {
        return invalid("names another image");
    }
    if r.commit != e.commit || r.version != e.version {
        return invalid("names another commit or version");
    }
    if r.mode != e.mode || r.pushed != (e.mode == "release") {
        return invalid("was made in another mode");
    }
    // The version is shown to the operator: one short printable word or two.
    let printable = |v: &str| {
        !v.trim().is_empty()
            && v.len() <= 100
            && v.chars().all(|c| c.is_ascii_graphic() || c == ' ')
    };
    if r.agent != plan.agent
        || r.agent_version.is_some() != r.agent.is_some()
        || !r.agent_version.as_deref().is_none_or(printable)
    {
        return invalid("does not name the expected agent and its version");
    }
    let platforms: BTreeSet<&str> = r.platforms.keys().map(String::as_str).collect();
    let digests: BTreeSet<&str> = r.platforms.values().map(String::as_str).collect();
    if platforms != plan.platforms.iter().map(String::as_str).collect() {
        return invalid("does not cover exactly the planned platforms");
    }
    if !is_digest(&r.index)
        || !digests.iter().all(|d| is_digest(d))
        || digests.len() != platforms.len()
        || digests.contains(r.index.as_str())
    {
        return invalid("has a malformed or repeated digest");
    }
    Ok(())
}

/// A missing or wrong attestation of an image is image evidence, whatever
/// code the verifier uses for release assets.
fn as_image_evidence(e: Stop) -> Stop {
    if e.code == "attestation-invalid" {
        Stop::new("image-evidence-invalid", e.message)
    } else {
        e
    }
}

fn download(w: &World, run_id: u64, a: &ArtifactInfo, name: &str, file: &Path) -> Step {
    let dir = file.parent().expect("record has a directory");
    let _ = std::fs::remove_dir_all(dir);
    crate::release::util::private_dir(dir.parent().expect("a directory for all records"))?;
    w.forge.download_artifact(run_id, a, dir)?;
    if !file.is_file() {
        stop!(
            "image-evidence-invalid",
            "{name}: artifact {} of run {run_id} has no image.json",
            a.id
        );
    }
    Ok(())
}

/// One step of `collect`: `Ok(true)` once every image record is verified.
pub(super) fn step(ctx: &mut Ctx) -> Step<bool> {
    if ctx.plan.images.is_empty() {
        return Ok(true);
    }
    if complete(&ctx.plan, &ctx.j) {
        ensure_evidence(ctx)?;
        return Ok(true);
    }
    let id = hosted::slot(ctx, &Slot::Images)
        .run_id
        .ok_or_else(|| Stop::new("state-corrupt", "the images run was never pinned"))?;
    let run = ctx.w.forge.run(id)?;
    hosted::observe_attempt(ctx, hosted::IMAGES, &run);
    if !run.completed() {
        return Ok(false);
    }
    record_run_timing(ctx, &run);
    // Once the choice is recorded, the failed run stands for the others.
    if !run.succeeded() && ctx.j.images_left_out.is_empty() {
        match hosted::failed_run(ctx, hosted::IMAGES, &run, "image-build-failed") {
            Ok(()) => return Ok(false),
            Err(e) if matches!(&*e.code, "image-build-failed" | "build-infrastructure") => {
                leave_out(ctx, &run, e)?
            }
            Err(e) => return Err(e),
        }
    }
    let artifacts = ctx.w.forge.artifacts(id)?;
    // Before the first record is saved: the sealed evidence names this
    // attempt even when the driver is killed after the last record.
    ctx.j.images_run.get_or_insert_default().run_attempt = run.attempt;
    let images: Vec<ImagePlan> = wanted(&ctx.plan, &ctx.j).cloned().collect();
    for image in images {
        if ctx.j.images.contains_key(&image.name) {
            continue;
        }
        ctx.event(&format!("{}: verifying its attested record", image.name));
        let record = verify_record(ctx, &run, &artifacts, &image)?;
        ctx.j.images.insert(image.name, record);
        ctx.save()?;
    }
    Ok(true)
}

fn verify_record(
    ctx: &Ctx,
    run: &RunInfo,
    artifacts: &[ArtifactInfo],
    image: &ImagePlan,
) -> Step<ImageRecord> {
    let expected = Expected {
        commit: &ctx.j.commit,
        version: &ctx.j.version,
        mode: mode(&ctx.j),
    };
    let file = record_path(ctx, &image.name);
    reader(ctx, |r| r.record(&expected, run, artifacts, image, &file))
}

/// The jobs of `images.yml` that belong to one image, and the step that turns
/// away an image which awman or the last checks did not accept. The jobs that
/// serve all images say nothing about one of them.
pub(super) fn build_job(name: &str) -> String {
    format!("Build {name} (")
}
pub(super) fn publish_job(name: &str) -> String {
    format!("Publish {name}")
}
pub(super) const ACCEPTED_STEP: &str =
    "Check the accepted archives, join the platforms and write the record";

/// How one image failed to build or test in this run; `None` when it did not.
/// An image that passed and only could not be pushed or attested did not fail.
pub(super) fn failure(
    run: &RunInfo,
    jobs: &[JobInfo],
    artifacts: &[ArtifactInfo],
    name: &str,
) -> Option<String> {
    if has_record(artifacts, name) {
        return None;
    }
    let ended = |j: &&JobInfo| {
        matches!(
            j.conclusion.as_deref(),
            Some("failure" | "cancelled" | "timed_out")
        )
    };
    let build = (jobs.iter().filter(ended)).find(|j| j.name.starts_with(&build_job(name)));
    let refused = || {
        (jobs.iter().filter(ended)).find(|j| {
            j.name == publish_job(name) && j.failed_steps.iter().any(|s| s == ACCEPTED_STEP)
        })
    };
    let job = build.or_else(refused)?;
    let step = (job.failed_steps.first())
        .map(|s| format!(" step `{s}`"))
        .unwrap_or_default();
    Some(format!(
        "job `{}`{step} ended `{}` in images run {} attempt {}",
        job.name,
        job.conclusion.as_deref().unwrap_or("unknown"),
        run.id,
        run.attempt
    ))
}

fn has_record(artifacts: &[ArtifactInfo], name: &str) -> bool {
    let record = format!("image-record-{name}");
    artifacts.iter().any(|a| a.name == record)
}

/// Refuse a `WITHOUT_IMAGES` that names anything but images which failed in
/// the finished image run of this attempt. Nothing is recorded here.
pub(in crate::release) fn check_choice(ctx: &Ctx) -> Step {
    let mut seen = None;
    for name in &ctx.without_images {
        let refuse = |why: String| {
            Err(Stop::new(
                "without-images-refused",
                format!("{name}: {why}"),
            ))
        };
        let Some(image) = ctx.plan.images.iter().find(|i| &i.name == name) else {
            return refuse("it is not an image of this release".into());
        };
        if image.agent.is_none() {
            return refuse("every agent image stands on it; it is never left out".into());
        }
        if ctx.j.images_left_out.iter().any(|l| &l.name == name) {
            continue; // chosen before: the same command again
        }
        if ctx.j.release.seal_sha256.is_some() {
            return refuse("the release is sealed; its images cannot change".into());
        }
        if ctx.j.images.contains_key(name) {
            return refuse("its build passed".into());
        }
        if seen.is_none() {
            let run = ctx.j.images_run.as_ref().and_then(|r| r.dispatch.run_id);
            let Some(run) = run else {
                return refuse("the image run of this attempt has not started".into());
            };
            let run = ctx.w.forge.run(run)?;
            if !run.completed() {
                return refuse(format!("images run {} has not finished", run.id));
            }
            let jobs = ctx.w.forge.jobs(run.id)?;
            let artifacts = ctx.w.forge.artifacts(run.id)?;
            seen = Some((run, jobs, artifacts));
        }
        let (run, jobs, artifacts) = seen.as_ref().expect("read above");
        if run.succeeded() || failure(run, jobs, artifacts, name).is_none() {
            return refuse(format!(
                "it did not fail to build or test in images run {}",
                run.id
            ));
        }
    }
    Ok(())
}

/// The image run failed for good. Go on without the images that failed, but
/// only when this invocation names every one of them; otherwise stop with
/// `stop` and say how.
fn leave_out(ctx: &mut Ctx, run: &RunInfo, mut stop: Stop) -> Step {
    let jobs = ctx.w.forge.jobs(run.id)?;
    let artifacts = ctx.w.forge.artifacts(run.id)?;
    let now = ctx.w.clock.now();
    // Every image without a record, and why it may be left out if it may.
    let missing: Vec<(&ImagePlan, Option<LeftOutImage>)> = (ctx.plan.images.iter())
        .filter(|i| !has_record(&artifacts, &i.name))
        .map(|i| {
            let reason = failure(run, &jobs, &artifacts, &i.name).filter(|_| i.agent.is_some());
            let left_out = reason.map(|reason| LeftOutImage {
                name: i.name.clone(),
                repository: i.repository.clone(),
                reason,
                at: now,
            });
            (i, left_out)
        })
        .collect();
    let choice: Option<Vec<LeftOutImage>> = missing.iter().map(|(_, l)| l.clone()).collect();
    // Something else failed (nothing is missing), or an image is missing that
    // cannot be left out: the option would not help.
    let Some(choice) = choice.filter(|c| !c.is_empty()) else {
        return Err(stop);
    };
    let unnamed: Vec<&str> = (choice.iter().map(|l| l.name.as_str()))
        .filter(|n| !ctx.without_images.iter().any(|w| w == n))
        .collect();
    if !unnamed.is_empty() {
        let all: Vec<&str> = choice.iter().map(|l| l.name.as_str()).collect();
        if !ctx.without_images.is_empty() {
            stop.message = format!(
                "{}; WITHOUT_IMAGES does not name {}, so nothing was left out",
                stop.message,
                unnamed.join(", ")
            );
        }
        // Before the words `make release`: the exact command replaces the rest.
        stop.remedy = format!(
            "to release without {} for now, add WITHOUT_IMAGES={} to the command; otherwise {}",
            all.join(" and "),
            all.join(","),
            stop.remedy
        );
        return Err(stop);
    }
    for l in &choice {
        let note = format!("{}: left out of this release: {}", l.name, l.reason);
        ctx.event(&note);
        ctx.store.log("collect", &note);
        ctx.timing_event(
            EventInput::instant("hosted", "images.left-out")
                .datum("image", l.name.clone())
                .datum("reason", l.reason.clone()),
        );
    }
    ctx.j.images_left_out = choice;
    ctx.save()?;
    ctx.update_claim(None)
}

/// Reads of evidence and of the registry that `late.rs` needs too, without an
/// attempt of its own. `wait` is how the caller sleeps between two tries.
pub(super) struct Reader<'r> {
    pub w: &'r World,
    pub wait: &'r dyn Fn(u64, &str),
}

fn reader<T>(ctx: &Ctx, read: impl FnOnce(&Reader) -> T) -> T {
    read(&Reader {
        w: ctx.w,
        wait: &|seconds, why| hosted::controller_wait(ctx, seconds, why),
    })
}

impl Reader<'_> {
    /// The verified record of one image: attested, for exactly this release, and
    /// (when it was pushed) served to anyone with its build provenance.
    pub fn record(
        &self,
        expected: &Expected,
        run: &RunInfo,
        artifacts: &[ArtifactInfo],
        image: &ImagePlan,
        file: &Path,
    ) -> Step<ImageRecord> {
        let wanted = format!("image-record-{}", image.name);
        // A rerun of failed jobs may upload a record again; the newest counts.
        let a = artifacts
            .iter()
            .filter(|a| a.name == wanted)
            .max_by_key(|a| a.id)
            .ok_or_else(|| {
                Stop::new(
                    "image-evidence-invalid",
                    format!("images run {} has no {wanted} artifact", run.id),
                )
            })?;
        if a.expired {
            stop!(
                "retained-bytes-missing",
                "{}: artifact {} of run {} expired",
                image.name,
                a.id,
                run.id
            );
        }
        download(self.w, run.id, a, &image.name, file)?;
        let r: ImageJson = read_json(file).map_err(|e| {
            Stop::new(
                "image-evidence-invalid",
                format!("{}: image.json: {e:#}", image.name),
            )
        })?;
        check_record(expected, image, &r)?;
        let attestation = self
            .w
            .forge
            .verify_attestation(file, WORKFLOW, expected.commit)
            .map_err(as_image_evidence)?;
        if r.pushed {
            // The record is attested; the bytes it names must be there too.
            // A push can take a moment to become readable. Nothing readable is
            // also what a private package looks like, so it is no verdict on the
            // evidence.
            let mut found = self.public(&image.repository, &r.index)?;
            for _ in 1..READS {
                if found.is_some() {
                    break;
                }
                self.w.interrupted()?;
                (self.wait)(READ_WAIT_SECONDS, "image-visibility");
                found = self.public(&image.repository, &r.index)?;
            }
            match found {
                Some(d) if d == r.index => {}
                Some(other) => stop!(
                    "image-evidence-invalid",
                    "{}: the registry serves {other} for the pushed digest {}@{}",
                    image.name,
                    image.repository,
                    r.index
                ),
                None => stop!(
                    "image-package-unavailable",
                    "{}: nobody without a login can read the pushed digest {}@{}",
                    image.name,
                    image.repository,
                    r.index
                ),
            }
            self.provenance(&image.repository, &r.index, expected.commit)?;
        }
        Ok(ImageRecord {
            repository: r.repository,
            agent: r.agent,
            agent_version: r.agent_version,
            index: r.index,
            platforms: r.platforms,
            pushed: r.pushed,
            record_sha256: sha256_file(file)?,
            artifact_id: a.id,
            attestation,
            validated: Some(run.updated),
        })
    }

    /// One anonymous read. A transport failure is retried; missing is an answer.
    pub fn public(&self, repository: &str, reference: &str) -> Step<Option<String>> {
        self.retried(|| self.w.forge.image_digest(repository, reference))
    }

    /// The build provenance of an index, with the operator's `gh` login. An
    /// unreachable registry or attestation service is retried and stays
    /// `network`: it says nothing about the image.
    pub fn provenance(&self, repository: &str, index: &str, commit: &str) -> Step {
        self.retried(|| {
            self.w
                .forge
                .verify_image_attestation(repository, index, WORKFLOW, commit)
        })
        .map_err(as_image_evidence)
    }

    fn retried<T>(&self, read: impl Fn() -> Step<T>) -> Step<T> {
        let mut tries = 1;
        loop {
            match read() {
                Err(e) if e.code == "network" && tries < READS => {
                    self.w.interrupted()?;
                    (self.wait)(READ_WAIT_SECONDS, "registry-read");
                    tries += 1;
                }
                other => return other,
            }
        }
    }
}

/// Every retained record must still be there; a missing or altered one is
/// fetched again by its pinned artifact ID and must have the same digest.
pub(super) fn ensure_evidence(ctx: &mut Ctx) -> Step {
    for (name, r) in ctx.j.images.clone() {
        if record_matches(ctx, &name, &r) {
            continue;
        }
        let run_id = hosted::slot(ctx, &Slot::Images)
            .run_id
            .ok_or_else(|| Stop::new("state-corrupt", "the images run was never pinned"))?;
        let artifacts = ctx.w.forge.artifacts(run_id)?;
        let Some(a) = artifacts
            .iter()
            .find(|a| a.id == r.artifact_id && !a.expired)
        else {
            stop!(
                "hosted-evidence-missing",
                "{name}: its retained record is gone and artifact {} of run {run_id} is no longer available",
                r.artifact_id
            );
        };
        download(ctx.w, run_id, a, &name, &record_path(ctx, &name))?;
        if !record_matches(ctx, &name, &r) {
            stop!(
                "image-evidence-invalid",
                "{name}: artifact {} no longer holds the recorded image.json",
                a.id
            );
        }
    }
    Ok(())
}

/// The images part of the confirmation summary.
pub(super) fn summary(j: &Journal, seal: &Seal) -> String {
    let images: String = seal
        .images
        .iter()
        .map(|i| {
            format!(
                "  {:<28} {}:{}@{} {}{}\n",
                i.name,
                i.repository,
                j.version,
                i.index,
                i.agent_version.as_deref().unwrap_or("base image"),
                if i.pushed {
                    ""
                } else {
                    " (rehearsal: not pushed, never tagged)"
                }
            )
        })
        .collect();
    let left_out: String = seal
        .images_left_out
        .iter()
        .map(|l| {
            format!(
                "  LEFT OUT: {0} gets no {1} image in this release, because it failed: {2}\n            to add it after the release: {3}\n",
                l.name,
                j.version,
                l.reason,
                late_command(&j.version, &l.name)
            )
        })
        .collect();
    images + &left_out
}

/// How a left-out image follows its release.
pub(in crate::release) fn late_command(version: &str, name: &str) -> String {
    format!("make release-image VERSION={version} IMAGE={name}")
}

fn read_public(ctx: &Ctx, repository: &str, reference: &str) -> Step<Option<String>> {
    reader(ctx, |r| r.public(repository, reference))
}

fn verify_provenance(ctx: &Ctx, repository: &str, index: &str) -> Step {
    reader(ctx, |r| r.provenance(repository, index, &ctx.j.commit))
}

/// Which sealed images still lack their version tag, for an anonymous
/// reader. A tag with any other digest stops: a version tag never moves.
fn untagged<'s>(ctx: &Ctx, seal: &'s Seal) -> Step<Vec<&'s SealedImage>> {
    let mut missing = Vec::new();
    for i in &seal.images {
        match read_public(ctx, &i.repository, &ctx.j.version)? {
            Some(d) if d == i.index => {}
            Some(other) => stop!(
                "image-tag-foreign",
                "{}:{} is {other}, not the sealed {}",
                i.repository,
                ctx.j.version,
                i.index
            ),
            None => missing.push(i),
        }
    }
    Ok(missing)
}

/// Whether the finished `tag` phase still holds for every image.
pub(in crate::release) fn all_tagged(ctx: &Ctx) -> Step<bool> {
    let seal = load_seal(ctx)?;
    Ok(!ctx.j.publishes_images() || untagged(ctx, &seal)?.is_empty())
}

/// Second half of the `tag` phase: the version tags of the sealed images.
pub(super) fn tag(ctx: &mut Ctx, parent: Option<&str>) -> Step {
    let seal = load_seal(ctx)?;
    if seal.images.is_empty() {
        return Ok(());
    }
    if !ctx.j.publishes_images() {
        let note = "rehearsal: no image package is tagged or read";
        ctx.event(note);
        ctx.store.log("tag", note);
        return Ok(());
    }
    let span = timed(
        ctx,
        parent,
        EventInput::interval("tag", "images.tag", Binding::default()),
    );
    let result = tag_sealed(ctx, &seal);
    let end = match &result {
        Ok(disposition) => data([("disposition", (*disposition).into())]),
        Err(_) => Data::new(),
    };
    timed_end(ctx, span.as_deref(), &result, end);
    result.map(|_| ())
}

fn tag_sealed(ctx: &mut Ctx, seal: &Seal) -> Step<&'static str> {
    let mut disposition = "retained";
    let before = untagged(ctx, seal)?;
    note_tagged(ctx, seal, &before)?;
    if !before.is_empty() {
        // After publication nothing is written any more, so the evidence age
        // and the policy have nothing left to decide.
        if super::publish::is_public(ctx)? {
            stop!(
                "verify-unavailable",
                "the release is public, but these image tags are missing or private: {}",
                references(ctx, &before)
            );
        }
        // The Git tag may exist from an earlier invocation, in which case
        // nothing has checked the claim, the draft and the policy yet.
        super::publish::guard(ctx, "tag images")?;
        // At the Git tag: the release branch may be deleted once R has landed.
        let git_tag = ctx.j.tag_name();
        let run = tag_run(ctx, &Slot::ImageTag, &git_tag)
            .map_err(|e| refused_dispatch(e, "image-tag-failed"))?;
        // A tag can take a moment to become readable.
        let mut after = untagged(ctx, seal)?;
        for _ in 1..READS {
            if after.is_empty() || !run.succeeded() {
                break;
            }
            hosted::controller_wait(ctx, READ_WAIT_SECONDS, "image-tag-visibility");
            after = untagged(ctx, seal)?;
        }
        note_tagged(ctx, seal, &after)?;
        if !after.is_empty() {
            stop!(
                "image-tag-failed",
                "images-tag run {} ended `{}` and these tags are missing or private: {}",
                run.id,
                run.conclusion.as_deref().unwrap_or("unknown"),
                references(ctx, &after)
            );
        }
        disposition = "performed";
    }
    Ok(disposition)
}

fn references(ctx: &Ctx, images: &[&SealedImage]) -> String {
    images
        .iter()
        .map(|i| format!("{}:{}", i.repository, ctx.j.version))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Before anything irreversible: `images-tag.yml` at R runs everything but
/// the tagging, on this seal. It is the only way to find out that the job
/// cannot tag while the attempt can still be abandoned. A rehearsal and a
/// disposable repository run it too, on a seal that lists unpushed images.
pub(super) fn check_tagging(ctx: &mut Ctx, phase: &str, parent: Option<&str>) -> Step {
    let seal = load_seal(ctx)?;
    let digest = seal.digest();
    if seal.images.is_empty()
        || ctx.j.release.confirmed_seal.as_deref() == Some(digest.as_str())
        || (ctx.j.images_tag_check.as_ref())
            .is_some_and(|c| c.passed_seal.as_deref() == Some(digest.as_str()))
    {
        return Ok(());
    }
    let span = timed(
        ctx,
        parent,
        EventInput::interval(phase, "images.tag-check", Binding::default()),
    );
    let result = dry_run(ctx, digest);
    timed_end(ctx, span.as_deref(), &result, Data::new());
    result
}

/// A sealed attempt cannot be superseded, so the usual way out of a workflow
/// that GitHub will not start does not apply to the tagging runs.
fn refused_dispatch(e: Stop, code: &'static str) -> Stop {
    if matches!(e.code.as_str(), "workflow-rejected" | "workflow-missing") {
        Stop::new(code, e.message)
    } else {
        e
    }
}

fn dry_run(ctx: &mut Ctx, seal_sha256: String) -> Step {
    ctx.event("checking the image tagging job; it writes no tag");
    let branch = hosted::branch(ctx);
    let run = tag_run(ctx, &Slot::ImageTagCheck, &branch)
        .map_err(|e| refused_dispatch(e, "image-tag-check-failed"))?;
    if !run.succeeded() {
        stop!(
            "image-tag-check-failed",
            "dry run {} of {TAG_WORKFLOW} ended `{}`",
            run.id,
            run.conclusion.as_deref().unwrap_or("unknown")
        );
    }
    let check = ctx.j.images_tag_check.get_or_insert_default();
    check.passed_seal = Some(seal_sha256);
    ctx.save()
}

/// Progress for `release-status`; never a reason to skip a read.
fn note_tagged(ctx: &mut Ctx, seal: &Seal, missing: &[&SealedImage]) -> Step {
    ctx.j.images_tagged = seal
        .images
        .iter()
        .filter(|i| !missing.iter().any(|m| m.name == i.name))
        .map(|i| i.name.clone())
        .collect();
    ctx.save()
}

/// Dispatch `images-tag.yml` and wait for that run to end. The job writes
/// only missing tags with sealed digests, so sending it again is harmless; a
/// run of this attempt that is still going is awaited instead, and a dry run
/// that passed for this seal is not repeated.
fn tag_run(ctx: &mut Ctx, s: &Slot, git_ref: &str) -> Step<RunInfo> {
    let known = hosted::matching(ctx, s)?;
    let passed = |r: &&RunInfo| matches!(s, Slot::ImageTagCheck) && r.succeeded();
    let mut run = (known.iter().rev())
        .find(|r| !r.completed() || passed(r))
        .cloned();
    if run.is_none() {
        if ctx
            .w
            .forge
            .workflow_revision(TAG_WORKFLOW, git_ref)?
            .is_none()
        {
            stop!(
                "workflow-missing",
                "{TAG_WORKFLOW} does not exist at {git_ref}"
            );
        }
        let (key, now) = (hosted::key(ctx, s), ctx.w.clock.now());
        *hosted::slot(ctx, s) = crate::release::journal::Dispatch {
            key,
            pending_since: Some(now),
            ..Default::default()
        };
        ctx.save()?;
        match ctx
            .w
            .forge
            .dispatch(TAG_WORKFLOW, git_ref, &hosted::inputs(ctx, s))
        {
            Ok(()) => hosted::slot(ctx, s).acked = true,
            // Uncertain delivery: visibility decides.
            Err(e) if e.code == "network" => ctx.store.log(
                "tag",
                &format!("uncertain dispatch of {TAG_WORKFLOW}: {}", e.message),
            ),
            Err(e) => return Err(e),
        }
        let sent = ctx.w.clock.now();
        while run.is_none() {
            run = hosted::matching(ctx, s)?
                .into_iter()
                .find(|r| !known.iter().any(|k| k.id == r.id));
            if run.is_some() {
                break;
            }
            if (ctx.w.clock.now() - sent).num_seconds() > hosted::VISIBILITY_SECONDS {
                stop!(
                    "dispatch-uncertain",
                    "no {TAG_WORKFLOW} run became visible within {} s",
                    hosted::VISIBILITY_SECONDS
                );
            }
            ctx.w.interrupted()?;
            hosted::controller_wait(ctx, 5, "dispatch-visibility");
        }
    }
    let mut run = run.expect("a run was found");
    let d = hosted::slot(ctx, s);
    d.run_id = Some(run.id);
    d.acked = true;
    ctx.save()?;
    ctx.event(&format!("waiting for images-tag run {}", run.id));
    let started = ctx.w.clock.now();
    while !run.completed() {
        if (ctx.w.clock.now() - started).num_minutes() > TAG_LIMIT_MINUTES {
            stop!(
                "timeout",
                "images-tag run {} is unfinished after {TAG_LIMIT_MINUTES} min; it is kept",
                run.id
            );
        }
        ctx.w.interrupted()?;
        hosted::controller_wait(ctx, ctx.w.poll_seconds.min(10), "hosted-poll");
        run = ctx.w.forge.run(run.id)?;
    }
    Ok(run)
}

/// Anonymous proof that each version tag serves the sealed index, and that
/// the index carries this release's build provenance.
pub(super) fn verify(ctx: &mut Ctx, parent: Option<&str>, seal: &Seal) -> Step {
    if seal.images.is_empty() || !ctx.j.publishes_images() {
        return Ok(());
    }
    for i in &seal.images {
        let span = timed(
            ctx,
            parent,
            EventInput::interval("verify", "images.verify", Binding::default())
                .datum("image", i.name.clone())
                .datum("anonymous", true),
        );
        let result = verify_one(ctx, i);
        timed_end(ctx, span.as_deref(), &result, Data::new());
        result?;
    }
    Ok(())
}

fn verify_one(ctx: &Ctx, i: &SealedImage) -> Step {
    let reference = format!("{}:{}", i.repository, ctx.j.version);
    let unavailable = |e: Stop| {
        if e.code == "network" {
            Stop::new("verify-unavailable", format!("{reference}: {}", e.message))
        } else {
            e
        }
    };
    let found = read_public(ctx, &i.repository, &ctx.j.version).map_err(unavailable)?;
    match found {
        Some(d) if d == i.index => {}
        Some(other) => stop!(
            "verify-mismatch",
            "public {reference} is {other}, but the sealed image is {}",
            i.index
        ),
        None => stop!(
            "verify-unavailable",
            "{reference} is missing or private for an anonymous reader"
        ),
    }
    verify_provenance(ctx, &i.repository, &i.index).map_err(|e| {
        if e.code == "image-evidence-invalid" {
            // Already public: there is no attempt left to correct.
            Stop::new("verify-mismatch", format!("{reference}: {}", e.message))
        } else {
            unavailable(e)
        }
    })
}

/// The additive `images` timing line: when the run was created and ended, as
/// GitHub reports it. Its jobs are not imported: they would add required
/// events to a requirement set that has no images.
fn record_run_timing(ctx: &Ctx, run: &RunInfo) {
    let seen = hosted::history_events(ctx, "images.run").iter().any(|e| {
        e.input.binding.run_id == Some(run.id) && e.input.binding.run_attempt == Some(run.attempt)
    });
    if seen {
        return;
    }
    let edge = |edge, at| {
        let mut e = EventInput::interval(
            "hosted",
            "images.run",
            Binding {
                run_id: Some(run.id),
                run_attempt: Some(run.attempt),
                job_role: Some(hosted::IMAGES.into()),
                ..Default::default()
            },
        )
        .with_stamp(Stamp::api(Some(at), Some(format!("run:{}", run.id))));
        e.edge = edge;
        e.span_id = Some(format!("images-run:{}:{}", run.id, run.attempt));
        e
    };
    ctx.timing_event(edge(Edge::Begin, run.created));
    ctx.timing_event(
        edge(Edge::End, run.updated).with_outcome(if run.succeeded() {
            Outcome::Succeeded
        } else {
            Outcome::Failed
        }),
    );
}
