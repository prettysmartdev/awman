//! Inert schema-2 compatibility. These identifiers and requirements describe
//! historical releases only; they never select, execute or admit release work.
use super::schema::*;
use super::validate::{ExpectedPath, Interval};
use serde::{Deserialize, Serialize};

pub const SBX_SMOKE_MAC: &str = "sbx.macos-arm64";
pub const SBX_SMOKE_LINUX: &str = "sbx.linux-x64";
const APPLE_NATIVE: &str = "native.macos-arm64-apple";
const DOCKER_NATIVE: &str = "native.linux-x64-docker";

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum SbxSelection {
    MacOnly,
    LinuxSelected,
    Mixed,
    #[default]
    Unknown,
}

pub(super) fn policy_problems(e: &ExpectedPath) -> Vec<String> {
    let mut out = Vec::new();
    if !matches!(
        e.requirement_set.as_str(),
        "release-current-v2" | "release-current-v3"
    ) {
        out.push(format!(
            "requirement set {} is not supported",
            e.requirement_set
        ));
        return out;
    }
    let mut required = vec![APPLE_NATIVE, DOCKER_NATIVE, SBX_SMOKE_MAC];
    match e.selection.unwrap_or_default() {
        SbxSelection::LinuxSelected => required.push(SBX_SMOKE_LINUX),
        SbxSelection::MacOnly => {}
        other => out.push(format!("SBX selection {} is not frozen", other.kebab())),
    }
    for id in required {
        if !e.checks.iter().any(|c| c == id) {
            out.push(format!("pinned inventory lacks {id}"));
        }
    }
    if e.selection == Some(SbxSelection::MacOnly) && e.checks.iter().any(|c| c == SBX_SMOKE_LINUX) {
        out.push("Linux SBX pinned without an explicit selection".into());
    }
    let dependencies = if e.selection == Some(SbxSelection::LinuxSelected) {
        std::collections::BTreeMap::from([(SBX_SMOKE_LINUX.into(), vec![DOCKER_NATIVE.into()])])
    } else {
        std::collections::BTreeMap::new()
    };
    if e.check_dependencies != dependencies {
        out.push("historical inventory has incorrect selected-check dependencies".into());
    }
    let kit_count: usize = e.kits.values().map(Vec::len).sum();
    let want_checks = 5 + usize::from(e.selection == Some(SbxSelection::LinuxSelected));
    if e.assets.len() != 4 || kit_count != 4 || e.checks.len() != want_checks {
        out.push(format!(
            "pinned inventory has {} assets, {kit_count} kits, {} checks (want 4, 4, {want_checks})",
            e.assets.len(),
            e.checks.len()
        ));
    }
    if e.sealed_files.len() != e.assets.len() + 2 {
        out.push(format!(
            "pinned inventory seals {} files",
            e.sealed_files.len()
        ));
    }
    out
}

pub(super) fn shape(event: &str, requirement: &str) -> Option<Shape> {
    match event {
        "preflight.repair" | "seal.sbx-identity" => Some(Shape::Interval),
        "admission.sbx-export" if requirement == "release-current-v3" => Some(Shape::Interval),
        _ => super::schema::shape(event),
    }
}

/// v3 added the selected Linux export; v2 never required this event.
pub(super) fn export_missing(e: &ExpectedPath, ivs: &[Interval]) -> Option<String> {
    if e.requirement_set != "release-current-v3" || e.selection != Some(SbxSelection::LinuxSelected)
    {
        return None;
    }
    let admissions: Vec<&SpanId> = ivs
        .iter()
        .filter(|i| i.event == "admission" && i.closed())
        .map(|i| &i.span_id)
        .collect();
    (!ivs.iter().any(|i| {
        i.event == "admission.sbx-export"
            && i.closed()
            && i.ok()
            && i.data.get("obligation").and_then(serde_json::Value::as_str) == Some(SBX_SMOKE_LINUX)
            && i.parent.as_ref().is_some_and(|p| admissions.contains(&p))
    }))
    .then(|| format!("admission.sbx-export {SBX_SMOKE_LINUX} inside an admission interval"))
}

/// Schema 2 always carries its original selection and requirement set.
/// Unknown sets remain readable historical records, but policy validation
/// prevents them from qualifying as a supported timing population.
pub(super) fn read_event(value: serde_json::Value) -> anyhow::Result<Event> {
    anyhow::ensure!(
        value["context"]
            .get("selection")
            .is_some_and(|v| v.is_string()),
        "schema-2 context is missing its historical selection"
    );
    let event: Event = serde_json::from_value(value)?;
    anyhow::ensure!(
        event.context.requirement_set != REQUIREMENT_SET,
        "schema-2 ledger cannot claim the current requirement set"
    );
    Ok(event)
}

pub(super) fn selected_hosts(events: &[Event]) -> Vec<String> {
    let mut selected_sbx_hosts: Vec<String> = events
        .iter()
        .filter(|event| event.name() == "check.inputs-ready")
        .filter(|event| {
            event
                .input
                .binding
                .check_id
                .as_deref()
                .is_some_and(|id| id.starts_with("sbx."))
        })
        .map(|event| {
            let host = event
                .input
                .binding
                .host_id
                .as_deref()
                .unwrap_or("selected-host");
            let destination = event
                .data_str("destination")
                .unwrap_or("destination unavailable");
            format!("{host}={destination}")
        })
        .collect();
    let has_pinned_selection = events.iter().any(|e| e.name() == "attempt.pinned");
    for event in events.iter().filter(|e| {
        e.name() == "attempt.pinned" || (!has_pinned_selection && e.name() == "attempt.opened")
    }) {
        if let Some(hosts) = event
            .input
            .data
            .get("selected_sbx_hosts")
            .and_then(|v| v.as_array())
        {
            for h in hosts {
                selected_sbx_hosts.push(format!(
                    "{}={}",
                    h["id"].as_str().unwrap_or("selected-host"),
                    h["destination"].as_str().unwrap_or("this Mac")
                ));
            }
        }
    }
    selected_sbx_hosts.sort();
    selected_sbx_hosts.dedup();
    selected_sbx_hosts
}

pub(super) fn seal_missing(e: &ExpectedPath, events: &[&Event], ivs: &[&Interval]) -> Vec<String> {
    let mut missing = Vec::new();
    let reauthenticated = ivs.iter().any(|i| {
        i.event == "seal.reauthenticate"
            && i.closed()
            && i.ok()
            && i.data.get("reason").and_then(|v| v.as_str()) == Some("sbx-raw-results")
    });
    if !reauthenticated
        && !events
            .iter()
            .any(|ev| ev.name() == "seal.reauthenticate" && ev.input.edge == Edge::Reuse)
    {
        missing.push("seal.reauthenticate sbx-raw-results".into());
    }
    if reauthenticated {
        let natives: Vec<_> = e.kits.values().flatten().collect();
        for check in e.checks.iter().filter(|c| !natives.contains(c)) {
            if !ivs.iter().any(|i| {
                i.event == "seal.sbx-identity"
                    && i.closed()
                    && i.ok()
                    && i.binding.check_id.as_deref() == Some(check)
            }) {
                missing.push(format!("seal.sbx-identity {check}"));
            }
        }
    }
    missing
}
