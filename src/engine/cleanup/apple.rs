//! Apple exposes reusable names without an atomic generation check.
//! Inventory stopped containers and images, but retain both.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::data::cleanup::{
    ByteEstimate, CleanupCandidate, CleanupCategory, CleanupStore, Disposition, OwnershipKind,
    Reference, RemovalOutcome, ResourceIdentity, RetainKind, Retention, RootKind, SafetyFacts,
    StoreAvailability, StoreKind, StoreStatus,
};
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::hash::sha256_hex;
use crate::engine::cleanup::builtin_store::builder_source_retention;
use crate::engine::cleanup::{
    host_cli, producer_lock, unsupported_inventory, unsupported_removal, CleanupRequest,
    CleanupSource, Inventory,
};
use crate::engine::container::apple::{
    extract_apple_image, extract_apple_name, parse_apple_listing,
};
use crate::engine::container::image_metadata::parse_inspection;
use crate::engine::container::naming::parse_squad_task_slug;
use crate::engine::image_prep::AgentImagePreparer;

const CONTAINER: CleanupCategory = CleanupCategory::StoppedRuntimeObject;
const IMAGE: CleanupCategory = CleanupCategory::RuntimeImage;
const CLI: &str = "container";

pub struct AppleCleanup {
    store: CleanupStore,
    env: Option<EnvSnapshot>,
}

/// `awman-<pid>-<nanoseconds>` or `awman-squad-<task>-<8 hex>`.
pub(super) fn generated_name(name: &str) -> bool {
    let numbers = |rest: &str| {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        rest.split_once('-')
            .is_some_and(|(pid, nanos)| digits(pid) && digits(nanos))
    };
    name.strip_prefix("awman-").is_some_and(numbers)
        || (name.is_ascii()
            && parse_squad_task_slug(name).is_some_and(|slug| {
                crate::engine::container::naming::validate_task_slug(slug).is_ok()
            }))
}

fn labels(row: &Value) -> BTreeMap<&str, &str> {
    row.pointer("/configuration/labels")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.as_str(), value.as_str()?)))
        .collect()
}

fn status(row: &Value) -> &str {
    row.get("status").and_then(Value::as_str).unwrap_or("")
}

fn is_stopped(row: &Value) -> bool {
    matches!(status(row), "stopped" | "exited" | "dead")
}

fn fingerprint(row: &Value) -> String {
    sha256_hex(format!(
        "{}\n{}\n{:?}\n{:?}\n{:?}",
        extract_apple_name(row),
        extract_apple_image(row),
        row.get("startedDate"),
        row.pointer("/configuration/creationDate"),
        labels(row),
    ))
}

impl AppleCleanup {
    /// Categories this source is responsible for.
    pub const CATEGORIES: &'static [CleanupCategory] = &[
        CleanupCategory::StoppedRuntimeObject,
        CleanupCategory::RuntimeImage,
        CleanupCategory::BuilderCache,
        CleanupCategory::RuntimeVolume,
    ];

    /// A source with no environment: it lists nothing and removes nothing.
    pub fn new(location: impl Into<String>) -> Self {
        Self {
            store: CleanupStore::new(StoreKind::Apple, location),
            env: None,
        }
    }

    /// The per-user store of the `container` CLI in `env`.
    pub fn with_env(env: EnvSnapshot) -> Self {
        Self {
            store: CleanupStore::new(StoreKind::Apple, ""),
            env: Some(env),
        }
    }

    /// Whether this host can have the store at all: it is macOS only.
    pub fn possible(env: &EnvSnapshot) -> bool {
        cfg!(target_os = "macos") || crate::engine::host_cli::program(env, CLI).exists()
    }

    fn query(
        &self,
        env: &EnvSnapshot,
        args: &[&str],
        request: &CleanupRequest,
    ) -> Result<String, String> {
        let output = host_cli::query(env, CLI, args, &request.control)?;
        match output.ok {
            true => Ok(output.stdout),
            false => Err(output.error()),
        }
    }

    fn rows(&self, env: &EnvSnapshot, request: &CleanupRequest) -> Result<Vec<Value>, String> {
        let listing = self.query(env, &["list", "--all", "--format", "json"], request)?;
        parse_apple_listing(&listing)
            .ok_or_else(|| "Apple Containers returned an unreadable container list".into())
    }

    fn container(&self, row: &Value, request: &CleanupRequest) -> CleanupCandidate {
        let name = extract_apple_name(row);
        let labels = labels(row);
        let labelled = labels.get("awman") == Some(&"true");
        let mut safety = SafetyFacts::new(producer_lock(CONTAINER))
            .owned_by(OwnershipKind::NamingConvention, "awman- container name")
            .fingerprint(fingerprint(row))
            .observed(status(row));
        if labelled {
            safety = safety.owned_by(OwnershipKind::Label, "awman=true");
        }
        let session = labels
            .get("awman.session")
            .map(|id| request.roots.reference(RootKind::ApiSession, [*id]));
        let disposition = if !labelled {
            Disposition::retained(
                RetainKind::NotOwned,
                "it has no awman ownership label; a name match alone is not proof",
            )
        } else if !is_stopped(row) {
            Disposition::retained(
                RetainKind::Active,
                format!("the container is {}", status(row)),
            )
        } else if !generated_name(&name) {
            Disposition::retained(
                RetainKind::Unsupported,
                "Apple Containers removes by name only, and this name could be reused",
            )
        } else if let Some(held) = session.filter(|r| !r.is_unreferenced()) {
            held.disposition()
        } else {
            let mut keys = vec![name.as_str()];
            keys.extend(labels.get("awman.profile-execution"));
            let reference = request.roots.reference(RootKind::RuntimeObject, keys);
            if let Reference::Unreferenced { checked } = &reference {
                safety = safety.checked(checked.iter().copied());
            }
            if reference.is_unreferenced() {
                Disposition::retained(
                    RetainKind::Unsupported,
                    "Apple Containers removes by name only, even for generated names",
                )
            } else {
                reference.disposition()
            }
        };
        CleanupCandidate::new(
            CONTAINER,
            self.store.clone(),
            ResourceIdentity::RuntimeObject {
                id: name.clone(),
                name: Some(name.clone()),
                digest: None,
            },
            name,
            ByteEstimate::unknown(),
            safety,
            disposition,
        )
    }

    fn images(
        &self,
        env: &EnvSnapshot,
        request: &CleanupRequest,
    ) -> Result<Vec<CleanupCandidate>, String> {
        let listing = self.query(env, &["image", "list", "--format", "json"], request)?;
        let rows: Vec<Value> = serde_json::from_str(&listing)
            .map_err(|_| "Apple Containers returned an unreadable image list".to_string())?;
        let names = rows.iter().filter_map(|row| {
            row.pointer("/configuration/name")
                .or_else(|| row.get("reference"))
                .and_then(Value::as_str)
        });
        let mut found = Vec::new();
        for tag in names {
            let normalized = AgentImagePreparer::normalize_build_reference(tag);
            if !normalized.starts_with("awman-") {
                continue;
            }
            // Without a description its size is unknown; it is kept anyway.
            let image = self
                .query(env, &["image", "inspect", tag], request)
                .ok()
                .and_then(|json| parse_inspection(json.as_bytes(), tag, true).ok());
            let mut keys = vec![tag, normalized.as_str()];
            keys.extend(image.iter().map(|i| i.id.as_str()));
            let reason = builder_source_retention(request, StoreKind::Apple, keys.iter().copied())
                .or_else(|| match request.roots.reference(RootKind::Image, keys) {
                    held @ Reference::Referenced { .. } => match held.disposition() {
                        Disposition::Retained { reason } => Some(reason),
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap_or_else(|| {
                    Retention::new(
                        RetainKind::Unsupported,
                        "Apple Containers removes images by name only, so exactly this one \
                         cannot be selected; remove it with `container image delete`",
                    )
                });
            found.push(CleanupCandidate::new(
                IMAGE,
                self.store.clone(),
                ResourceIdentity::RuntimeObject {
                    id: tag.to_string(),
                    name: Some(tag.to_string()),
                    digest: image.as_ref().map(|i| i.id.clone()),
                },
                tag,
                image
                    .as_ref()
                    .filter(|i| i.size_bytes > 0)
                    .map_or_else(ByteEstimate::unknown, |i| {
                        ByteEstimate::logical_only(i.size_bytes).shared(&i.id)
                    }),
                SafetyFacts::new(producer_lock(IMAGE))
                    .owned_by(OwnershipKind::NamingConvention, "awman- image name"),
                Disposition::Retained { reason },
            ));
        }
        Ok(found)
    }
}

impl CleanupSource for AppleCleanup {
    fn store(&self) -> CleanupStore {
        self.store.clone()
    }

    fn categories(&self) -> &'static [CleanupCategory] {
        Self::CATEGORIES
    }

    fn inventory(&self, request: &CleanupRequest) -> Inventory {
        let Some(env) = &self.env else {
            return unsupported_inventory(&self.store, Self::CATEGORIES);
        };
        let rows = match self.rows(env, request) {
            Ok(rows) => rows,
            Err(e) => return Inventory::unavailable(self.store.clone(), e),
        };
        let mut found = Inventory {
            candidates: rows
                .iter()
                .filter(|row| is_stopped(row) && extract_apple_name(row).starts_with("awman-"))
                .map(|row| self.container(row, request))
                .collect(),
            stores: Vec::new(),
        };
        match self.images(env, request) {
            Ok(images) => found.candidates.extend(images),
            Err(reason) => found.stores.push(StoreStatus {
                store: self.store.clone(),
                category: Some(IMAGE),
                availability: StoreAvailability::Unavailable,
                reason,
            }),
        }
        found.stores.extend([
            StoreStatus::unsupported(
                self.store.clone(),
                CleanupCategory::BuilderCache,
                "Apple Containers cannot show which build cache is awman's",
            ),
            StoreStatus::unsupported(
                self.store.clone(),
                CleanupCategory::RuntimeVolume,
                "awman creates no labelled volumes, so none can be proved its own",
            ),
        ]);
        found
    }

    fn remove_by_identity(
        &self,
        _candidate: &CleanupCandidate,
        _request: &CleanupRequest,
    ) -> RemovalOutcome {
        unsupported_removal()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_generated_names_identify_a_container() {
        assert!(generated_name("awman-4121-88213"));
        assert!(generated_name("awman-squad-nightly-build-0a1b2c3d"));
        for name in [
            "awman-web",
            "awman-1",
            "awman-1-x",
            "awman-squad-web",
            "other-1-2",
        ] {
            assert!(!generated_name(name), "{name}");
        }
    }

    #[test]
    fn generated_names_cannot_authorize_apple_removal() {
        use std::sync::Arc;

        use awman_test_support::{TestCase, TestSandbox};

        use crate::engine::cleanup::worktrees::testing::{assert_retained, inputs, request};

        let s = TestSandbox::for_test(TestCase::component(
            "engine::cleanup::apple::tests::generated_names_cannot_authorize_apple_removal",
        ));
        let live = request(&inputs(&s, None));
        let source = AppleCleanup::new("");
        let row = |name: &str, status: &str, labels: Value| serde_json::json!({"status": status, "configuration": {"id": name, "labels": labels}});
        let owned = || serde_json::json!({"awman": "true"});

        let stopped = row("awman-1-2", "stopped", owned());
        assert_retained(
            &source.container(&stopped, &live),
            RetainKind::Unsupported,
            "by name only",
        );
        for (row, kind) in [
            (row("awman-1-2", "running", owned()), RetainKind::Active),
            (
                row("awman-web", "stopped", owned()),
                RetainKind::Unsupported,
            ),
            (
                row("awman-1-2", "stopped", Value::Null),
                RetainKind::NotOwned,
            ),
        ] {
            assert_retained(&source.container(&row, &live), kind, "");
        }
        let unknown = CleanupRequest {
            roots: Arc::new(crate::data::cleanup::ReferenceRoots::unknown()),
            ..live
        };
        assert!(!source.container(&stopped, &unknown).is_eligible());
        // A container created later under the same name is another object.
        let mut later = stopped.clone();
        later["startedDate"] = 7.into();
        assert_ne!(fingerprint(&stopped), fingerprint(&later));
    }
}
