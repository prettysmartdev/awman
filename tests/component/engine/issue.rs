//! Provider protocol tests: private snapshots, owned loopback listeners and fake gh.
use crate::support;
use awman::data::{
    config::{env::EnvSnapshot, work_items::WorkItemProviderConfig},
    work_item_ref::WorkItemRef,
};
use awman::engine::{
    git::GitEngine,
    issue::{
        GithubIssueSource, HttpIssueSource, Issue, IssueOperation, IssueSource, IssueSourceError,
        IssueSourceRouter,
    },
};
use awman_test_support::{fixtures::RepoBuilder, TestSandbox};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use wiremock::{
    matchers::{header, method, path},
    Mock, MockServer, ResponseTemplate,
};

async fn server(sandbox: &TestSandbox) -> MockServer {
    MockServer::builder()
        .listener(sandbox.ports().tcp_listener())
        .start()
        .await
}
fn private_env(sandbox: &TestSandbox) -> EnvSnapshot {
    support::env_snapshot(sandbox)
}
fn provider_config(base: &str) -> WorkItemProviderConfig {
    WorkItemProviderConfig {
        base_url: base.into(),
        token_env: "TRACKER_TOKEN".into(),
    }
}
fn http(base: &str, env: &EnvSnapshot) -> HttpIssueSource {
    HttpIssueSource::new("tracker", &provider_config(base), env).unwrap()
}
fn json(id: &str, body: &str) -> serde_json::Value {
    serde_json::json!({"id":id,"title":"A title","body":body,"number":42})
}
fn secret(sandbox: &mut TestSandbox) {
    sandbox.redact("test-secret-tracker");
    sandbox
        .env_mut()
        .set("TRACKER_TOKEN", "test-secret-tracker");
}
fn github(sandbox: &TestSandbox, command: PathBuf, base: &str) -> GithubIssueSource {
    let env = private_env(sandbox);
    GithubIssueSource::with_endpoints(
        Arc::new(GitEngine::with_env(env.clone())),
        env,
        command,
        base.parse().unwrap(),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn http_reads_json_and_markdown_without_guessing_numbers() {
    let mut sandbox =
        support::sandbox("engine::issue::http_reads_json_and_markdown_without_guessing_numbers");
    secret(&mut sandbox);
    let server = server(&sandbox).await;
    Mock::given(method("GET"))
        .and(path("/items/PROJ-42"))
        .and(header("Authorization", "Bearer test-secret-tracker"))
        .and(header("Accept", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json("PROJ-42", "raw body")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items/84"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "intro\n\n## First heading\n\nraw body",
            "text/markdown; charset=utf-8",
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items/no-heading"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("plain text", "text/markdown"))
        .expect(1)
        .mount(&server)
        .await;
    let base = format!("{}/items", server.uri());
    let env = private_env(&sandbox);
    tokio::task::spawn_blocking(move || {
        let provider = http(&base, &env);
        let issue = provider
            .fetch_issue(&format!("{base}/PROJ-42?private=query"), Path::new(""))
            .unwrap();
        assert_eq!(issue.id, "PROJ-42");
        assert_eq!(issue.number, Some(42));
        assert_eq!(issue.body, "raw body");
        assert_eq!(issue.provider, "http:tracker");
        assert!(issue.source_id.ends_with("?private=query"));
        assert!(!format!("{issue:?}").contains("query"));
        let issue = provider
            .fetch_issue(&format!("{base}/84"), Path::new(""))
            .unwrap();
        assert_eq!(issue.title, "First heading");
        assert_eq!(issue.number, None);
        assert!(issue.body.starts_with("intro"));
        assert_eq!(
            provider
                .fetch_issue(&format!("{base}/no-heading"), Path::new(""))
                .unwrap()
                .title,
            "Untitled work item"
        );
    })
    .await
    .unwrap();
    server.verify().await;
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn http_maps_auth_missing_permission_and_rate_limit_without_echoing_secrets() {
    let mut sandbox = support::sandbox(
        "engine::issue::http_maps_auth_missing_permission_and_rate_limit_without_echoing_secrets",
    );
    secret(&mut sandbox);
    let server = server(&sandbox).await;
    for (id, status) in [
        ("auth", 401),
        ("forbidden", 403),
        ("missing", 404),
        ("rate", 429),
    ] {
        Mock::given(path(format!("/items/{id}")))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_string("test-secret-tracker private upstream text"),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(path("/items/rate403"))
        .respond_with(ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0"))
        .expect(1)
        .mount(&server)
        .await;
    let base = format!("{}/items", server.uri());
    let env = private_env(&sandbox);
    tokio::task::spawn_blocking(move || {
        let provider = http(&base, &env);
        for id in ["auth", "forbidden", "missing", "rate", "rate403"] {
            let error = provider
                .fetch_issue(
                    &format!("{base}/{id}?token=test-secret-query"),
                    Path::new(""),
                )
                .unwrap_err();
            assert!(!format!("{error:?} {error}").contains("test-secret"));
            match id {
                "auth" => assert!(matches!(error, IssueSourceError::Unauthorized { .. })),
                "forbidden" => assert!(matches!(error, IssueSourceError::Forbidden { .. })),
                "missing" => assert!(matches!(error, IssueSourceError::NotFound { .. })),
                _ => assert!(matches!(error, IssueSourceError::RateLimited { .. })),
            }
        }
    })
    .await
    .unwrap();
    server.verify().await;
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn http_redirects_and_unmatched_urls_never_receive_credentials() {
    let mut sandbox = support::sandbox(
        "engine::issue::http_redirects_and_unmatched_urls_never_receive_credentials",
    );
    secret(&mut sandbox);
    let first = server(&sandbox).await;
    let other = server(&sandbox).await;
    Mock::given(path("/items/redirect"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", format!("{}/stolen", other.uri())),
        )
        .expect(1)
        .mount(&first)
        .await;
    let base = format!("{}/items", first.uri());
    let unmatched = format!("{}/unconfigured", other.uri());
    let env = private_env(&sandbox);
    tokio::task::spawn_blocking(move || {
        let provider = http(&base, &env);
        assert!(provider
            .fetch_issue(&format!("{base}/redirect"), Path::new(""))
            .is_err());
        assert!(matches!(
            provider.fetch_issue(&unmatched, Path::new("")),
            Err(IssueSourceError::UnsafeUrl { .. })
        ));
        assert!(provider
            .fetch_issue(&format!("{base}-evil/42"), Path::new(""))
            .is_err());
        assert!(provider
            .fetch_issue("https://a.example.evil.com/items/42", Path::new(""))
            .is_err());
        assert!(
            HttpIssueSource::new("bad", &provider_config("http://a.example/items"), &env).is_err()
        );
    })
    .await
    .unwrap();
    assert!(
        other.received_requests().await.unwrap().is_empty(),
        "redirect or unmatched destination received a request"
    );
    assert_eq!(first.received_requests().await.unwrap().len(), 1);
    first.verify().await;
    drop(first);
    drop(other);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn http_creates_encoded_ids_and_updates_only_the_original_identity() {
    let mut sandbox = support::sandbox(
        "engine::issue::http_creates_encoded_ids_and_updates_only_the_original_identity",
    );
    secret(&mut sandbox);
    let server = server(&sandbox).await;
    Mock::given(method("POST"))
        .and(path("/items"))
        .and(wiremock::matchers::body_json(
            serde_json::json!({"title":"-title","body":"first raw body"}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(json("PROJ/a:b", "first raw body")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/items/PROJ%2Fa%3Ab"))
        .and(wiremock::matchers::body_json(
            serde_json::json!({"body":"edited body"}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/items/original"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json("different", "changed")))
        .expect(1)
        .mount(&server)
        .await;
    let base = format!("{}/items", server.uri());
    let env = private_env(&sandbox);
    tokio::task::spawn_blocking(move || {
        let provider = http(&base, &env);
        let issue = provider
            .create_issue("-title", "first raw body", Path::new(""))
            .unwrap();
        assert!(issue.source_id.ends_with("/PROJ%2Fa%3Ab"));
        let updated = provider.update_issue(&issue, "edited body").unwrap();
        assert_eq!(updated.source_id, issue.source_id);
        assert_eq!(updated.id, issue.id);
        assert_eq!(updated.body, "edited body");
        let original = Issue {
            source_id: format!("{base}/original"),
            id: "original".into(),
            ..issue
        };
        assert!(provider.update_issue(&original, "body").is_err());
    })
    .await
    .unwrap();
    server.verify().await;
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn http_missing_tokens_and_invalid_inputs_make_no_requests() {
    let sandbox =
        support::sandbox("engine::issue::http_missing_tokens_and_invalid_inputs_make_no_requests");
    let server = server(&sandbox).await;
    let base = format!("{}/items", server.uri());
    let env = private_env(&sandbox);
    tokio::task::spawn_blocking(move || {
        let provider = http(&base, &env);
        assert!(matches!(
            provider.fetch_issue(&format!("{base}/42"), Path::new("")),
            Err(IssueSourceError::Unauthorized { .. })
        ));
        for suffix in ["/../outside", "/%252e%252e%252foutside", "/a%5Cb", "/%ZZ"] {
            assert!(matches!(
                provider.fetch_issue(&format!("{base}{suffix}"), Path::new("")),
                Err(IssueSourceError::UnsafeUrl { .. })
            ));
        }
    })
    .await
    .unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn http_indeterminate_creates_and_response_limits_are_typed() {
    let mut sandbox =
        support::sandbox("engine::issue::http_indeterminate_creates_and_response_limits_are_typed");
    secret(&mut sandbox);
    let server = server(&sandbox).await;
    Mock::given(method("POST"))
        .and(path("/items"))
        .respond_with(ResponseTemplate::new(201).set_body_string("malformed success"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/items/large"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(2 * 1024 * 1024 + 1)))
        .expect(1)
        .mount(&server)
        .await;
    let base = format!("{}/items", server.uri());
    let env = private_env(&sandbox);
    tokio::task::spawn_blocking(move || {
        let provider = http(&base, &env);
        assert!(matches!(
            provider.create_issue("t", "b", Path::new("")),
            Err(IssueSourceError::CreateOutcomeUnknown { .. })
        ));
        assert!(matches!(
            provider.fetch_issue(&format!("{base}/large"), Path::new("")),
            Err(IssueSourceError::ResponseTooLarge { .. })
        ));
    })
    .await
    .unwrap();
    server.verify().await;
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn parsed_router_rejects_bare_and_lookalike_urls_and_uses_specificity() {
    let sandbox = support::sandbox(
        "engine::issue::parsed_router_rejects_bare_and_lookalike_urls_and_uses_specificity",
    );
    let env = private_env(&sandbox);
    let providers = BTreeMap::from([
        ("wide".into(), provider_config("https://a.example/api")),
        (
            "narrow".into(),
            provider_config("https://a.example/api/items"),
        ),
    ]);
    let router =
        IssueSourceRouter::new(Arc::new(GitEngine::with_env(env.clone())), &env, &providers)
            .unwrap();
    assert_eq!(
        router
            .route(&WorkItemRef::parse("https://a.example/api/items/42").unwrap())
            .unwrap()
            .provider,
        "http:narrow"
    );
    assert!(router
        .route(&WorkItemRef::parse("https://a.example.evil.com/api/items/42").unwrap())
        .is_err());
    assert!(router.route(&WorkItemRef::parse("42").unwrap()).is_err());
    assert_eq!(
        router
            .route(&WorkItemRef::parse("github:42").unwrap())
            .unwrap()
            .provider,
        "github"
    );
    let mut providers = providers;
    providers.insert(
        "tied".into(),
        provider_config("https://a.example/api/items/"),
    );
    let router =
        IssueSourceRouter::new(Arc::new(GitEngine::with_env(env.clone())), &env, &providers)
            .unwrap();
    assert!(
        matches!(router.route(&WorkItemRef::parse("https://a.example/api/items/42").unwrap()), Err(IssueSourceError::AmbiguousProvider { providers }) if providers == ["http:narrow", "http:tied"])
    );
    // A definition the transport refuses (here, an encoded dot segment)
    // fails only references that could reach it.
    let providers = BTreeMap::from([
        ("good".into(), provider_config("https://a.example/api")),
        (
            "bad".into(),
            provider_config("https://b.example/x/%2e%2e/items"),
        ),
    ]);
    let router =
        IssueSourceRouter::new(Arc::new(GitEngine::with_env(env.clone())), &env, &providers)
            .unwrap();
    let route = |text: &str| router.route(&WorkItemRef::parse(text).unwrap());
    assert_eq!(route("github:42").unwrap().provider, "github");
    assert_eq!(route("http:good:7").unwrap().provider, "http:good");
    assert!(route("http:bad:7").is_err());
    assert!(router.http("bad").is_err());
    assert!(route("https://a.example/api/7").is_err());
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn github_cli_create_and_edit_use_stdin_and_literal_title() {
    let mut sandbox =
        support::sandbox("engine::issue::github_cli_create_and_edit_use_stdin_and_literal_title");
    // gh must not follow GH_HOST to a server other than the one awman reports.
    sandbox.env_mut().set("GH_HOST", "ghe.corp.example");
    sandbox.env_mut().set("GH_REPO", "other/repo");
    let server = server(&sandbox).await;
    let repo = RepoBuilder::new(&sandbox, "repo")
        .file("README.md", "fixture")
        .init();
    repo.git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/owner/repo.git",
    ]);
    let gh = sandbox.install_fake(support::fake_cli_exe(), "gh");
    gh.on(&["issue", "create"])
        .read_stdin()
        // gh may print a different owner/repo casing than origin uses.
        .stdout("https://github.com/Owner/Repo/issues/73\n");
    gh.on(&["issue", "edit"]).read_stdin();
    gh.on(&["issue","view"]).stdout(r#"{"number":73,"title":"fetched","body":"raw","url":"https://github.com/owner/repo/issues/73"}"#);
    let provider = github(&sandbox, gh.exe().into(), &server.uri());
    let root = repo.path().to_owned();
    tokio::task::spawn_blocking(move || {
        let issue = provider
            .create_issue("-dash-title", "first\nraw body", &root)
            .unwrap();
        assert_eq!(issue.number, Some(73));
        assert_eq!(issue.provider, "github");
        assert_eq!(issue.source_id, "https://github.com/owner/repo/issues/73");
        let updated = provider.update_issue(&issue, "edited\nraw body").unwrap();
        assert_eq!(updated.body, "edited\nraw body");
        assert_eq!(updated.source_id, issue.source_id);
        assert_eq!(
            provider.fetch_issue("owner/repo#73", &root).unwrap().body,
            "raw"
        );
    })
    .await
    .unwrap();
    let calls = gh.calls();
    for call in &calls {
        assert!(!call.env.contains_key("GH_HOST") && !call.env.contains_key("GH_REPO"));
    }
    assert_eq!(
        calls[0].argv,
        [
            "issue",
            "create",
            "--repo",
            "github.com/owner/repo",
            "--title=-dash-title",
            "--body-file",
            "-"
        ]
    );
    assert_eq!(calls[0].stdin, b"first\nraw body");
    assert_eq!(
        calls[1].argv,
        [
            "issue",
            "edit",
            "73",
            "--repo",
            "github.com/owner/repo",
            "--body-file",
            "-"
        ]
    );
    assert_eq!(calls[1].stdin, b"edited\nraw body");
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn github_rest_fallback_fetches_creates_and_updates_against_loopback() {
    let mut sandbox = support::sandbox(
        "engine::issue::github_rest_fallback_fetches_creates_and_updates_against_loopback",
    );
    sandbox.redact("test-secret-github");
    sandbox.env_mut().set("GITHUB_TOKEN", "test-secret-github");
    let server = server(&sandbox).await;
    let response = serde_json::json!({"number":73,"title":"-dash-title","body":"rest raw"});
    for (verb, endpoint) in [
        ("POST", "/repos/owner/repo/issues"),
        ("GET", "/repos/owner/repo/issues/73"),
        ("PATCH", "/repos/owner/repo/issues/73"),
    ] {
        Mock::given(method(verb))
            .and(path(endpoint))
            .and(header("Authorization", "Bearer test-secret-github"))
            .respond_with(
                ResponseTemplate::new(if verb == "POST" { 201 } else { 200 })
                    .set_body_json(&response),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    let repo = RepoBuilder::new(&sandbox, "repo")
        .file("README.md", "fixture")
        .init();
    repo.git(&["remote", "add", "origin", "git@github.com:owner/repo.git"]);
    let gh = sandbox.install_fake(support::fake_cli_exe(), "gh");
    gh.on(&["issue"])
        .stderr("run gh auth login")
        .exit(4)
        .read_stdin();
    let provider = github(&sandbox, gh.exe().into(), &server.uri());
    let root = repo.path().to_owned();
    tokio::task::spawn_blocking(move || {
        let issue = provider
            .create_issue("-dash-title", "rest raw", &root)
            .unwrap();
        assert_eq!(issue.source_id, "https://github.com/owner/repo/issues/73");
        let fetched = provider.fetch_issue("owner/repo#73", &root).unwrap();
        assert_eq!(fetched.id, "73");
        assert_eq!(
            provider.update_issue(&issue, "rest raw").unwrap().body,
            "rest raw"
        );
    })
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&requests[0].body).unwrap(),
        serde_json::json!({"title":"-dash-title","body":"rest raw"})
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&requests[2].body).unwrap(),
        serde_json::json!({"body":"rest raw"})
    );
    server.verify().await;
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn github_uncertain_cli_create_never_falls_back() {
    let mut sandbox =
        support::sandbox("engine::issue::github_uncertain_cli_create_never_falls_back");
    sandbox.env_mut().set("GITHUB_TOKEN", "test-secret-github");
    sandbox.redact("test-secret-github");
    let server = server(&sandbox).await;
    let repo = RepoBuilder::new(&sandbox, "repo")
        .file("README.md", "fixture")
        .init();
    repo.git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/owner/repo.git",
    ]);
    let gh = sandbox.install_fake(support::fake_cli_exe(), "gh");
    gh.on(&["issue", "create"])
        .read_stdin()
        .stderr("connection lost after upload")
        .exit(1);
    let provider = github(&sandbox, gh.exe().into(), &server.uri());
    let root = repo.path().to_owned();
    tokio::task::spawn_blocking(move || {
        assert!(matches!(
            provider.create_issue("title", "body", &root),
            Err(IssueSourceError::CreateOutcomeUnknown { .. })
        ));
    })
    .await
    .unwrap();
    assert_eq!(gh.calls().len(), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn github_classified_cli_create_failure_never_creates_over_rest() {
    let mut sandbox = support::sandbox(
        "engine::issue::github_classified_cli_create_failure_never_creates_over_rest",
    );
    sandbox.env_mut().set("GITHUB_TOKEN", "test-secret-github");
    sandbox.redact("test-secret-github");
    let server = server(&sandbox).await;
    let repo = RepoBuilder::new(&sandbox, "repo")
        .file("README.md", "fixture")
        .init();
    repo.git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/owner/repo.git",
    ]);
    let gh = sandbox.install_fake(support::fake_cli_exe(), "gh");
    // gh may have created the issue before a later step failed with this.
    gh.on(&["issue", "create"])
        .read_stdin()
        .stderr("HTTP 403: permission denied adding labels")
        .exit(1);
    let provider = github(&sandbox, gh.exe().into(), &server.uri());
    let root = repo.path().to_owned();
    tokio::task::spawn_blocking(move || {
        assert!(matches!(
            provider.create_issue("title", "body", &root),
            Err(IssueSourceError::Forbidden { .. })
        ));
    })
    .await
    .unwrap();
    assert_eq!(gh.calls().len(), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn github_missing_auth_and_write_permission_are_distinct() {
    let sandbox =
        support::sandbox("engine::issue::github_missing_auth_and_write_permission_are_distinct");
    let server = server(&sandbox).await;
    let gh = sandbox.install_fake(support::fake_cli_exe(), "gh");
    gh.on(&["issue", "view"]).stderr("gh auth login").exit(4);
    gh.on(&["issue", "edit"])
        .read_stdin()
        .stderr("HTTP 403: permission denied")
        .exit(1);
    let provider = github(&sandbox, gh.exe().into(), &server.uri());
    tokio::task::spawn_blocking(move || {
        assert!(matches!(provider.fetch_issue("owner/repo#73",Path::new("")), Err(IssueSourceError::Unauthorized { hint, .. }) if hint.contains("gh auth login")));
        let issue = Issue { source_id:"https://github.com/owner/repo/issues/73".into(), id:"73".into(), number:Some(73),title:"title".into(),body:"body".into(),provider:"github".into(), linear:None };
        assert!(matches!(provider.update_issue(&issue,"new"), Err(IssueSourceError::Forbidden { .. })));
    }).await.unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn github_cli_timeout_has_a_typed_operation_and_reaps_the_child() {
    let sandbox = support::sandbox(
        "engine::issue::github_cli_timeout_has_a_typed_operation_and_reaps_the_child",
    );
    let server = server(&sandbox).await;
    let gh = sandbox.install_fake(support::fake_cli_exe(), "gh");
    gh.on(&["issue", "view"]).hold_until_released();
    let provider = github(&sandbox, gh.exe().into(), &server.uri());
    tokio::task::spawn_blocking(move || {
        assert!(matches!(
            provider.fetch_issue("owner/repo#73", Path::new("")),
            Err(IssueSourceError::Timeout {
                operation: IssueOperation::Fetch,
                ..
            })
        ));
    })
    .await
    .unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(server);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn github_create_timeout_is_unknown_and_never_retried() {
    let mut sandbox =
        support::sandbox("engine::issue::github_create_timeout_is_unknown_and_never_retried");
    sandbox.env_mut().set("GITHUB_TOKEN", "test-secret-github");
    sandbox.redact("test-secret-github");
    let server = server(&sandbox).await;
    let repo = RepoBuilder::new(&sandbox, "repo")
        .file("README.md", "fixture")
        .init();
    repo.git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/owner/repo.git",
    ]);
    let gh = sandbox.install_fake(support::fake_cli_exe(), "gh");
    gh.on(&["issue", "create"])
        .read_stdin()
        .hold_until_released();
    let provider = github(&sandbox, gh.exe().into(), &server.uri());
    let root = repo.path().to_owned();
    tokio::task::spawn_blocking(move || {
        assert!(matches!(
            provider.create_issue("title", "body", &root),
            Err(IssueSourceError::CreateOutcomeUnknown { .. })
        ));
    })
    .await
    .unwrap();
    assert_eq!(gh.calls().len(), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(server);
    sandbox.finish();
}

// ── Linear ──────────────────────────────────────────────────────────────────

mod linear_fixtures {
    pub use crate::support::linear::*;
}
use awman::data::issue::LinearCreationScope;
use awman::engine::issue::LinearIssueSource;
use linear_fixtures::{
    LinearFake, Reply, API_KEY, IDENTIFIER, ISSUE_ID, OTHER_TEAM_ID, TEAM_ID, WORKSPACE_ID,
};
use std::time::Duration;

fn linear_env(sandbox: &mut TestSandbox, key: Option<&str>) -> EnvSnapshot {
    sandbox.redact(API_KEY);
    if let Some(key) = key {
        sandbox.env_mut().set("LINEAR_API_KEY", key);
    }
    private_env(sandbox)
}
fn linear(env: &EnvSnapshot, fake: &LinearFake, team: Option<&str>) -> LinearIssueSource {
    LinearIssueSource::with_endpoint(env, team.map(str::to_owned), fake.uri().parse().unwrap())
        .unwrap()
}
fn linear_source_id() -> String {
    format!("linear:{WORKSPACE_ID}:{ISSUE_ID}")
}
/// The key never appears in any rendering of `error`.
fn no_secret(error: &IssueSourceError) {
    let text = format!("{error} {error:?}");
    assert!(!text.contains(API_KEY), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_fetch_aliases_send_variables_and_map_raw_markdown() {
    let mut sandbox =
        support::sandbox("engine::issue::linear_fetch_aliases_send_variables_and_map_raw_markdown");
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = LinearFake::start(&sandbox).await;
    let markdown = "## Ziel ✅\n\n- [ ] `code` and [link](https://example.com)\n\n```rust\nfn main() {}\n```\n";
    fake.edit(ISSUE_ID, |issue| issue.description = Some(markdown.into()));
    let fake = Arc::new(fake);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        let fake = shared;
        let provider = linear(&env, &fake, None);
        let inputs = [
            IDENTIFIER.to_string(),
            ISSUE_ID.to_string(),
            format!("acme/{IDENTIFIER}"),
            linear_source_id(),
        ];
        for input in &inputs {
            let issue = provider.fetch_issue(input, Path::new("")).unwrap();
            assert_eq!(issue.source_id, linear_source_id(), "{input}");
            assert_eq!(issue.id, ISSUE_ID);
            assert_eq!(issue.number, None);
            assert_eq!(issue.provider, "linear");
            assert_eq!(issue.title, "Fix the widget");
            assert_eq!(issue.body, markdown);
            let meta = issue.linear.as_ref().unwrap();
            assert_eq!(meta.identifier, IDENTIFIER);
            assert_eq!(meta.workspace_id, WORKSPACE_ID);
            assert_eq!(meta.workspace_slug, "acme");
            assert_eq!(meta.team_id, TEAM_ID);
            assert_eq!(meta.team_key, "ENG");
            assert_eq!(meta.url, "https://linear.app/acme/issue/ENG-123/some-title");
            assert_eq!(issue.display_identifier(), Some(IDENTIFIER));
            assert_eq!(provider.issue_identifier(&issue), IDENTIFIER);
            assert_eq!(provider.title_slug(&issue), "linear");
            assert!(!format!("{issue:?}").contains(API_KEY));
        }
        let requests = fake.requests();
        let sent: Vec<_> = requests
            .iter()
            .map(|r| r.variables["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(sent, [IDENTIFIER, ISSUE_ID, IDENTIFIER, ISSUE_ID]);
        for request in &requests {
            assert_eq!(request.operation, "AwmanIssue");
            // Exact header: the personal key, no `Bearer` scheme.
            assert_eq!(request.authorization.as_deref(), Some(API_KEY));
            // Values travel only as variables, never in the document.
            assert!(!request.query.contains(IDENTIFIER) && !request.query.contains(ISSUE_ID));
            assert_eq!(request.variables.as_object().unwrap().len(), 1);
        }
        // A null description is an empty body.
        fake.edit(ISSUE_ID, |issue| issue.description = None);
        assert_eq!(
            provider
                .fetch_issue(IDENTIFIER, Path::new(""))
                .unwrap()
                .body,
            ""
        );
    })
    .await
    .unwrap();
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_workspace_mismatch_and_bad_inputs_never_yield_an_issue() {
    let mut sandbox = support::sandbox(
        "engine::issue::linear_workspace_mismatch_and_bad_inputs_never_yield_an_issue",
    );
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        let provider = linear(&env, &shared, None);
        for input in [
            format!("other/{IDENTIFIER}"),
            format!("linear:0b1e2c3d-0000-4000-8000-00000000ffff:{ISSUE_ID}"),
        ] {
            let error = provider.fetch_issue(&input, Path::new("")).unwrap_err();
            assert!(
                matches!(&error, IssueSourceError::InvalidRef { hint, .. } if hint.contains("different Linear workspace")),
                "{error}"
            );
        }
        let before = shared.requests().len();
        for input in ["42", "", "ENG-0", "acme/42", "Bad Slug/ENG-1", "https://linear.app/acme/issue/ENG-1", "linear:ENG-1"] {
            assert!(
                matches!(
                    provider.fetch_issue(input, Path::new("")),
                    Err(IssueSourceError::InvalidRef { .. })
                ),
                "{input}"
            );
        }
        assert_eq!(shared.requests().len(), before, "invalid inputs send nothing");
        // A missing issue (Linear: "Entity not found" input error) is NotFound.
        assert!(matches!(
            provider.fetch_issue("ENG-999", Path::new("")),
            Err(IssueSourceError::NotFound { .. })
        ));
        // A null `issue` without errors is NotFound too.
        shared.script(
            "AwmanIssue",
            Reply::Json(200, serde_json::json!({"data": {"organization": {"id": WORKSPACE_ID, "urlKey": "acme", "name": "Acme"}, "issue": null}})),
        );
        assert!(matches!(
            provider.fetch_issue(IDENTIFIER, Path::new("")),
            Err(IssueSourceError::NotFound { .. })
        ));
    })
    .await
    .unwrap();
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_rename_team_move_and_hostile_urls_keep_identity() {
    let mut sandbox =
        support::sandbox("engine::issue::linear_rename_team_move_and_hostile_urls_keep_identity");
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        let provider = linear(&env, &shared, None);
        let before = provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap();
        shared.edit(ISSUE_ID, |issue| issue.title = "Renamed".into());
        shared.move_team(ISSUE_ID, "OPS-7");
        let after = provider
            .fetch_issue(&before.source_id, Path::new(""))
            .unwrap();
        assert_eq!(after.source_id, before.source_id);
        assert_eq!(after.title, "Renamed");
        let meta = after.linear.as_ref().unwrap();
        assert_eq!(meta.identifier, "OPS-7");
        assert_eq!(meta.team_id, OTHER_TEAM_ID);
        // The old identifier still resolves to the same issue.
        assert_eq!(
            provider
                .fetch_issue(IDENTIFIER, Path::new(""))
                .unwrap()
                .source_id,
            before.source_id
        );
        // Returned URLs are display data: anything but this issue's
        // linear.app URL is replaced by one built from validated parts.
        for hostile in [
            "https://linear.app.evil.example/acme/issue/OPS-7",
            "https://evil.example/steal?k=1",
            "http://linear.app/acme/issue/OPS-7",
            "https://user:pw@linear.app/acme/issue/OPS-7",
            "https://linear.app/other/issue/OPS-7",
            "https://linear.app/acme/issue/OPS-8",
            "javascript:alert(1)",
        ] {
            shared.edit(ISSUE_ID, |issue| issue.url = Some(hostile.into()));
            let issue = provider.fetch_issue(ISSUE_ID, Path::new("")).unwrap();
            assert_eq!(
                issue.linear.unwrap().url,
                "https://linear.app/acme/issue/OPS-7",
                "{hostile}"
            );
        }
        shared.edit(ISSUE_ID, |issue| {
            issue.url = Some("https://linear.app/acme/issue/OPS-7/slug?q=1#frag".into())
        });
        let issue = provider.fetch_issue(ISSUE_ID, Path::new("")).unwrap();
        assert_eq!(
            issue.display_source(),
            "https://linear.app/acme/issue/OPS-7/slug"
        );
        assert!(shared
            .requests()
            .iter()
            .all(|r| r.operation == "AwmanIssue"));
    })
    .await
    .unwrap();
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_creates_with_team_and_updates_only_the_description_by_uuid() {
    let mut sandbox = support::sandbox(
        "engine::issue::linear_creates_with_team_and_updates_only_the_description_by_uuid",
    );
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        // No creation team: refused before any request.
        let error = linear(&env, &shared, None)
            .create_issue("t", "b", Path::new(""))
            .unwrap_err();
        assert!(error.to_string().contains("teamId"), "{error}");
        assert!(shared.requests().is_empty());

        let provider = linear(&env, &shared, Some(&TEAM_ID.to_uppercase()));
        assert_eq!(
            provider.creation_scope().unwrap(),
            LinearCreationScope {
                workspace_id: WORKSPACE_ID.into(),
                workspace_slug: "acme".into(),
                workspace_name: "Acme".into(),
                team_id: TEAM_ID.into(),
                team_key: "ENG".into(),
                team_name: "Engineering".into(),
            }
        );
        let created = provider
            .create_issue("New — título", "# Body\n\nünïcode", Path::new(""))
            .unwrap();
        assert_eq!(created.title, "New — título");
        assert_eq!(created.body, "# Body\n\nünïcode");
        assert_eq!(created.number, None);
        let meta = created.linear.clone().unwrap();
        assert_eq!(meta.identifier, "ENG-201");
        assert_eq!(meta.team_id, TEAM_ID);
        assert_eq!(created.source_id, format!("linear:{WORKSPACE_ID}:{}", meta.issue_id));
        let requests = shared.requests();
        assert_eq!(
            shared.operations(),
            ["AwmanCreationScope", "AwmanCreationScope", "AwmanIssueCreate"],
            "the team is checked before the mutation"
        );
        assert_eq!(
            requests[2].variables,
            serde_json::json!({"input": {"teamId": TEAM_ID, "title": "New — título", "description": "# Body\n\nünïcode"}})
        );

        // Update: UUID id, description-only input, even after a team move.
        let issue = provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap();
        shared.move_team(ISSUE_ID, "OPS-7");
        let updated = provider.update_issue(&issue, "new **body** ✓").unwrap();
        assert_eq!(updated.body, "new **body** ✓");
        assert_eq!(updated.source_id, issue.source_id);
        assert_eq!(updated.linear.as_ref().unwrap().identifier, "OPS-7");
        let request = shared.requests().pop().unwrap();
        assert_eq!(request.operation, "AwmanIssueUpdate");
        assert_eq!(
            request.variables,
            serde_json::json!({"id": ISSUE_ID, "input": {"description": "new **body** ✓"}})
        );
        assert_eq!(request.authorization.as_deref(), Some(API_KEY));
        assert_eq!(
            shared.issue(ISSUE_ID).unwrap().description.as_deref(),
            Some("new **body** ✓")
        );

        // Identity checks refuse before any request.
        let count = shared.requests().len();
        let mut foreign = issue.clone();
        foreign.provider = "github".into();
        assert!(provider.update_issue(&foreign, "x").is_err());
        let mut tampered = issue.clone();
        tampered.source_id = format!("linear:{WORKSPACE_ID}:{OTHER_TEAM_ID}");
        assert!(provider.update_issue(&tampered, "x").is_err());
        // Oversized bodies are refused before any request.
        let big = "x".repeat(1024 * 1024 + 1);
        assert!(provider.update_issue(&issue, &big).is_err());
        assert!(provider.create_issue("t", &big, Path::new("")).is_err());
        assert_eq!(shared.requests().len(), count);

        // An unknown or inaccessible team is a typed error, before creation.
        let other = linear(&env, &shared, Some("0b1e2c3d-0000-4000-8000-00000000beef"));
        assert!(
            matches!(other.creation_scope(), Err(IssueSourceError::InvalidRef { hint, .. }) if hint.contains("teamId"))
        );
        assert!(matches!(
            other.create_issue("t", "b", Path::new("")),
            Err(IssueSourceError::InvalidRef { .. })
        ));
        shared.script(
            "AwmanCreationScope",
            Reply::Json(200, serde_json::json!({"data": null, "errors": [{"message": "x", "extensions": {"type": "forbidden", "code": "FORBIDDEN"}}]})),
        );
        assert!(matches!(
            provider.create_issue("t", "b", Path::new("")),
            Err(IssueSourceError::Forbidden { .. })
        ));
        assert_eq!(
            shared.operations().iter().filter(|o| *o == "AwmanIssueCreate").count(),
            1,
            "a refused preflight sends no mutation"
        );
        // Losing write access to the issue is Forbidden.
        shared.script(
            "AwmanIssueUpdate",
            Reply::Json(200, serde_json::json!({"data": null, "errors": [{"message": "x", "extensions": {"type": "forbidden"}}]})),
        );
        assert!(matches!(
            provider.update_issue(&issue, "y"),
            Err(IssueSourceError::Forbidden { .. })
        ));
    })
    .await
    .unwrap();
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_missing_and_revoked_keys_are_actionable_without_echoing_secrets() {
    let mut sandbox = support::sandbox(
        "engine::issue::linear_missing_and_revoked_keys_are_actionable_without_echoing_secrets",
    );
    let missing_env = linear_env(&mut sandbox, None);
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        let provider = linear(&missing_env, &shared, Some(TEAM_ID));
        for error in [
            provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap_err(),
            provider.create_issue("t", "b", Path::new("")).unwrap_err(),
            provider.creation_scope().unwrap_err(),
        ] {
            assert!(
                matches!(&error, IssueSourceError::Unauthorized { hint, .. } if hint.contains("LINEAR_API_KEY")),
                "{error}"
            );
        }
        assert!(shared.requests().is_empty(), "no request without a key");

        let provider = linear(&env, &shared, Some(TEAM_ID));
        // Linear reports a revoked key as a GraphQL authentication error
        // (HTTP 400) or as HTTP 401.
        shared.script(
            "*",
            Reply::Json(400, serde_json::json!({"errors": [{"message": format!("bad key {API_KEY}"), "extensions": {"type": "authentication error", "code": "AUTHENTICATION_ERROR"}}]})),
        );
        shared.script("*", Reply::Raw(401, format!("{{\"echo\":\"{API_KEY}\"}}")));
        for _ in 0..2 {
            let error = provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap_err();
            assert!(matches!(error, IssueSourceError::Unauthorized { .. }), "{error}");
            no_secret(&error);
        }
        assert!(!format!("{provider:?}").contains(API_KEY));
    })
    .await
    .unwrap();
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_graphql_failures_on_http_200_are_typed() {
    let mut sandbox =
        support::sandbox("engine::issue::linear_graphql_failures_on_http_200_are_typed");
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        use serde_json::json;
        let provider = linear(&env, &shared, Some(TEAM_ID));
        let issue = provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap();
        let org = json!({"id": WORKSPACE_ID, "urlKey": "acme", "name": "Acme"});
        let good = json!({"id": ISSUE_ID, "identifier": IDENTIFIER, "title": "t", "description": "d",
                          "url": null, "team": {"id": TEAM_ID, "key": "ENG", "name": "E"}});
        let other_error = json!([{"message": format!("leak {API_KEY} upstream text"), "extensions": {"code": "INTERNAL_ERROR"}}]);
        let fetch = |reply: Reply| {
            shared.script("AwmanIssue", reply);
            provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap_err()
        };
        let create = |reply: Reply| {
            shared.script("AwmanIssueCreate", reply);
            provider.create_issue("t", "b", Path::new("")).unwrap_err()
        };
        let update = |reply: Reply| {
            shared.script("AwmanIssueUpdate", reply);
            provider.update_issue(&issue, "b").unwrap_err()
        };
        let provider_error = |e: &IssueSourceError| matches!(e, IssueSourceError::ProviderError { .. });
        let unknown = |e: &IssueSourceError| matches!(e, IssueSourceError::CreateOutcomeUnknown { .. });

        // HTTP 200 with errors, with and without partial data.
        let e = fetch(Reply::Json(200, json!({"data": null, "errors": other_error})));
        assert!(provider_error(&e) && e.to_string().contains("INTERNAL_ERROR"), "{e}");
        no_secret(&e);
        assert!(!e.to_string().contains("upstream text"));
        let e = fetch(Reply::Json(200, json!({"data": {"organization": org, "issue": good}, "errors": other_error})));
        assert!(provider_error(&e), "partial data never yields an issue: {e}");
        // Malformed bodies and missing required fields.
        for reply in [
            Reply::Raw(200, "not json".into()),
            Reply::Raw(200, "{}".into()),
            Reply::Json(200, json!({"data": {"issue": good}})),
            Reply::Json(200, json!({"data": {"organization": org, "issue": {"id": "not-a-uuid", "identifier": IDENTIFIER, "title": "t", "team": {"id": TEAM_ID, "key": "ENG"}}}})),
            Reply::Json(200, json!({"data": {"organization": org, "issue": {"id": ISSUE_ID, "identifier": "nope", "title": "t", "team": {"id": TEAM_ID, "key": "ENG"}}}})),
            Reply::Json(200, json!({"data": {"organization": {"id": WORKSPACE_ID, "urlKey": "../x"}, "issue": good}})),
        ] {
            let e = fetch(reply);
            assert!(provider_error(&e), "{e}");
        }
        // A UUID fetch must return that UUID.
        shared.script("AwmanIssue", Reply::Json(200, json!({"data": {"organization": org, "issue": {
            "id": OTHER_TEAM_ID, "identifier": IDENTIFIER, "title": "t", "team": {"id": TEAM_ID, "key": "ENG"}}}})));
        assert!(provider.fetch_issue(ISSUE_ID, Path::new("")).is_err());
        // A 5xx on a read is a retryable provider error.
        assert!(provider_error(&fetch(Reply::Raw(502, String::new()))));

        // Create: definite failure vs. uncertain outcome.
        let e = create(Reply::Json(200, json!({"data": {"issueCreate": {"success": false, "issue": null}}})));
        assert!(provider_error(&e), "{e}");
        for reply in [
            Reply::Json(200, json!({"data": {"issueCreate": {"success": false, "issue": good}}})),
            Reply::Json(200, json!({"data": {"issueCreate": {"success": true, "issue": null}}})),
            Reply::Json(200, json!({"data": {"issueCreate": {"success": true, "issue": {"id": ISSUE_ID}}}})),
            Reply::Json(200, json!({"data": {"issueCreate": {"success": true, "issue": good}}, "errors": other_error})),
            Reply::Json(200, json!({"data": null, "errors": other_error})),
            Reply::Json(200, json!({"data": {}})),
            Reply::Raw(200, "{\"data\": {\"issueCreate\"".into()),
            Reply::Raw(503, String::new()),
            Reply::Raw(200, "x".repeat(2 * 1024 * 1024 + 1)),
        ] {
            let e = create(reply);
            assert!(unknown(&e), "{e}");
            no_secret(&e);
        }
        // A create GraphQL rejected outright (rate limit) was not performed.
        let e = create(Reply::Json(200, json!({"data": null, "errors": [{"message": "x", "extensions": {"code": "RATELIMITED"}}]})));
        assert!(matches!(e, IssueSourceError::RateLimited { .. }), "{e}");

        // Update: success false, wrong identity, not found.
        assert!(provider_error(&update(Reply::Json(200, json!({"data": {"issueUpdate": {"success": false, "issue": null}}})))));
        let mut moved = good.clone();
        moved["id"] = json!(OTHER_TEAM_ID);
        assert!(provider_error(&update(Reply::Json(200, json!({"data": {"issueUpdate": {"success": true, "issue": moved}}})))));
        assert!(matches!(
            update(Reply::Json(200, json!({"data": null, "errors": [{"message": "Entity not found: Issue", "extensions": {"type": "invalid input"}}]}))),
            IssueSourceError::NotFound { .. }
        ));
        // Oversized read responses are typed.
        assert!(matches!(
            fetch(Reply::Raw(200, "x".repeat(2 * 1024 * 1024 + 1))),
            IssueSourceError::ResponseTooLarge { .. }
        ));
        // Exactly one create mutation reached the fake per scripted case: no
        // automatic recreation after an uncertain outcome.
        let creates = shared.operations().iter().filter(|o| *o == "AwmanIssueCreate").count();
        assert_eq!(creates, 11);
    })
    .await
    .unwrap();
    drop(fake);
    sandbox.finish();
}

// Regressions for uncertain mutation envelopes and required nullable fields.
#[tokio::test(flavor = "multi_thread")]
async fn linear_malformed_mutations_never_claim_definite_noncreation() {
    let mut sandbox = support::sandbox(
        "engine::issue::linear_malformed_mutations_never_claim_definite_noncreation",
    );
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        use serde_json::{json, Value};
        let provider = linear(&env, &shared, Some(TEAM_ID));
        let mut cases = vec![
            json!({}),
            json!({"issue":null}),
            json!({"success":true}),
            json!({"success":false}),
        ];
        for success in [Value::Null, json!("true"), json!(1)] {
            cases.push(json!({"success":success,"issue":null}));
        }
        for payload in cases {
            shared.script(
                "AwmanIssueCreate",
                Reply::Json(200, json!({"data":{"issueCreate":payload}})),
            );
            let error = provider.create_issue("t", "b", Path::new("")).unwrap_err();
            assert!(
                matches!(error, IssueSourceError::CreateOutcomeUnknown { .. }),
                "{payload}: {error}"
            );
        }
        for status in [200, 400, 401, 403, 404, 422, 429] {
            shared.script(
                "AwmanIssueCreate",
                Reply::Json(
                    status,
                    json!({
                        "data":{"issueCreate":{"success":true,"issue":{"id":ISSUE_ID}}},
                        "errors":[{"extensions":{"code":"RATELIMITED"}}]
                    }),
                ),
            );
            assert!(
                matches!(
                    provider.create_issue("t", "b", Path::new("")),
                    Err(IssueSourceError::CreateOutcomeUnknown { .. })
                ),
                "HTTP {status}"
            );
        }
    })
    .await
    .unwrap();
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_description_is_required_but_nullable_on_every_operation() {
    let mut sandbox = support::sandbox(
        "engine::issue::linear_description_is_required_but_nullable_on_every_operation",
    );
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        use serde_json::{json, Value};
        let provider = linear(&env, &shared, Some(TEAM_ID));
        let existing = provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap();
        for description in [None, Some(Value::Null), Some(json!("")), Some(json!("Markdown 🦀")), Some(json!(42))] {
            let mut issue = json!({"id":ISSUE_ID,"identifier":IDENTIFIER,"title":"t","team":{"id":TEAM_ID,"key":"ENG"}});
            if let Some(value) = &description { issue["description"] = value.clone(); }
            for op in ["AwmanIssue", "AwmanIssueCreate", "AwmanIssueUpdate"] {
                let field = match op { "AwmanIssue" => "issue", "AwmanIssueCreate" => "issueCreate", _ => "issueUpdate" };
                let payload = if op == "AwmanIssue" { issue.clone() } else { json!({"success":true,"issue":issue}) };
                let mut data = json!({"organization":{"id":WORKSPACE_ID,"urlKey":"acme"}});
                data[field] = payload;
                shared.script(op, Reply::Json(200, json!({"data":data})));
                let result = match op {
                    "AwmanIssue" => provider.fetch_issue(IDENTIFIER, Path::new("")),
                    "AwmanIssueCreate" => provider.create_issue("t", "b", Path::new("")),
                    _ => provider.update_issue(&existing, "b"),
                };
                if let Some(value) = description.as_ref().filter(|v| v.is_null() || v.is_string()) {
                    assert_eq!(result.unwrap().body, value.as_str().unwrap_or_default());
                } else {
                    let error = result.unwrap_err();
                    if op == "AwmanIssueCreate" { assert!(matches!(error, IssueSourceError::CreateOutcomeUnknown { .. }), "{error}"); }
                    else { assert!(matches!(error, IssueSourceError::ProviderError { .. }), "{error}"); }
                }
            }
        }
    }).await.unwrap();
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_rate_limits_carry_a_bounded_retry_delay() {
    let mut sandbox =
        support::sandbox("engine::issue::linear_rate_limits_carry_a_bounded_retry_delay");
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        use serde_json::json;
        let provider = linear(&env, &shared, Some(TEAM_ID));
        let limited = json!({"errors": [{"message": "Rate limit exceeded", "extensions": {"type": "ratelimited", "code": "RATELIMITED"}}]});
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let delay = |reply: Reply| {
            shared.script("AwmanIssue", reply);
            match provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap_err() {
                IssueSourceError::RateLimited { retry_after, provider } => {
                    assert_eq!(provider, "linear");
                    retry_after
                }
                other => panic!("{other}"),
            }
        };
        let header = |name: &str, value: String| vec![(name.to_string(), value)];
        assert_eq!(
            delay(Reply::WithHeaders(429, header("Retry-After", "7".into()), limited.clone())),
            Some(Duration::from_secs(7))
        );
        // Bounded: a huge or zero Retry-After is clamped.
        assert_eq!(
            delay(Reply::WithHeaders(429, header("Retry-After", "999999".into()), limited.clone())),
            Some(Duration::from_secs(3600))
        );
        assert_eq!(
            delay(Reply::WithHeaders(429, header("Retry-After", "0".into()), limited.clone())),
            Some(Duration::from_secs(1))
        );
        assert_eq!(delay(Reply::Json(429, limited.clone())), None);
        // GraphQL RATELIMITED on HTTP 200 or 400 with an epoch-ms reset header.
        for status in [200, 400] {
            let reset = (now_ms + 30_000).to_string();
            let got = delay(Reply::WithHeaders(
                status,
                header("X-RateLimit-Requests-Reset", reset),
                limited.clone(),
            ))
            .unwrap();
            assert!(got > Duration::from_secs(20) && got <= Duration::from_secs(30), "{got:?}");
        }
        // A rate-limited update is typed the same way.
        let issue = provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap();
        shared.script("AwmanIssueUpdate", Reply::WithHeaders(429, header("Retry-After", "5".into()), limited));
        assert!(matches!(
            provider.update_issue(&issue, "b"),
            Err(IssueSourceError::RateLimited { retry_after: Some(d), .. }) if d == Duration::from_secs(5)
        ));
    })
    .await
    .unwrap();
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_redirects_are_refused_and_the_target_receives_nothing() {
    let mut sandbox = support::sandbox(
        "engine::issue::linear_redirects_are_refused_and_the_target_receives_nothing",
    );
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    let other = server(&sandbox).await;
    let target = format!("{}/graphql", other.uri());
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        let provider = linear(&env, &shared, Some(TEAM_ID));
        shared.script("AwmanIssue", Reply::Redirect(target.clone()));
        let error = provider.fetch_issue(IDENTIFIER, Path::new("")).unwrap_err();
        assert!(
            matches!(error, IssueSourceError::ProviderError { .. }),
            "{error}"
        );
        shared.script("AwmanIssueCreate", Reply::Redirect(target));
        assert!(matches!(
            provider.create_issue("t", "b", Path::new("")),
            Err(IssueSourceError::CreateOutcomeUnknown { .. })
        ));
    })
    .await
    .unwrap();
    assert!(other.received_requests().await.unwrap().is_empty());
    drop(other);
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_timeouts_are_typed_and_an_uncertain_create_is_unknown() {
    let mut sandbox = support::sandbox(
        "engine::issue::linear_timeouts_are_typed_and_an_uncertain_create_is_unknown",
    );
    let env = linear_env(&mut sandbox, Some(API_KEY));
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    // Both requests outlive the shared 15 s request timeout; they run
    // concurrently so the test stays within its deadline.
    fake.script("AwmanIssue", Reply::Delayed(Duration::from_secs(17)));
    fake.script("AwmanIssueCreate", Reply::Delayed(Duration::from_secs(17)));
    let (a, b) = (fake.clone(), fake.clone());
    let (env_a, env_b) = (env.clone(), env);
    let fetch = tokio::task::spawn_blocking(move || {
        linear(&env_a, &a, None).fetch_issue(IDENTIFIER, Path::new(""))
    });
    let create = tokio::task::spawn_blocking(move || {
        linear(&env_b, &b, Some(TEAM_ID)).create_issue("t", "b", Path::new(""))
    });
    assert!(matches!(
        fetch.await.unwrap(),
        Err(IssueSourceError::Timeout {
            operation: IssueOperation::Fetch,
            ..
        })
    ));
    assert!(matches!(
        create.await.unwrap(),
        Err(IssueSourceError::CreateOutcomeUnknown { .. })
    ));
    assert_eq!(
        fake.operations()
            .iter()
            .filter(|o| *o == "AwmanIssueCreate")
            .count(),
        1,
        "an uncertain create is never retried"
    );
    drop(fake);
    sandbox.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_endpoint_is_fixed_and_the_test_seam_is_loopback_only() {
    let mut sandbox = support::sandbox(
        "engine::issue::linear_endpoint_is_fixed_and_the_test_seam_is_loopback_only",
    );
    let fake = Arc::new(LinearFake::start(&sandbox).await);
    sandbox
        .env_mut()
        .set("AWMAN_TEST_LINEAR_API_URL", "http://linear.example/graphql");
    let public_override = linear_env(&mut sandbox, Some(API_KEY));
    fake.configure(&mut sandbox);
    let loopback_override = private_env(&sandbox);
    let shared = fake.clone();
    tokio::task::spawn_blocking(move || {
        let env = &loopback_override;
        for endpoint in [
            "http://linear.example/graphql",
            "http://user:pw@127.0.0.1:9/graphql",
        ] {
            assert!(
                LinearIssueSource::with_endpoint(env, None, endpoint.parse().unwrap()).is_err()
            );
        }
        let query = format!("{}?x=1", shared.uri());
        assert!(LinearIssueSource::with_endpoint(env, None, query.parse().unwrap()).is_err());
        // Under test isolation the fixed public endpoint is refused.
        assert!(matches!(
            LinearIssueSource::with_endpoint(
                env,
                None,
                awman::engine::issue::LINEAR_API_URL.parse().unwrap()
            ),
            Err(IssueSourceError::Network { .. })
        ));
        // A non-loopback override is ignored: the fixed endpoint is kept, and
        // test isolation refuses it without any request.
        let error = LinearIssueSource::new(&public_override, None)
            .fetch_issue(IDENTIFIER, Path::new(""))
            .unwrap_err();
        assert!(matches!(error, IssueSourceError::Network { .. }), "{error}");
        assert!(shared.requests().is_empty());
        // The loopback override reaches the fake.
        let issue = LinearIssueSource::new(env, None)
            .fetch_issue(IDENTIFIER, Path::new(""))
            .unwrap();
        assert_eq!(issue.source_id, linear_source_id());
    })
    .await
    .unwrap();
    drop(fake);
    sandbox.finish();
}

struct LinearSpy(std::sync::Mutex<Vec<String>>);
impl IssueSource for LinearSpy {
    fn provider_name(&self) -> &str {
        "Linear"
    }
    fn provider_prefix(&self) -> &str {
        "lin"
    }
    fn issue_identifier(&self, issue: &Issue) -> String {
        issue.id.clone()
    }
    fn fetch_issue(&self, input: &str, _: &Path) -> Result<Issue, IssueSourceError> {
        self.0.lock().unwrap().push(input.into());
        Err(IssueSourceError::NotFound {
            provider: "linear".into(),
            source_id: input.into(),
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn linear_router_routes_explicit_references_independently_of_http_providers() {
    let sandbox = support::sandbox(
        "engine::issue::linear_router_routes_explicit_references_independently_of_http_providers",
    );
    let env = private_env(&sandbox);
    // An invalid HTTP provider definition must not affect Linear routing.
    let providers = BTreeMap::from([(
        "bad".into(),
        provider_config("https://b.example/x/%2e%2e/items"),
    )]);
    let router =
        IssueSourceRouter::new(Arc::new(GitEngine::with_env(env.clone())), &env, &providers)
            .unwrap();
    let route = |text: &str| router.route(&WorkItemRef::parse(text).unwrap());
    assert_eq!(route("linear:eng-123").unwrap().provider, "linear");
    assert!(router.linear_creation_scope().is_err(), "no key, no team");
    let spy = Arc::new(LinearSpy(Default::default()));
    let scope = LinearCreationScope {
        workspace_id: WORKSPACE_ID.into(),
        workspace_slug: "acme".into(),
        workspace_name: "Acme".into(),
        team_id: TEAM_ID.into(),
        team_key: "ENG".into(),
        team_name: "Engineering".into(),
    };
    let router = router
        .with_linear_source(spy.clone(), Some(scope.clone()))
        .with_linear_team(Some(TEAM_ID.into()));
    for text in [
        "linear:eng-123",
        &format!("LINEAR:{}", ISSUE_ID.to_uppercase()),
        "https://linear.app/Acme/issue/eng-123/a-title?x=1#y",
    ] {
        let routed = router.route(&WorkItemRef::parse(text).unwrap()).unwrap();
        assert_eq!(routed.provider, "linear");
        let _ = router.fetch_issue(&WorkItemRef::parse(text).unwrap(), Path::new(""));
    }
    assert_eq!(
        *spy.0.lock().unwrap(),
        [
            "ENG-123".to_string(),
            ISSUE_ID.to_string(),
            "acme/ENG-123".to_string()
        ]
    );
    assert_eq!(router.linear_creation_scope().unwrap(), scope);
    let router = router.with_linear_source(spy, None);
    assert!(router.linear_creation_scope().is_err());
    sandbox.finish();
}
