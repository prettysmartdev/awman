//! Build and import contracts without a real runtime or host agent.
use super::builder::SourceImage;
use super::*;
use crate::data::{
    message::{UserMessage, UserMessageSink},
    oci_identity::{Digest, ImageIdentity, OciPlatform},
    session::Session,
};
use crate::engine::{
    agent_runtime::*,
    container::{BuildControl, BuildTarget},
};
use awman_test_support::{TestCase, TestSandbox};
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct Store {
    pub importer: Option<Arc<dyn ImageImporter>>,
    pub source_metadata: Mutex<HashMap<String, crate::engine::container::runtime::ImageMetadata>>,
    pub installed_metadata:
        Mutex<HashMap<String, crate::engine::container::runtime::ImageMetadata>>,
    pub source: Mutex<HashSet<String>>,
    pub installed: Mutex<HashMap<String, ImageIdentity>>,
    pub installed_sources:
        Mutex<HashMap<String, crate::data::config::image_source::ImageSourceSpec>>,
    pub built: Mutex<Vec<String>>,
    pub source_build_recipes: Mutex<Vec<(BuildTarget, String)>>,
    pub source_build_requests: Mutex<Vec<BuildRequest>>,
    pub source_build_ignores: Mutex<Vec<Option<Vec<u8>>>>,
    pub imports: Mutex<Vec<String>>,
    pub import_requests: Mutex<Vec<ImageImportRequest>>,
    pub fail_build: std::sync::atomic::AtomicBool,
    pub apple_missing: std::sync::atomic::AtomicBool,
    pub apple_unbound: std::sync::atomic::AtomicBool,
    pub legacy_apple_inspection: std::sync::atomic::AtomicBool,
    pub import_entered: tokio::sync::Notify,
    pub release_import: (Mutex<bool>, std::sync::Condvar),
    pub hold_import: std::sync::atomic::AtomicBool,
    /// The runtime's image store cannot be read.
    pub store_unreadable: std::sync::atomic::AtomicBool,
}
pub(crate) fn identity(reference: &str) -> ImageIdentity {
    ImageIdentity {
        reference: reference.into(),
        manifest_digest: Digest::parse(&format!("sha256:{}", "1".repeat(64))).unwrap(),
        config_digest: Digest::parse(&format!("sha256:{}", "2".repeat(64))).unwrap(),
        platform: OciPlatform::host_linux(),
        source: ImageSourceKind::AppleStore,
    }
}

#[tokio::test]
async fn prerequisite_review_checks_source_inputs_provenance_and_pending_imports_without_mutation()
{
    let s = TestSandbox::for_test(TestCase::component("engine::image_prep::contracts::prerequisite_review_checks_source_inputs_provenance_and_pending_imports_without_mutation"));
    let store = Arc::new(Store::default());
    let mut prep = preparer(
        &s,
        store.clone(),
        true,
        Some(crate::data::config::image_source::ImageSourceSpec::AppleStore { reference: None }),
    );
    let tag = crate::data::image_tags::agent_image_tag(&s.work(), "claude");
    prep.prepare(
        &AgentImageRequest {
            tag: &tag,
            agent: "claude",
            policy: BuildPolicy::SessionSetup,
        },
        &mut Sink::default(),
    )
    .await
    .unwrap();
    assert_eq!(prep.preparation_reason(&tag, "claude").unwrap(), None);
    let builds = store.built.lock().unwrap().len();
    let imports = store.imports.lock().unwrap().len();
    std::fs::write(
        s.work().join(".awman/Dockerfile.claude"),
        "FROM scratch\nRUN echo changed\n",
    )
    .unwrap();
    assert!(prep
        .preparation_reason(&tag, "claude")
        .unwrap()
        .unwrap()
        .contains("rebuild required"));
    std::fs::write(
        s.work().join("Dockerfile.dev"),
        "FROM scratch\nRUN echo base\n",
    )
    .unwrap();
    let reason = prep.preparation_reason(&tag, "claude").unwrap().unwrap();
    assert!(reason.contains(&crate::data::image_tags::project_image_tag(&s.work())));
    assert_eq!(store.built.lock().unwrap().len(), builds);
    assert_eq!(store.imports.lock().unwrap().len(), imports);
    let source = prep.plan(&tag, "claude").source.unwrap();
    let receipt = PendingBuiltImage {
        key: PendingBuildKey {
            store: source.store_key.unwrap(),
            reference: AgentImagePreparer::normalize_build_reference(&source.reference),
            platform: source.platform,
            install_tag: tag.clone(),
        },
        identity: built_identity(),
    };
    prep.pending_builds.save(&receipt, || Ok(())).unwrap();
    assert!(prep
        .preparation_reason(&tag, "claude")
        .unwrap()
        .unwrap()
        .contains("awaiting import"));
    assert_eq!(
        prep.pending_builds.load(&receipt.key).unwrap(),
        Some(receipt.clone())
    );
    prep.pending_builds.remove(&receipt.key).unwrap();
    // A disabled builder still checks the configured acquisition source.
    let mut prep = preparer(
        &s,
        store.clone(),
        false,
        Some(
            crate::data::config::image_source::ImageSourceSpec::Registry {
                reference: None,
                registry: None,
            },
        ),
    );
    assert!(prep
        .preparation_reason(&tag, "claude")
        .unwrap()
        .unwrap()
        .contains("configured source"));
    assert_eq!(store.built.lock().unwrap().len(), builds);
    assert_eq!(store.imports.lock().unwrap().len(), imports);
    s.finish();
}
fn built_identity() -> BuiltImageIdentity {
    let id = identity("unused");
    BuiltImageIdentity::new(
        Some(id.config_digest),
        Some(id.manifest_digest),
        id.platform,
    )
    .unwrap()
}
impl LocalImageBuilder for Store {
    fn inspect_metadata(
        &self,
        _: &BuildTarget,
        reference: &str,
        _: &BuildControl,
    ) -> Result<Option<crate::engine::container::runtime::ImageMetadata>, EngineError> {
        let image = self.source_metadata.lock().unwrap().get(reference).cloned();
        if self
            .legacy_apple_inspection
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            // Exercise ready through the same parser as the host builder,
            // including existing, unlabelled Apple 0.12 images.
            return image
                .map(|image| {
                    let json = serde_json::json!([{
                        "name": reference,
                        "index": {"digest": image.id},
                        "variants": [{
                            "platform": OciPlatform::host_linux(), "size": image.size_bytes,
                            "config": {"config": {"Labels": image.labels}}
                        }]
                    }]);
                    crate::engine::container::host_build::parse_image_inspection(
                        &serde_json::to_vec(&json).unwrap(),
                        reference,
                        true,
                    )
                })
                .transpose();
        }
        Ok(image)
    }
    fn probe(&self, _: &BuildTarget, _: &BuildControl) -> Result<(), EngineError> {
        Ok(())
    }
    fn inspect(
        &self,
        _: &BuildTarget,
        reference: &str,
        _: &OciPlatform,
        _: &BuildControl,
    ) -> Result<SourceImage, EngineError> {
        Ok(if self.source.lock().unwrap().contains(reference) {
            if self.apple_unbound.load(std::sync::atomic::Ordering::SeqCst) {
                SourceImage::Unbound
            } else {
                SourceImage::Present(built_identity())
            }
        } else {
            SourceImage::Absent
        })
    }
    fn build(
        &self,
        request: &BuildRequest,
        _: &BuildControl,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<BuiltImageIdentity, EngineError> {
        on_line("builder stdout");
        self.built.lock().unwrap().push(request.reference.clone());
        self.source_build_recipes.lock().unwrap().push((
            request.target.clone(),
            std::fs::read_to_string(&request.dockerfile).unwrap_or_default(),
        ));
        self.source_build_requests
            .lock()
            .unwrap()
            .push(request.clone());
        let mut ignore = request.dockerfile.as_os_str().to_owned();
        ignore.push(".dockerignore");
        self.source_build_ignores
            .lock()
            .unwrap()
            .push(std::fs::read(std::path::Path::new(&ignore)).ok());
        if self.fail_build.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(EngineError::ImageBuildExitNonzero {
                tag: request.reference.clone(),
                exit_code: 64,
                output: "builder stderr: invalid Dockerfile".into(),
            });
        }
        self.source
            .lock()
            .unwrap()
            .insert(request.reference.clone());
        self.source_metadata.lock().unwrap().insert(
            request.reference.clone(),
            crate::engine::container::runtime::ImageMetadata {
                manifest_digest: Some(identity(&request.reference).manifest_digest),
                id: identity(&request.reference).config_digest.to_string(),
                tags: vec![request.reference.clone()],
                labels: request.labels.clone(),
                size_bytes: 100,
            },
        );
        Ok(built_identity())
    }
}
impl AgentRuntimeEngine for Store {
    fn remove_agent_checked(
        &self,
        handle: &crate::data::session::AgentHandle,
        execution: &str,
    ) -> Result<(), crate::engine::error::EngineError> {
        let _ = (handle, execution);
        Err(crate::engine::error::EngineError::NotImplemented(
            "identity-checked agent removal",
        ))
    }
    fn import_image_in(
        &self,
        request: &crate::engine::agent_runtime::ImageImportRequest,
        env: &crate::data::config::env::EnvSnapshot,
        sink: &mut dyn crate::data::message::UserMessageSink,
        cancel: &crate::engine::oci::CancelToken,
    ) -> Result<crate::engine::agent_runtime::ImportedImage, crate::engine::error::EngineError>
    {
        let _ = env;
        self.import_image_cancellable(request, sink, cancel)
    }
    fn inspect_image(
        &self,
        tag: &str,
    ) -> Result<Option<crate::engine::container::runtime::ImageMetadata>, EngineError> {
        Ok(self.installed_metadata.lock().unwrap().get(tag).cloned())
    }
    fn list_images_by_repo(
        &self,
        repo: &crate::data::image_inputs::RepoKey,
    ) -> Result<Vec<crate::engine::container::runtime::ImageMetadata>, EngineError> {
        Ok(self
            .installed_metadata
            .lock()
            .unwrap()
            .values()
            .filter(|image| {
                image
                    .labels
                    .get(crate::data::image_inputs::REPO_LABEL)
                    .map(String::as_str)
                    == Some(repo.as_str())
            })
            .cloned()
            .collect())
    }
    fn remove_image(&self, reference: &str) -> Result<(), EngineError> {
        self.installed_metadata
            .lock()
            .unwrap()
            .retain(|tag, image| tag != reference && image.id != reference);
        Ok(())
    }
    fn runtime_name(&self) -> &'static str {
        "builtin"
    }
    fn display_name(&self) -> &'static str {
        "test importer"
    }
    fn capabilities(&self) -> &Capabilities {
        static CAPS: Capabilities = Capabilities {
            image_acquisition: ImageAcquisition::Import,
            per_launch_vm_settings: true,
        };
        &CAPS
    }
    fn is_available(&self) -> bool {
        true
    }
    fn probe_agent_cli_version(
        &self,
        _tag: &str,
        _pin: &crate::engine::agent::definition::CliMajorRequirement,
    ) -> crate::engine::container::agent_version::CliVersionStatus {
        crate::engine::container::agent_version::CliVersionStatus::Unknown {
            reason: format!("{} cannot probe images", self.runtime_name()),
        }
    }
    fn image_exists(&self, tag: &str) -> Result<bool, EngineError> {
        if self
            .store_unreadable
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(EngineError::Other("image store unreadable".into()));
        }
        Ok(self.installed.lock().unwrap().contains_key(tag))
    }
    fn image_identity(&self, tag: &str) -> Result<Option<ImageIdentity>, EngineError> {
        if self
            .store_unreadable
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(EngineError::Other("image store unreadable".into()));
        }
        Ok(self.installed.lock().unwrap().get(tag).cloned())
    }
    fn image_matches_source(&self, request: &ImageImportRequest) -> Result<bool, EngineError> {
        Ok(
            self.installed_sources.lock().unwrap().get(&request.tag) == Some(&request.source)
                && self
                    .installed
                    .lock()
                    .unwrap()
                    .get(&request.tag)
                    .is_some_and(|identity| {
                        request.platform.matches(&identity.platform)
                            && request
                                .expected_built_identity
                                .as_ref()
                                .is_none_or(|built| built.matches(identity))
                    }),
        )
    }
    fn image_home_dir(&self, _: &str) -> Result<Option<String>, EngineError> {
        Ok(None)
    }
    fn import_image(
        &self,
        request: &ImageImportRequest,
        _: &mut dyn UserMessageSink,
    ) -> Result<ImportedImage, EngineError> {
        self.imports.lock().unwrap().push(request.tag.clone());
        self.import_requests.lock().unwrap().push(request.clone());
        if let Some(importer) = &self.importer {
            let imported = importer.import(
                request,
                &crate::engine::oci::CancelToken::new(),
                &mut Sink::default(),
            )?;
            self.installed_sources
                .lock()
                .unwrap()
                .insert(request.tag.clone(), request.source.clone());
            self.installed
                .lock()
                .unwrap()
                .insert(request.tag.clone(), imported.identity.clone());
            return Ok(imported);
        }
        if self
            .apple_missing
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(EngineError::AppleImageContentMissing {
                reference: request.tag.clone(),
                platform: request.platform.to_string(),
                detail: "lost layer".into(),
            });
        }
        self.import_entered.notify_one();
        if self.hold_import.load(std::sync::atomic::Ordering::SeqCst) {
            let (lock, wake) = &self.release_import;
            let (guard, _) = wake
                .wait_timeout_while(
                    lock.lock().unwrap(),
                    std::time::Duration::from_secs(5),
                    |released| !*released,
                )
                .unwrap();
            assert!(*guard, "test must release held import");
        }
        let identity = identity(&request.tag);
        self.installed_sources
            .lock()
            .unwrap()
            .insert(request.tag.clone(), request.source.clone());
        self.installed
            .lock()
            .unwrap()
            .insert(request.tag.clone(), identity.clone());
        Ok(ImportedImage {
            tag: request.tag.clone(),
            identity,
            home_dir: None,
            user: None,
        })
    }
    fn build(
        &self,
        _: crate::engine::container::options::ResolvedContainerOptions,
    ) -> Result<Box<dyn AgentInstance>, EngineError> {
        panic!("no agents")
    }
    fn build_image(
        &self,
        request: &BuildRequest,
        on_line: &mut dyn FnMut(&str),
    ) -> Result<(), EngineError> {
        LocalImageBuilder::build(
            self,
            request,
            &BuildControl::source_build(crate::engine::oci::CancelToken::new()),
            on_line,
        )?;
        let metadata = self
            .source_metadata
            .lock()
            .unwrap()
            .get(&request.reference)
            .unwrap()
            .clone();
        self.installed_metadata
            .lock()
            .unwrap()
            .insert(request.reference.clone(), metadata);
        Ok(())
    }
    fn list_running(&self, _: &Session) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("no agents")
    }
    fn list_running_all(&self) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("no agents")
    }
    fn list_running_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("no agents")
    }
    fn list_all_with_name_prefix(&self, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("no agents")
    }
    fn list_all_with_label(&self, _: &str, _: &str) -> Result<Vec<AgentHandle>, EngineError> {
        panic!("no agents")
    }
    fn stats(&self, _: &AgentHandle) -> Result<AgentStats, EngineError> {
        panic!("no agents")
    }
    fn stop(
        &self,
        _: &AgentHandle,
        _: &crate::engine::agent_runtime::StopRequest,
    ) -> Result<crate::engine::agent_runtime::StopOutcome, EngineError> {
        panic!("no agents")
    }
    fn attach(&self, _: &AgentHandle) -> Result<Box<dyn AgentInstance>, EngineError> {
        panic!("no agents")
    }
}
pub(crate) fn preparer(
    s: &TestSandbox,
    store: Arc<Store>,
    enabled: bool,
    source: Option<crate::data::config::image_source::ImageSourceSpec>,
) -> AgentImagePreparer {
    let root = s.work();
    std::fs::create_dir_all(root.join(".awman")).unwrap();
    std::fs::write(root.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
    std::fs::write(root.join(".awman/Dockerfile.claude"), "FROM scratch\n").unwrap();
    let env = crate::data::config::env::EnvSnapshot::from_full_env(
        s.env()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    let mut prep = AgentImagePreparer::with_inputs(
        ImageSources {
            default: source,
            ..Default::default()
        },
        enabled,
        store.clone(),
        s.root().join("data"),
        ImageBuildContext {
            git_root: root.clone(),
            project_dockerfile: root.join("Dockerfile.dev"),
            default_agent: "claude".into(),
        },
    )
    .with_definition_env(env);
    prep.local_builder = Some(store);
    prep
}
#[derive(Default)]
pub(crate) struct Sink(pub Vec<String>);
impl UserMessageSink for Sink {
    fn write_message(&mut self, message: UserMessage) {
        self.0.push(message.text);
    }
    fn replay_queued(&mut self) {}
}
impl ImagePreparationSink for Sink {
    fn report_step(&mut self, _: &SetupStep, _: StepStatus) {}
}

#[derive(Default)]
struct ProgressSink {
    messages: Vec<String>,
    steps: Vec<(String, StepStatus)>,
}
impl UserMessageSink for ProgressSink {
    fn write_message(&mut self, message: UserMessage) {
        self.messages.push(message.text);
    }
    fn replay_queued(&mut self) {}
}
impl ImagePreparationSink for ProgressSink {
    fn report_step(&mut self, step: &SetupStep, status: StepStatus) {
        self.steps.push((step.to_string(), status));
    }
}

#[tokio::test]
async fn repeated_launch_ready_and_preflight_reuse_current_images_without_import_progress() {
    use crate::data::config::image_source::ImageSourceSpec;
    let s = TestSandbox::for_test(TestCase::component("engine::image_prep::contracts::repeated_launch_ready_and_preflight_reuse_current_images_without_import_progress"));
    let store = Arc::new(Store::default());
    let source = Some(ImageSourceSpec::AppleStore { reference: None });
    let tag = crate::data::image_tags::agent_image_tag(&s.work(), "claude");
    let mut first = preparer(&s, store.clone(), true, source.clone());
    let policy = first
        .missing_image_policy(&tag, "claude", BuildPolicy::CheckOnly)
        .await
        .unwrap();
    assert_eq!(policy, BuildPolicy::SessionSetup);
    let mut initial = ProgressSink::default();
    let result = first
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent: "claude",
                policy,
            },
            &mut initial,
        )
        .await
        .unwrap();
    assert_eq!(result.import, StepStatus::Done);
    assert_eq!(store.imports.lock().unwrap().len(), 1);
    let preparation = format!("Preparing {tag} (apple-local)");
    let image_steps: Vec<_> = initial
        .steps
        .iter()
        .filter(|(name, _)| name.contains(&tag))
        .cloned()
        .collect();
    assert_eq!(
        image_steps,
        vec![
            (preparation.clone(), StepStatus::Running),
            (preparation, StepStatus::Done),
        ],
        "one preparation row, without a duplicate identity summary"
    );

    // Each invocation has a new preparer. Match chat's policy selection, and
    // exercise ready/preflight plus older Apple index-only inspection too.
    for unbound in [false, true] {
        store
            .apple_unbound
            .store(unbound, std::sync::atomic::Ordering::SeqCst);
        for policy in [
            BuildPolicy::SessionSetup,
            BuildPolicy::Ready {
                build: false,
                no_cache: false,
                refresh: false,
            },
            BuildPolicy::ImportOnly,
        ] {
            let mut prep = preparer(&s, store.clone(), true, source.clone());
            assert_eq!(
                prep.missing_image_policy(&tag, "claude", BuildPolicy::CheckOnly)
                    .await
                    .unwrap(),
                BuildPolicy::SessionSetup
            );
            let mut seen = ProgressSink::default();
            let result = prep
                .prepare(
                    &AgentImageRequest {
                        tag: &tag,
                        agent: "claude",
                        policy,
                    },
                    &mut seen,
                )
                .await
                .unwrap();
            assert_eq!(result.build, StepStatus::Skipped);
            assert_eq!(result.import, StepStatus::Done);
            assert!(
                seen.steps.is_empty(),
                "reuse must not claim an import: {:?}",
                seen.steps
            );
            assert!(seen.messages.is_empty(), "{:?}", seen.messages);
            assert_eq!(
                store.imports.lock().unwrap().len(),
                1,
                "no acquisition/import call on reuse"
            );
            assert_eq!(store.built.lock().unwrap().len(), 2);
        }
    }
    // Removing source configuration still permits installed reuse, without
    // adding an identity/digest preamble to every launch.
    let mut prep = preparer(&s, store.clone(), false, None);
    let mut seen = ProgressSink::default();
    let result = prep
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent: "claude",
                policy: BuildPolicy::ImportOnly,
            },
            &mut seen,
        )
        .await
        .unwrap();
    assert_eq!(result.import, StepStatus::Done);
    assert!(seen.steps.is_empty(), "{:?}", seen.steps);
    assert!(seen.messages.is_empty(), "{:?}", seen.messages);
    assert_eq!(store.imports.lock().unwrap().len(), 1);
    s.finish();
}

#[tokio::test]
async fn reuse_never_hides_changed_sources_content_receipts_or_explicit_refresh() {
    use crate::data::config::image_source::ImageSourceSpec;
    let s = TestSandbox::for_test(TestCase::component("engine::image_prep::contracts::reuse_never_hides_changed_sources_content_receipts_or_explicit_refresh"));
    let store = Arc::new(Store::default());
    let local = Some(ImageSourceSpec::AppleStore { reference: None });
    let tag = crate::data::image_tags::agent_image_tag(&s.work(), "claude");
    let mut prep = preparer(&s, store.clone(), true, local.clone());
    prep.prepare(
        &AgentImageRequest {
            tag: &tag,
            agent: "claude",
            policy: BuildPolicy::SessionSetup,
        },
        &mut Sink::default(),
    )
    .await
    .unwrap();
    // Matching source, different installed content: source inspection binds a
    // fresh acquisition to the actual built identity.
    store
        .installed
        .lock()
        .unwrap()
        .get_mut(&tag)
        .unwrap()
        .config_digest = Digest::parse(&format!("sha256:{}", "3".repeat(64))).unwrap();
    let mut prep = preparer(&s, store.clone(), true, local.clone());
    let result = prep
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent: "claude",
                policy: BuildPolicy::SessionSetup,
            },
            &mut Sink::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.import, StepStatus::Done);
    assert_eq!(store.imports.lock().unwrap().len(), 2);
    assert!(
        store
            .import_requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .refresh
    );
    assert_eq!(
        store
            .import_requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .expected_built_identity,
        Some(built_identity())
    );

    let resolved = prep.plan(&tag, "claude").source.unwrap();
    let receipt = PendingBuiltImage {
        key: PendingBuildKey {
            store: resolved.store_key.unwrap(),
            reference: AgentImagePreparer::normalize_build_reference(&resolved.reference),
            platform: resolved.platform,
            install_tag: tag.clone(),
        },
        identity: built_identity(),
    };
    prep.pending_builds.save(&receipt, || Ok(())).unwrap();
    let result = prep
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent: "claude",
                policy: BuildPolicy::ImportOnly,
            },
            &mut Sink::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.import, StepStatus::Done);
    assert_eq!(store.imports.lock().unwrap().len(), 3);
    assert_eq!(prep.pending_builds.load(&receipt.key).unwrap(), None);

    let result = prep
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent: "claude",
                policy: BuildPolicy::Ready {
                    build: false,
                    no_cache: true,
                    refresh: false,
                },
            },
            &mut Sink::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.import, StepStatus::Done);
    assert_eq!(
        store.imports.lock().unwrap().len(),
        4,
        "explicit refresh still acquires"
    );
    assert!(
        store
            .import_requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .refresh
    );

    let other = ImageSourceSpec::AppleStore {
        reference: Some("other:latest".into()),
    };
    let mut prep = preparer(&s, store.clone(), false, Some(other.clone()));
    let result = prep
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent: "claude",
                policy: BuildPolicy::ImportOnly,
            },
            &mut Sink::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.import, StepStatus::Done);
    assert_eq!(
        store.imports.lock().unwrap().len(),
        5,
        "same tag from another source must be acquired"
    );
    assert_eq!(
        store.import_requests.lock().unwrap().last().unwrap().source,
        other
    );
    store.installed_sources.lock().unwrap().clear();
    let result = prep
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent: "claude",
                policy: BuildPolicy::ImportOnly,
            },
            &mut Sink::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.import, StepStatus::Done);
    assert_eq!(
        store.imports.lock().unwrap().len(),
        6,
        "unknown provenance is never reused"
    );

    // Archives must still reach acquisition's replacement fingerprint check.
    let archive = s.work().join("image.tar");
    std::fs::write(&archive, "fake importer fixture").unwrap();
    let mut prep = preparer(
        &s,
        store.clone(),
        false,
        Some(ImageSourceSpec::Archive { path: archive }),
    );
    for _ in 0..2 {
        let result = prep
            .prepare(
                &AgentImageRequest {
                    tag: &tag,
                    agent: "claude",
                    policy: BuildPolicy::ImportOnly,
                },
                &mut Sink::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.import, StepStatus::Done);
    }
    assert_eq!(store.imports.lock().unwrap().len(), 8);
    s.finish();
}

#[tokio::test]
async fn missing_image_policy_preserves_installed_disabled_and_unconfigured_behavior() {
    use crate::data::config::image_source::ImageSourceSpec;
    let s = TestSandbox::for_test(TestCase::component("engine::image_prep::contracts::missing_image_policy_preserves_installed_disabled_and_unconfigured_behavior"));
    let store = Arc::new(Store::default());
    let tag = crate::data::image_tags::agent_image_tag(&s.work(), "claude");
    for source in [
        Some(ImageSourceSpec::AppleStore { reference: None }),
        Some(ImageSourceSpec::Registry {
            registry: None,
            reference: None,
        }),
        None,
    ] {
        for enabled in [false, true] {
            for installed in [false, true] {
                store.installed.lock().unwrap().clear();
                if installed {
                    store
                        .installed
                        .lock()
                        .unwrap()
                        .insert(tag.clone(), identity(&tag));
                }
                let mut prep = preparer(&s, store.clone(), enabled, source.clone());
                for fallback in [BuildPolicy::CheckOnly, BuildPolicy::ImportOnly] {
                    assert_eq!(
                        prep.missing_image_policy(&tag, "claude", fallback).await.unwrap(),
                        if enabled && source.is_some() && (!installed || matches!(source, Some(crate::data::config::image_source::ImageSourceSpec::AppleStore { .. }) | Some(crate::data::config::image_source::ImageSourceSpec::DockerStore { .. }))) {
                            BuildPolicy::SessionSetup
                        } else {
                            fallback
                        }
                    );
                }
            }
        }
    }
    assert!(store.built.lock().unwrap().is_empty());
    assert!(store.imports.lock().unwrap().is_empty());
    s.finish();
}

fn build_spec(s: &TestSandbox, tag: &str, inputs: &str) -> ImageBuildSpec {
    crate::engine::agent::image_freshness::StagedBuild::unstaged(
        BuildRequest::runtime(tag, &s.work().join("Dockerfile.dev"), &s.work(), false),
        crate::data::image_inputs::InputsHash::from_label(inputs),
    )
    .spec(
        &BuildStoreKey::AppleLocal,
        &crate::data::image_inputs::RepoKey::from_label("example.test/team/repo"),
        false,
    )
}

#[test]
fn freshness_distinguishes_missing_unlabelled_stale_and_fresh() {
    use crate::data::image_inputs::{InputsHash, INPUTS_LABEL};
    use crate::engine::container::runtime::ImageMetadata;
    let expected = InputsHash::from_label("expected");
    assert_eq!(
        ImageFreshness::from_image(None, &expected),
        ImageFreshness::Missing
    );
    let mut image = ImageMetadata {
        manifest_digest: None,
        id: "id".into(),
        tags: vec!["tag".into()],
        labels: Default::default(),
        size_bytes: 123,
    };
    assert!(matches!(
        ImageFreshness::from_image(Some(image.clone()), &expected),
        ImageFreshness::Unlabelled(_)
    ));
    image.labels.insert(INPUTS_LABEL.into(), "old".into());
    assert!(matches!(
        ImageFreshness::from_image(Some(image.clone()), &expected),
        ImageFreshness::Stale(_)
    ));
    image.labels.insert(INPUTS_LABEL.into(), "expected".into());
    assert!(matches!(
        ImageFreshness::from_image(Some(image), &expected),
        ImageFreshness::Fresh(_)
    ));
}

struct WaitSink(tokio::sync::mpsc::UnboundedSender<()>);
impl UserMessageSink for WaitSink {
    fn write_message(&mut self, message: UserMessage) {
        if message
            .text
            .starts_with("Waiting for another awman process")
        {
            let _ = self.0.send(());
        }
    }
    fn replay_queued(&mut self) {}
}
impl ImagePreparationSink for WaitSink {
    fn report_step(&mut self, _: &SetupStep, _: StepStatus) {}
}

#[tokio::test]
async fn a_cancelled_lease_wait_is_an_acquisition_cancellation() {
    let s = TestSandbox::for_test(TestCase::component(
        "engine::image_prep::contracts::a_cancelled_lease_wait_is_an_acquisition_cancellation",
    ));
    let store = Arc::new(Store::default());
    let prep = preparer(&s, store.clone(), false, None);
    let cancel = prep.cancel_token();
    let spec = build_spec(&s, "held:latest", "inputs");
    // Another process holds the image's build lease.
    let _held = prep
        .build_locks
        .try_lock(spec.store(), "held:latest")
        .unwrap()
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let build = tokio::spawn(async move { prep.build_if_needed(spec, &mut WaitSink(tx)).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), build)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    // Typed, so a rebuild reports cancellation (exit 130), never an
    // `image_stale` warning or a build failure.
    assert!(
        matches!(error, EngineError::ImageAcquisitionCancelled),
        "{error:?}"
    );
    assert!(store.built.lock().unwrap().is_empty());
    s.finish();
}

#[tokio::test]
async fn concurrent_runtime_builds_recheck_inputs_after_the_existing_lease() {
    let s = TestSandbox::for_test(TestCase::component("engine::image_prep::contracts::concurrent_runtime_builds_recheck_inputs_after_the_existing_lease"));
    let store = Arc::new(Store::default());
    let first = preparer(&s, store.clone(), false, None);
    let second = preparer(&s, store.clone(), false, None);
    let spec = build_spec(&s, "shared:latest", "inputs");
    let held = first
        .build_locks
        .try_lock(spec.store(), "shared:latest")
        .unwrap()
        .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let other_spec = build_spec(&s, "docker.io/library/shared:latest", "inputs");
    // Use one installed tag; aliases already share the same lock key.
    assert_eq!(
        AgentImagePreparer::normalize_build_reference(other_spec.reference()),
        "shared:latest"
    );
    let second_spec = build_spec(&s, "shared:latest", "inputs");
    let first_tx = tx.clone();
    let a = tokio::spawn(async move { first.build_if_needed(spec, &mut WaitSink(first_tx)).await });
    let b =
        tokio::spawn(async move { second.build_if_needed(second_spec, &mut WaitSink(tx)).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        rx.recv().await.unwrap();
        rx.recv().await.unwrap();
    })
    .await
    .unwrap();
    assert!(store.built.lock().unwrap().is_empty());
    drop(held);
    let (a, b) = tokio::join!(a, b);
    let outcomes = [a.unwrap().unwrap(), b.unwrap().unwrap()];
    assert!(outcomes.contains(&ImageBuildOutcome::Built));
    assert!(outcomes.contains(&ImageBuildOutcome::Reused));
    assert_eq!(*store.built.lock().unwrap(), ["shared:latest"]);
    let metadata = AgentRuntimeEngine::inspect_image(store.as_ref(), "shared:latest")
        .unwrap()
        .unwrap();
    assert_eq!(
        metadata.labels[crate::data::image_inputs::INPUTS_LABEL],
        "inputs"
    );
    assert_eq!(
        metadata.labels[crate::data::image_inputs::REPO_LABEL],
        "example.test/team/repo"
    );
    s.finish();
}

#[tokio::test]
async fn failed_rebuild_preserves_old_image_and_releases_build_lease() {
    let s = TestSandbox::for_test(TestCase::component("engine::image_prep::contracts::failed_rebuild_preserves_old_image_and_releases_build_lease"));
    let store = Arc::new(Store::default());
    let prep = preparer(&s, store.clone(), false, None);
    prep.build_if_needed(
        build_spec(&s, "project:latest", "old"),
        &mut Sink::default(),
    )
    .await
    .unwrap();
    store
        .fail_build
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(prep
        .build_if_needed(
            build_spec(&s, "project:latest", "new"),
            &mut Sink::default()
        )
        .await
        .is_err());
    assert!(matches!(
        prep.freshness(
            "project:latest",
            &crate::data::image_inputs::InputsHash::from_label("old")
        )
        .unwrap(),
        ImageFreshness::Fresh(_)
    ));
    assert!(prep
        .build_locks
        .try_lock(&BuildStoreKey::AppleLocal, "project:latest")
        .unwrap()
        .is_some());
    store
        .fail_build
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        prep.build_if_needed(
            build_spec(&s, "project:latest", "new"),
            &mut Sink::default()
        )
        .await
        .unwrap(),
        ImageBuildOutcome::Built
    );
    s.finish();
}

#[tokio::test]
async fn ready_source_builds_label_project_and_agent_with_layer_zero_hashes() {
    use crate::data::image_inputs::{
        agent_inputs_hash, project_inputs, DirBuildContext, INPUTS_LABEL, REPO_LABEL,
    };
    let s = TestSandbox::for_test(TestCase::component("engine::image_prep::contracts::ready_source_builds_label_project_and_agent_with_layer_zero_hashes"));
    let store = Arc::new(Store::default());
    store
        .legacy_apple_inspection
        .store(true, std::sync::atomic::Ordering::SeqCst);
    store
        .apple_unbound
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let project_tag = crate::data::image_tags::project_image_tag(&s.work());
    store.source_metadata.lock().unwrap().insert(
        project_tag.clone(),
        crate::engine::container::runtime::ImageMetadata {
            id: identity(&project_tag).manifest_digest.to_string(),
            manifest_digest: None,
            tags: vec![project_tag.clone()],
            labels: Default::default(),
            size_bytes: 123,
        },
    );
    let mut prep = preparer(
        &s,
        store.clone(),
        true,
        Some(crate::data::config::image_source::ImageSourceSpec::AppleStore { reference: None }),
    );
    let tag = crate::data::image_tags::agent_image_tag(&s.work(), "claude");
    let result = prep
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent: "claude",
                policy: BuildPolicy::Ready {
                    build: true,
                    no_cache: true,
                    refresh: false,
                },
            },
            &mut Sink::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.build, StepStatus::Done);
    assert_eq!(
        store.built.lock().unwrap().as_slice(),
        [project_tag.clone(), tag.clone()]
    );
    assert_eq!(
        store.imports.lock().unwrap().as_slice(),
        std::slice::from_ref(&tag)
    );
    {
        let metadata = store.source_metadata.lock().unwrap();
        assert_eq!(
            metadata[&project_tag].labels[INPUTS_LABEL],
            project_inputs(Some(b"FROM scratch\n"), &DirBuildContext::new(s.work()))
                .hash
                .as_str()
        );
        let base_id = metadata[&project_tag].id.clone();
        assert_eq!(
            metadata[&tag].labels[INPUTS_LABEL],
            agent_inputs_hash(b"FROM scratch\n", &base_id).as_str()
        );
        assert_eq!(
            metadata[&project_tag].labels[REPO_LABEL],
            crate::data::image_inputs::RepoKey::local(&s.work()).as_str()
        );
    }
    let mut next = preparer(
        &s,
        store.clone(),
        true,
        Some(crate::data::config::image_source::ImageSourceSpec::AppleStore { reference: None }),
    );
    let reused = next
        .prepare(
            &AgentImageRequest {
                tag: &tag,
                agent: "claude",
                policy: BuildPolicy::Ready {
                    build: false,
                    no_cache: false,
                    refresh: false,
                },
            },
            &mut Sink::default(),
        )
        .await
        .unwrap();
    assert_eq!(reused.build, StepStatus::Skipped);
    assert_eq!(store.built.lock().unwrap().len(), 2);
    s.finish();
}

#[tokio::test]
async fn builtin_local_builders_use_the_project_tag_for_agent_images() {
    use crate::data::config::image_source::ImageSourceSpec;
    use crate::data::image_tags::{agent_image_tag, project_image_tag};

    let docker_host = if cfg!(windows) {
        "tcp://127.0.0.1:2375"
    } else {
        "unix:///tmp/awman-builder-test.sock"
    };
    for source in [
        ImageSourceSpec::AppleStore { reference: None },
        ImageSourceSpec::DockerStore {
            host: Some(docker_host.into()),
            tls: None,
            reference: None,
        },
    ] {
        let s = TestSandbox::for_test(TestCase::component(
            "engine::image_prep::contracts::builtin_local_builders_use_the_project_tag_for_agent_images",
        ));
        let store = Arc::new(Store::default());
        let mut prep = preparer(&s, store.clone(), true, Some(source.clone()));
        // A paused squad task can retain the old shared workspace base name.
        let root = s.work().join("tasks/fix-main-ci/workspace");
        std::fs::create_dir_all(root.join(".awman")).unwrap();
        std::fs::write(root.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
        prep.context.git_root = root.clone();
        prep.context.project_dockerfile = root.join("Dockerfile.dev");
        let project_tag = project_image_tag(&root);
        let agent_tag = agent_image_tag(&root, "claude");
        let recipe = "FROM awman-workspace:latest\nRUN true\n";
        std::fs::write(root.join(".awman/Dockerfile.claude"), recipe).unwrap();
        let ignore = b"private-input\n";
        std::fs::write(root.join(".awman/Dockerfile.claude.dockerignore"), ignore).unwrap();

        let result = prep
            .prepare(
                &AgentImageRequest {
                    tag: &agent_tag,
                    agent: "claude",
                    policy: BuildPolicy::SessionSetup,
                },
                &mut Sink::default(),
            )
            .await
            .unwrap();
        if cfg!(windows) && matches!(source, ImageSourceSpec::DockerStore { .. }) {
            assert_eq!(result.build, StepStatus::Skipped);
            assert!(store.source_build_recipes.lock().unwrap().is_empty());
            s.finish();
            continue;
        }
        assert_eq!(result.build, StepStatus::Done, "{source:?}");
        {
            let recipes = store.source_build_recipes.lock().unwrap();
            assert_eq!(recipes.len(), 2, "{source:?}");
            {
                // Base and agent alike build a private staged copy of the
                // bytes their inputs label hashes, never the live recipe.
                let requests = store.source_build_requests.lock().unwrap();
                for request in requests.iter() {
                    assert_eq!(
                        request.dockerfile.parent(),
                        Some(s.root().join("data/image-recipes").as_path()),
                        "{} must build a staged copy",
                        request.reference
                    );
                    assert_eq!(
                        request.staged_recipe.as_deref(),
                        Some(request.dockerfile.as_path())
                    );
                }
                assert_eq!(
                    requests[0].labels[crate::data::image_inputs::INPUTS_LABEL],
                    crate::data::image_inputs::project_inputs(
                        Some(b"FROM scratch\n"),
                        &crate::data::image_inputs::DirBuildContext::new(&root),
                    )
                    .hash
                    .as_str(),
                    "the base label hashes the staged bytes"
                );
            }
            assert_eq!(recipes[0].1, "FROM scratch\n");
            assert_eq!(recipes[1].1, format!("FROM {project_tag}\nRUN true\n"));
            assert_eq!(
                store.source_build_ignores.lock().unwrap()[1].as_deref(),
                Some(ignore.as_slice()),
                "the staged build must retain the recipe's ignore policy"
            );
            {
                let requests = store.source_build_requests.lock().unwrap();
                assert_eq!(requests[1].context, root);
                assert_eq!(
                    requests[1].dockerfile.parent(),
                    Some(s.root().join("data/image-recipes").as_path()),
                    "stage outside the build context in private awman storage"
                );
                assert!(
                    !requests[1].dockerfile.exists(),
                    "temporary recipe is removed"
                );
                let mut staged_ignore = requests[1].dockerfile.as_os_str().to_owned();
                staged_ignore.push(".dockerignore");
                assert!(!std::path::Path::new(&staged_ignore).exists());
            }
            assert_eq!(
                std::fs::read_to_string(root.join(".awman/Dockerfile.claude")).unwrap(),
                recipe,
                "binding the build must not overwrite the saved recipe"
            );
            assert_eq!(
                store.built.lock().unwrap().as_slice(),
                [project_tag.clone(), agent_tag.clone()],
                "build the task base before its agent"
            );
            assert_eq!(
                store.imports.lock().unwrap().as_slice(),
                std::slice::from_ref(&agent_tag)
            );
            let metadata = store.source_metadata.lock().unwrap();
            assert_eq!(
                metadata[&agent_tag].labels[crate::data::image_inputs::INPUTS_LABEL],
                crate::data::image_inputs::agent_inputs_hash(
                    recipe.as_bytes(),
                    &metadata[&project_tag].id
                )
                .as_str(),
                "freshness must hash the saved recipe, not its temporary build copy"
            );
            assert!(match (&source, &recipes[1].0) {
                (ImageSourceSpec::AppleStore { .. }, BuildTarget::Apple) => true,
                (ImageSourceSpec::DockerStore { .. }, BuildTarget::Docker { endpoint }) => {
                    endpoint == docker_host
                }
                _ => false,
            });
        }
        let reused = prep
            .prepare(
                &AgentImageRequest {
                    tag: &agent_tag,
                    agent: "claude",
                    policy: BuildPolicy::SessionSetup,
                },
                &mut Sink::default(),
            )
            .await
            .unwrap();
        assert_eq!(reused.build, StepStatus::Skipped);
        assert_eq!(store.built.lock().unwrap().len(), 2);
        assert_eq!(store.imports.lock().unwrap().len(), 1);
        s.finish();
    }
}

/// Round 6 finding 9: the local builder's check of what is installed under
/// the tag runs on the blocking pool and fails closed. A failed lookup is
/// neither "not installed" (which would re-import) nor reusable.
#[tokio::test]
async fn an_unreadable_installed_image_fails_local_preparation_closed() {
    use crate::data::config::image_source::ImageSourceSpec;
    let s = TestSandbox::for_test(TestCase::component(
        "engine::image_prep::contracts::an_unreadable_installed_image_fails_local_preparation_closed",
    ));
    let store = Arc::new(Store::default());
    let source = Some(ImageSourceSpec::AppleStore { reference: None });
    let tag = crate::data::image_tags::agent_image_tag(&s.work(), "claude");
    let request = AgentImageRequest {
        tag: &tag,
        agent: "claude",
        policy: BuildPolicy::SessionSetup,
    };
    preparer(&s, store.clone(), true, source.clone())
        .prepare(&request, &mut ProgressSink::default())
        .await
        .unwrap();
    assert_eq!(store.imports.lock().unwrap().len(), 1);
    store
        .store_unreadable
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let outcome = preparer(&s, store.clone(), true, source)
        .prepare(&request, &mut ProgressSink::default())
        .await;
    let text = match &outcome {
        Ok(result) => format!("{result:?}"),
        Err(error) => error.to_string(),
    };
    assert!(text.contains("could not verify image"), "{text}");
    assert_eq!(
        store.imports.lock().unwrap().len(),
        1,
        "nothing re-imported"
    );
    s.finish();
}

/// Round 7 finding 3: a session-setup build that fails before staging (here
/// a base recipe that is a FIFO, which the recipe reader refuses) keeps the
/// installed image with an `image_stale` warning whose expected inputs are
/// unknown. Nothing re-reads the recipe to fill them in, so nothing blocks
/// on the FIFO, and an earlier request's inputs are never reported.
#[cfg(unix)]
#[tokio::test]
async fn a_build_that_fails_before_staging_warns_without_reading_the_recipe() {
    use crate::data::config::image_source::ImageSourceSpec;
    #[derive(Default)]
    struct StaleSink(Vec<crate::data::execution_event::ImageStaleWarning>);
    impl UserMessageSink for StaleSink {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
        fn report_image_stale(
            &mut self,
            warning: &crate::data::execution_event::ImageStaleWarning,
        ) {
            self.0.push(warning.clone());
        }
    }
    impl ImagePreparationSink for StaleSink {
        fn report_step(&mut self, _: &SetupStep, _: StepStatus) {}
    }
    let s = TestSandbox::for_test(TestCase::component(
        "engine::image_prep::contracts::a_build_that_fails_before_staging_warns_without_reading_the_recipe",
    ));
    let store = Arc::new(Store::default());
    let source = Some(ImageSourceSpec::AppleStore { reference: None });
    let tag = crate::data::image_tags::agent_image_tag(&s.work(), "claude");
    let request = AgentImageRequest {
        tag: &tag,
        agent: "claude",
        policy: BuildPolicy::SessionSetup,
    };
    let mut prep = preparer(&s, store.clone(), true, source);
    prep.prepare(&request, &mut StaleSink::default())
        .await
        .unwrap();
    let dockerfile = s.work().join("Dockerfile.dev");
    std::fs::remove_file(&dockerfile).unwrap();
    nix::unistd::mkfifo(&dockerfile, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
    let mut sink = StaleSink::default();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        prep.prepare(&request, &mut sink),
    )
    .await
    .expect("a FIFO recipe must not block preparation")
    .unwrap();
    assert!(matches!(result.build, StepStatus::Warn(_)), "{result:?}");
    assert_eq!(result.import, StepStatus::Done);
    assert_eq!(sink.0.len(), 1, "{:?}", sink.0);
    assert_eq!(sink.0[0].expected_inputs, None);
    assert!(
        sink.0[0].reason.contains("cannot be used"),
        "{:?}",
        sink.0[0]
    );
    s.finish();
}

/// An exactly-named agent keeps its reference across versions, so an image
/// another recipe left there must be rebuilt before it is launched.
#[tokio::test]
async fn an_image_of_another_recipe_at_an_agent_reference_is_rebuilt() {
    use crate::data::image_inputs::agent_inputs_hash;
    use crate::engine::agent::image_freshness::{
        refresh_stale_images, test_runtime::BuildRuntime, SessionImageInputs,
    };
    let s = TestSandbox::for_test(TestCase::component(
        "engine::image_prep::contracts::an_image_of_another_recipe_at_an_agent_reference_is_rebuilt",
    ));
    let root = s.work();
    std::fs::create_dir_all(root.join(".awman")).unwrap();
    std::fs::write(root.join("Dockerfile.dev"), "FROM scratch\n").unwrap();
    let project_tag = crate::data::image_tags::project_image_tag(&root);
    let tag = crate::data::image_tags::agent_image_tag(&root, "pi");
    let recipe = format!("FROM {project_tag}\nRUN echo pi\n");
    std::fs::write(root.join(".awman/Dockerfile.pi"), &recipe).unwrap();
    let env = crate::data::config::env::EnvSnapshot::from_full_env(
        s.env()
            .iter()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect(),
    );
    let inputs = SessionImageInputs::at(&root, &root.join("Dockerfile.dev"), &env).unwrap();
    let runtime = Arc::new(BuildRuntime::default());
    let project_inputs = project_inputs_from_disk(&root, &root.join("Dockerfile.dev"))
        .unwrap()
        .unwrap();
    let base = runtime.install(&project_tag, Some(project_inputs.as_str()));
    let other = agent_inputs_hash(b"FROM scratch\nRUN echo other\n", &base);
    runtime.install(&tag, Some(other.as_str()));

    let refresh = refresh_stale_images(
        runtime.clone(),
        &inputs,
        &["pi".into()],
        &mut Sink::default(),
    )
    .await
    .unwrap();

    assert_eq!(refresh.rebuilt, std::slice::from_ref(&tag));
    assert_eq!(runtime.built(), std::slice::from_ref(&tag));
    assert_eq!(
        runtime.label(&tag),
        Some(agent_inputs_hash(recipe.as_bytes(), &base).as_str().into())
    );
    s.finish();
}
