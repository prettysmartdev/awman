//! Readiness cache (WI 0140 §2.5). Only cheap environment-readiness exercises
//! are reusable, each bound to an exact identity key and a short freshness
//! bound. A hit is `How::ExercisedCached`; it is never native/SBX evidence:
//! nothing outside `preflight/` reads this file, and no conversion from a
//! `CheckRecord` to an exact-asset record exists.
use super::record::{CheckOutcome, CheckRecord, Cleanup, HostRef, How};
use crate::release::{
    error::Step,
    util::{read_json, sha256, write_json},
};
use awman_time::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const CACHE_SCHEMA: u32 = 1;

/// Freshness bound and what a hit does not prove, per reusable check.
/// Every check not listed here (identity, login, tools, service status, free
/// space, GitHub, source, OCI export) is never cached.
pub fn policy(check: &str) -> Option<(u64, &'static str)> {
    match check {
        "mac.apple.lifecycle" => Some((
            30 * 60,
            "that the Apple container service is still running now (its inspect row stays live) or the candidate's session",
        )),
        "linux.kvm.access" => Some((
            60 * 60,
            "that a VM boots, or that the host has not changed since this boot ID",
        )),
        "mac.sbx.kit-build" | "linux.sbx.kit-build" => Some((
            30 * 60,
            "that the candidate's kit builds, or that the kit builder store is still writable now",
        )),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheKey {
    pub check: String,
    pub host: HostRef,
    pub endpoint: Option<String>,
    pub cli_version: Option<String>,
    pub cli_sha256: Option<String>,
    pub driver_fingerprint: Option<String>,
    pub selection_sha256: String,
    pub capabilities: Vec<String>,
    pub service_identity: Option<String>,
}
impl CacheKey {
    pub fn sha256(&self) -> String {
        sha256(&serde_json::to_vec(self).expect("cache key serializes"))
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub key_sha256: String,
    pub key: CacheKey,
    pub observed: DateTime<Utc>,
    pub ttl_seconds: u64,
    pub record_sha256: String,
    pub does_not_prove: String,
}
impl CacheEntry {
    pub fn expires(&self) -> DateTime<Utc> {
        i64::try_from(self.ttl_seconds)
            .ok()
            .and_then(Duration::try_seconds)
            .and_then(|ttl| self.observed.checked_add_signed(ttl))
            .unwrap_or(self.observed) // Corrupt expiry is already expired, never a panic.
    }
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CacheFile {
    schema: u32,
    entries: Vec<CacheEntry>,
}
/// An unreadable or foreign file is an empty cache, never a hit.
fn load(path: &Path) -> CacheFile {
    read_json::<CacheFile>(path)
        .ok()
        .filter(|f| f.schema == CACHE_SCHEMA)
        .unwrap_or_default()
}
fn save(path: &Path, mut file: CacheFile) -> Step {
    file.schema = CACHE_SCHEMA;
    Ok(write_json(path, &file)?)
}

// This cache is optional: contention or an unwritable directory means a live
// exercise, never a release blocker. Invalidation that cannot take ownership
// disables reuse conservatively so a concurrent stale writer cannot revive it.
fn disabled(path: &Path) -> bool {
    path.with_extension("disabled").try_exists().unwrap_or(true)
}
fn lock(path: &Path) -> Option<std::fs::File> {
    // Verify that invalidation could persist a rename/disable marker here.
    let _writable = tempfile::tempfile_in(path.parent()?).ok()?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path.with_extension("lock")).ok()?;
    file.try_lock().ok()?;
    Some(file)
}
fn disable(path: &Path) -> Step {
    Ok(crate::release::util::write_atomic(
        &path.with_extension("disabled"),
        b"readiness reuse disabled: invalidation could not be persisted exclusively\n",
    )?)
}

/// A hit needs an exactly equal key and `now < observed + ttl`, with the
/// observation not in the future (clock skew is a miss).
pub fn lookup(path: &Path, key: &CacheKey, now: DateTime<Utc>) -> Option<CacheEntry> {
    let _lock = lock(path)?;
    if disabled(path) {
        return None;
    }
    let want = key.sha256();
    load(path)
        .entries
        .into_iter()
        .find(|e| e.key_sha256 == want && &e.key == key)
        .filter(|e| policy(&e.key.check).is_some_and(|(ttl, _)| e.ttl_seconds <= ttl))
        .filter(|e| e.observed <= now && now < e.expires())
}

/// Store a live, passed, exercised record with verified (or unneeded) cleanup.
/// Anything else is refused silently: it must never become a reusable fact.
pub fn store(
    path: &Path,
    key: &CacheKey,
    record: &CheckRecord,
    ttl: u64,
    now: DateTime<Utc>,
) -> Step {
    let Some((max, does_not_prove)) = policy(&key.check) else {
        return Ok(());
    };
    if record.outcome != CheckOutcome::Passed
        || record.how != How::Exercised
        || matches!(record.cleanup, Cleanup::Unverified { .. })
        || record.id != key.check
    {
        return Ok(());
    }
    let Some(_lock) = lock(path) else {
        return Ok(());
    };
    if disabled(path) {
        return Ok(());
    }
    let mut file = load(path);
    let key_sha256 = key.sha256();
    file.entries
        .retain(|e| e.key_sha256 != key_sha256 && e.expires() > now);
    file.entries.push(CacheEntry {
        key_sha256,
        key: key.clone(),
        observed: now,
        ttl_seconds: ttl.min(max),
        record_sha256: sha256(&serde_json::to_vec(record).expect("record serializes")),
        does_not_prove: does_not_prove.into(),
    });
    save(path, file)
}

/// Any observed failure on a host drops every cached fact for that host.
pub fn invalidate_host(path: &Path, host: &HostRef) -> Step {
    if disabled(path) {
        return Ok(());
    }
    let Some(_lock) = lock(path) else {
        return disable(path);
    };
    if !path.exists() {
        return Ok(());
    }
    let mut file = load(path);
    let before = file.entries.len();
    file.entries
        .retain(|e| !(e.key.host.role == host.role && e.key.host.destination == host.destination));
    if file.entries.len() != before && save(path, file).is_err() {
        disable(path)?;
    }
    Ok(())
}

/// The key for a reusable check, derived only from identity rows that passed
/// live in this invocation. Without the binding identity there is no key and
/// therefore no hit and no store.
pub fn key_for(
    check: &str,
    host: &HostRef,
    prior: &[CheckRecord],
    selection_sha256: &str,
    capabilities: Vec<String>,
    input: Option<&str>,
) -> Option<CacheKey> {
    policy(check)?;
    let live = |id: &str| {
        prior.iter().rev().find(|c| {
            c.id == id
                && c.outcome == CheckOutcome::Passed
                && matches!(c.how, How::Inspected | How::Exercised)
                && c.host.role == host.role
                && c.host.destination == host.destination
        })
    };
    let get = |c: &CheckRecord, k: &str| c.identity.get(k).filter(|v| !v.is_empty()).cloned();
    let base = CacheKey {
        check: check.into(),
        host: host.clone(),
        endpoint: host.destination.clone(),
        cli_version: None,
        cli_sha256: None,
        driver_fingerprint: None,
        selection_sha256: selection_sha256.into(),
        capabilities,
        service_identity: None,
    };
    match check {
        "mac.apple.lifecycle" => {
            let row = live("mac.apple.service")?;
            Some(CacheKey {
                cli_sha256: Some(get(row, "cli_sha256")?),
                cli_version: get(row, "cli_version"),
                // A version string identifies software, not a host/account or
                // service instance. Until the live probe supplies these facts,
                // repeat the exercise instead of guessing a reusable identity.
                endpoint: Some(get(row, "endpoint")?),
                service_identity: Some(format!(
                    "{}:{}:{}",
                    get(row, "host_id")?,
                    get(row, "account")?,
                    get(row, "service_identity")?
                )),
                driver_fingerprint: input.map(str::to_owned),
                ..base
            })
        }
        "linux.kvm.access" => {
            let row = live("linux.host")?;
            Some(CacheKey {
                service_identity: Some(get(row, "boot_id")?),
                driver_fingerprint: input.map(str::to_owned),
                cli_version: Some(get(row, "account")?),
                ..base
            })
        }
        "mac.sbx.kit-build" | "linux.sbx.kit-build" => {
            let row = live(if check.starts_with("mac.") {
                "mac.sbx.identity"
            } else {
                "linux.sbx.identity"
            })?;
            Some(CacheKey {
                cli_sha256: Some(get(row, "cli_sha256")?),
                cli_version: Some(get(row, "cli_version")?),
                // The diagnostic input is part of the identity: a different
                // predecessor is a different exercise.
                driver_fingerprint: Some(input?.to_owned()),
                service_identity: Some(format!(
                    "{}@{}",
                    get(row, "service_identity")
                        .or_else(|| host.account.clone())
                        .unwrap_or_else(|| "local".into()),
                    crate::sbx_validation::release::kit_build::builder::NAME
                )),
                ..base
            })
        }
        _ => None,
    }
}

/// An exact-asset/runtime failure invalidates readiness as well. It never
/// changes candidate evidence, only forces the next admission exercise live.
pub(crate) fn invalidate_runtime(path: &Path, destination: Option<&str>) {
    let host = HostRef {
        role: if destination.is_some() {
            "linux"
        } else {
            "mac"
        }
        .into(),
        destination: destination.map(str::to_owned),
        account: destination.and_then(|d| d.split_once('@').map(|(a, _)| a.into())),
    };
    let _ = invalidate_host(path, &host);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn host(dest: Option<&str>) -> HostRef {
        HostRef {
            role: if dest.is_some() { "linux" } else { "mac" }.into(),
            destination: dest.map(str::to_owned),
            account: dest.and_then(|d| d.split_once('@').map(|(u, _)| u.to_owned())),
        }
    }
    fn record(id: &str, h: &HostRef, how: How, identity: &[(&str, &str)]) -> CheckRecord {
        CheckRecord {
            schema: 1,
            id: id.into(),
            host: h.clone(),
            identity: identity
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
            how,
            deadline_seconds: 1,
            cleanup_deadline_seconds: 1,
            started: Utc::now(),
            elapsed_ms: 0,
            outcome: CheckOutcome::Passed,
            code: None,
            original_error: None,
            repair: None,
            ownership: None,
            cleanup: Cleanup::Verified,
            proves: String::new(),
            does_not_prove: String::new(),
        }
    }
    fn kit_key(
        prior: &[CheckRecord],
        h: &HostRef,
        selection: &str,
        input: &str,
    ) -> Option<CacheKey> {
        key_for(
            "linux.sbx.kit-build",
            h,
            prior,
            selection,
            vec!["sbx.linux-x64".into()],
            Some(input),
        )
    }
    #[test]
    fn software_versions_alone_do_not_identify_an_apple_host_or_account() {
        let h = host(None);
        let row = record(
            "mac.apple.service",
            &h,
            How::Inspected,
            &[
                ("cli_sha256", "aa"),
                ("cli_version", "1"),
                ("service_version", "1"),
            ],
        );
        assert!(key_for(
            "mac.apple.lifecycle",
            &h,
            &[row],
            "s",
            vec![],
            Some("image")
        )
        .is_none());
        let h = host(Some("alias"));
        let row = record("linux.host", &h, How::Inspected, &[("boot_id", "boot")]);
        assert!(key_for("linux.kvm.access", &h, &[row], "s", vec![], None).is_none());
    }
    #[test]
    fn contended_failure_invalidation_disables_reuse_even_if_a_stale_writer_finishes() {
        let s = awman_test_support::TestSandbox::named(
            "release::preflight::cache::invalidation_contention",
        );
        let path = s.root().join("readiness-cache.json");
        let h = host(Some("build@host"));
        let identity = record(
            "linux.sbx.identity",
            &h,
            How::Inspected,
            &[("cli_sha256", "aa"), ("cli_version", "1")],
        );
        let key = kit_key(&[identity], &h, "selection", "input").unwrap();
        let now = Utc::now();
        store(
            &path,
            &key,
            &record("linux.sbx.kit-build", &h, How::Exercised, &[]),
            1800,
            now,
        )
        .unwrap();
        let writer = lock(&path).unwrap();
        let stale = load(&path);
        invalidate_host(&path, &h).unwrap();
        save(&path, stale).unwrap(); // The already-active unrelated writer finishes.
        drop(writer);
        assert!(disabled(&path));
        assert!(lookup(&path, &key, now).is_none());
        s.finish();
    }

    #[test]
    fn corrupt_expiry_values_are_misses_not_panics() {
        let s = awman_test_support::TestSandbox::named("release::preflight::cache::corrupt_expiry");
        let path = s.root().join("readiness-cache.json");
        let h = host(Some("build@host"));
        let identity = record(
            "linux.sbx.identity",
            &h,
            How::Inspected,
            &[("cli_sha256", "aa"), ("cli_version", "1")],
        );
        let key = kit_key(&[identity], &h, "selection", "input").unwrap();
        let now = Utc::now();
        store(
            &path,
            &key,
            &record("linux.sbx.kit-build", &h, How::Exercised, &[]),
            1800,
            now,
        )
        .unwrap();
        let original = load(&path).entries.remove(0);
        for (ttl, observed) in [
            (i64::MAX as u64, now),
            (u64::MAX, now),
            (1800, DateTime::<Utc>::MAX_UTC),
        ] {
            let mut entry = original.clone();
            entry.ttl_seconds = ttl;
            entry.observed = observed;
            assert_eq!(entry.expires(), observed);
            save(
                &path,
                CacheFile {
                    schema: CACHE_SCHEMA,
                    entries: vec![entry],
                },
            )
            .unwrap();
            assert!(lookup(&path, &key, now).is_none());
        }
        s.finish();
    }

    #[test]
    fn a_hit_needs_an_equal_live_identity_and_freshness() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readiness-cache.json");
        let h = host(Some("build@kvm1"));
        let ident = record(
            "linux.sbx.identity",
            &h,
            How::Inspected,
            &[("cli_sha256", "aa"), ("cli_version", "0.54.1")],
        );
        let key = kit_key(std::slice::from_ref(&ident), &h, "sel", "pred").unwrap();
        let now = Utc::now();
        store(
            &path,
            &key,
            &record("linux.sbx.kit-build", &h, How::Exercised, &[]),
            1800,
            now,
        )
        .unwrap();
        assert!(lookup(&path, &key, now + Duration::seconds(60)).is_some());
        // Expiry, clock skew and every identity component miss.
        assert!(lookup(&path, &key, now + Duration::seconds(1800)).is_none());
        assert!(lookup(&path, &key, now - Duration::seconds(1)).is_none());
        let changed = |identity: &[(&str, &str)], h2: &HostRef, sel: &str, input: &str| {
            let row = record("linux.sbx.identity", h2, How::Inspected, identity);
            kit_key(&[row], h2, sel, input).unwrap()
        };
        let id = [("cli_sha256", "aa"), ("cli_version", "0.54.1")];
        for other in [
            changed(
                &[("cli_sha256", "bb"), ("cli_version", "0.54.1")],
                &h,
                "sel",
                "pred",
            ),
            changed(
                &[("cli_sha256", "aa"), ("cli_version", "0.55.0")],
                &h,
                "sel",
                "pred",
            ),
            changed(&id, &host(Some("build@kvm2")), "sel", "pred"),
            changed(&id, &host(Some("other@kvm1")), "sel", "pred"),
            changed(&id, &h, "changed-selection", "pred"),
            changed(&id, &h, "sel", "other-predecessor"),
        ] {
            assert!(lookup(&path, &other, now).is_none(), "{other:?}");
        }
        // Any failure on the host drops the fact.
        invalidate_host(&path, &h).unwrap();
        assert!(lookup(&path, &key, now).is_none());
    }
    #[test]
    fn no_live_identity_means_no_key_and_unproven_records_are_never_stored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readiness-cache.json");
        let h = host(Some("build@kvm1"));
        // A cached identity row, a failed row or a row for another host binds nothing.
        let mut cached = record(
            "linux.sbx.identity",
            &h,
            How::ExercisedCached {
                observed: Utc::now(),
                expires: Utc::now(),
                key_sha256: "x".into(),
            },
            &[("cli_sha256", "aa"), ("cli_version", "1.0.0")],
        );
        assert!(kit_key(std::slice::from_ref(&cached), &h, "s", "p").is_none());
        cached.how = How::Inspected;
        cached.outcome = CheckOutcome::Blocked;
        assert!(kit_key(std::slice::from_ref(&cached), &h, "s", "p").is_none());
        cached.outcome = CheckOutcome::Passed;
        assert!(kit_key(&[cached.clone()], &host(Some("build@kvm2")), "s", "p").is_none());
        // KVM needs the boot ID; login/identity/export checks are never reusable.
        let lh = record("linux.host", &h, How::Inspected, &[]);
        assert!(key_for("linux.kvm.access", &h, &[lh], "s", vec![], None).is_none());
        for never in [
            "linux.sbx.identity",
            "linux.sbx.oci-export",
            "controller.tools",
            "mac.sbx.identity",
        ] {
            assert!(policy(never).is_none());
            assert!(key_for(never, &h, &[cached.clone()], "s", vec![], Some("p")).is_none());
        }
        let key = kit_key(&[cached], &h, "s", "p").unwrap();
        let now = Utc::now();
        let mut r = record("linux.sbx.kit-build", &h, How::Exercised, &[]);
        r.cleanup = Cleanup::Unverified { detail: "x".into() };
        store(&path, &key, &r, 1800, now).unwrap();
        r.cleanup = Cleanup::Verified;
        r.outcome = CheckOutcome::Blocked;
        store(&path, &key, &r, 1800, now).unwrap();
        r.outcome = CheckOutcome::Passed;
        r.how = How::NotExercised { reason: "x".into() };
        store(&path, &key, &r, 1800, now).unwrap();
        assert!(lookup(&path, &key, now).is_none());
        // A longer stored TTL than the policy is never honoured.
        r.how = How::Exercised;
        store(&path, &key, &r, 99_999, now).unwrap();
        assert!(lookup(&path, &key, now + Duration::seconds(1801)).is_none());
        // A corrupt cache file is an empty cache.
        std::fs::write(&path, b"{not json").unwrap();
        assert!(lookup(&path, &key, now).is_none());
    }
}
