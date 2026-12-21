//! `make release-abandon VERSION=…`: delete this attempt's own draft, claim
//! and private state. Refused once the version tag exists; never deletes a
//! draft, branch or tag it cannot prove it owns.

use super::error::{Step, Stop};
use super::evidence::draft_marker;
use super::journal::Store;
use super::run::claim_key;
use super::world::World;
use std::path::Path;

pub fn abandon(w: &World, dir: &Path, version: &str, mode: &str) -> Step {
    let store = Store::open(dir)?;
    let remote = super::run::retained_claim(w, &store, version, mode)?;
    if remote
        .as_ref()
        .is_some_and(|(_, d)| d.schema == 1 && d.seal_sha256.is_some())
    {
        return Err(super::legacy::read_only());
    }
    let Some(j) = store.load()? else {
        super::legacy::ownership(&store)?;
        if remote.as_ref().is_some_and(|(_, d)| d.schema == 1) {
            return Err(Stop::new(
                "legacy-unsealed",
                "lost local journal, retain the original claim",
            ));
        }
        return Err(Stop::new(
            "usage",
            format!("no local release attempt in {}", dir.display()),
        ));
    };
    let root = super::journal::StateRoot::new(dir.parent().expect("release root").into())?;
    if j.version != version
        || j.mode() != mode
        || j.repository_id != w.forge.repo()?.id
        || j.owner != root.owner_id()?
        || remote.as_ref().is_some_and(|(_, d)| {
            d.owner.id != j.owner
                || d.operation != j.operation
                || d.schema != j.schema
                || d.linux_host != j.linux_host
        })
        || (remote.is_none() && j.claim_oid.is_some())
        || store.path("superseding.json").exists()
    {
        return Err(Stop::new(
            "state-foreign",
            "cannot abandon an unproven, superseding or foreign attempt",
        ));
    }
    if j.schema == 1 {
        super::legacy::guard(w, &store, &j, true)?;
        if let Some((c, _)) = &remote {
            super::legacy::compare_selection(&store, c)?;
        }
        super::run::supersede(w, &store, &root, &j, remote.as_ref().map(|(c, _)| c))?;
    } else {
        super::legacy::ownership(&store)?;
        super::run::check_retained_evidence(&store, &j)?;
        if j.release.tag || j.release.published || w.forge.tag(&j.tag_name())?.is_some() {
            return Err(Stop::new(
                "supersede-refused",
                format!("{} is tagged and cannot be abandoned", j.version),
            ));
        }
        super::native::cleanup_attempt(w, &store, &j)?;
        super::preflight::runner::reconcile_all(w, &store.path("preflight"))?;
        let marker = draft_marker(&j.operation);
        for r in w.forge.releases()? {
            if r.draft && r.body.contains(&marker) {
                w.forge.delete_release(r.id)?;
            }
        }
    }
    if let Some((claim, _)) = remote {
        let key = claim_key(&j.version, j.mode(), &j.owner);
        if w.forge.read_claim(&key)?.as_ref() != Some(&claim) {
            return Err(Stop::new(
                "state-foreign",
                "claim changed while abandoning the attempt",
            ));
        }
        w.forge.delete_claim(&key)?;
    }
    if j.rehearsal && w.forge.get_ref(&j.push_ref)?.as_deref() == Some(j.commit.as_str()) {
        w.forge.delete_branch(&j.push_ref)?;
    }
    w.source.remove_checkout(&store.path("src"));
    drop(store);
    std::fs::remove_dir_all(dir)
        .map_err(|e| Stop::new("state-corrupt", format!("{}: {e}", dir.display())))?;
    println!(
        "abandoned {} (commit {} kept; release branch untouched)",
        j.version,
        &j.commit[..12]
    );
    Ok(())
}
