//! The release that is published and verified is authenticated by its ID,
//! its tag and this attempt's ownership marker, and its public inventory must
//! equal the seal exactly. Driven through the production driver against the
//! fault world; a mismatch stops `seal-mismatch` without changing the release
//! and without writing a receipt. One world per test keeps each within the
//! component budget.

use super::timing_tests::{Release, VERSION};
use crate::release::forge::AssetInfo;
use crate::release::forge_dir::Store;

const OTHER: &str = "v9.99.99";

/// Move the owned release (and its asset URLs) to another tag whose Git tag
/// names another commit, keeping the release and asset IDs. The expected
/// `VERSION` tag is left intact.
fn retag(s: &mut Store) {
    let r = &mut s.releases[0];
    r.tag = OTHER.into();
    for a in &mut r.assets {
        a.url = a
            .url
            .replace(&format!("/{VERSION}/"), &format!("/{OTHER}/"));
    }
    if let Some(t) = s.tags.get(VERSION).cloned() {
        let mut other = t;
        other.commit = "3".repeat(40);
        s.tags.insert(OTHER.into(), other);
    }
}

fn calls_since(r: &Release, from: usize, prefix: &str) -> Vec<String> {
    r.dir.load().calls[from..]
        .iter()
        .filter(|c| c.starts_with(prefix))
        .cloned()
        .collect()
}

#[test]
fn a_draft_moved_to_another_tag_is_never_published() {
    let r = Release::new("release::publish::retag_before_publish");
    r.fault("checkpoint:publish", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    assert!(r.dir.load().tags.contains_key(VERSION), "not tagged yet");
    r.dir.with(retag);
    let before = r.dir.load().calls.len();
    for _ in 0..2 {
        let e = r.resume().unwrap_err();
        assert_eq!(e.code, "seal-mismatch", "{}", e.message);
        assert!(e.message.contains(OTHER), "{}", e.message);
    }
    assert_eq!(calls_since(&r, before, "publish "), Vec::<String>::new());
    assert!(
        r.dir.load().releases[0].draft,
        "the retagged draft was published"
    );
    assert!(!r.state("evidence/receipt.json").exists());
}

#[test]
fn a_published_release_moved_to_another_tag_is_never_verified() {
    let r = Release::new("release::publish::retag_before_verify");
    r.fault("checkpoint:verify", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    assert!(!r.dir.load().releases[0].draft, "not published yet");
    r.dir.with(retag);
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, "seal-mismatch", "{}", e.message);
    assert!(e.message.contains(OTHER), "{}", e.message);
    assert!(
        !r.state("evidence/receipt.json").exists(),
        "a receipt was written"
    );
}

#[test]
fn a_release_without_the_ownership_marker_is_never_published() {
    let r = Release::new("release::publish::marker_before_publish");
    r.fault("checkpoint:publish", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    r.dir.with(|s| s.releases[0].body = "edited notes".into());
    let before = r.dir.load().calls.len();
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, "seal-mismatch", "{}", e.message);
    assert_eq!(calls_since(&r, before, "publish "), Vec::<String>::new());
}

/// Publish, stop before the first verification, change the public release,
/// then resume: verification refuses without a receipt or any asset write.
fn published_inventory_change_is_refused(id: &str, tamper: impl FnOnce(&mut Store)) {
    let r = Release::new(id);
    r.fault("checkpoint:verify", 1, "error");
    assert_eq!(r.run().unwrap_err().code, "network");
    assert!(!r.dir.load().releases[0].draft, "not published yet");
    r.dir.with(tamper);
    let before = r.dir.load().calls.len();
    let e = r.resume().unwrap_err();
    assert_eq!(e.code, "seal-mismatch", "{}", e.message);
    assert!(
        !r.state("evidence/receipt.json").exists(),
        "a receipt was written"
    );
    let writes: Vec<String> = r.dir.load().calls[before..]
        .iter()
        .filter(|c| c.starts_with("upload ") || c.starts_with("delete-asset "))
        .cloned()
        .collect();
    assert_eq!(writes, Vec::<String>::new());
}

fn extra(s: &mut Store, name: Option<&str>) -> AssetInfo {
    s.next_id += 1;
    let mut copy = s.releases[0].assets[0].clone();
    copy.id = s.next_id;
    if let Some(n) = name {
        copy.name = n.into();
        copy.url = format!("https://example.invalid/{n}");
    }
    copy
}

#[test]
fn an_extra_public_asset_fails_verification() {
    published_inventory_change_is_refused("release::publish::extra_asset", |s| {
        let a = extra(s, Some("unverified.tar.gz"));
        s.releases[0].assets.push(a);
    });
}

#[test]
fn a_duplicate_public_asset_name_fails_verification() {
    published_inventory_change_is_refused("release::publish::duplicate_asset", |s| {
        let a = extra(s, None);
        s.releases[0].assets.push(a);
    });
}

#[test]
fn a_renamed_public_asset_fails_verification() {
    published_inventory_change_is_refused("release::publish::renamed_asset", |s| {
        s.releases[0].assets[0].name = "renamed.tar.gz".into();
    });
}

#[test]
fn an_incomplete_public_asset_fails_verification() {
    published_inventory_change_is_refused("release::publish::incomplete_asset", |s| {
        s.releases[0].assets[0].state = "starter".into();
    });
}
