//! Workspace snapshots over the daemon's API: the method that `/v1/status`
//! names, and `POST /v1/worker/snapshots/release` against a real remote.
#![cfg(unix)]
use super::session_git_auth::{assert_not_persisted, git_auth, sandbox, seed, start, TOKEN};
use super::support::{Api, Served};
use awman::command::daemon_api::{keys, Operation};
use awman::data::daemon_state::StopMode;
use awman::data::workspace_snapshot::{SnapshotId, SnapshotKey};
use awman_test_support::fakes::FakeGitHttp;
use awman_test_support::fixtures::Repo;
use awman_test_support::{wait_for_async, TestSandbox};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const RELEASE: &str = "/v1/worker/snapshots/release";
const REMOTE: &str = "remotes/origin.git";

fn api_key(s: &TestSandbox, server: &Api) -> String {
    let key = keys::keys_create(&server.api, "worker").unwrap().key;
    s.redact(&key);
    key
}

/// A daemon with its owner-only listener, the only one that serves snapshots.
async fn start_for_owner(s: &TestSandbox) -> (Api, Served) {
    let server = start(s).await;
    let owner = server.serve_owner_on_private_address(s).await;
    (server, owner)
}

async fn release(server: &Api, owner: &Served, body: Value) -> (u16, Value) {
    server
        .request_at(&owner.base, "POST", RELEASE, None, None, Some(body))
        .await
}

fn configure_remote(s: &TestSandbox, repo: &Repo<'_>, key: &str, value: &str) {
    let remote = s.root().join(REMOTE);
    repo.git(&["--git-dir", remote.to_str().unwrap(), "config", key, value]);
}

/// The file of a snapshot's ref on the remote, which has no packed refs.
fn ref_file(s: &TestSandbox, id: &str) -> PathBuf {
    let id: SnapshotId = id.parse().unwrap();
    s.root().join(REMOTE).join(id.ref_name())
}

/// Store a snapshot ref of `key` on the remote, as another machine did.
fn stored(repo: &Repo<'_>, key: &str, epoch: u64, number: u64) -> String {
    let id = SnapshotId::new(SnapshotKey::new(key), epoch, number, &repo.head()).unwrap();
    repo.git(&["push", "origin", &format!("HEAD:{}", id.ref_name())]);
    id.to_string()
}

/// The IDs of all snapshots on the remote.
fn on_remote(s: &TestSandbox, repo: &Repo<'_>) -> Vec<String> {
    let remote = s.root().join(REMOTE);
    let refs = repo.git(&["ls-remote", remote.to_str().unwrap(), "refs/awman/*"]);
    let mut ids: Vec<_> = refs
        .lines()
        .map(|line| line.split_once('\t').unwrap().1)
        .map(|name| SnapshotId::from_ref(name).unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

fn sorted(ids: &[&String]) -> Vec<String> {
    let mut ids: Vec<_> = ids.iter().map(ToString::to_string).collect();
    ids.sort();
    ids
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_names_the_snapshot_method_in_use_and_the_readable_ones() {
    let s = sandbox(
        "daemon::snapshot_release::status_names_the_snapshot_method_in_use_and_the_readable_ones",
    );
    let server = start(&s).await;
    let key = api_key(&s, &server);
    let expected = json!({"method": "git-refs", "readable": ["git-refs"]});
    let (_, status) = server.get("/v1/status", Some(&key)).await;
    assert_eq!(status["snapshots"], expected);
    // Sessions can't take snapshots yet, so clients aren't told that they can.
    let capabilities = status["capabilities"].as_array().unwrap();
    assert!(!capabilities.contains(&json!("workspace_snapshots")));
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_removes_only_what_its_owner_no_longer_needs() {
    let s =
        sandbox("daemon::snapshot_release::release_removes_only_what_its_owner_no_longer_needs");
    let repo = seed(&s);
    let [_, _, kept, newer, next_owner] =
        [(1, 1), (1, 2), (2, 1), (2, 2), (3, 1)].map(|(e, n)| stored(&repo, "thread-42", e, n));
    let other_key = stored(&repo, "thread-7", 1, 1);
    let http = FakeGitHttp::builder(&s, &s.root().join("remotes"))
        .basic_auth("alice", TOKEN)
        .start();
    let (server, owner) = start_for_owner(&s).await;
    let post = |body: Value| release(&server, &owner, body);

    let (code, released) = post(
        json!({"repo_url": http.url("origin.git"), "key": "thread-42",
        "lease_epoch": 2, "keep": kept, "git_auth": git_auth(TOKEN)}),
    )
    .await;
    assert_eq!(code, 200, "{released}");
    assert_eq!(released, json!({"removed": 2, "failed": 0}));
    assert_eq!(
        on_remote(&s, &repo),
        sorted(&[&kept, &newer, &next_owner, &other_key])
    );
    // The caller's credential served every request, and stayed in memory.
    let users: Vec<_> = http.requests().into_iter().flatten().collect();
    assert!(users.len() >= 2, "{users:?}");
    assert!(users.iter().all(|user| user == "alice"), "{users:?}");

    // Without `git_auth`, awman uses what Git on this host can reach.
    configure_remote(&s, &repo, "http.receivepack", "true");
    let open = FakeGitHttp::start(&s, &s.root().join("remotes"));
    let all = json!({"repo_url": open.url("origin.git"), "key": "thread-42", "lease_epoch": 2, "keep": null});
    let (code, released) = post(all.clone()).await;
    assert_eq!(code, 200, "{released}");
    assert_eq!(released, json!({"removed": 2, "failed": 0}));
    assert_eq!(on_remote(&s, &repo), sorted(&[&next_owner, &other_key]));
    assert_eq!(post(all).await, (200, json!({"removed": 0, "failed": 0})));

    owner.stop().await;
    server.shutdown().await;
    assert_not_persisted(s.root(), TOKEN);
}

/// The URL of a web server that answers every request, but not as Git does.
fn not_a_git_server(s: &TestSandbox) -> (String, tokio::task::JoinHandle<()>) {
    let listener = s.ports().tcp_listener();
    let url = format!("http://{}/r.git", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let listener = TcpListener::from_std(listener).unwrap();
    let server = tokio::spawn(async move {
        while let Ok((mut connection, _)) = listener.accept().await {
            let _ = connection.read(&mut [0; 4096]).await;
            let page = "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n<html>\n";
            let _ = connection.write_all(page.as_bytes()).await;
        }
    });
    (url, server)
}

/// Every SSH connection ends as that of a host which has no such repository.
fn refuse_ssh(s: &TestSandbox) {
    let command = "echo 'ERROR: Repository not found.' >&2; exit 1; :";
    s.command("git")
        .args(["config", "--global", "core.sshCommand", command])
        .run()
        .assert_success();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_release_says_why_and_removes_nothing() {
    let s = sandbox("daemon::snapshot_release::a_refused_release_says_why_and_removes_nothing");
    let repo = seed(&s);
    let ids = [
        stored(&repo, "thread-42", 1, 1),
        stored(&repo, "thread-7", 1, 1),
    ];
    let missing = SnapshotId::new(SnapshotKey::new("thread-42"), 1, 9, &repo.head())
        .unwrap()
        .to_string();
    let root = s.root().join("remotes");
    let http = FakeGitHttp::builder(&s, &root)
        .basic_auth("alice", TOKEN)
        .start();
    let down = FakeGitHttp::builder(&s, &root)
        .fail_before_response(usize::MAX)
        .start();
    let (not_git, web) = not_a_git_server(&s);
    refuse_ssh(&s);
    let wrong = "test-secret-snapshot-wrong";
    s.redact(wrong);
    let (server, owner) = start_for_owner(&s).await;
    let base = json!({"repo_url": http.url("origin.git"), "key": "thread-42", "lease_epoch": 9,
        "keep": null, "git_auth": git_auth(TOKEN)});
    // JSON has no other way to write a number that is too large or no integer.
    let epochs = ["-1", "1.5", "9007199254740992", "18446744073709551616"];
    let bad_epochs = epochs.map(|epoch| {
        let change = format!("{{\"lease_epoch\": {epoch}}}");
        let change = serde_json::from_str(&change).unwrap();
        (change, 400, "snapshot_invalid")
    });

    for (change, status, code) in [
        (json!({"keep": "nonsense"}), 400, "snapshot_invalid"),
        (json!({"keep": ids[1]}), 400, "snapshot_invalid"),
        (json!({"key": ""}), 400, "snapshot_invalid"),
        (json!({"key": "é".repeat(201)}), 400, "snapshot_invalid"),
        (json!({"lease_epoch": "9"}), 400, "invalid_request"),
        (
            json!({"keep": "s3.1.anything"}),
            409,
            "snapshot_method_unavailable",
        ),
        (json!({"keep": missing}), 404, "snapshot_not_found"),
        (json!({"repo_url": " "}), 400, "session_repo_url_empty"),
        (
            json!({"repo_url": "file:///srv/r.git"}),
            400,
            "session_repo_url_invalid_scheme",
        ),
        (
            json!({"repo_url": "git@host"}),
            400,
            "session_repo_url_invalid_scheme",
        ),
        (
            json!({"repo_url": format!("https://alice:{wrong}@git.example/r.git")}),
            400,
            "session_ref_invalid",
        ),
        (
            json!({"repo_url": "ssh://git@git.example/r.git"}),
            400,
            "git_auth_unsupported_url",
        ),
        (
            json!({"git_auth": {"kind": "token", "password": wrong}}),
            400,
            "invalid_git_auth",
        ),
        (json!({"git_auth": git_auth(wrong)}), 422, "git_auth_failed"),
        (
            json!({"repo_url": down.url("origin.git")}),
            502,
            "push_unreachable",
        ),
        (
            json!({"repo_url": http.url("absent.git")}),
            502,
            "push_failed",
        ),
        (
            json!({"repo_url": not_git, "git_auth": null}),
            502,
            "push_failed",
        ),
        (
            json!({"repo_url": "ssh://git@git.example/absent.git", "git_auth": null}),
            502,
            "push_failed",
        ),
    ]
    .into_iter()
    .chain(bad_epochs)
    {
        let mut body = base.clone();
        super::support::merge(&mut body, change);
        let (got, answer) = release(&server, &owner, body).await;
        assert_eq!((got, &answer["code"]), (status, &json!(code)), "{answer}");
        for secret in [TOKEN, wrong] {
            assert!(!answer.to_string().contains(secret), "{code}");
        }
        if code == "snapshot_method_unavailable" {
            assert_eq!(answer["details"], json!({"method": "s3.1"}));
        }
    }
    // A forgotten `keep` must not mean "remove all".
    for required in ["keep", "lease_epoch"] {
        let mut body = base.clone();
        body.as_object_mut().unwrap().remove(required);
        let (code, answer) = release(&server, &owner, body).await;
        assert_eq!(code, 400, "{answer}");
    }
    assert_eq!(on_remote(&s, &repo), sorted(&[&ids[0], &ids[1]]));

    // The ends of both ranges are accepted.
    for (key, epoch) in [
        ("é".repeat(200), 9_007_199_254_740_991_u64),
        ("k".into(), 0),
    ] {
        let mut body = base.clone();
        super::support::merge(&mut body, json!({"key": key, "lease_epoch": epoch}));
        let answer = release(&server, &owner, body).await;
        assert_eq!(answer, (200, json!({"removed": 0, "failed": 0})));
    }
    web.abort();
    let _ = web.await;
    owner.stop().await;
    server.shutdown().await;
    for secret in [TOKEN, wrong] {
        assert_not_persisted(s.root(), secret);
    }
}

/// A remote that accepts connections and never answers, and a release of it.
fn stalled(s: &TestSandbox) -> (TcpListener, Value) {
    let listener = s.ports().tcp_listener();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/r.git", listener.local_addr().unwrap());
    let body = json!({"repo_url": url, "key": "thread-42", "lease_epoch": 1, "keep": null});
    (TcpListener::from_std(listener).unwrap(), body)
}

/// Git holds the connection until it ends: nothing else closes it.
async fn git_ended(mut connection: TcpStream) {
    let mut request = Vec::new();
    let read = connection.read_to_end(&mut request);
    // A killed process may reset the connection instead of closing it.
    let _ = tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .expect("Git still runs");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_is_refused_whenever_session_creation_is() {
    let s = sandbox("daemon::snapshot_release::release_is_refused_whenever_session_creation_is");
    let (remote, body) = stalled(&s);
    let server = Api::with_config(
        &s,
        json!({"daemon":{"features":{"worker":{"enabled":true,"push":{"enabled":false}}},
            "network":{"listeners":{"component":{"features":["engine","worker"]}}}}}),
    )
    .await;
    let owner = server.serve_owner_on_private_address(&s).await;
    let session = json!({"session_type": "remote", "repo_url": body["repo_url"]});
    let sessions = "/v1/worker/sessions";
    let created = server
        .request_at(&owner.base, "POST", sessions, None, None, Some(session))
        .await;
    let released = release(&server, &owner, body).await;
    assert_eq!(
        (released.0, &released.1["code"]),
        (503, &json!("feature_disabled"))
    );
    assert_eq!(released, created);
    // Draining and degraded workers refuse the operations in this same set.
    assert!(Operation::WorkerSnapshotsRelease.creates());
    let remote = remote.into_std().unwrap();
    assert_eq!(
        remote.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "Git reached the remote"
    );
    owner.stop().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_disconnect_ends_git_and_frees_its_slot() {
    let s = sandbox("daemon::snapshot_release::a_client_disconnect_ends_git_and_frees_its_slot");
    let (remote, body) = stalled(&s);
    let (server, owner) = start_for_owner(&s).await;
    let post = || release(&server, &owner, body.clone());
    let running = futures_util::future::join_all([post(), post(), post(), post()]);
    let accept = async {
        let mut connections = Vec::new();
        for _ in 0..4 {
            connections.push(remote.accept().await.unwrap().0);
        }
        let (code, answer) = post().await;
        assert_eq!((code, &answer["code"]), (409, &json!("worker_busy")));
        connections
    };
    // The clients disconnect when `select!` drops their requests.
    let connections = tokio::select! {
        answers = running => panic!("answered without a remote: {answers:?}"),
        connections = accept => connections,
    };
    for connection in connections {
        git_ended(connection).await;
    }
    drop(remote);
    wait_for_async("a free slot", Duration::from_secs(20), || async {
        let (code, answer) = post().await;
        (answer["code"] != "worker_busy").then(|| assert_eq!(code, 502, "{answer}"))
    })
    .await;
    owner.stop().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_daemon_ends_git() {
    let s = sandbox("daemon::snapshot_release::stopping_the_daemon_ends_git");
    let (remote, body) = stalled(&s);
    let (server, owner) = start_for_owner(&s).await;
    let ((code, answer), ()) = tokio::join!(release(&server, &owner, body), async {
        let connection = remote.accept().await.unwrap().0;
        // What the first interrupt does; it waits for running jobs only.
        server.api.runtime.shutdown(StopMode::Drain).await;
        git_ended(connection).await;
    });
    assert_eq!((code, &answer["code"]), (503, &json!("feature_disabled")));
    owner.stop().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_network_key_cannot_release_snapshots() {
    let s = sandbox("daemon::snapshot_release::a_network_key_cannot_release_snapshots");
    let (remote, body) = stalled(&s);
    let server = start(&s).await;
    let key = api_key(&s, &server);
    let (code, answer) = server
        .request("POST", RELEASE, Some(&key), None, Some(body.clone()))
        .await;
    assert_eq!((code, &answer["code"]), (403, &json!("forbidden")));
    let (code, _) = server
        .request("POST", RELEASE, None, None, Some(body))
        .await;
    assert_eq!(code, 401);
    let remote = remote.into_std().unwrap();
    assert_eq!(
        remote.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "Git reached the remote"
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_remote_refuses_to_delete_is_counted_as_failed() {
    use std::os::unix::fs::PermissionsExt;
    let s =
        sandbox("daemon::snapshot_release::what_the_remote_refuses_to_delete_is_counted_as_failed");
    let repo = seed(&s);
    let ids = [1, 2, 3].map(|n| stored(&repo, "thread-42", 1, n));
    configure_remote(&s, &repo, "http.receivepack", "true");
    // The remote says no to one, and never mentions another when it is pushed to.
    let hook = s.root().join(REMOTE).join("hooks/update");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ncase $1 in */1-1-*) exit 1;; esac\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hooks = hook.parent().unwrap().to_str().unwrap();
    configure_remote(&s, &repo, "core.hooksPath", hooks);
    let hidden: SnapshotId = ids[1].parse().unwrap();
    configure_remote(&s, &repo, "receive.hideRefs", &hidden.ref_name());
    let http = FakeGitHttp::start(&s, &s.root().join("remotes"));
    let (server, owner) = start_for_owner(&s).await;
    let body = json!({"repo_url": http.url("origin.git"), "key": "thread-42",
        "lease_epoch": 1, "keep": null});
    let answer = release(&server, &owner, body.clone()).await;
    assert_eq!(answer, (200, json!({"removed": 1, "failed": 2})));
    assert_eq!(on_remote(&s, &repo), sorted(&[&ids[0], &ids[1]]));

    // Refusing everything is no partial success.
    std::fs::rename(&hook, hook.with_file_name("pre-receive")).unwrap();
    std::fs::write(hook.with_file_name("pre-receive"), "#!/bin/sh\nexit 1\n").unwrap();
    let (code, answer) = release(&server, &owner, body).await;
    assert_eq!((code, &answer["code"]), (502, &json!("push_failed")));
    assert_eq!(on_remote(&s, &repo), sorted(&[&ids[0], &ids[1]]));
    owner.stop().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_releases_of_one_key_at_once_both_succeed() {
    let s = sandbox("daemon::snapshot_release::two_releases_of_one_key_at_once_both_succeed");
    let repo = seed(&s);
    let ids = [1, 2, 3].map(|n| stored(&repo, "thread-42", 1, n));
    configure_remote(&s, &repo, "http.receivepack", "true");
    // The first push has read the refs when another release removes one.
    let taken = ref_file(&s, &ids[0]);
    let raced = AtomicBool::new(false);
    let http = FakeGitHttp::builder(&s, &s.root().join("remotes"))
        .fault(move |request| {
            if request.is_push_rpc() && !raced.swap(true, Ordering::SeqCst) {
                std::fs::remove_file(&taken).unwrap();
            }
            None
        })
        .start();
    let (server, owner) = start_for_owner(&s).await;
    let body = json!({"repo_url": http.url("origin.git"), "key": "thread-42",
        "lease_epoch": 1, "keep": null});
    let answer = release(&server, &owner, body.clone()).await;
    assert_eq!(answer, (200, json!({"removed": 3, "failed": 0})));

    for n in 1..=20 {
        stored(&repo, "thread-42", 1, n);
    }
    let both = tokio::join!(
        release(&server, &owner, body.clone()),
        release(&server, &owner, body)
    );
    for (code, answer) in [both.0, both.1] {
        assert_eq!((code, &answer["failed"]), (200, &json!(0)), "{answer}");
    }
    assert_eq!(on_remote(&s, &repo), [""; 0]);
    owner.stop().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_with_the_name_of_a_removed_snapshot_survives_a_race() {
    let s = sandbox(
        "daemon::snapshot_release::a_branch_with_the_name_of_a_removed_snapshot_survives_a_race",
    );
    let repo = seed(&s);
    let id = stored(&repo, "thread-42", 1, 1);
    configure_remote(&s, &repo, "http.receivepack", "true");
    // After the refs were listed, the snapshot goes and such a branch appears.
    let hidden = ref_file(&s, &id);
    let name = id.parse::<SnapshotId>().unwrap().ref_name();
    let branch = s.root().join(REMOTE).join("refs/heads").join(name);
    let moved = branch.clone();
    let raced = AtomicBool::new(false);
    let http = FakeGitHttp::builder(&s, &s.root().join("remotes"))
        .fault(move |request| {
            if request.service() == Some("git-receive-pack") && !raced.swap(true, Ordering::SeqCst)
            {
                std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
                std::fs::rename(&hidden, &moved).unwrap();
            }
            None
        })
        .start();
    let (server, owner) = start_for_owner(&s).await;
    let body = json!({"repo_url": http.url("origin.git"), "key": "thread-42",
        "lease_epoch": 1, "keep": null});
    let answer = release(&server, &owner, body).await;
    assert!(branch.is_file(), "the branch was deleted");
    assert_eq!(answer, (200, json!({"removed": 1, "failed": 0})));
    owner.stop().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_or_tag_with_the_full_name_of_a_snapshot_keeps_only_that_one() {
    let s = sandbox(
        "daemon::snapshot_release::a_branch_or_tag_with_the_full_name_of_a_snapshot_keeps_only_that_one",
    );
    let repo = seed(&s);
    configure_remote(&s, &repo, "http.receivepack", "true");
    let http = FakeGitHttp::start(&s, &s.root().join("remotes"));
    let (server, owner) = start_for_owner(&s).await;
    for (key, kind) in [("thread-42", "refs/heads"), ("thread-7", "refs/tags")] {
        let ids = [1, 2].map(|n| stored(&repo, key, 1, n));
        let name = ids[0].parse::<SnapshotId>().unwrap().ref_name();
        let same = format!("{kind}/{name}");
        repo.git(&["push", "origin", &format!("HEAD:{same}")]);
        let body = json!({"repo_url": http.url("origin.git"), "key": key,
            "lease_epoch": 1, "keep": null});
        let answer = release(&server, &owner, body).await;
        assert_eq!(answer, (200, json!({"removed": 1, "failed": 1})), "{kind}");
        let remote = s.root().join(REMOTE);
        assert!(remote.join(&same).is_file(), "{same} was deleted");
        assert!(ref_file(&s, &ids[0]).is_file());
        assert!(!ref_file(&s, &ids[1]).exists());
    }
    owner.stop().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_snapshots_are_removed_in_several_pushes() {
    let s = sandbox("daemon::snapshot_release::many_snapshots_are_removed_in_several_pushes");
    let repo = seed(&s);
    let head = repo.head();
    configure_remote(&s, &repo, "http.receivepack", "true");
    let http = FakeGitHttp::start(&s, &s.root().join("remotes"));
    let (server, owner) = start_for_owner(&s).await;
    let body = json!({"repo_url": http.url("origin.git"), "key": "thread-42",
        "lease_epoch": 1, "keep": null});
    let mut before = 0;
    for (count, pushes) in [(150, 1), (151, 2), (301, 3)] {
        let refs: Vec<_> = (1..=count)
            .map(|n| SnapshotId::new(SnapshotKey::new("thread-42"), 1, n, &head).unwrap())
            .map(|id| format!("HEAD:{}", id.ref_name()))
            .collect();
        let mut push = vec!["push", "-q", "origin"];
        push.extend(refs.iter().map(String::as_str));
        repo.git(&push);
        let answer = release(&server, &owner, body.clone()).await;
        assert_eq!(answer, (200, json!({"removed": count, "failed": 0})));
        assert_eq!(http.receive_packs() - before, pushes);
        before = http.receive_packs();
        assert_eq!(on_remote(&s, &repo), [""; 0]);
    }
    owner.stop().await;
    server.shutdown().await;
}
