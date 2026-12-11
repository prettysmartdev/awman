//! Daemon hooks for lease-image cleanup. Reuse, build sharing, invalidation,
//! and eviction policy are covered by command::worker::image_contracts.
use super::*;
use awman::data::{
    fs::DataPaths,
    worker::{
        lease_image_store::LeaseImageStore, lease_store::LeaseStore, link_store::LinkStore,
        LeaseRecord,
    },
};
use awman_test_support::fakes::{FakeGitHttp, FakeWorkServer};

struct Images<'a> {
    sandbox: &'a TestSandbox,
    api: Api,
    docker: FakeCli,
    mock: FakeWorkServer,
    git_http: FakeGitHttp,
    url: String,
    config: Value,
}

impl<'a> Images<'a> {
    async fn start(s: &'a mut TestSandbox, max_images: usize) -> Self {
        let temp_root = s.root().display().to_string();
        for key in ["TMPDIR", "TMP", "TEMP"] {
            s.env_mut().set(key, &temp_root);
        }
        let endpoint = format!("unix://{}", s.work().join("fake-engine.sock").display());
        s.env_mut().set("DOCKER_HOST", endpoint);
        s.require::<LocalGit>();
        let repo = RepoBuilder::new(s, "seed-images")
            .file("Dockerfile.dev", "FROM scratch\n")
            .file(
                ".awman/Dockerfile.claude",
                "FROM awman-project:latest\nRUN echo agent\n",
            )
            .init();
        let bare = repo.bare_remote("origin-images");
        let git_http = FakeGitHttp::start(s, bare.parent().unwrap());
        let url = git_http.url(bare.file_name().unwrap().to_str().unwrap());
        let mock = FakeWorkServer::start(s).await;
        let link = mock.server().link();
        mock.server()
            .approve_link(&link.link_id, Default::default());
        let client = awman_wsp::Client::new(mock.base_url(), String::new()).unwrap();
        let token = client.poll_link(&link.link_id).await.unwrap().unwrap();
        let paths = DataPaths::from_env(&support::env_snapshot(s)).unwrap();
        LinkStore::new(&paths).write("images", &token).unwrap();
        // The scripted agent has no terminal client: exercise images through
        // headless execution, independently of platform-specific PTY lifecycle.
        let config = json!({"workServers":{"images":{"url":mock.base_url(),"claim":"manual","maxConcurrentJobs":1,"imageBudget":{"maxImages":max_images}}},
            "daemon":{"features":{"worker":{"enabled":true,"push":{"enabled":true},"pull":{"enabled":true,"interaction":"headless"}}},
            "network":{"listeners":{"component":{"features":["engine","worker"]}}}}});
        let mut docker = None;
        let api = Api::with_docker(s, config.clone(), |fake| {
            fake.enable_docker_image_store();
            fake.on(&["build"]).stdout("lease builder progress\n").exit(0);
            fake.on(&["rmi"]).exit(0);
            fake.on(&["ps"]).exit(0);
            fake.on(&["run"]).stdout("{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"session_id\":\"fixture\"}\n").exit(0);
            docker = Some(fake.clone());
        }).await;
        let pull = api.api.pull.as_ref().expect("pull worker");
        wait_for_async("worker registration", Duration::from_secs(5), || async {
            pull.servers()
                .iter()
                .any(|server| server.name == "images" && server.state == "registered")
                .then_some(())
        })
        .await;
        Self {
            sandbox: s,
            api,
            docker: docker.unwrap(),
            mock,
            git_http,
            url,
            config,
        }
    }

    fn enqueue(&self, id: &str) {
        let mut item = awman_wsp::conformance::work_item(id);
        item.repo.url = self.url.clone();
        item.repo.base_ref = "main".into();
        item.repo.branch = format!("wsp/{id}");
        item.exec.agent = Some("claude".into());
        item.exec.timeout_ms = Some(15_000);
        self.mock
            .server()
            .enqueue(item, awman_time::Utc::now())
            .unwrap();
    }

    async fn claim(&self, id: &str) -> LeaseRecord {
        let pull = self.api.api.pull.as_ref().unwrap();
        wait_for_async(
            "worker accepting claims",
            Duration::from_secs(5),
            || async {
                match pull.claim(id, Some("images")).await {
                    Ok(record) => Some(record),
                    Err(awman::command::daemon_api::worker_pull::WorkerError::PullDisabled(_)) => {
                        None
                    }
                    Err(error) => panic!("claim failed: {error}"),
                }
            },
        )
        .await
    }

    async fn finished(&self, lease: &LeaseRecord) {
        let store = LeaseStore::open(self.api.api.worker.as_ref().unwrap().store.clone()).unwrap();
        wait_for_async(
            &format!("{} lease terminal", lease.item_id),
            Duration::from_secs(10),
            || async {
                let row = store.get(&lease.id).unwrap().unwrap();
                (!row.state.is_active()).then_some(())
            },
        )
        .await;
        let result = self
            .mock
            .server()
            .result_for(&lease.item_id)
            .expect("lease reported its result");
        assert_eq!(
            result.result["outcome"], "done",
            "{}: {result:?}",
            lease.item_id
        );
    }

    async fn run(&self, id: &str) {
        self.enqueue(id);
        let lease = self.claim(id).await;
        self.finished(&lease).await;
    }

    fn calls(&self, command: &str) -> usize {
        self.docker
            .calls()
            .iter()
            .filter(|call| call.argv.first().is_some_and(|a| a == command))
            .count()
    }

    async fn evicted(&self, count: usize) {
        wait_for_async(
            "lease end image eviction",
            Duration::from_secs(5),
            || async { (self.calls("rmi") == count).then_some(()) },
        )
        .await;
    }

    async fn shutdown(self) {
        self.api.shutdown().await;
        self.mock.shutdown().await;
        drop(self.git_http);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_completion_triggers_image_budget_cleanup() {
    let mut s = support::sandbox(
        "daemon::init_api::lease_images::lease_completion_triggers_image_budget_cleanup",
    );
    let f = Images::start(&mut s, 1).await;
    f.run("one-lease").await;
    assert_eq!(f.calls("build"), 2);
    f.evicted(1).await;
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_evicts_over_budget_images_and_shutdown_joins_cleanup() {
    let mut s = support::sandbox("daemon::init_api::lease_images::restart_evicts_over_budget_images_and_shutdown_joins_cleanup");
    let f = Images::start(&mut s, 2).await;
    f.run("initial").await;
    assert_eq!(f.calls("build"), 2);
    assert_eq!(f.calls("rmi"), 0);
    let db = f.api.api.worker.as_ref().unwrap().store.clone();
    f.api.shutdown().await;
    // Startup must evict without another lease ending, and shutdown must
    // retain ownership of cleanup after the feature's async task has stopped.
    let mut smaller = f.config;
    smaller["workServers"]["images"]["imageBudget"]["maxImages"] = json!(1);
    f.docker.on(&["rmi"]).hold_until_released();
    let restarted = Api::restart_with_config(f.sandbox, smaller).await;
    wait_for_async(
        "worker startup image eviction",
        Duration::from_secs(5),
        || async {
            f.docker
                .calls()
                .into_iter()
                .find(|call| call.argv.first().is_some_and(|a| a == "rmi") && call.held)
        },
    )
    .await;
    let store = LeaseImageStore::open(db).unwrap();
    assert!(store.servers("nonexistent").unwrap().is_empty());
    let shutdown = restarted.shutdown();
    tokio::pin!(shutdown);
    let cleanup_pending = tokio::time::timeout(Duration::from_millis(100), &mut shutdown)
        .await
        .is_err();
    f.docker.release();
    assert!(
        cleanup_pending,
        "shutdown must wait for held recovery image cleanup"
    );
    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .expect("shutdown finishes after recovery cleanup is released");
    assert_eq!(
        f.docker
            .calls()
            .iter()
            .filter(|call| call.argv.first().is_some_and(|a| a == "rmi") && call.exit == Some(0))
            .count(),
        1,
        "all image removals finished before shutdown returned"
    );
    f.mock.shutdown().await;
    drop(f.git_http);
}
