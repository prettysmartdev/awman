//! Content checks and the shared build-lease primitive. Callers decide when
//! to rebuild and whether a failed build may keep using an older image.
use super::*;
use crate::data::image_inputs::{InputsHash, RepoKey, INPUTS_LABEL, REPO_LABEL};
use crate::engine::container::runtime::ImageMetadata;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageFreshness {
    Fresh(ImageMetadata),
    Stale(ImageMetadata),
    Unlabelled(ImageMetadata),
    Missing,
}

impl ImageFreshness {
    pub fn from_image(image: Option<ImageMetadata>, expected: &InputsHash) -> Self {
        match image {
            None => Self::Missing,
            Some(image) => match image.labels.get(INPUTS_LABEL) {
                None => Self::Unlabelled(image),
                Some(label) if expected.matches_label(Some(label)) => Self::Fresh(image),
                Some(_) => Self::Stale(image),
            },
        }
    }
}

/// A build into the selected runtime or an explicit source store. The store
/// key must identify that endpoint; references are normalized
/// before locking so `foo` and `docker.io/library/foo:latest` share a lease.
pub struct ImageBuildSpec {
    pub request: BuildRequest,
    pub store: BuildStoreKey,
    pub inputs: InputsHash,
    pub repo: RepoKey,
    pub force: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageBuildOutcome {
    Built,
    Reused,
}

/// Keep this result alive until export/import finishes, so a concurrent
/// caller cannot retag the source between the build and its import.
pub struct PreparedSourceImage {
    pub identity: BuiltImageIdentity,
    pub outcome: ImageBuildOutcome,
    _lease: ImageBuildLease,
}

impl AgentImagePreparer {
    pub fn for_runtime(
        runtime: Arc<dyn AgentRuntimeEngine>,
        data_home: PathBuf,
        context: ImageBuildContext,
    ) -> Self {
        Self::with_inputs(ImageSources::default(), false, runtime, data_home, context)
    }

    pub fn freshness(
        &self,
        tag: &str,
        expected: &InputsHash,
    ) -> Result<ImageFreshness, EngineError> {
        Ok(ImageFreshness::from_image(
            self.runtime.inspect_image(tag)?,
            expected,
        ))
    }

    /// Recheck *after* acquiring the existing cross-process build lease.
    /// The lease stays held through the build and final label verification.
    /// A failed build is returned unchanged; no warn-and-continue policy here.
    ///
    /// Only a runtime that builds its own images reaches this, and every
    /// such runtime reports image metadata: an image it cannot inspect
    /// (including a typed refusal from a wrapper that did not forward
    /// `inspect_image`) is [`EngineError::ImageUnverifiable`], never an
    /// unchecked build.
    pub async fn build_if_needed(
        &self,
        build: ImageBuildSpec,
        sink: &mut (impl ImagePreparationSink + ?Sized),
    ) -> Result<ImageBuildOutcome, EngineError> {
        build.request.require_runtime_build()?;
        let reference = Self::normalize_build_reference(&build.request.reference);
        let lease = self.build_lock(build.store, reference, sink).await?;
        let runtime = self.runtime.clone();
        let tag = build.request.reference.clone();
        let expected = build.inputs.clone();
        let check_tag = tag.clone();
        let check_runtime = runtime.clone();
        let expected_repo = build.repo.as_str().to_string();
        let fresh = self
            .blocking(move || {
                check_runtime.inspect_image(&check_tag).map(|image| {
                    let same_repo = image
                        .as_ref()
                        .is_some_and(|image| image.labels.get(REPO_LABEL) == Some(&expected_repo));
                    match ImageFreshness::from_image(image, &expected) {
                        ImageFreshness::Fresh(image) if !same_repo => ImageFreshness::Stale(image),
                        freshness => freshness,
                    }
                })
            })
            .await?
            .map_err(|source| unverifiable(&tag, source))?;
        if !build.force && matches!(fresh, ImageFreshness::Fresh(_)) {
            return Ok(ImageBuildOutcome::Reused);
        }
        let mut request = build.request.with_inputs(&build.inputs, &build.repo);
        // The builder process dies with the preparation (run cancel, drop).
        request.cancel = self.cancel.clone();
        sink.build_started(&tag);
        let result = super::bridge::stream(
            self.cancel.clone(),
            move |tx| {
                // The blocking worker owns the lease. Dropping its awaiting
                // future must not release it while a CLI is still building.
                runtime.build_image(&request, &mut |line| {
                    let _ = tx.blocking_send(line.to_owned());
                })?;
                Ok(lease)
            },
            |line: String| sink.build_output(&line),
        )
        .await;
        sink.build_finished(
            &tag,
            result.as_ref().err().map(ToString::to_string).as_deref(),
        );
        let _lease = result?;
        let runtime = self.runtime.clone();
        let expected = build.inputs;
        self.blocking(move || {
            let image = runtime
                .inspect_image(&tag)
                .map_err(|source| unverifiable(&tag, source))?;
            if matches!(
                ImageFreshness::from_image(image, &expected),
                ImageFreshness::Fresh(_)
            ) {
                Ok(ImageBuildOutcome::Built)
            } else {
                Err(EngineError::Container(format!(
                    "{tag}: build did not install the expected inputs label"
                )))
            }
        })
        .await?
    }

    pub async fn source_freshness(
        &mut self,
        target: builder::BuildTarget,
        reference: String,
        expected: &InputsHash,
    ) -> Result<ImageFreshness, EngineError> {
        let builder = self.builder();
        let control = crate::engine::container::BuildControl::source_build(self.cancel.clone());
        let image = self
            .blocking(move || builder.inspect_metadata(&target, &reference, &control))
            .await??;
        Ok(ImageFreshness::from_image(image, expected))
    }

    /// Source-store counterpart of `build_if_needed`. Both use the same
    /// build lock store as ready's receipt/import path.
    pub async fn build_source_if_needed(
        &mut self,
        spec: &ImageBuildSpec,
        sink: &mut (impl ImagePreparationSink + ?Sized),
    ) -> Result<PreparedSourceImage, EngineError> {
        let target_store = match &spec.request.target {
            builder::BuildTarget::Docker { endpoint } => BuildStoreKey::Docker {
                endpoint: endpoint.clone(),
            },
            builder::BuildTarget::Apple => BuildStoreKey::AppleLocal,
            builder::BuildTarget::Runtime => {
                return Err(EngineError::Config(
                    "source build requires an explicit source store".into(),
                ))
            }
        };
        if target_store != spec.store {
            return Err(EngineError::Config(
                "image build lock does not match its source store".into(),
            ));
        }
        let lease = self
            .build_lock(
                spec.store.clone(),
                Self::normalize_build_reference(&spec.request.reference),
                sink,
            )
            .await?;
        let cached = if spec.force {
            None
        } else {
            match self
                .source_freshness(
                    spec.request.target.clone(),
                    spec.request.reference.clone(),
                    &spec.inputs,
                )
                .await?
            {
                ImageFreshness::Fresh(image) => Some(image),
                _ => None,
            }
        };
        let cached_identity = if let Some(image) = cached {
            match self
                .inspect_source(
                    spec.request.target.clone(),
                    spec.request.reference.clone(),
                    spec.request.platform.clone(),
                )
                .await?
            {
                builder::SourceImage::Present(identity) => Some(identity),
                builder::SourceImage::Unbound
                    if spec.request.target == builder::BuildTarget::Apple =>
                {
                    // Older Apple inspection only reports an index. Rebuild
                    // to obtain a manifest receipt rather than treating that
                    // index as a selected platform's manifest.
                    image
                        .manifest_digest
                        .map(|digest| {
                            BuiltImageIdentity::new(
                                None,
                                Some(digest),
                                spec.request.platform.clone(),
                            )
                            .map_err(EngineError::Config)
                        })
                        .transpose()?
                }
                _ => {
                    return Err(EngineError::Container(
                        "source image has no single-platform build identity".into(),
                    ))
                }
            }
        } else {
            None
        };
        let (identity, outcome, lease) = if let Some(identity) = cached_identity {
            (identity, ImageBuildOutcome::Reused, lease)
        } else {
            let request = spec.request.clone().with_inputs(&spec.inputs, &spec.repo);
            let builder = self.builder();
            let control = crate::engine::container::BuildControl::source_build(self.cancel.clone());
            sink.build_started(&spec.request.reference);
            let result = super::bridge::stream(
                self.cancel.clone(),
                move |tx| {
                    let identity = builder.build(&request, &control, &mut |line| {
                        let _ = tx.blocking_send(line.to_owned());
                    })?;
                    Ok((identity, lease))
                },
                |line: String| sink.build_output(&line),
            )
            .await;
            sink.build_finished(
                &spec.request.reference,
                result.as_ref().err().map(ToString::to_string).as_deref(),
            );
            let (identity, lease) = result?;
            if !matches!(
                self.source_freshness(
                    spec.request.target.clone(),
                    spec.request.reference.clone(),
                    &spec.inputs
                )
                .await?,
                ImageFreshness::Fresh(_)
            ) {
                return Err(EngineError::Container(
                    "source build did not publish the expected inputs label".into(),
                ));
            }
            (identity, ImageBuildOutcome::Built, lease)
        };
        Ok(PreparedSourceImage {
            identity,
            outcome,
            _lease: lease,
        })
    }

    pub(super) fn repo_labels(&self) -> std::collections::BTreeMap<String, String> {
        [(REPO_LABEL.into(), self.repo_key().as_str().into())].into()
    }
}

/// An image under `tag` whose metadata could not be read: neither absent
/// nor safely reusable.
pub(crate) fn unverifiable(tag: &str, source: EngineError) -> EngineError {
    EngineError::ImageUnverifiable {
        tag: tag.to_string(),
        source: Box::new(source),
    }
}

/// Resolve the store used by the runtime CLI, including Docker's persistent
/// context selection. Ready, session refresh and lease cleanup share this key.
pub(crate) fn runtime_store_key(
    runtime: &dyn AgentRuntimeEngine,
    env: &crate::data::config::env::EnvSnapshot,
) -> Result<BuildStoreKey, EngineError> {
    match runtime.runtime_name() {
        "apple-containers" => Ok(BuildStoreKey::AppleLocal),
        "docker" => {
            if let (Some(context), _) = env.runtime_endpoint() {
                return Ok(BuildStoreKey::Docker {
                    endpoint: format!("docker-context:{context}"),
                });
            }
            // The Docker CLI also supports endpoints the builtin source
            // exporter cannot open (SSH and Windows pipes). Keep them isolated
            // using a non-secret key without requiring the exporter to run.
            if let Some(host) = env
                .docker_host()
                .filter(|host| host.starts_with("npipe:") || host.starts_with("ssh:"))
            {
                return Ok(BuildStoreKey::Docker {
                    endpoint: format!("docker-cli:{}", crate::data::fs::hash::sha256_hex(&host)),
                });
            }
            if env.docker_host().is_none() {
                let config = env
                    .get("DOCKER_CONFIG")
                    .map(std::path::PathBuf::from)
                    .or_else(|| env.home_dir().map(|home| home.join(".docker")))
                    .map(|dir| dir.join("config.json"));
                if let Some(path) = config {
                    match std::fs::read(&path) {
                        Ok(bytes) => {
                            let value: serde_json::Value =
                                serde_json::from_slice(&bytes).map_err(|_| {
                                    EngineError::Config(
                                        "cannot read Docker context configuration".into(),
                                    )
                                })?;
                            if let Some(context) = value
                                .get("currentContext")
                                .and_then(serde_json::Value::as_str)
                                .filter(|c| !c.is_empty() && *c != "default")
                            {
                                return Ok(BuildStoreKey::Docker {
                                    endpoint: format!("docker-context:{context}"),
                                });
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(EngineError::io(&path, error)),
                    }
                }
            }
            let endpoint = crate::engine::oci::docker_engine::resolve_endpoint(None, None, env)?;
            Ok(BuildStoreKey::Docker {
                endpoint: endpoint.describe(),
            })
        }
        _ => Err(EngineError::NotImplemented("lease image store")),
    }
}

/// Resolve repository attribution once using the same environment as builds.
/// The repo label for a typed setup root: `project-<uuid>` for project-owned
/// setup (never inferred from the folder or its `config.json`), else the
/// repository key of the root.
pub fn setup_repo_key(
    root: &crate::data::project::SetupRoot,
    env: &crate::data::config::env::EnvSnapshot,
) -> RepoKey {
    RepoKey::for_setup_root(root, |path| repo_key(path, env))
}

pub fn repo_key(root: &std::path::Path, env: &crate::data::config::env::EnvSnapshot) -> RepoKey {
    let origin = crate::engine::git::GitEngine::with_env(env.clone())
        .remote_url(root, "origin")
        .ok();
    RepoKey::for_repo(origin.as_deref(), root)
}
