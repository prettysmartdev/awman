//! Workspace snapshots over the daemon's API: the method that `/v1/status`
//! names, and `POST /v1/worker/snapshots/release` against a real remote.
#![cfg(unix)]
use super::session_git_auth::{assert_not_persisted, git_auth, sandbox, seed, start, TOKEN};
use super::support::Api;
use awman::command::daemon_api::keys;
use awman::data::workspace_snapshot::{SnapshotId, SnapshotKey};
use awman_test_support::fakes::FakeGitHttp;
use awman_test_support::fixtures::Repo;
use awman_test_support::TestSandbox;
use serde_json::{json, Value};

const RELEASE: &str = "/v1/worker/snapshots/release";
const REMOTE: &str = "remotes/origin.git";

fn api_key(s: &TestSandbox, server: &Api) -> String {
    let key = keys::keys_create(&server.api, "worker").unwrap().key;
    s.redact(&key);
    key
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
    assert_eq!(status["features"]["worker"]["snapshots"], expected);
    assert!(status["features"]["engine"].get("snapshots").is_none());
    let (_, feature) = server.get("/v1/features/worker", Some(&key)).await;
    assert_eq!(feature["snapshots"], expected);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_removes_only_what_its_owner_no_longer_needs() {
    let s =
        sandbox("daemon::snapshot_release::release_removes_only_what_its_owner_no_longer_needs");
    let repo = seed(&s);
    let [old, older, kept, newer, next_owner] =
        [(1, 1), (1, 2), (2, 1), (2, 2), (3, 1)].map(|(e, n)| stored(&repo, "thread-42", e, n));
    let other_key = stored(&repo, "thread-7", 1, 1);
    let http = FakeGitHttp::builder(&s, &s.root().join("remotes"))
        .basic_auth("alice", TOKEN)
        .start();
    let server = start(&s).await;
    let key = api_key(&s, &server);
    let post = |body: Value| server.request("POST", RELEASE, Some(&key), None, Some(body));

    let (code, released) = post(
        json!({"repo_url": http.url("origin.git"), "key": "thread-42",
        "epoch": 2, "keep": kept, "git_auth": git_auth(TOKEN)}),
    )
    .await;
    assert_eq!(code, 200, "{released}");
    assert_eq!(released, json!({"removed": sorted(&[&old, &older])}));
    assert_eq!(
        on_remote(&s, &repo),
        sorted(&[&kept, &newer, &next_owner, &other_key])
    );
    // The caller's credential served every request, and stayed in memory.
    let users: Vec<_> = http.requests().into_iter().flatten().collect();
    assert!(users.len() >= 2, "{users:?}");
    assert!(users.iter().all(|user| user == "alice"), "{users:?}");

    // Without `git_auth`, awman uses what Git on this host can reach.
    let remote = s.root().join(REMOTE);
    repo.git(&[
        "--git-dir",
        remote.to_str().unwrap(),
        "config",
        "http.receivepack",
        "true",
    ]);
    let open = FakeGitHttp::start(&s, &s.root().join("remotes"));
    let all =
        json!({"repo_url": open.url("origin.git"), "key": "thread-42", "epoch": 2, "keep": null});
    let (code, released) = post(all.clone()).await;
    assert_eq!(code, 200, "{released}");
    assert_eq!(released, json!({"removed": sorted(&[&kept, &newer])}));
    assert_eq!(on_remote(&s, &repo), sorted(&[&next_owner, &other_key]));
    assert_eq!(post(all).await, (200, json!({"removed": []})));

    server.shutdown().await;
    assert_not_persisted(s.root(), TOKEN);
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
    let wrong = "test-secret-snapshot-wrong";
    s.redact(wrong);
    let server = start(&s).await;
    let key = api_key(&s, &server);
    let base = json!({"repo_url": http.url("origin.git"), "key": "thread-42", "epoch": 9,
        "keep": null, "git_auth": git_auth(TOKEN)});
    // The remote accepts the caller but no change to these refs.
    let remote = s.root().join(REMOTE);
    repo.git(&[
        "--git-dir",
        remote.to_str().unwrap(),
        "config",
        "receive.hideRefs",
        "refs/awman",
    ]);

    for (change, status, code) in [
        (json!({"keep": "nonsense"}), 400, "snapshot_invalid"),
        (json!({"keep": ids[1]}), 400, "snapshot_invalid"),
        (json!({"key": ""}), 400, "snapshot_invalid"),
        (json!({"epoch": -1}), 400, "invalid_request"),
        (
            json!({"keep": "s3.1.anything"}),
            409,
            "snapshot_method_unavailable",
        ),
        (json!({"keep": missing}), 409, "snapshot_not_found"),
        (json!({"repo_url": " "}), 400, "session_repo_url_empty"),
        (
            json!({"repo_url": "file:///srv/r.git"}),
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
        (json!({}), 502, "push_failed"),
    ] {
        let mut body = base.clone();
        super::support::merge(&mut body, change);
        let (got, answer) = server
            .request("POST", RELEASE, Some(&key), None, Some(body))
            .await;
        assert_eq!((got, &answer["code"]), (status, &json!(code)), "{answer}");
        for secret in [TOKEN, wrong] {
            assert!(!answer.to_string().contains(secret), "{code}");
        }
        if code == "snapshot_method_unavailable" {
            assert_eq!(answer["details"], json!({"method": "s3.1"}));
        }
    }
    // A forgotten `keep` must not mean "remove all".
    let mut body = base.clone();
    body.as_object_mut().unwrap().remove("keep");
    let (code, answer) = server
        .request("POST", RELEASE, Some(&key), None, Some(body))
        .await;
    assert_eq!(code, 400, "{answer}");
    let (code, _) = server
        .request("POST", RELEASE, None, None, Some(base))
        .await;
    assert_eq!(code, 401);

    assert_eq!(on_remote(&s, &repo), sorted(&[&ids[0], &ids[1]]));
    server.shutdown().await;
    for secret in [TOKEN, wrong] {
        assert_not_persisted(s.root(), secret);
    }
}
