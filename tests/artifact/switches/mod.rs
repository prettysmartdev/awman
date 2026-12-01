use crate::support;
const OPT_INS: &[&str] = &[
    "AWMAN_TEST_DOCKER",
    "AWMAN_TEST_APPLE_CONTAINER",
    "AWMAN_TEST_SBX",
    "AWMAN_TEST_BUILTIN",
];
fn observe(
    s: &awman_test_support::TestSandbox,
    a: &awman_test_support::capability::ReleaseArtifact,
    isolation: &str,
    opt: Option<&str>,
) -> awman_test_support::process::Output {
    let mut command = support::run_artifact(s, a)
        .env("AWMAN_TEST_ISOLATION", isolation)
        .args(["agents", "list", "--json"]);
    for switch in OPT_INS {
        command = command.env_remove(switch);
    }
    if let Some(switch) = opt {
        command = command.env(switch, "1");
    }
    command.run()
}
/// Guards: shipped switches never widen the non-isolated release's host access.
#[test]
fn runtime_opt_ins_have_no_effect_without_isolation() {
    let mut s = support::sandbox("switches::runtime_opt_ins_have_no_effect_without_isolation");
    let a = support::artifact(&mut s);
    // All observations use a private HOME, repo and network namespace even when
    // the release's own isolation switch is off. No real runtime is installed.
    let bin = s.bin().to_path_buf();
    s.env_mut().set("PATH", bin);
    let baseline = observe(&s, &a, "0", None);
    for switch in OPT_INS {
        let out = observe(&s, &a, "0", Some(switch));
        assert_eq!(out.exit, baseline.exit, "{switch}: {out:?}");
        assert_eq!(out.stdout, baseline.stdout, "{switch}");
        assert_eq!(out.stderr, baseline.stderr, "{switch}");
    }
    support::no_helpers(&s);
}
#[test]
fn test_isolation_only_reduces_access() {
    let mut s = support::sandbox("switches::test_isolation_only_reduces_access");
    let a = support::artifact(&mut s);
    // Listing agents queries the selected host runtime directly. Use Apple
    // Containers on macOS and Docker elsewhere; no Docker service is needed
    // on the release Mac. The installed fake records attempts.
    let fake_exe = support::fake_cli_exe();
    s.register_exe("fake-cli", fake_exe);
    let (runtime, cli) = if cfg!(target_os = "macos") {
        ("apple", "container")
    } else {
        ("docker", "docker")
    };
    std::fs::write(
        s.awman_home().join("config.json"),
        serde_json::to_vec(&serde_json::json!({"runtime":{"kind":runtime}})).unwrap(),
    )
    .unwrap();
    let fake = s.install_fake(fake_exe, cli);
    fake.on(&[]).stdout("[]\n");
    let observe_list = |isolated: &str, opt: Option<&str>| {
        let mut cmd = support::run_artifact(&s, &a)
            .env("AWMAN_TEST_ISOLATION", isolated)
            .args(["agents", "list", "--json"]);
        for name in OPT_INS {
            cmd = cmd.env_remove(name);
        }
        if let Some(name) = opt {
            cmd = cmd.env(name, "1");
        }
        cmd.run()
    };
    let before = fake.calls().len();
    let isolated = observe_list("1", None);
    assert_eq!(
        fake.calls().len(),
        before,
        "isolated release reached the host {cli} CLI: {isolated:?}"
    );
    let normal = observe_list("0", None);
    let normal_calls = fake.calls().len() - before;
    assert!(
        normal_calls > 0,
        "positive control never reached the instrumented {cli} runtime: stdout={} stderr={}",
        normal.stdout_text(),
        normal.stderr_text()
    );
    for switch in OPT_INS {
        let start = fake.calls().len();
        let _ = observe_list("1", Some(switch));
        let added = fake.calls().len() - start;
        assert!(
            added <= normal_calls,
            "{switch} added host calls beyond normal execution"
        );
    }
    support::no_helpers(&s);
}
/// Fault-injection hooks must not remain reachable in the distributed executable.
#[test]
fn release_has_no_countdown_fault_injection_hooks() {
    let mut s = support::sandbox("switches::release_has_no_countdown_fault_injection_hooks");
    let a = support::artifact(&mut s);
    let bytes = std::fs::read(&a.exe).unwrap();
    for hook in [
        "AWMAN_TEST_YOLO_COUNTDOWN_MS",
        "AWMAN_TEST_AGENT_DONE_COUNTDOWN_MS",
    ] {
        assert!(!bytes.windows(hook.len()).any(|window| window == hook.as_bytes()), "release-reachable fault injection hook remains: {hook}; owner layer0/engine must remove it");
    }
}

// This protocol fixture has no dependency on awman's library. The proof below
// observes only the exact candidate executable and its network requests.
#[allow(dead_code)]
#[path = "../../component/support/linear.rs"]
mod linear;

#[tokio::test(flavor = "multi_thread")]
async fn linear_endpoint_override_is_isolated_and_loopback_only() {
    use awman_test_support::fixtures::RepoBuilder;
    let mut s =
        support::sandbox("switches::linear_endpoint_override_is_isolated_and_loopback_only");
    let a = support::artifact(&mut s);
    let api = linear::LinearFake::start(&s).await;
    api.configure(&mut s);
    let repo = RepoBuilder::new(&s, "repo")
        .file("README.md", "private fixture")
        .init();
    let args = [
        "edit",
        "spec",
        "linear:ENG-123",
        "--headless",
        "--prompt",
        "Verify",
        "--json",
    ];

    // A failing private proxy observes the fixed HTTPS destination without
    // contacting it. An erroneously honored override bypasses that proxy and
    // reaches api instead; its scripted 401 prevents any agent launch.
    api.script(
        "AwmanIssue",
        linear::Reply::Json(401, serde_json::json!({})),
    );
    let listener = s.ports().tcp_listener();
    listener.set_nonblocking(true).unwrap();
    let proxy_url = format!("http://{}", listener.local_addr().unwrap());
    let proxy = tokio::task::spawn_blocking(move || {
        use std::io::{BufRead, Write};
        use std::time::Duration;
        let (mut stream, _) = awman_test_support::wait_for(
            "fixed-endpoint proxy connection",
            Duration::from_secs(10),
            || listener.accept().ok(),
        );
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = String::new();
        std::io::BufReader::new(&mut stream)
            .read_line(&mut request)
            .unwrap();
        stream
            .write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        request
    });
    let out = s
        .command(&a.exe)
        .current_dir(repo.path())
        .env("AWMAN_TEST_ISOLATION", "0")
        .env("AWMAN_TEST_LINEAR_API_URL", api.uri())
        .env("HTTPS_PROXY", &proxy_url)
        .env("https_proxy", &proxy_url)
        .env("HTTP_PROXY", &proxy_url)
        .env("http_proxy", &proxy_url)
        .env("ALL_PROXY", &proxy_url)
        .env("all_proxy", &proxy_url)
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .args(args)
        .run();
    assert!(!out.exit.success(), "{out:?}");
    assert!(
        api.requests().is_empty(),
        "non-isolated executable honored the override"
    );
    assert_eq!(
        proxy.await.unwrap(),
        "CONNECT api.linear.app:443 HTTP/1.1\r\n"
    );
    for endpoint in [
        "http://example.com/graphql".to_string(),
        "https://example.com/graphql".to_string(),
        api.uri().replace("http://", "http://user:password@"),
        format!("{}?token=secret", api.uri()),
        format!("{}#secret", api.uri()),
    ] {
        let out = support::run_artifact(&s, &a)
            .current_dir(repo.path())
            .env("AWMAN_TEST_ISOLATION", "1")
            .env("AWMAN_TEST_LINEAR_API_URL", &endpoint)
            .args(args)
            .run();
        assert!(!out.exit.success(), "{out:?}");
        assert!(
            format!("{}{}", out.stdout_text(), out.stderr_text())
                .contains("destination disabled under test isolation"),
            "{out:?}"
        );
        assert!(
            api.requests().is_empty(),
            "rejected override sent credentials: {endpoint}"
        );
    }
    // The sole online leg uses product isolation (public destinations refused)
    // and a sandbox-owned literal loopback listener. No host agent can launch.
    let _out = s
        .command(&a.exe)
        .current_dir(repo.path())
        .env("AWMAN_TEST_ISOLATION", "1")
        .env("AWMAN_TEST_LINEAR_API_URL", api.uri())
        .args(args)
        .run();
    let requests = api.requests();
    assert_eq!(
        requests.len(),
        1,
        "positive control must fetch through the fake"
    );
    assert_eq!(requests[0].operation, "AwmanIssue");
    assert_eq!(requests[0].authorization.as_deref(), Some(linear::API_KEY));
    drop(api);
    support::no_helpers(&s);
}
