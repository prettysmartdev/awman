use super::*;
use crate::data::error::DataError;

pub(crate) struct BuildPreparation {
    /// The content the import must install, when it is known: the build's
    /// receipt, or the identity the source store reports for the reference.
    pub(crate) expected: Option<BuiltImageIdentity>,
    pub(crate) force_refresh: bool,
    pub(crate) pending_key: Option<PendingBuildKey>,
    // The base and agent references cannot be rebuilt or retagged by
    // another awman process until the resulting archive has been imported
    // and the receipt settled.
    pub(super) _leases: Vec<ImageBuildLease>,
    pub(super) status: StepStatus,
    pub(super) warning: Option<ReadyImageWarning>,
    /// The build succeeded but the import must not run (cancelled, or its
    /// receipt could not be recorded): the import row fails with this.
    pub(super) blocked: Option<String>,
}

impl BuildPreparation {
    /// Nothing to build and nothing to bind: import exactly as with the
    /// builder disabled.
    pub(super) fn import_only(status: StepStatus, warning: Option<ReadyImageWarning>) -> Self {
        Self {
            expected: None,
            force_refresh: false,
            pending_key: None,
            _leases: Vec::new(),
            status,
            warning,
            blocked: None,
        }
    }
}

impl AgentImagePreparer {
    /// Take the cross-process build lock on `reference` in `store`. When
    /// another awman process holds it (e.g. a running `awman ready --build`),
    /// say so before waiting rather than block silently. A wait abandoned
    /// because the preparation was cancelled is
    /// [`EngineError::ImageAcquisitionCancelled`]; a lock file that cannot
    /// be taken is [`EngineError::Data`].
    pub(crate) async fn build_lock(
        &self,
        store: BuildStoreKey,
        reference: String,
        frontend: &mut (impl crate::data::message::UserMessageSink + ?Sized),
    ) -> Result<ImageBuildLease, EngineError> {
        let locks = self.build_locks.clone();
        let (try_locks, try_store, try_reference) =
            (locks.clone(), store.clone(), reference.clone());
        if let Some(lease) = self
            .blocking(move || try_locks.try_lock(&try_store, &try_reference))
            .await??
        {
            return Ok(lease);
        }
        frontend.write_message(crate::data::message::UserMessage {
            level: crate::data::message::MessageLevel::Info,
            text: format!(
                "Waiting for another awman process to finish with {reference} in {}…",
                store.describe()
            ),
        });
        let cancel = self.cancel.clone();
        let check = cancel.clone();
        let lease = self
            .blocking(move || locks.lock(&store, &reference, || cancelled_check(&check)))
            .await?;
        lease.map_err(|error| cancelled_or_data(&cancel, error))
    }

    pub(super) async fn load_receipt(
        &self,
        key: &PendingBuildKey,
    ) -> Result<Option<PendingBuiltImage>, EngineError> {
        let store = self.pending_builds.clone();
        let key = key.clone();
        Ok(self.blocking(move || store.load(&key)).await??)
    }

    async fn save_receipt(&self, receipt: PendingBuiltImage) -> Result<(), EngineError> {
        let store = self.pending_builds.clone();
        let cancel = self.cancel.clone();
        let check = cancel.clone();
        self.blocking(move || store.save(&receipt, || cancelled_check(&check)))
            .await?
            .map_err(|error| cancelled_or_data(&cancel, error))
    }

    /// Remove the receipt for `key` only if it still describes `installed`
    /// (compare-and-delete). Callers hold the agent's build lease, which
    /// every receipt writer also holds, so no newer receipt can be lost.
    pub(super) async fn settle_receipt(
        &self,
        key: &PendingBuildKey,
        installed: &crate::data::oci_identity::ImageIdentity,
    ) -> Result<(), String> {
        let store = self.pending_builds.clone();
        let key = key.clone();
        let installed = installed.clone();
        self.blocking(move || match store.load(&key)? {
            Some(receipt) if receipt.identity.matches(&installed) => store.remove(&key),
            _ => Ok(()),
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    /// Drop a receipt whose build the source reference no longer holds.
    async fn discard_receipt(&self, key: &PendingBuildKey) -> Result<(), String> {
        let store = self.pending_builds.clone();
        let key = key.clone();
        self.blocking(move || store.remove(&key))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    pub(super) async fn prepare_local_image(
        &mut self,
        frontend: &mut (impl ImagePreparationSink + ?Sized),
        resolved: &crate::engine::oci::ResolvedImageSource,
        selected: &BuilderSelection,
        request: &AgentImageRequest<'_>,
    ) -> Result<BuildPreparation, String> {
        let diagnostic = |error: EngineError| {
            crate::engine::oci::docker_engine::failure_message_at(
                &error,
                resolved.docker_endpoint.as_ref(),
            )
        };
        let tag = request.tag;
        let agent = request.agent;
        let policy = request.policy;
        use crate::data::message::{MessageLevel, UserMessage};
        use crate::engine::oci::SourceImage;
        let target = match selected {
            BuilderSelection::Local(target) => target.clone(),
            BuilderSelection::Incompatible(source_kind) => {
                // A failed lookup fails closed (`ImageUnverifiable`): it is
                // neither absent nor installed.
                let attempted =
                    policy.forces_build() || !self.installed(tag).await.map_err(diagnostic)?;
                let warning = (attempted && self.warned_tags.insert(tag.to_string())).then(|| {
                    ReadyImageWarning::IncompatibleBuilder {
                        tag: tag.to_string(),
                        source_kind: *source_kind,
                        reason: "the configured source is not a local writable image store".into(),
                    }
                });
                if let Some(w) = &warning {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: w.to_string(),
                    });
                }
                return Ok(BuildPreparation::import_only(StepStatus::Skipped, warning));
            }
            BuilderSelection::Unconfigured | BuilderSelection::Disabled => {
                return Ok(BuildPreparation::import_only(StepStatus::Skipped, None))
            }
        };
        crate::engine::oci::docker_engine::validate_reference(&resolved.reference)
            .map_err(diagnostic)?;
        let store = resolved
            .store_key
            .clone()
            .expect("local builder has a store");
        let agent_ref = AgentImagePreparer::normalize_build_reference(&resolved.reference);
        let project_tag = self.project_tag();
        let project_ref = AgentImagePreparer::normalize_build_reference(&project_tag);
        let key = PendingBuildKey {
            store: store.clone(),
            reference: agent_ref.clone(),
            platform: resolved.platform.clone(),
            install_tag: tag.to_string(),
        };
        // The same image family, recipe rules and staging the runtime pass
        // uses: every recipe is read once (a project-owned setup folder's
        // without following a link), hashed, and built from a private
        // staged copy of exactly those bytes.
        let inputs = self.session_inputs();
        let no_cache = policy.no_cache();
        // Leases first, base before agent in every process, held through
        // the import and the receipt update: no other awman process can
        // rebuild or retag either reference between inspection and import.
        let mut leases = vec![self
            .build_lock(store.clone(), project_ref.clone(), frontend)
            .await
            .map_err(diagnostic)?];
        if agent_ref != project_ref {
            leases.push(
                self.build_lock(store.clone(), agent_ref.clone(), frontend)
                    .await
                    .map_err(diagnostic)?,
            );
        }
        // Read and stage the base recipe while both source leases are held.
        // Registry and archive sources never reach this local-builder path.
        let staged_base = {
            let (inputs, project_tag) = (inputs.clone(), project_tag.clone());
            self.blocking(move || {
                let staged = inputs.stage_project(&project_tag, no_cache)?;
                let hash = match &staged {
                    Some(staged) => staged.inputs.clone(),
                    // No recipe: an installed base is compared with the
                    // default template's inputs; it cannot be built.
                    None => inputs.default_project_inputs()?,
                };
                let repo = inputs.repo_key();
                Ok::<_, EngineError>((staged, hash, repo))
            })
            .await
            .and_then(|staged| staged)
            .map_err(diagnostic)?
        };
        let (staged_base, project_inputs, repo) = staged_base;
        let parent = self
            .source_freshness(target.clone(), project_tag.clone(), &project_inputs)
            .await
            .map_err(diagnostic)?;
        let parent_current = matches!(parent, ImageFreshness::Fresh(_));
        let parent_id = match &parent {
            ImageFreshness::Fresh(image)
            | ImageFreshness::Stale(image)
            | ImageFreshness::Unlabelled(image) => Some(image.id.clone()),
            ImageFreshness::Missing => None,
        };
        let installed_agent = {
            let (inputs, agent) = (inputs.clone(), agent.to_string());
            self.blocking(move || {
                let Some(recipe) = inputs.read_agent_recipe(&agent)? else {
                    return Ok(None);
                };
                Ok::<_, EngineError>(
                    parent_id.map(|parent_id| inputs.agent_inputs(&agent, &recipe, &parent_id)),
                )
            })
            .await
            .and_then(|expected| expected)
            .map_err(diagnostic)?
        };
        let inputs_current = match installed_agent {
            Some(expected) => {
                parent_current
                    && matches!(
                        self.source_freshness(
                            target.clone(),
                            resolved.reference.clone(),
                            &expected
                        )
                        .await
                        .map_err(diagnostic)?,
                        ImageFreshness::Fresh(_)
                    )
            }
            None => false,
        };
        let pending = self.load_receipt(&key).await.map_err(diagnostic)?;
        if !policy.forces_build() && inputs_current {
            // What is installed under the tag, asked on the blocking pool; a
            // failed lookup fails closed rather than reading as absent.
            let installed = if self.installed(tag).await.map_err(diagnostic)? {
                let (runtime, lookup) = (self.runtime.clone(), tag.to_string());
                self.blocking(move || runtime.image_identity(&lookup))
                    .await
                    .map_err(diagnostic)?
                    .map_err(|source| diagnostic(super::freshness::unverifiable(tag, source)))?
            } else {
                None
            };
            let inspected = self
                .inspect_source(
                    target.clone(),
                    resolved.reference.clone(),
                    resolved.platform.clone(),
                )
                .await;
            match inspected {
                // Nothing may need building; keep the installed image rather
                // than fail, unless an earlier build still awaits import.
                Err(e)
                    if pending.is_none()
                        && installed.is_some()
                        && !crate::engine::oci::retry::is_cancelled(&e) =>
                {
                    let detail = diagnostic(e);
                    let note = format!(
                        "{} is unreachable; using the installed image ({detail})",
                        target.describe()
                    );
                    let warning = ReadyImageWarning::BuilderUnreachable {
                        tag: tag.to_string(),
                        builder: target.describe(),
                        detail,
                    };
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: warning.to_string(),
                    });
                    // Keep the store/reference leases through the import, as
                    // every other path does: another awman process must not
                    // rebuild or retag the reference meanwhile.
                    let mut prepared =
                        BuildPreparation::import_only(StepStatus::Warn(note), Some(warning));
                    prepared._leases = leases;
                    return Ok(prepared);
                }
                // The build row is a `StepStatus`, whose failure is display
                // text by design (Layer 0 result data). Format the typed
                // diagnosis here so every frontend receives the same text.
                Err(e) => return Err(diagnostic(e)),
                // Importable as the builder-disabled path imports it; the
                // store cannot vouch for one platform manifest.
                Ok(SourceImage::Unbound) => {
                    if pending.is_some() {
                        let warning = ReadyImageWarning::BuiltImageNotExposed {
                            tag: tag.to_string(),
                            reference: resolved.reference.clone(),
                        };
                        frontend.write_message(UserMessage {
                            level: MessageLevel::Warning,
                            text: warning.to_string(),
                        });
                        self.discard_receipt(&key).await?;
                        return Ok(BuildPreparation {
                            expected: None,
                            force_refresh: true,
                            pending_key: Some(key),
                            _leases: leases,
                            status: StepStatus::Skipped,
                            warning: Some(warning),
                            blocked: None,
                        });
                    }
                    let mut prepared = BuildPreparation::import_only(StepStatus::Skipped, None);
                    prepared._leases = leases;
                    return Ok(prepared);
                }
                Ok(SourceImage::Present(existing)) => {
                    let mut warning = None;
                    if let Some(receipt) = &pending {
                        if receipt.identity != existing {
                            let stale = ReadyImageWarning::StaleBuildReceipt {
                                tag: tag.to_string(),
                                reference: resolved.reference.clone(),
                            };
                            frontend.write_message(UserMessage {
                                level: MessageLevel::Warning,
                                text: stale.to_string(),
                            });
                            self.discard_receipt(&key).await?;
                            warning = Some(stale);
                        }
                    }
                    // Already installed and nothing pending: the ordinary
                    // reuse path, without re-exporting the image.
                    let current = pending.is_none()
                        && installed.as_ref().is_some_and(|i| existing.matches(i));
                    return Ok(BuildPreparation {
                        expected: (!current).then_some(existing),
                        force_refresh: !current,
                        pending_key: Some(key),
                        _leases: leases,
                        status: StepStatus::Skipped,
                        warning,
                        blocked: None,
                    });
                }
                Ok(SourceImage::Absent) => {}
            }
        }
        if resolved.reference.contains('@') {
            return Err(format!(
                "{tag}: digest-addressed image references are not writable build outputs"
            ));
        }
        if agent_ref == project_ref {
            return Err(format!(
                "{tag}: agent build output collides with project base image {project_tag}"
            ));
        }
        let base_key = (store.clone(), project_ref.clone());
        if let Some(Err(error)) = self.prepared_bases.get(&base_key) {
            return Err(error.clone());
        }
        if !self.prepared_bases.contains_key(&base_key) {
            let base_exists = !policy.forces_build() && parent_current;
            if !base_exists {
                let step: SetupStep = ReadyStep::BuildBaseImageIn {
                    store: store.describe(),
                    tag: project_tag.clone(),
                }
                .into();
                frontend.report_step(&step, StepStatus::Running);
                self.last_installed_inputs = match &parent {
                    ImageFreshness::Fresh(image)
                    | ImageFreshness::Stale(image)
                    | ImageFreshness::Unlabelled(image) => image
                        .labels
                        .get(crate::data::image_inputs::INPUTS_LABEL)
                        .cloned(),
                    ImageFreshness::Missing => None,
                };
                self.last_build_inputs = Some(project_inputs.clone());
                let result = match staged_base {
                    Some(mut staged) => {
                        staged.request.target = target.clone();
                        staged.request.platform = resolved.platform.clone();
                        self.build_source(
                            staged,
                            &repo,
                            resolved.docker_endpoint.as_ref(),
                            frontend,
                        )
                        .await
                    }
                    None => Err(EngineError::ProjectDockerfileMissing {
                        path: self.context.project_dockerfile.clone(),
                        tag: project_tag.clone(),
                    }),
                };
                let result = match result {
                    Ok(receipt) => match self
                        .inspect_source(
                            target.clone(),
                            project_tag.clone(),
                            resolved.platform.clone(),
                        )
                        .await
                    {
                        Ok(SourceImage::Present(current)) if current == receipt => Ok(receipt),
                        // Stores that keep build output as an index (Apple
                        // Containers) cannot vouch for one manifest without
                        // exporting; the builder already bound the receipt
                        // to the manifest its build reported.
                        Ok(SourceImage::Unbound) => Ok(receipt),
                        Ok(_) => Err(EngineError::ImageBuilder(
                            crate::engine::error::BuilderFailure::BaseImageChanged {
                                tag: project_tag.clone(),
                            },
                        )),
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                };
                let status = match &result {
                    Ok(_) => StepStatus::Done,
                    Err(e) => {
                        StepStatus::Failed(crate::engine::oci::docker_engine::failure_message_at(
                            e,
                            resolved.docker_endpoint.as_ref(),
                        ))
                    }
                };
                frontend.report_step(&step, status.clone());
                self.base_results.push(ReadyBaseImageResult {
                    store: store.describe(),
                    tag: project_tag.clone(),
                    build: status,
                    optional: agent != self.context.default_agent,
                });
                if let Err(e) = result {
                    let message = diagnostic(e);
                    self.prepared_bases.insert(base_key, Err(message.clone()));
                    return Err(message);
                }
            }
            self.prepared_bases.insert(base_key, Ok(()));
        }
        self.provision_agent_dockerfile(frontend, agent)
            .await
            .map_err(diagnostic)?;
        // The base installed now (just built, or kept): the agent's inputs
        // hash covers its id, and the staged recipe is pinned to its tag.
        let parent_id = match self
            .source_freshness(target.clone(), project_tag.clone(), &project_inputs)
            .await
            .map_err(diagnostic)?
        {
            ImageFreshness::Fresh(image)
            | ImageFreshness::Stale(image)
            | ImageFreshness::Unlabelled(image) => image.id,
            ImageFreshness::Missing => {
                return Err(diagnostic(EngineError::AgentRequiresProjectImage {
                    tag: project_tag,
                }))
            }
        };
        let mut staged = {
            let (inputs, agent, reference, base) = (
                inputs.clone(),
                agent.to_string(),
                resolved.reference.clone(),
                project_tag.clone(),
            );
            self.blocking(move || {
                let recipe = inputs.read_agent_recipe(&agent)?.ok_or_else(|| {
                    EngineError::AgentDockerfileMissing {
                        path: inputs.agent_dockerfile(&agent),
                        agent: agent.clone(),
                    }
                })?;
                let expected = inputs.agent_inputs(&agent, &recipe, &parent_id);
                inputs.stage_agent(&agent, &reference, &recipe, &base, expected, no_cache)
            })
            .await
            .and_then(|staged| staged)
            .map_err(diagnostic)?
        };
        staged.request.target = target.clone();
        staged.request.platform = resolved.platform.clone();
        self.last_build_inputs = Some(staged.inputs.clone());
        self.last_installed_inputs = match self
            .source_freshness(target, resolved.reference.clone(), &staged.inputs)
            .await
            .map_err(diagnostic)?
        {
            ImageFreshness::Fresh(image)
            | ImageFreshness::Stale(image)
            | ImageFreshness::Unlabelled(image) => image
                .labels
                .get(crate::data::image_inputs::INPUTS_LABEL)
                .cloned(),
            ImageFreshness::Missing => None,
        };
        let receipt = self
            .build_source(staged, &repo, resolved.docker_endpoint.as_ref(), frontend)
            .await
            .map_err(|e| match self.definitions.get(agent) {
                Some(def)
                    if crate::engine::oci::docker_engine::local_unavailability(&e).is_none() =>
                {
                    crate::engine::agent::custom_build_failure(def, e)
                }
                _ => diagnostic(e),
            })?;
        // The build succeeded. Anything that stops the import from here on
        // fails the import, not the build.
        let blocked = self
            .save_receipt(PendingBuiltImage {
                key: key.clone(),
                identity: receipt.clone(),
            })
            .await
            .err()
            .map(|e| format!("the build succeeded, but its receipt was not recorded: {e}"));
        Ok(BuildPreparation {
            expected: Some(receipt),
            force_refresh: true,
            pending_key: Some(key),
            _leases: leases,
            status: StepStatus::Done,
            warning: None,
            blocked,
        })
    }
}

/// Abandon a lock wait (or a receipt write) once `cancel` has fired.
fn cancelled_check(cancel: &crate::engine::oci::CancelToken) -> Result<(), DataError> {
    if cancel.is_cancelled() {
        Err(DataError::Other("image preparation cancelled".into()))
    } else {
        Ok(())
    }
}

/// The typed error for a lock or receipt operation that failed: a
/// cancellation abandoned it, or its private file could not be used.
fn cancelled_or_data(cancel: &crate::engine::oci::CancelToken, error: DataError) -> EngineError {
    if cancel.is_cancelled() {
        EngineError::ImageAcquisitionCancelled
    } else {
        EngineError::Data(error)
    }
}
