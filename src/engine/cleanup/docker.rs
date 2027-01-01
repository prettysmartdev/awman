//! Docker store cleanup: stopped awman containers, unreferenced awman images
//! and awman's idle network, by full object id. The builder cache and volumes are reported as
//! unsupported, and no prune is ever used.
//!
//! Every call names the endpoint that was resolved for the review, so an
//! edit of the Docker context between preview and removal cannot redirect a
//! removal to another daemon.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::data::cleanup::{
    ByteEstimate, CleanupCandidate, CleanupCategory, CleanupStore, Disposition, OwnershipKind,
    Reference, RemovalOutcome, ResourceIdentity, RetainKind, Retention, RootKind, SafetyFacts,
    StoreAvailability, StoreKind, StoreStatus,
};
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::hash::sha256_hex;
use crate::data::image_inputs::{INPUTS_LABEL, REPO_LABEL};
use crate::engine::cleanup::builtin_store::builder_source_retention;
use crate::engine::cleanup::host_cli::{self, Output};
use crate::engine::cleanup::producers::{build_fence, owner_absence, pending_reference};
use crate::engine::cleanup::{
    producer_lock, unsupported_inventory, unsupported_removal, CleanupControl, CleanupRequest,
    CleanupSource, Inventory,
};
use crate::engine::container::docker_network::{NETWORK_FILTER, NETWORK_NAME};
use crate::engine::image_prep::AgentImagePreparer;

const CONTAINER: CleanupCategory = CleanupCategory::StoppedRuntimeObject;
const IMAGE: CleanupCategory = CleanupCategory::RuntimeImage;
const NETWORK: CleanupCategory = CleanupCategory::RuntimeNetwork;

/// Label of an image a worker built for a lease. Those are recorded in, and
/// removed through, the worker's own lease image store.
pub const LEASE_OWNER_LABEL: &str = "dev.awman.lease-owner";

/// Most ids handed to one `inspect`, well below any argument limit.
const INSPECT_BATCH: usize = 200;

/// Only the fields the decision needs: a full inspection would also carry
/// every container's environment.
const CONTAINER_FORMAT: &str = r#"{"id":{{json .Id}},"name":{{json .Name}},"state":{{json .State.Status}},"finished":{{json .State.FinishedAt}},"image":{{json .Image}},"labels":{{json .Config.Labels}},"networks":{{json .NetworkSettings.Networks}}}"#;
const IMAGE_FORMAT: &str = r#"{"id":{{json .Id}},"tags":{{json .RepoTags}},"digests":{{json .RepoDigests}},"size":{{json .Size}},"labels":{{json .Config.Labels}}}"#;
const NETWORK_FORMAT: &str =
    r#"{"id":{{json .ID}},"name":{{json .Name}},"labels":{{json .Labels}}}"#;

pub struct DockerCleanup {
    store: CleanupStore,
    env: Option<EnvSnapshot>,
    /// Why no endpoint was resolved.
    unresolved: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct Container {
    id: String,
    name: String,
    state: String,
    finished: String,
    image: String,
    labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    networks: Option<BTreeMap<String, Endpoint>>,
}

#[derive(Debug, Clone, Deserialize)]
struct Endpoint {
    #[serde(rename = "NetworkID", default)]
    network_id: String,
}

impl Container {
    /// The names and IDs of its networks, also of a stopped container. One
    /// that never started can have a network without its ID.
    fn networks(&self) -> impl Iterator<Item = &str> {
        let networks = self.networks.iter().flatten();
        networks.flat_map(|(key, endpoint)| [key.as_str(), endpoint.network_id.as_str()])
    }

    fn name(&self) -> &str {
        self.name.trim_start_matches('/')
    }

    fn label(&self, key: &str) -> Option<&str> {
        self.labels.as_ref()?.get(key).map(String::as_str)
    }

    fn is_stopped(&self) -> bool {
        matches!(self.state.as_str(), "exited" | "dead")
    }

    fn fingerprint(&self) -> String {
        sha256_hex(format!(
            "{}\n{}\n{}\n{}\n{:?}",
            self.id, self.name, self.image, self.finished, self.labels
        ))
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Image {
    id: String,
    tags: Option<Vec<String>>,
    digests: Option<Vec<String>>,
    size: u64,
    labels: Option<BTreeMap<String, String>>,
}

impl Image {
    fn tags(&self) -> Vec<&str> {
        self.tags
            .iter()
            .flatten()
            .map(String::as_str)
            .filter(|tag| !tag.is_empty() && *tag != "<none>:<none>")
            .collect()
    }

    fn label(&self, key: &str) -> Option<&str> {
        self.labels.as_ref()?.get(key).map(String::as_str)
    }

    /// Every spelling a reference may use for it.
    fn keys(&self) -> BTreeSet<String> {
        let mut keys = BTreeSet::from([self.id.clone()]);
        for tag in self.tags() {
            keys.insert(tag.to_string());
            keys.insert(AgentImagePreparer::normalize_build_reference(tag));
        }
        for reference in self.digests.iter().flatten() {
            if let Some((_, digest)) = reference.split_once('@') {
                keys.insert(digest.to_string());
            }
        }
        keys
    }

    fn fingerprint(&self) -> String {
        let mut tags = self.tags();
        tags.sort_unstable();
        sha256_hex(format!("{}\n{tags:?}\n{:?}", self.id, self.labels))
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Network {
    id: String,
    name: String,
    labels: Option<BTreeMap<String, String>>,
}

impl Network {
    fn is_awmans(&self) -> bool {
        let label = self.labels.as_ref().and_then(|labels| labels.get("awman"));
        self.name == NETWORK_NAME && label.is_some_and(|value| value == "true")
    }

    fn fingerprint(&self) -> String {
        sha256_hex(format!("{}\n{}\n{:?}", self.id, self.name, self.labels))
    }
}

fn full_id(id: &str) -> bool {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether the CLI's error says the object does not exist.
fn is_missing(stderr: &str) -> bool {
    let mut lines = stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .peekable();
    lines.peek().is_some()
        && lines.all(|line| {
            let line = line.to_ascii_lowercase();
            let network = line.split_once("network ");
            network.is_some_and(|(_, rest)| rest.ends_with(" not found"))
                || [
                    "no such container:",
                    "no such image:",
                    "no such object:",
                    "no such network:",
                ]
                .iter()
                .any(|message| line.contains(message))
        })
}

fn local_socket(endpoint: &str) -> bool {
    (endpoint.starts_with("unix:///") || endpoint.starts_with("npipe://"))
        && !endpoint.chars().any(char::is_control)
}

impl DockerCleanup {
    pub const CATEGORIES: &'static [CleanupCategory] = &[
        CleanupCategory::StoppedRuntimeObject,
        CleanupCategory::RuntimeImage,
        CleanupCategory::BuilderCache,
        CleanupCategory::RuntimeVolume,
        CleanupCategory::RuntimeNetwork,
    ];

    /// Without an explicit instance environment no host probe is authorized.
    pub fn new(location: impl Into<String>) -> Self {
        Self {
            store: CleanupStore::new(StoreKind::Docker, location),
            env: None,
            unresolved: None,
        }
    }

    /// The location must be a local socket, not a context name.
    pub fn with_env(location: impl Into<String>, env: EnvSnapshot) -> Self {
        let location = location.into();
        let unresolved = (!local_socket(&location))
            .then(|| "its endpoint is not a local socket; remote engines are not cleaned".into());
        Self {
            store: CleanupStore::new(StoreKind::Docker, location),
            env: Some(env),
            unresolved,
        }
    }

    /// The engine the Docker CLI already uses in `env` (`DOCKER_HOST`,
    /// `DOCKER_CONTEXT` or the current context). Reads the CLI's own
    /// configuration; contacts no engine and lists no other context. Blocks.
    pub fn resolve(env: EnvSnapshot, control: &CleanupControl) -> Self {
        let args = [
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ];
        let endpoint = match host_cli::query(&env, "docker", &args, control) {
            Ok(output) if output.ok => Ok(output.stdout.trim().to_string()),
            Ok(output) => Err(format!(
                "its endpoint could not be read: {}",
                output.error()
            )),
            Err(reason) => Err(reason),
        };
        match endpoint {
            Ok(endpoint) => Self::with_env(endpoint, env),
            Err(reason) => Self {
                store: CleanupStore::new(StoreKind::Docker, ""),
                env: Some(env),
                unresolved: Some(reason),
            },
        }
    }

    fn args<'a>(&'a self, args: &[&'a str]) -> Vec<&'a str> {
        let mut full = vec!["--host", self.store.location.as_str()];
        full.extend_from_slice(args);
        full
    }

    fn query(
        &self,
        env: &EnvSnapshot,
        args: &[&str],
        request: &CleanupRequest,
    ) -> Result<Output, String> {
        host_cli::query(env, "docker", &self.args(args), &request.control)
    }

    fn ids(
        &self,
        env: &EnvSnapshot,
        args: &[&str],
        request: &CleanupRequest,
    ) -> Result<BTreeSet<String>, String> {
        let output = self.query(env, args, request)?;
        if !output.ok {
            return Err(output.error());
        }
        Ok(output
            .stdout
            .lines()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Inspect `ids`. An object that vanished since it was listed is left
    /// out; any other error fails the whole inspection.
    fn inspect<T: serde::de::DeserializeOwned>(
        &self,
        env: &EnvSnapshot,
        kind: &str,
        format: &str,
        ids: &BTreeSet<String>,
        request: &CleanupRequest,
    ) -> Result<Vec<T>, String> {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut found = Vec::new();
        for batch in ids.chunks(INSPECT_BATCH) {
            let mut args = vec![kind, "inspect", "--format", format];
            args.extend_from_slice(batch);
            let output = self.query(env, &args, request)?;
            if !output.ok && !is_missing(&output.stderr) {
                return Err(output.error());
            }
            for line in output.stdout.lines().filter(|l| !l.trim().is_empty()) {
                found
                    .push(serde_json::from_str(line).map_err(|_| {
                        format!("Docker returned an unreadable {kind} description")
                    })?);
            }
        }
        Ok(found)
    }

    fn container(&self, container: &Container, request: &CleanupRequest) -> CleanupCandidate {
        let mut safety = SafetyFacts::new(producer_lock(CONTAINER))
            .owned_by(OwnershipKind::NamingConvention, "awman- container name")
            .fingerprint(container.fingerprint())
            .observed(&container.state);
        let labelled = container.label("awman") == Some("true");
        if labelled {
            safety = safety.owned_by(OwnershipKind::Label, "awman=true");
        }
        let mut keys = vec![container.id.as_str(), container.name()];
        keys.extend(container.label("awman.profile-execution"));
        let session = container
            .label("awman.session")
            .map(|id| request.roots.reference(RootKind::ApiSession, [id]));
        let disposition = if !labelled
            || !full_id(&container.id)
            || !super::apple::generated_name(container.name())
        {
            Disposition::retained(
                RetainKind::NotOwned,
                "it has no awman ownership label, generated name or full container ID",
            )
        } else if !container.is_stopped() {
            Disposition::retained(
                RetainKind::Active,
                format!("the container is {}", container.state),
            )
        } else if let Some(held) = session.filter(|r| !r.is_unreferenced()) {
            held.disposition()
        } else {
            let reference = request.roots.reference(RootKind::RuntimeObject, keys);
            if let Reference::Unreferenced { checked } = &reference {
                safety = safety.checked(checked.iter().copied());
            }
            reference.disposition()
        };
        CleanupCandidate::new(
            CONTAINER,
            self.store.clone(),
            ResourceIdentity::RuntimeObject {
                id: container.id.clone(),
                name: Some(container.name().to_string()),
                digest: None,
            },
            container.name(),
            ByteEstimate::unknown(),
            safety,
            disposition,
        )
    }

    /// `holders` are the images of containers that stay.
    fn image(
        &self,
        env: &EnvSnapshot,
        image: &Image,
        holders: &BTreeSet<String>,
        request: &CleanupRequest,
    ) -> CleanupCandidate {
        let tags = image.tags();
        let keys = image.keys();
        let keys = || keys.iter().map(String::as_str);
        let awman_named =
            |tag: &&str| AgentImagePreparer::normalize_build_reference(tag).starts_with("awman-");
        let mut safety = SafetyFacts::new(producer_lock(IMAGE)).fingerprint(image.fingerprint());
        let labelled = image.label(REPO_LABEL).is_some() && image.label(INPUTS_LABEL).is_some();
        // A label is inherited by whatever is built on an awman image, so the
        // image must also carry awman's own name.
        let owned =
            labelled && full_id(&image.id) && !tags.is_empty() && tags.iter().all(awman_named);
        if owned {
            safety = safety.owned_by(OwnershipKind::Label, format!("{REPO_LABEL} label"));
        }
        let reference = request.roots.reference(RootKind::Image, keys());
        let disposition = if labelled && tags.is_empty() {
            Disposition::retained(
                RetainKind::NotOwned,
                "it lost its tag, and every image built on an awman image inherits its labels, \
                 so they do not prove that awman built it",
            )
        } else if !owned {
            Disposition::retained(
                RetainKind::NotOwned,
                "it is not an image awman built under its own name",
            )
        } else if let Some(reason) = builder_source_retention(request, StoreKind::Docker, keys()) {
            Disposition::Retained { reason }
        } else if image.label(LEASE_OWNER_LABEL).is_some() {
            Disposition::retained(
                RetainKind::Referenced,
                "a worker keeps it in its lease image cache",
            )
        } else if !reference.is_unreferenced() {
            reference.disposition()
        } else if holders.contains(&image.id) {
            Disposition::retained(RetainKind::Referenced, "a container still uses it")
        } else if tags.len() > 1 {
            Disposition::retained(
                RetainKind::Unsupported,
                "it has several tags, so Docker cannot remove it by id without force",
            )
        } else {
            owner_absence(env, image.label(REPO_LABEL))
        };
        if let Reference::Unreferenced { checked } = reference {
            safety = safety.checked(checked);
        }
        let label = match tags.first() {
            Some(tag) => tag.to_string(),
            None => format!(
                "untagged image {}",
                image
                    .id
                    .trim_start_matches("sha256:")
                    .chars()
                    .take(12)
                    .collect::<String>()
            ),
        };
        CleanupCandidate::new(
            IMAGE,
            self.store.clone(),
            ResourceIdentity::RuntimeObject {
                id: image.id.clone(),
                name: tags.first().map(|tag| tag.to_string()),
                digest: None,
            },
            label,
            ByteEstimate::logical_only(image.size).shared(&image.id),
            safety,
            disposition,
        )
    }

    /// `holders` name the networks of containers that stay, whoever runs them.
    fn network(&self, network: &Network, holders: &BTreeSet<String>) -> CleanupCandidate {
        let mut safety = SafetyFacts::new(producer_lock(NETWORK))
            .owned_by(OwnershipKind::NamingConvention, NETWORK_NAME)
            .fingerprint(network.fingerprint());
        let disposition = if !network.is_awmans() || !full_id(&network.id) {
            Disposition::retained(
                RetainKind::NotOwned,
                "it has no awman ownership label or full network ID",
            )
        } else {
            safety = safety.owned_by(OwnershipKind::Label, "awman=true");
            if holders.contains(&network.id) || holders.contains(&network.name) {
                Disposition::retained(RetainKind::Referenced, "a container still uses it")
            } else {
                Disposition::Eligible
            }
        };
        CleanupCandidate::new(
            NETWORK,
            self.store.clone(),
            ResourceIdentity::RuntimeObject {
                id: network.id.clone(),
                name: Some(network.name.clone()),
                digest: None,
            },
            &network.name,
            ByteEstimate::exact(0),
            safety,
            disposition,
        )
    }

    /// Worker records must use this same local endpoint and bounded CLI.
    pub(crate) fn lease_image(
        &self,
        id: &str,
        request: &CleanupRequest,
    ) -> Result<Option<crate::engine::container::runtime::ImageMetadata>, String> {
        if let Some(reason) = &self.unresolved {
            return Err(reason.clone());
        }
        let env = self.env.as_ref().ok_or("Docker is unavailable")?;
        if !full_id(id) {
            return Err("worker record has no full image ID".into());
        }
        let mut rows = self.inspect::<Image>(
            env,
            "image",
            IMAGE_FORMAT,
            &BTreeSet::from([id.to_string()]),
            request,
        )?;
        Ok(rows
            .pop()
            .map(|image| crate::engine::container::runtime::ImageMetadata {
                id: image.id,
                tags: image.tags.unwrap_or_default(),
                labels: image.labels.unwrap_or_default(),
                manifest_digest: None,
                size_bytes: image.size,
            }))
    }

    pub(crate) fn remove_lease_image(&self, id: &str) -> RemovalOutcome {
        let Some(env) = self
            .env
            .as_ref()
            .filter(|_| self.unresolved.is_none() && full_id(id))
        else {
            return unsupported_removal();
        };
        self.remove_object(env, &["image", "rm", "--no-prune", id])
            .unwrap_or_else(|outcome| outcome)
    }

    fn containers(
        &self,
        env: &EnvSnapshot,
        request: &CleanupRequest,
    ) -> Result<Vec<Container>, String> {
        let ids = self.ids(env, &["ps", "--all", "--quiet", "--no-trunc"], request)?;
        self.inspect(env, "container", CONTAINER_FORMAT, &ids, request)
    }

    fn images(&self, env: &EnvSnapshot, request: &CleanupRequest) -> Result<Vec<Image>, String> {
        let filter = format!("label={REPO_LABEL}");
        let args = ["image", "ls", "--quiet", "--no-trunc", "--filter", &filter];
        let ids = self.ids(env, &args, request)?;
        self.inspect(env, "image", IMAGE_FORMAT, &ids, request)
    }

    fn networks(
        &self,
        env: &EnvSnapshot,
        request: &CleanupRequest,
    ) -> Result<Vec<Network>, String> {
        let args = [
            "network",
            "ls",
            "--quiet",
            "--no-trunc",
            "--filter",
            NETWORK_FILTER,
        ];
        let ids = self.ids(env, &args, request)?;
        self.inspect(env, "network", NETWORK_FORMAT, &ids, request)
    }

    /// Re-read one object by id: `Ok(None)` when it is gone.
    fn one<T: serde::de::DeserializeOwned>(
        &self,
        env: &EnvSnapshot,
        kind: &str,
        format: &str,
        id: &str,
        request: &CleanupRequest,
    ) -> Result<Option<T>, RemovalOutcome> {
        self.inspect(
            env,
            kind,
            format,
            &BTreeSet::from([id.to_string()]),
            request,
        )
        .map(|mut rows| rows.pop())
        .map_err(|e| retained(RetainKind::UnreadableMetadata, e))
    }

    fn remove(
        &self,
        env: &EnvSnapshot,
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> Result<RemovalOutcome, RemovalOutcome> {
        let ResourceIdentity::RuntimeObject { id, .. } = &candidate.identity else {
            return Err(retained(RetainKind::NotOwned, "is not a Docker object"));
        };
        let absent = Err(RemovalOutcome::AlreadyAbsent);
        // Held until the image is gone: no build can start or tag it.
        let mut _fence = None;
        let (current, command) = if candidate.category == CONTAINER {
            let Some(found) = self.one(env, "container", CONTAINER_FORMAT, id, request)? else {
                return absent;
            };
            (
                self.container(&found, request),
                vec!["container", "rm", id.as_str()],
            )
        } else if candidate.category == NETWORK {
            let Some(found) = self.one(env, "network", NETWORK_FORMAT, id, request)? else {
                return absent;
            };
            // Docker refuses only for running containers, so ask for all.
            let holders = self
                .containers(env, request)
                .map_err(|e| retained(RetainKind::UnreadableMetadata, e))?
                .iter()
                .flat_map(Container::networks)
                .map(str::to_owned)
                .collect();
            (
                self.network(&found, &holders),
                vec!["network", "rm", id.as_str()],
            )
        } else {
            _fence = Some(build_fence(env, request)?);
            let Some(found) = self.one::<Image>(env, "image", IMAGE_FORMAT, id, request)? else {
                return absent;
            };
            let keys = found.keys();
            let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
            if let Some(outcome) = pending_reference(env, &keys, request) {
                return Err(outcome);
            }
            (
                self.image(env, &found, &BTreeSet::new(), request),
                // Without `--no-prune` Docker also deletes untagged parents.
                vec!["image", "rm", "--no-prune", id.as_str()],
            )
        };
        if let Disposition::Retained { reason } = current.disposition {
            return Err(RemovalOutcome::Retained(reason));
        }
        if current.id != candidate.id || current.safety.fingerprint != candidate.safety.fingerprint
        {
            return Err(retained(
                RetainKind::Changed,
                "it changed since it was reviewed",
            ));
        }
        if let Err(e) = request.control.check() {
            return Err(retained(RetainKind::Other, e.to_string()));
        }
        self.remove_object(env, &command)
    }

    fn remove_object(
        &self,
        env: &EnvSnapshot,
        command: &[&str],
    ) -> Result<RemovalOutcome, RemovalOutcome> {
        let absent = Err(RemovalOutcome::AlreadyAbsent);
        let output = host_cli::remove(env, "docker", &self.args(command))
            .map_err(|error| RemovalOutcome::Failed { error })?;
        if output.ok {
            return Ok(RemovalOutcome::Deleted { reclaimed: None });
        }
        if is_missing(&output.stderr) {
            return absent;
        }
        // Docker itself refuses an object that came into use in between.
        let refusal = output.stderr.to_ascii_lowercase();
        if [
            "conflict",
            "is being used",
            "running container",
            "container is running",
            "has active endpoints",
        ]
        .iter()
        .any(|text| refusal.contains(text))
        {
            return Err(retained(RetainKind::Active, output.error()));
        }
        Ok(RemovalOutcome::Failed {
            error: output.error(),
        })
    }
}

fn retained(kind: RetainKind, detail: impl Into<String>) -> RemovalOutcome {
    RemovalOutcome::Retained(Retention::new(kind, detail))
}

impl CleanupSource for DockerCleanup {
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
        if let Some(reason) = &self.unresolved {
            return Inventory::unavailable(self.store.clone(), reason);
        }
        let containers = match self.containers(env, request) {
            Ok(containers) => containers,
            Err(e) => return Inventory::unavailable(self.store.clone(), e),
        };
        let mut found = Inventory::default();
        let mut holders = BTreeSet::new();
        let mut network_holders = BTreeSet::new();
        for container in &containers {
            let ours = container.is_stopped()
                && container.name().starts_with("awman-")
                && container.name() != "awman-";
            let candidate = ours.then(|| self.container(container, request));
            if !candidate
                .as_ref()
                .is_some_and(CleanupCandidate::is_eligible)
            {
                holders.insert(container.image.clone());
                network_holders.extend(container.networks().map(str::to_owned));
            }
            found.candidates.extend(candidate);
        }
        match self.images(env, request) {
            Ok(images) => found.candidates.extend(
                images
                    .iter()
                    .map(|image| self.image(env, image, &holders, request)),
            ),
            Err(reason) => found.stores.push(StoreStatus {
                store: self.store.clone(),
                category: Some(IMAGE),
                availability: StoreAvailability::Unavailable,
                reason,
            }),
        }
        match self.networks(env, request) {
            Ok(networks) => found.candidates.extend(
                networks
                    .iter()
                    .map(|network| self.network(network, &network_holders)),
            ),
            Err(reason) => found.stores.push(StoreStatus {
                store: self.store.clone(),
                category: Some(NETWORK),
                availability: StoreAvailability::Unavailable,
                reason,
            }),
        }
        found.stores.extend([
            StoreStatus::unsupported(
                self.store.clone(),
                CleanupCategory::BuilderCache,
                "Docker cannot show which build cache is awman's",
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
        candidate: &CleanupCandidate,
        request: &CleanupRequest,
    ) -> RemovalOutcome {
        let Some(env) = &self.env else {
            return unsupported_removal();
        };
        if self.unresolved.is_some() || !matches!(candidate.category, CONTAINER | IMAGE | NETWORK) {
            return unsupported_removal();
        }
        self.remove(env, candidate, request)
            .unwrap_or_else(|outcome| outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_sockets_and_full_ids_are_accepted() {
        for endpoint in [
            "unix:///var/run/docker.sock",
            "npipe:////./pipe/docker_engine",
        ] {
            assert!(local_socket(endpoint), "{endpoint}");
        }
        for endpoint in ["tcp://127.0.0.1:2375", "ssh://host", "", "unix:///a\nb"] {
            assert!(!local_socket(endpoint), "{endpoint:?}");
        }
        assert!(full_id(&"a".repeat(64)));
        assert!(full_id(&format!("sha256:{}", "a".repeat(64))));
        assert!(!full_id("abc123"));
    }

    #[test]
    fn only_a_pure_not_found_error_means_absent() {
        assert!(is_missing(
            "Error response from daemon: No such container: x\n"
        ));
        for network in [
            "Error response from daemon: network aa11 not found\n",
            "Error: No such network: aa11\n",
        ] {
            assert!(is_missing(network), "{network}");
        }
        assert!(!is_missing(""));
        assert!(!is_missing(
            "dial unix docker.sock: no such file or directory"
        ));
        assert!(!is_missing(
            "No such image: x\nCannot connect to the Docker daemon"
        ));
    }

    #[test]
    fn an_image_the_enabled_builder_reads_is_kept_for_its_owner() {
        use std::sync::Arc;

        use awman_test_support::{TestCase, TestSandbox};

        use crate::data::cleanup::ProtectedImages;
        use crate::engine::cleanup::worktrees::testing::{assert_retained, inputs, request};

        let s = TestSandbox::for_test(TestCase::component(
            "engine::cleanup::docker::tests::an_image_the_enabled_builder_reads_is_kept_for_its_owner",
        ));
        let inputs = inputs(&s, None);
        let live = request(&inputs);
        let source = DockerCleanup::new("unix:///private/docker.sock");
        let gone = "project-6a0f4b52-0b1c-4e0e-9a59-3d1f3f2f7c11";
        let image = Image {
            id: format!("sha256:{}", "a".repeat(64)),
            tags: Some(vec!["awman-web:latest".into()]),
            digests: None,
            size: 1,
            labels: Some(BTreeMap::from([
                (REPO_LABEL.to_string(), gone.to_string()),
                (INPUTS_LABEL.to_string(), "aa".to_string()),
            ])),
        };
        let judge = |image: &Image, request: &CleanupRequest| {
            source.image(&inputs.env, image, &BTreeSet::new(), request)
        };
        assert!(judge(&image, &live).is_eligible());

        let mut protected = ProtectedImages::none();
        protected.protect(StoreKind::Docker, ["awman-web:latest"], "worktree feature");
        let builder = CleanupRequest {
            protected_images: Arc::new(protected),
            ..live.clone()
        };
        assert_retained(
            &judge(&image, &builder),
            RetainKind::EnabledBuilderSource,
            "enabled builder source for worktree feature",
        );

        // Labels are inherited, so without awman's own name they prove nothing.
        for tags in [vec![], vec!["my-app:latest".to_string()]] {
            let foreign = Image {
                tags: Some(tags),
                ..image.clone()
            };
            assert_retained(&judge(&foreign, &live), RetainKind::NotOwned, "awman");
        }
    }
}
