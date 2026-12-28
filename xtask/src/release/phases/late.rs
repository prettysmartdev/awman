//! `make release-image`: an image that a published release left out
//! (`WITHOUT_IMAGES`) follows it. One `images.yml` run at the release's Git
//! tag builds, tests and pushes that image by digest; its verified digest is
//! written once to `late-image-<name>.json` on the release-state branch; then
//! `images-tag.yml` gives it the version tag.
//!
//! The seal cannot change any more. It decides which names may come late, and
//! the attestation of `images.yml` for the release commit decides which bytes.
//!
//! There is no journal: the runs are found by their key, the file is the
//! record, and the public tag is the result. After any stop the same command
//! continues from what exists.

use super::images::{self, Expected, Reader};
use crate::release::error::{stop, Step, Stop};
use crate::release::evidence::{late_image_file, tag_seal, LateImage, Seal};
use crate::release::forge::{Claim, RefWrite, RunInfo};
use crate::release::plan::ImagePlan;
use crate::release::run::parse_claim;
use crate::release::util::{sha256, valid_version};
use crate::release::world::World;
use std::collections::BTreeMap;
use std::path::Path;

const BUILD_LIMIT_MINUTES: i64 = 150;
const TAG_LIMIT_MINUTES: i64 = 30;
/// A finished build is used again only while it is recent: the clean-up
/// removes untagged digests after some weeks.
const REUSE_DAYS: i64 = 7;
const WRITES: u32 = 3;

pub(in crate::release) struct Request<'a> {
    pub version: &'a str,
    pub image: &'a str,
    /// The only repository this may run against; `None` in the fault world.
    pub canonical_repo: Option<&'a str>,
    /// Where the downloaded record is kept.
    pub state_root: &'a Path,
}

pub(in crate::release) fn run(w: &World, req: &Request) -> Step {
    follow(w, req).map_err(|mut e| {
        // Shared stops name `make release`, which has nothing left to do.
        let action = (e.remedy.split("make release").next().unwrap_or_default())
            .trim_end_matches("run ")
            .trim_end_matches([' ', ',', ';'])
            .trim_end_matches(" then")
            .trim_end_matches([' ', ',', ';']);
        let again = images::late_command(req.version, req.image);
        e.remedy = if matches!(&*e.code, "usage" | "late-image-refused") {
            action.to_string()
        } else {
            format!("{action}; continue with: {again}")
        };
        e
    })
}

/// A published release that left this image out, as its Git tag proves it.
struct Release {
    claim: Claim,
    seal: Seal,
    image: ImagePlan,
}

fn refused<T>(why: impl Into<String>) -> Step<T> {
    Err(Stop::new("late-image-refused", why))
}

fn release(w: &World, req: &Request) -> Step<Release> {
    let version = req.version;
    let Some(claim) = w.forge.read_claim(version)? else {
        return refused(format!("{version} has no release-state branch"));
    };
    let doc = parse_claim(&claim)?;
    let Some(bytes) = claim.files.get("seal.json") else {
        return refused(format!("{version} is not sealed; finish it first"));
    };
    let seal: Seal = serde_json::from_slice(bytes)
        .map_err(|e| Stop::new("state-corrupt", format!("seal.json: {e}")))?;
    let tagged = w.forge.tag(version)?.is_some_and(|t| {
        t.annotated && t.commit == seal.commit && tag_seal(&t.message) == Some(sha256(bytes))
    });
    if doc.mode != "production" || seal.version != version || !tagged {
        return refused(format!("the Git tag {version} does not carry this seal"));
    }
    let public = (w.forge.releases()?.iter())
        .any(|r| r.id == seal.release_id && r.tag == version && !r.draft);
    if !public {
        return refused(format!("{version} is not published yet; finish it first"));
    }
    let Some(left_out) = seal.images_left_out.iter().find(|l| l.name == req.image) else {
        let names: Vec<&str> = (seal.images_left_out.iter())
            .map(|l| l.name.as_str())
            .collect();
        return refused(format!(
            "{version} did not leave out {}; it left out: {}",
            req.image,
            if names.is_empty() {
                "nothing".into()
            } else {
                names.join(", ")
            }
        ));
    };
    let plan = crate::release::legacy::plan(
        &claim.files["plan.json"],
        doc.schema,
        &doc.plan_sha256,
        &doc.policy_sha256,
    )?;
    let image = (plan.images.into_iter())
        .find(|i| i.name == left_out.name && i.repository == left_out.repository)
        .ok_or_else(|| Stop::new("state-corrupt", "the plan does not hold the left-out image"))?;
    Ok(Release { claim, seal, image })
}

fn follow(w: &World, req: &Request) -> Step {
    let version = req.version;
    if !valid_version(version) {
        stop!("usage", "VERSION must be vX.Y.Z");
    }
    let repo = w.forge.repo()?;
    if (req.canonical_repo).is_some_and(|c| c != repo.full_name)
        || w.source.origin_repo()? != repo.full_name
    {
        stop!("wrong-repo", "origin is {}", repo.full_name);
    }
    if !repo.can_push {
        stop!("gh-auth", "this gh login cannot push to {}", repo.full_name);
    }
    let reader = Reader {
        w,
        wait: &|seconds, _| w.clock.sleep(seconds),
    };
    let release = release(w, req)?;
    let (image, commit) = (&release.image, &release.seal.commit);
    let late = match recorded(&release.claim, &release)? {
        Some(late) => late,
        None => {
            // A tag without the file was not written by this command.
            if let Some(d) = reader.public(&image.repository, version)? {
                stop!(
                    "image-tag-foreign",
                    "{}:{version} is already {d}, but no late image is recorded",
                    image.repository
                );
            }
            let late = build(w, req, &release, &reader)?;
            record(w, &release, &late)?;
            late
        }
    };
    let reference = format!("{}:{version}", image.repository);
    let tagged = |found: Option<String>| -> Step<bool> {
        match found {
            Some(d) if d == late.index => Ok(true),
            Some(d) => Err(Stop::new(
                "image-tag-foreign",
                format!("{reference} is {d}, not the recorded {}", late.index),
            )),
            None => Ok(false),
        }
    };
    if !tagged(reader.public(&image.repository, version)?)? {
        let mut i = inputs(&release, version);
        i.insert("late_image".into(), late.name.clone());
        let run = hosted_run(
            w,
            version,
            commit,
            images::TAG_WORKFLOW,
            &i,
            TAG_LIMIT_MINUTES,
            |_| false,
        )?;
        let mut done = false;
        for tries in 0..3 {
            done = tagged(reader.public(&image.repository, version)?)?;
            if done || !run.succeeded() || tries == 2 {
                break;
            }
            w.clock.sleep(10);
        }
        if !done {
            stop!(
                "late-image-tag-failed",
                "images-tag run {} ended `{}` and {reference} is missing or private",
                run.id,
                run.conclusion.as_deref().unwrap_or("unknown")
            );
        }
    }
    reader.provenance(&image.repository, &late.index, commit)?;
    println!(
        "release: {reference} is {} ({}), built from {} after the release",
        late.index,
        late.agent_version.as_deref().unwrap_or("no agent"),
        &commit[..12]
    );
    Ok(())
}

/// The late image that the state branch already records, if any.
fn recorded(claim: &Claim, r: &Release) -> Step<Option<LateImage>> {
    let file = late_image_file(&r.image.name);
    let Some(bytes) = claim.files.get(&file) else {
        return Ok(None);
    };
    let late: LateImage = serde_json::from_slice(bytes)
        .map_err(|e| Stop::new("state-corrupt", format!("{file}: {e}")))?;
    if late.schema != 1
        || late.name != r.image.name
        || late.repository != r.image.repository
        || late.version != r.seal.version
        || late.commit != r.seal.commit
        || !images::is_digest(&late.index)
    {
        stop!("state-corrupt", "{file} is for another image or release");
    }
    Ok(Some(late))
}

fn key(r: &Release) -> String {
    // The seal, not the commit alone: it is what left the image out.
    format!("late-{}-{}", r.image.name, &r.seal.digest()[..12])
}

fn inputs(r: &Release, version: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("version".to_string(), version.to_string()),
        ("commit".to_string(), r.seal.commit.clone()),
        ("key".to_string(), key(r)),
    ])
}

fn build(w: &World, req: &Request, r: &Release, reader: &Reader) -> Step<LateImage> {
    let (version, commit) = (req.version, &r.seal.commit);
    let mut i = inputs(r, version);
    i.insert("mode".into(), "release".into());
    i.insert("image".into(), r.image.name.clone());
    let now = w.clock.now();
    let recent = |run: &RunInfo| run.succeeded() && (now - run.updated).num_days() < REUSE_DAYS;
    let run = hosted_run(
        w,
        version,
        commit,
        images::WORKFLOW,
        &i,
        BUILD_LIMIT_MINUTES,
        recent,
    )?;
    let artifacts = w.forge.artifacts(run.id)?;
    if !run.succeeded() {
        let jobs = w.forge.jobs(run.id)?;
        let why = images::failure(&run, &jobs, &artifacts, &r.image.name);
        stop!(
            "late-image-build-failed",
            "{}: {}",
            r.image.name,
            why.unwrap_or_else(|| format!(
                "images run {} ended `{}`",
                run.id,
                run.conclusion.as_deref().unwrap_or("unknown")
            ))
        );
    }
    let expected = Expected {
        commit,
        version,
        mode: "release",
    };
    let file = (req.state_root)
        .join("late-images")
        .join(version)
        .join(&r.image.name)
        .join("image.json");
    crate::release::util::private_dir(&req.state_root.join("late-images"))?;
    let record = reader.record(&expected, &run, &artifacts, &r.image, &file)?;
    Ok(LateImage {
        schema: 1,
        name: r.image.name.clone(),
        repository: record.repository,
        version: version.into(),
        commit: commit.clone(),
        index: record.index,
        platforms: record.platforms,
        agent: record.agent,
        agent_version: record.agent_version,
        run_id: run.id,
    })
}

/// Write the late image once. The branch only moves by fast-forward from the
/// commit that was read, so of two writers one sees the other's file.
fn record(w: &World, r: &Release, late: &LateImage) -> Step {
    let mut bytes = serde_json::to_vec_pretty(late).map_err(anyhow::Error::from)?;
    bytes.push(b'\n');
    let mut claim = r.claim.clone();
    for _ in 0..WRITES {
        if let Some(earlier) = recorded(&claim, r)? {
            if earlier.index == late.index {
                return Ok(());
            }
            return refused(format!(
                "{} was recorded meanwhile as {}; {} is not used. Run the command again to tag the recorded one",
                late.name, earlier.index, late.index
            ));
        }
        if claim.files.get("seal.json") != r.claim.files.get("seal.json") {
            stop!("seal-mismatch", "the seal on the state branch changed");
        }
        let mut files = claim.files.clone();
        files.insert(late_image_file(&late.name), bytes.clone());
        let message = format!("awman release {} late image {}", late.version, late.name);
        match (w.forge).write_claim(&late.version, Some(&claim.oid), &files, &message)? {
            RefWrite::Done(_) => return Ok(()),
            RefWrite::Rejected(_) => {
                claim = (w.forge.read_claim(&late.version)?)
                    .ok_or_else(|| Stop::new("state-foreign", "the state branch disappeared"))?;
            }
        }
    }
    stop!(
        "state-foreign",
        "the state branch of {} keeps moving",
        late.version
    )
}

/// `record` for a writer that read the state branch as `claim`.
#[cfg(test)]
pub(super) fn record_for_test(w: &World, claim: Claim, late: &LateImage) -> Step {
    let seal: Seal = serde_json::from_slice(&claim.files["seal.json"]).expect("seal");
    let image = ImagePlan {
        name: late.name.clone(),
        repository: late.repository.clone(),
        platforms: vec![],
        agent: late.agent.clone(),
    };
    record(w, &Release { claim, seal, image }, late)
}

/// Find the unfinished run of this key, or one that `reusable` accepts, or
/// dispatch a new one at the Git tag, and wait for its end.
fn hosted_run(
    w: &World,
    git_tag: &str,
    commit: &str,
    workflow: &str,
    inputs: &BTreeMap<String, String>,
    limit_minutes: i64,
    reusable: impl Fn(&RunInfo) -> bool,
) -> Step<RunInfo> {
    let key = &inputs["key"];
    let matching = || -> Step<Vec<RunInfo>> {
        let mut runs = w.forge.runs(workflow, commit)?;
        runs.retain(|r| r.title.split_whitespace().any(|t| t == key));
        runs.sort_by_key(|r| r.id);
        Ok(runs)
    };
    let known = matching()?;
    let mut run = (known.iter().rev())
        .find(|r| !r.completed() || reusable(r))
        .cloned();
    if run.is_none() {
        match w.forge.dispatch(workflow, git_tag, inputs) {
            Ok(()) => {}
            // Uncertain delivery: visibility decides.
            Err(e) if e.code == "network" => println!("release: {workflow}: {}", e.message),
            Err(e) => return Err(e),
        }
        let sent = w.clock.now();
        while run.is_none() {
            run = matching()?
                .into_iter()
                .find(|r| !known.iter().any(|k| k.id == r.id));
            if run.is_some() {
                break;
            }
            if (w.clock.now() - sent).num_seconds() > super::hosted::VISIBILITY_SECONDS {
                stop!("dispatch-uncertain", "no {workflow} run became visible");
            }
            w.interrupted()?;
            w.clock.sleep(5);
        }
    }
    let mut run = run.expect("a run was found");
    println!("release: waiting for {workflow} run {}", run.id);
    let started = w.clock.now();
    while !run.completed() {
        if (w.clock.now() - started).num_minutes() > limit_minutes {
            stop!(
                "timeout",
                "{workflow} run {} is unfinished after {limit_minutes} min; it is kept",
                run.id
            );
        }
        w.interrupted()?;
        w.clock.sleep(w.poll_seconds);
        run = w.forge.run(run.id)?;
    }
    Ok(run)
}
