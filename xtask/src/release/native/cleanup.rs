//! Preserve ownership until unfinished runtime resources are reconciled, including
//! when the operator abandons or supersedes an attempt rather than resuming it.
use crate::release::{
    error::{Step, Stop},
    journal::{Journal, Store},
    run::Ctx,
    util::read_json,
    world::World,
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn cleanup_attempt(w: &World, store: &Store, journal: &Journal) -> Step {
    let plan = crate::release::legacy::plan(
        &std::fs::read(store.path("plan.json")).map_err(anyhow::Error::from)?,
        journal.schema,
        &journal.plan_sha256,
        &journal.policy_sha256,
    )?;
    let ctx = Ctx {
        w,
        store: Store::view(&store.dir),
        j: journal.clone(),
        plan,
        repo: w.forge.repo()?,
        linux_host: None,
        previous_owners: vec![],
        deferred: vec![],
        retried: BTreeSet::new(),
        controller_sha256: String::new(),
        hosts: BTreeMap::new(),
        invoked: std::time::Instant::now(),

        progress: None,
        fresh: false,
        without_images: vec![],
    };
    for n in &ctx.plan.native {
        let out = store.path(&format!("native/{}", n.id));
        let marker = ["lease.json", "intent.json"]
            .iter()
            .map(|s| out.join(s))
            .find(|p| p.exists());
        let Some(marker) = marker else {
            if journal
                .native_stage
                .get(&n.id)
                .is_some_and(|s| s.stage != "done" && s.allocation.is_some())
            {
                return Err(Stop::new(
                    "state-corrupt",
                    format!("missing cleanup records for {}", n.id),
                ));
            }
            continue;
        };
        let v: serde_json::Value = read_json(&marker)
            .map_err(|e| Stop::new("state-corrupt", format!("cleanup record: {e:#}")))?;
        let host = if n.host == "ssh" {
            // Production leases retain their original destination. Fake leases
            // need no transport; use the diagnostic host only in that world.
            v["host"].as_str().map(str::to_string).or_else(|| {
                if w.production {
                    None
                } else {
                    journal.linux_host.clone()
                }
            })
        } else {
            None
        };
        if n.host == "ssh"
            && (host != journal.linux_host
                || !host
                    .as_deref()
                    .is_some_and(crate::release::util::valid_ssh_destination))
        {
            return Err(Stop::new(
                "state-corrupt",
                "cleanup has no authenticated SSH destination",
            ));
        }
        let job = crate::release::phases::hosted::job(&ctx, &n.id)?
            .ok_or_else(|| Stop::new("native-result-invalid", "cleanup has no bound kit"))?;
        w.hosts.host(n, host.as_deref())?.cancel(&job, w)?;
        if out
            .join("lease.json")
            .try_exists()
            .map_err(anyhow::Error::from)?
            || out
                .join("intent.json")
                .try_exists()
                .map_err(anyhow::Error::from)?
        {
            return Err(Stop::new(
                "native-blocked",
                format!("cleanup incomplete for {}", n.id),
            ));
        }
    }
    Ok(())
}
