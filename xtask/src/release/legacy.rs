//! Read-only schema 1 boundary. Keep the original bytes for archival. The
//! projections below retain schema 1 and can never be saved or driven.
use super::{
    error::{Step, Stop},
    evidence::ClaimDoc,
    journal::{Journal, Store, SCHEMA},
    plan::Plan,
    util::{read_json, sha256, sha256_file},
    world::World,
};
use serde_json::Value;
use std::path::Path;

pub(super) const DIRS: [&str; 2] = ["sbx-smoke", "sbx-admission"];
const PROVIDER: &str = "native.macos-arm64-sbx";
const MAC: &str = "sbx.macos-arm64";
const LINUX: &str = "sbx.linux-x64";

fn corrupt(detail: impl std::fmt::Display) -> Stop {
    Stop::new(
        "state-corrupt",
        format!("invalid retained release state: {detail}"),
    )
}

pub(super) fn reject_retired_fields(value: &Value) -> Step {
    match value {
        Value::Object(obj) => {
            for (key, child) in obj {
                if key
                    .split(['.', '_', '-'])
                    .any(|k| k.eq_ignore_ascii_case("sbx"))
                {
                    return Err(corrupt(format!("retired field {key} in schema 2")));
                }
                reject_retired_fields(child)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                reject_retired_fields(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn projection(mut v: Value) -> Step<Value> {
    match v["schema"].as_u64() {
        Some(1) => {
            let obj = v.as_object_mut().expect("schema field");
            let selection = obj
                .remove("sbx_selection")
                .ok_or_else(|| corrupt("missing legacy selection"))?;
            let hosts = selection["hosts"]
                .as_array()
                .ok_or_else(|| corrupt("legacy hosts"))?;
            if selection["schema"] != 1
                || !(1..=2).contains(&hosts.len())
                || hosts[0]["id"] != MAC
                || hosts[0]["host"] != "local"
                || !hosts[0]["destination"].is_null()
                || hosts.get(1).is_some_and(|h| {
                    h["id"] != LINUX
                        || h["host"] != "ssh"
                        || h["destination"] != obj["linux_host"]
                        || !h["destination"]
                            .as_str()
                            .is_some_and(super::util::valid_ssh_destination)
                })
                || selection["sha256"]
                    != crate::evidence::digest::input_digest(
                        &serde_json::json!({"schema":1,"hosts":hosts}),
                    )?
            {
                return Err(corrupt("legacy selection"));
            }
            if obj.contains_key("native") {
                if !obj.remove("sbx_smoke").is_some_and(|s| s.is_object()) {
                    return Err(corrupt("legacy results"));
                }
                if let Some(n) = obj.get_mut("native").and_then(Value::as_object_mut) {
                    n.remove(PROVIDER);
                }
            }
        }
        Some(n) if n == u64::from(SCHEMA) => {
            reject_retired_fields(&v)?;
            if !v["linux_host"]
                .as_str()
                .is_some_and(super::util::valid_ssh_destination)
            {
                return Err(corrupt("missing or invalid frozen Linux host"));
            }
        }
        _ => return Err(corrupt(format!("unsupported schema {}", v["schema"]))),
    }
    Ok(v)
}

pub(super) fn journal(v: Value) -> Step<Journal> {
    let j: Journal = serde_json::from_value(projection(v)?).map_err(corrupt)?;
    if j.native.keys().chain(j.native_stage.keys()).any(|id| {
        !(super::plan::NATIVE_IDS.contains(&id.as_str()) || j.schema == 1 && id == PROVIDER)
    }) {
        return Err(corrupt("unexpected native obligation"));
    }
    if j.decided_at_raw.as_deref().is_some_and(|raw| {
        awman_time::DateTime::parse_from_rfc3339(raw)
            .map(|t| Some(t.with_timezone(&awman_time::Utc)) != j.decided_at)
            .unwrap_or(true)
    }) {
        return Err(corrupt(
            "journal decision timestamp contradicts its raw identity",
        ));
    }
    validate_identity(&ClaimDoc::identity(&j))?;
    Ok(j)
}

pub(super) fn claim(bytes: &[u8]) -> Step<ClaimDoc> {
    let doc = serde_json::from_value(projection(serde_json::from_slice(bytes).map_err(corrupt)?)?)
        .map_err(corrupt)?;
    validate_identity(&doc)?;
    Ok(doc)
}

pub(super) fn compare_selection(store: &Store, claim: &super::forge::Claim) -> Step {
    let local: Value = read_json(&store.journal_path()).map_err(corrupt)?;
    let remote: Value = serde_json::from_slice(&claim.files["claim.json"]).map_err(corrupt)?;
    if local["sbx_selection"] != remote["sbx_selection"] {
        return Err(corrupt("different legacy selections in journal and claim"));
    }
    Ok(())
}

/// Inspect surviving files before a lost-journal rebuild can overwrite them.
pub(super) fn retained_files(store: &Store, doc: &ClaimDoc) -> Step {
    let path = store.path("plan.json");
    if path.try_exists().map_err(corrupt)? {
        plan(
            &std::fs::read(path).map_err(corrupt)?,
            doc.schema,
            &doc.plan_sha256,
            &doc.policy_sha256,
        )?;
    }
    let path = store.path("evidence/release-evidence.json");
    if path.try_exists().map_err(corrupt)? {
        let ev: Value = read_json(&path).map_err(corrupt)?;
        if ev["schema"] != doc.schema
            || ev["commit"] != doc.commit
            || ev["plan_sha256"] != doc.plan_sha256
            || ev["policy_sha256"] != doc.policy_sha256
        {
            return Err(corrupt("inconsistent retained release evidence"));
        }
        if doc.schema == SCHEMA {
            reject_retired_fields(&ev)?;
        }
    }
    Ok(())
}

fn validate_identity(doc: &ClaimDoc) -> Step {
    if !matches!(doc.mode.as_str(), "production" | "rehearsal" | "disposable")
        || !super::util::valid_version(&doc.version)
        || doc.generation == 0
        || doc.generation == u32::MAX
        || doc.commit.len() != 40
        || !doc.commit.bytes().all(|c| c.is_ascii_hexdigit())
        || doc.owner.id.len() != 32
        || !doc.owner.id.bytes().all(|c| c.is_ascii_hexdigit())
        || !super::util::is_sha256(&doc.policy_sha256)
        || !super::util::is_sha256(&doc.plan_sha256)
        || doc.operation
            != super::journal::operation_key(
                doc.repository_id,
                doc.mode == "rehearsal",
                &doc.version,
                &doc.commit,
                &doc.plan_sha256,
                doc.generation,
            )
    {
        return Err(corrupt("attempt identity or operation key"));
    }
    Ok(())
}

/// Decode only the native subset needed to cancel unfinished jobs. Never
/// change schema or hash the projection in place of the original document.
pub(super) fn plan(bytes: &[u8], schema: u32, digest: &str, policy: &str) -> Step<Plan> {
    if sha256(bytes) != digest {
        return Err(corrupt("plan digest differs from pinned identity"));
    }
    let p = if schema == 1 {
        let mut v: Value = serde_json::from_slice(bytes).map_err(corrupt)?;
        let smoke = v
            .as_object_mut()
            .and_then(|o| o.remove("sbx_smoke"))
            .ok_or_else(|| corrupt("legacy smoke declarations"))?;
        let ids = smoke
            .as_array()
            .ok_or_else(|| corrupt("legacy smoke declarations"))?;
        if !matches!(ids.len(), 1 | 2)
            || !ids.iter().any(|h| h["id"] == MAC)
            || (ids.len() == 2 && !ids.iter().any(|h| h["id"] == LINUX))
        {
            return Err(corrupt("legacy smoke obligations"));
        }
        if let Some(n) = v["native"].as_array_mut() {
            n.retain(|n| n["id"] != PROVIDER);
        }
        let p: Plan = serde_json::from_value(v).map_err(corrupt)?;
        if p.schema != 1 {
            return Err(corrupt("legacy plan schema"));
        }
        p.validate_native_policy()?;
        p
    } else {
        Plan::parse(bytes)?.0
    };
    if p.policy_sha256 != policy {
        return Err(corrupt("pinned policy differs from plan"));
    }
    Ok(p)
}

// The pinned controller can reconcile an interrupted job without writing
// a passing smoke report. Its sweep binds both unique sandbox names.
fn reconciled_smoke(dir: &Path, id: &str) -> bool {
    let Ok(intent) = read_json::<Value>(&dir.join("intent.json")) else {
        return false;
    };
    let Ok(sweep) = read_json::<Value>(&dir.join("resume-reconcile.json")) else {
        return false;
    };
    let timestamp = |v: &Value| awman_time::DateTime::parse_from_rfc3339(v.as_str()?).ok();
    matches!(id, MAC | LINUX)
        && intent["obligation"] == id
        && sweep["schema"] == 1
        && sweep["removed"].is_array()
        && sweep["error"].is_null()
        && (if id == MAC {
            sweep.get("root").is_some_and(Value::is_null)
        } else {
            sweep["root"] == "absent"
        })
        && ["sandbox", "ready_sandbox"]
            .iter()
            .all(|k| intent[*k].as_str().is_some_and(|s| !s.is_empty()) && intent[*k] == sweep[*k])
        && timestamp(&intent["started"])
            .zip(timestamp(&sweep["at"]))
            .is_some_and(|(start, end)| start <= end)
}

pub(super) fn ownership(store: &Store) -> Step {
    let blocked = |path: &Path| {
        Stop::new(
            "legacy-ownership",
            format!("legacy SBX cleanup is unverified at {}", path.display()),
        )
    };
    let raw: Value = if store.journal_path().exists() {
        read_json(&store.journal_path())?
    } else {
        Value::Null
    };
    if raw["native_stage"]
        .get(PROVIDER)
        .is_some_and(|s| s["stage"] != "done")
        || raw["native"]
            .get(PROVIDER)
            .is_some_and(|n| n["outcome"] != "passed")
    {
        return Err(blocked(&store.journal_path()));
    }
    if let Some(results) = raw["sbx_smoke"].as_object() {
        for (id, record) in results {
            if !matches!(id.as_str(), MAC | LINUX) {
                return Err(blocked(&store.journal_path()));
            }
            let dir = store.path(&format!("sbx-smoke/{id}"));
            if reconciled_smoke(&dir, id) {
                continue;
            }
            if record["outcome"] != "passed" || record["reason_code"] == "cleanup" {
                return Err(blocked(&store.journal_path()));
            }
            let report = dir.join("report.json");
            let proof: Value = read_json(&report).map_err(|_| blocked(&dir))?;
            let audit = dir.join("reconcile.json");
            let cleanup: Value = read_json(&audit).map_err(|_| blocked(&dir))?;
            if proof["outcome"] != "passed"
                || proof["obligation"] != *id
                || proof["steps"]["cleanup"] != 0
                || cleanup["schema"] != 1
                || cleanup["leaked"] != 0
                || !cleanup["error"].is_null()
                || proof["files"]["reconcile.json"]
                    != sha256_file(&audit).map_err(|_| blocked(&dir))?
                || record["report_sha256"] != sha256_file(&report).map_err(|_| blocked(&dir))?
                || record["selection_sha256"] != raw["sbx_selection"]["sha256"]
                || proof["files"]["intent.json"]
                    != sha256_file(&dir.join("intent.json")).map_err(|_| blocked(&dir))?
            {
                return Err(blocked(&dir));
            }
        }
    }
    // Check the filesystem independently. A killed controller can leave an
    // intent before the journal or the first remote claim exists.
    for parent in ["preflight", "native", "sbx-smoke", "sbx-admission"] {
        let base = store.path(parent);
        if !base.try_exists().map_err(corrupt)? {
            continue;
        }
        for entry in std::fs::read_dir(&base).map_err(corrupt)? {
            let dir = entry.map_err(corrupt)?.path();
            let name = dir.file_name().unwrap().to_string_lossy();
            if parent == "preflight"
                && name.contains("sbx")
                && name.ends_with(".repair.json")
                && !read_json::<Value>(&dir).is_ok_and(|v| {
                    v["schema"] == 1
                        && matches!(
                            v["result"].as_str(),
                            Some("restored" | "still-failing" | "refused")
                        )
                })
            {
                return Err(blocked(&dir));
            }
            if !dir.is_dir() || (!parent.starts_with("sbx") && !name.contains("sbx")) {
                continue;
            }
            if parent == "native"
                && (dir.join("lease.json").exists() || dir.join("sbx-owned.json").exists())
            {
                return Err(blocked(&dir));
            }
            if !dir.join("intent.json").try_exists().map_err(corrupt)? {
                continue;
            }
            let clean = match parent {
                "sbx-smoke" => {
                    raw["sbx_smoke"].get(name.as_ref()).is_some() || reconciled_smoke(&dir, &name)
                }
                "preflight" if name.contains("kit-build") => {
                    read_json::<Value>(&dir.join("done.json"))
                        .is_ok_and(|d| d["cleanup_verified"] == true)
                }
                "preflight" | "sbx-admission" => read_json::<Value>(&dir.join("reconcile.json"))
                    .is_ok_and(|a| {
                        a["schema"] == 1
                            && a["cleanup_verified"] == true
                            && read_json::<Value>(&dir.join("intent.json")).is_ok_and(|i| {
                                i["schema"] == 1
                                    && i["destination"].is_string()
                                    && i["destination"] == a["destination"]
                                    && i["remote_root"].is_string()
                                    && i["remote_root"] == a["root"]
                            })
                    }),
                _ => false,
            };
            if !clean {
                return Err(blocked(&dir));
            }
        }
    }
    Ok(())
}

pub(super) fn retired_preflight(dir: &Path) -> bool {
    dir.file_name()
        .is_some_and(|s| s.to_string_lossy().contains("sbx"))
}

pub(super) fn read_only() -> Stop {
    Stop::new(
        "legacy-read-only",
        "schema 1 sealed, tagged or published release is read-only",
    )
}

pub(super) fn guard(w: &World, store: &Store, j: &Journal, supersede: bool) -> Step {
    if j.release.seal_sha256.is_some()
        || j.done("seal")
        || j.release.tag
        || j.release.published
        || j.release.confirmed_seal.is_some()
        || j.release.receipt_sha256.is_some()
        || store.path("evidence/seal.json").exists()
        || store.path("evidence/receipt.json").exists()
        || w.forge.tag(&j.tag_name())?.is_some()
        || w.forge
            .releases()?
            .iter()
            .any(|r| r.tag == j.tag_name() && !r.draft)
    {
        return Err(read_only());
    }
    ownership(store)?;
    if !supersede {
        return Err(Stop::new(
            "legacy-unsealed",
            "the old schema 1 release contract cannot resume with this tooling",
        )
        .with_remedy(super::run::journal_command(j, true)));
    }
    Ok(())
}
