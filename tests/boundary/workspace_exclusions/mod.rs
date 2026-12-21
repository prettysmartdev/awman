//! Operator-run runtime qualification. Refusal never qualifies isolation.
mod apple;
mod docker;

use crate::support::workspace_exclusions as probe;
use awman_test_support::TestSandbox;

fn pinned_image(s: &TestSandbox) -> String {
    let image = awman_test_support::runtime_env::get()
        .host_resource("workspace-node-image")
        .unwrap_or_else(|| panic!("BLOCKED[workspace-node-fixture]: name a preloaded immutable Node 22.14.0/npm 10.9.2 image with workspace-node-image=sha256:<digest>"))
        .to_owned();
    let digest = image.strip_prefix("sha256:").unwrap_or_default();
    assert!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "BLOCKED[workspace-node-fixture]: image must be an immutable sha256 id"
    );
    s.note("workspace_node_image", &image);
    image
}

// npm is normally a symlink into a system package installation. Register its
// canonical tool path explicitly; never discover tools in a developer HOME.
fn prepare_host_node_tools(s: &mut TestSandbox) {
    if cfg!(target_os = "macos") {
        for key in ["workspace-host-node", "workspace-host-npm"] {
            if let Some(path) = awman_test_support::runtime_env::get().host_resource(key) {
                let path = std::path::Path::new(path)
                    .canonicalize()
                    .unwrap_or_else(|e| panic!("BLOCKED[workspace-node-fixture]: {key}: {e}"));
                assert!(["/usr/bin", "/usr/local", "/opt/homebrew"].iter().any(|root| path.starts_with(root)),
                    "BLOCKED[workspace-node-fixture]: {key} must be installed in a system tool location outside HOME");
                s.register_exe(key, &path);
            }
        }
        std::fs::write(s.root().join("npmrc"), "").unwrap();
        std::fs::write(s.root().join("npmrc-global"), "").unwrap();
    }
}

fn host_command(s: &TestSandbox, key: &str) -> awman_test_support::OwnedCommand {
    let node = awman_test_support::runtime_env::get().host_resource("workspace-host-node")
        .unwrap_or_else(|| panic!("BLOCKED[workspace-node-fixture]: name workspace-host-node=<system Node 22.14.0 executable>"));
    awman_test_support::runtime_env::get().host_resource("workspace-host-npm")
        .unwrap_or_else(|| panic!("BLOCKED[workspace-node-fixture]: name workspace-host-npm=<system npm 10.9.2 executable>"));
    let node = std::path::Path::new(node).canonicalize().unwrap();
    s.command(key)
        .env(
            "PATH",
            format!(
                "{}:{}",
                node.parent().unwrap().display(),
                s.env().get("PATH").unwrap().to_string_lossy()
            ),
        )
        .env("NPM_CONFIG_USERCONFIG", s.root().join("npmrc"))
        .env("NPM_CONFIG_GLOBALCONFIG", s.root().join("npmrc-global"))
        .deadline(std::time::Duration::from_secs(25))
}

fn host_install(s: &TestSandbox, root: &std::path::Path) {
    if cfg!(target_os = "macos") {
        for (key, expected) in [
            ("workspace-host-node", "v22.14.0"),
            ("workspace-host-npm", "10.9.2"),
        ] {
            let version = host_command(s, key).arg("--version").run();
            assert!(
                version.exit.success() && version.stdout_text().trim() == expected,
                "BLOCKED[workspace-node-fixture]: {key} requires {expected}"
            );
        }
        let out = host_command(s, "workspace-host-npm")
            .args(["ci", "--offline", "--no-audit", "--no-fund", "--cache"])
            .arg(s.tmp().join("host-npm-cache"))
            .current_dir(root.join("app"))
            .run();
        out.assert_success();
        host_command(s, "workspace-host-npm")
            .arg("test")
            .current_dir(root.join("app"))
            .run()
            .assert_success();
    } else {
        std::fs::write(
            root.join("app/node_modules/host-darwin-marker"),
            "host-reinstalled\n",
        )
        .unwrap();
        s.note(
            "darwin_host_journey",
            "BLOCKED: requires a Darwin host; Linux verifies planted host bytes only",
        );
    }
}
mod apple_comparison;
