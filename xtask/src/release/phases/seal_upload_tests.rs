//! Lost-response and timeout recovery of release-asset uploads through the
//! production driver against the fault world. A transport stop leaves the
//! remote outcome unknown; the next pass reads the owned draft back and
//! adopts an asset only by name, size and digest. Only an owned incomplete
//! stub is replaced; anything else that conflicts blocks, and sealed or
//! published bytes are never repaired. One world per test keeps each within
//! the component budget.

use super::timing_tests::{of_file, substeps, Release, VERSION};
use crate::release::forge::AssetInfo;
use crate::release::forge_dir::Store;

/// Stop with the second upload's response lost; return the lost file's
/// name and the number of world calls so far.
fn lose_second_upload(r: &Release) -> (String, usize) {
    r.fault("upload_asset", 2, "error-after-commit");
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "network", "{}", e.message);
    let s = r.dir.load();
    let uploads: Vec<&String> = s
        .calls
        .iter()
        .filter(|c| c.starts_with("upload "))
        .collect();
    assert_eq!(uploads.len(), 2);
    (uploads[1]["upload ".len()..].to_string(), s.calls.len())
}

fn draft_asset<'a>(s: &'a mut Store, name: &str) -> &'a mut AssetInfo {
    s.releases
        .iter_mut()
        .flat_map(|r| r.assets.iter_mut())
        .find(|a| a.name == name)
        .unwrap()
}

/// Calls made since `from` that write release assets.
fn asset_writes(r: &Release, from: usize) -> Vec<String> {
    r.dir.load().calls[from..]
        .iter()
        .filter(|c| c.starts_with("upload ") || c.starts_with("delete-asset "))
        .cloned()
        .collect()
}

/// Asset writes since `from` that upload `name`, plus every deletion.
fn writes_of(r: &Release, from: usize, name: &str) -> Vec<String> {
    asset_writes(r, from)
        .into_iter()
        .filter(|c| c.starts_with("delete-asset ") || *c == format!("upload {name}"))
        .collect()
}

/// A completed asset that differs from the verified file blocks the seal,
/// again on the next invocation, without any asset write.
fn conflicting_lost_upload_blocks(id: &str, tamper: impl FnOnce(&Release, &str)) {
    let r = Release::new(id);
    let (lost, before) = lose_second_upload(&r);
    tamper(&r, &lost);
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, "upload-conflict", "{}", e.message);
    assert!(e.message.contains(&lost), "{}", e.message);
    assert_eq!(asset_writes(&r, before), Vec::<String>::new());
    // A conflict is never rerun into a pass.
    assert_eq!(r.resume().unwrap_err().code, "upload-conflict");
    assert_eq!(asset_writes(&r, before), Vec::<String>::new());
    assert!(r.dir.load().tags.is_empty(), "{VERSION} was tagged");
}

#[test]
fn a_lost_upload_of_another_size_blocks_without_writes() {
    conflicting_lost_upload_blocks("release::seal::upload::conflict_size", |r, name| {
        r.dir.with(|s| draft_asset(s, name).size += 1)
    });
}

#[test]
fn a_lost_upload_with_another_digest_blocks_without_writes() {
    conflicting_lost_upload_blocks("release::seal::upload::conflict_digest", |r, name| {
        r.dir
            .with(|s| draft_asset(s, name).digest = Some("0".repeat(64)))
    });
}

#[test]
fn duplicate_asset_names_on_the_draft_block_without_writes() {
    conflicting_lost_upload_blocks("release::seal::upload::conflict_duplicate", |r, name| {
        r.dir.with(|s| {
            s.next_id += 1;
            let mut copy = draft_asset(s, name).clone();
            copy.id = s.next_id;
            let draft = s.releases.iter_mut().find(|r| r.draft).unwrap();
            draft.assets.push(copy);
        })
    });
}

#[test]
fn a_lost_upload_without_an_api_digest_and_other_bytes_blocks_after_hashing() {
    conflicting_lost_upload_blocks("release::seal::upload::no_digest_mismatch", |r, name| {
        // Same size, other bytes: only the download and hash can tell.
        let size = r.dir.with(|s| draft_asset(s, name).size) as usize;
        let other = r.dir.put_blob(&vec![b'x'; size]);
        r.dir.with(|s| {
            let a = draft_asset(s, name);
            a.digest = None;
            let id = a.id;
            s.asset_blobs.insert(id, other);
        });
    });
}

#[test]
fn a_lost_upload_without_an_api_digest_is_adopted_only_after_download_and_hash() {
    let r = Release::new("release::seal::upload::no_digest_match");
    let (lost, before) = lose_second_upload(&r);
    r.dir.with(|s| draft_asset(s, &lost).digest = None);
    r.resume().unwrap();
    assert_eq!(writes_of(&r, before, &lost), Vec::<String>::new());
    let sample = r.sample();
    let readbacks = substeps(&sample, "seal.readback");
    let lost_readbacks = of_file(&readbacks, &lost);
    assert!(!lost_readbacks.is_empty());
    assert!(lost_readbacks
        .iter()
        .all(|s| s.datum("readback_method") == Some("download-and-hash")));
    let passes = substeps(&sample, "seal.reconcile-file");
    assert_eq!(
        of_file(&passes, &lost).last().unwrap().datum("disposition"),
        Some("recovered-after-lost-response")
    );
}

#[test]
fn only_an_owned_incomplete_stub_is_replaced_and_exactly_once() {
    let r = Release::new("release::seal::upload::stub");
    r.fault("upload_asset", 2, "stub");
    assert_eq!(r.run().unwrap_err().code, "network");
    let s = r.dir.load();
    let stub = s
        .releases
        .iter()
        .flat_map(|r| &r.assets)
        .find(|a| a.state != "uploaded")
        .unwrap()
        .clone();
    let before = s.calls.len();
    r.resume().unwrap();
    assert_eq!(
        writes_of(&r, before, &stub.name),
        [
            format!("delete-asset {}", stub.id),
            format!("upload {}", stub.name)
        ]
    );
    // The published release holds one complete asset of that name.
    let s = r.dir.load();
    let published = s.releases.iter().find(|r| !r.draft).unwrap();
    let named: Vec<_> = published
        .assets
        .iter()
        .filter(|a| a.name == stub.name)
        .collect();
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].state, "uploaded");
    assert_ne!(named[0].id, stub.id);
}

#[test]
fn a_foreign_draft_for_the_tag_is_never_written() {
    let r = Release::new("release::seal::upload::foreign_draft");
    let (_, before) = lose_second_upload(&r);
    r.dir.with(|s| {
        s.next_id += 1;
        let mut foreign = s.releases.iter().find(|r| r.draft).unwrap().clone();
        foreign.id = s.next_id;
        foreign.body = "someone else's draft".into();
        foreign.assets.clear();
        s.releases.push(foreign);
    });
    assert_eq!(r.resume().unwrap_err().code, "draft-foreign");
    assert_eq!(asset_writes(&r, before), Vec::<String>::new());
}

#[test]
fn a_draft_published_before_the_seal_is_never_repaired() {
    let r = Release::new("release::seal::upload::published_draft");
    let (_, before) = lose_second_upload(&r);
    r.dir
        .with(|s| s.releases.iter_mut().for_each(|r| r.draft = false));
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, "draft-foreign", "{}", e.message);
    assert!(e.message.contains("published"), "{}", e.message);
    assert_eq!(asset_writes(&r, before), Vec::<String>::new());
}

/// Seal, then re-enter the seal phase as if the driver stopped between
/// freezing and finishing it, with the draft changed meanwhile.
fn reentered_seal_refuses_repair(id: &str, tamper: impl FnOnce(&mut Store, &str)) {
    let r = Release::new(id);
    r.fault("checkpoint:confirm", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    let journal = r.state("state.json");
    let mut j: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    assert!(j["release"]["seal_sha256"].is_string(), "not sealed");
    j["phases"]["seal"]["status"] = "pending".into();
    std::fs::write(&journal, serde_json::to_vec_pretty(&j).unwrap()).unwrap();
    let name = r.dir.load().releases[0].assets[0].name.clone();
    r.dir.with(|s| tamper(s, &name));
    let before = r.dir.load().calls.len();
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, "seal-mismatch", "{}", e.message);
    assert!(e.message.contains("never repaired"), "{}", e.message);
    assert_eq!(asset_writes(&r, before), Vec::<String>::new());
    assert!(r.dir.load().tags.is_empty(), "{VERSION} was tagged");
}

#[test]
fn an_incomplete_asset_on_a_sealed_draft_is_never_replaced() {
    reentered_seal_refuses_repair("release::seal::upload::sealed_stub", |s, name| {
        draft_asset(s, name).state = "starter".into()
    });
}

#[test]
fn a_missing_asset_on_a_sealed_draft_is_never_uploaded_again() {
    reentered_seal_refuses_repair("release::seal::upload::sealed_missing", |s, name| {
        s.releases
            .iter_mut()
            .for_each(|r| r.assets.retain(|a| a.name != name))
    });
}

/// A lost upload whose next listing reports a state that is not a known
/// incomplete upload blocks on every resume: the asset may be complete, so
/// it is never deleted and nothing is uploaded over it.
fn unknown_state_blocks(id: &str, state: &str, digest: Option<String>) {
    let r = Release::new(id);
    let (lost, before) = lose_second_upload(&r);
    r.dir.with(|s| {
        let a = draft_asset(s, &lost);
        a.state = state.into();
        if digest.is_some() {
            a.digest = digest.clone();
        }
    });
    for _ in 0..2 {
        let e = r.resume().unwrap_err();
        assert_eq!(e.code, "upload-conflict", "{}", e.message);
        assert!(e.message.contains(&lost), "{}", e.message);
        assert!(e.message.contains("never deleted"), "{}", e.message);
    }
    assert_eq!(asset_writes(&r, before), Vec::<String>::new());
    assert!(r.dir.load().tags.is_empty(), "{VERSION} was tagged");
}

#[test]
fn a_missing_asset_state_never_authorises_deletion() {
    // The production parser reads an absent or non-string state as "".
    unknown_state_blocks(
        "release::seal::upload::missing_state",
        "",
        Some("0".repeat(64)),
    );
}

#[test]
fn an_unknown_asset_state_never_authorises_deletion() {
    unknown_state_blocks("release::seal::upload::unknown_state", "processing", None);
}
