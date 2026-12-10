use crate::support;

/// Validate the native session fixture before a release reaches real hosts.
/// Reading config needs neither a guest fixture nor a running runtime.
#[test]
fn native_session_fixture_configuration_is_valid() {
    let mut s = support::sandbox("entrypoints::native_session_fixture_configuration_is_valid");
    let a = support::artifact(&mut s);
    let archive = s.root().join("unused-image.tar");
    std::fs::write(&archive, []).unwrap();
    let repo = support::session::prepare(&s, &archive, "claude", "#!/bin/sh\nexit 0\n");
    for runtime in ["builtin", "docker", "apple"] {
        if runtime != "builtin" {
            support::runtime_smoke::configure(
                &s,
                &repo,
                &s.root().join("synthetic-agent"),
                runtime,
            );
        }
        let out = support::run_artifact(&s, &a)
            .current_dir(&repo)
            // Inspect every fixture on all shipping platforms. Docker's
            // config command needs no service; builtin/Apple require a host.
            .args([
                "--set",
                "runtime.kind=docker",
                "config",
                "get",
                "agents.auth.refresh.enabled",
                "--json",
            ])
            .run();
        out.assert_success();
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["effective_value"], "false", "{runtime}: {value}");
        assert_eq!(value["global_value"], "false", "{runtime}: {value}");
        assert!(value["repo_value"].is_null(), "{runtime}: {value}");
    }
    support::no_helpers(&s);
}

/// Prove shipping bytes reach SBX agent admission without a debug/test switch.
/// Cursor is refused before CLI access, so no SBX service or provider is needed.
#[test]
fn sbx_release_is_enabled_on_qualified_hosts_without_test_isolation() {
    use awman_test_support::fixtures::{ConfigTree, RepoBuilder};
    let mut s = support::sandbox(
        "entrypoints::sbx_release_is_enabled_on_qualified_hosts_without_test_isolation",
    );
    let a = support::artifact(&mut s);
    ConfigTree::new()
        .global(serde_json::json!({
            "runtime":{"kind":"sbx"},
            "agents":{"auth":{"refresh":{"enabled":false}}}
        }))
        .write(&s, None);
    let repo = RepoBuilder::new(&s, "workspace")
        .file("README.md", "SBX admission\n")
        .init();
    let out = support::run_artifact(&s, &a)
        .current_dir(repo.path())
        .env("AWMAN_TEST_ISOLATION", "0")
        .args(["ready", "--agent", "cursor", "--prepare-only"])
        .run();
    assert!(!out.exit.success());
    let text = format!("{}{}", out.stdout_text(), out.stderr_text());
    assert!(!text.contains("runtime.kind=sbx is disabled"), "{text}");
    if cfg!(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )) {
        assert!(
            text.contains("per-execution state and credential isolation"),
            "shipping runtime did not reach SBX agent admission: {text}"
        );
    } else {
        assert!(text.contains("not supported on platform"), "{text}");
    }
    support::no_helpers(&s);
}
#[test]
fn version_and_provider_info_work_without_path_or_network() {
    let mut s =
        support::sandbox("entrypoints::version_and_provider_info_work_without_path_or_network");
    let a = support::artifact(&mut s);
    let out = support::run_artifact(&s, &a)
        .arg("--version")
        .env("PATH", "")
        .run();
    out.assert_success();
    assert!(out.stdout_text().starts_with("awman "), "{out:?}");
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        let refused = support::run_artifact(&s, &a)
            .arg("__awman-builtin-info")
            .run();
        assert_eq!(refused.exit, awman_test_support::Exit::Code(70));
    }
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    {
        let info = support::info(&s, &a);
        assert_eq!(info["host_helpers"], false);
        assert_eq!(info["embedded_kernel"], true);
        assert_eq!(info["embedded_guest_agent"], true);
        assert_eq!(info["target_os"], std::env::consts::OS);
        assert_eq!(info["target_arch"], std::env::consts::ARCH);
        let manifest: toml::Value = toml::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../third_party/msb-payloads/manifest.toml"
        )))
        .unwrap();
        let target = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
            ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
            ("macos", "aarch64") => "aarch64-apple-darwin",
            platform => panic!("unsupported builtin artifact target: {platform:?}"),
        };
        assert_eq!(
            info["kernel_sha256"].as_str(),
            manifest["targets"][target]["kernel_sha256"].as_str(),
            "candidate's embedded kernel differs from the pinned payload"
        );
    }
}
#[test]
fn worker_refuses_missing_descriptors_without_echoing_secrets() {
    let mut s =
        support::sandbox("entrypoints::worker_refuses_missing_descriptors_without_echoing_secrets");
    let a = support::artifact(&mut s);
    let out = support::run_artifact(&s, &a)
        .args([
            "machine",
            "--config-fd",
            "-1",
            "--private-secret=canary-secret",
        ])
        .run();
    assert!(!out.exit.success());
    assert!(!format!(
        "{}{}",
        out.stdout_text(),
        String::from_utf8_lossy(&out.stderr)
    )
    .contains("canary-secret"));
    support::no_helpers(&s);
}
#[test]
fn ambient_overrides_fail_closed_and_redact_values() {
    let mut s = support::sandbox("entrypoints::ambient_overrides_fail_closed_and_redact_values");
    let a = support::artifact(&mut s);
    for name in [
        "MSB_PATH",
        "MSB_HOME",
        "MSB_BACKEND",
        "MSB_AGENTD_PATH",
        "MSB_LIBKRUNFW_PATH",
    ] {
        let out = support::run_artifact(&s, &a)
            .env(name, "secret-runtime-override")
            .arg("__awman-builtin-info")
            .run();
        assert_eq!(out.exit, awman_test_support::Exit::Code(64));
        assert!(!format!("{out:?}").contains("secret-runtime-override"));
    }
    support::no_helpers(&s);
}
