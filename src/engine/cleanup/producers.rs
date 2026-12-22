//! What every image store checks before it removes an image: no awman build
//! is running or unsettled, and the owner named by the image is really gone.

use crate::data::cleanup::{Disposition, RemovalOutcome, RetainKind, Retention};
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::data_paths::data_home;
use crate::data::image_build_lock::ImageBuildLockStore;
use crate::data::image_build_state::PendingBuiltImageStore;
use crate::engine::cleanup::roots::image_preparations::pending_keys;
use crate::engine::cleanup::CleanupRequest;

fn retained(kind: RetainKind, detail: impl Into<String>) -> RemovalOutcome {
    RemovalOutcome::Retained(Retention::new(kind, detail))
}

/// Exclude every awman image build, in any store, until the file is dropped.
pub(super) fn build_fence(
    env: &EnvSnapshot,
    request: &CleanupRequest,
) -> Result<std::fs::File, RemovalOutcome> {
    if let Err(e) = request.control.check() {
        return Err(retained(RetainKind::Other, e.to_string()));
    }
    let unreadable =
        |e: crate::data::error::DataError| retained(RetainKind::UnreadableMetadata, e.to_string());
    let home = data_home(env).map_err(unreadable)?;
    let locks = ImageBuildLockStore::under_data_home(home.as_path());
    let Some(fence) = locks.try_cleanup_fence().map_err(unreadable)? else {
        return Err(retained(RetainKind::LockBusy, "active image preparation"));
    };
    match locks.has_legacy_active_builds(request.control.data_check()) {
        Ok(false) => Ok(fence),
        Ok(true) => Err(retained(
            RetainKind::LockBusy,
            "active legacy image preparation",
        )),
        Err(e) => Err(unreadable(e)),
    }
}

/// An unsettled build receipt that names any of `keys`.
pub(super) fn pending_reference(
    env: &EnvSnapshot,
    keys: &[&str],
    request: &CleanupRequest,
) -> Option<RemovalOutcome> {
    let receipts = data_home(env).and_then(|home| {
        PendingBuiltImageStore::under_data_home(home.as_path())
            .inventory(request.control.data_check())
    });
    match receipts {
        Ok(receipts) => receipts
            .iter()
            .find(|receipt| {
                pending_keys(receipt)
                    .iter()
                    .any(|key| keys.contains(&key.as_str()))
            })
            .map(|receipt| {
                retained(
                    RetainKind::Active,
                    format!("pending build of {}", receipt.key.install_tag),
                )
            }),
        Err(e) => Some(retained(RetainKind::UnreadableMetadata, e.to_string())),
    }
}

/// Whether the owner in an image's repository label is proved gone. A named
/// project's UUID is an authoritative identity; the origin or path hash of a
/// Default repository says nothing about whether that repository still exists.
pub(super) fn owner_absence(env: &EnvSnapshot, repo_label: Option<&str>) -> Disposition {
    let Some(id) = repo_label
        .and_then(|label| label.strip_prefix("project-"))
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
    else {
        return Disposition::retained(
            RetainKind::UnknownReference,
            "owning repository or task cannot be proved absent",
        );
    };
    let discovery = match crate::data::project::ProjectStore::from_env(env) {
        Ok(store) => store.discover(),
        Err(e) => return Disposition::retained(RetainKind::UnreadableMetadata, e.to_string()),
    };
    if !discovery.malformed.is_empty() {
        return Disposition::retained(
            RetainKind::UnknownReference,
            "project catalogue is incomplete",
        );
    }
    if discovery
        .projects
        .iter()
        .any(|p| p.metadata.id.as_uuid() == id)
    {
        return Disposition::retained(RetainKind::Referenced, format!("in use by project {id}"));
    }
    Disposition::Eligible
}
