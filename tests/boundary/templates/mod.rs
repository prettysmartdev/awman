//! Boundary tests: every shipped Dockerfile template builds on the real
//! Docker Engine.
//!
//! Each agent template is built `FROM` the project base image, which is
//! itself built from `templates/Dockerfile.project`, exactly as `awman
//! ready` layers them. The templates download their agents (apt, npm,
//! vendor installers), so the engine needs outbound network access while
//! these tests run; the runner provides it for the build only. What is
//! built is what the binary ships (`awman::data::templates`), and a test
//! proves the shipped text equals the file under `templates/`.
//!
//! Adding `templates/Dockerfile.<name>` without a test here fails
//! `every_dockerfile_template_has_a_build_test`.

use crate::docker::engine::Engine;
use crate::support;
use awman::data::templates::{agent_dockerfile_for, pinned_cli_version, project_dockerfile_dev};
use std::path::{Path, PathBuf};

/// Every `templates/Dockerfile.<name>`, each with a build test below.
const DOCKERFILE_TEMPLATES: &[&str] = &[
    "antigravity",
    "aw",
    "base",
    "claude",
    "cline",
    "codex",
    "copilot",
    "cursor",
    "custom",
    "opencode",
    "opencode-v2",
    "project",
];

fn templates_dir() -> PathBuf {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates")).to_path_buf()
}

/// Build the project base from its shipped template, then `agent`'s
/// template on top of it, on the granted engine; both images are removed
/// afterwards, also when the build fails.
fn build_on_project_base(
    sandbox: &mut awman_test_support::TestSandbox,
    agent: &str,
    template: &str,
) {
    let engine = Engine::grant(sandbox);
    let id = engine.run_id();
    let base_tag = format!("awman-boundary-{agent}-{id}-base:latest");
    let tag = format!("awman-boundary-{agent}-{id}:latest");
    let cleanup = crate::docker::engine::Cleanup::new(&engine);

    let (dockerfile, context) =
        engine.write_context(&format!("{agent}-base"), project_dockerfile_dev());
    cleanup.build_image(&base_tag, &dockerfile, &context);

    let rendered = template
        .replace("{{AWMAN_BASE_IMAGE}}", &base_tag)
        .replace("{{AWMAN_HEADER}}", "# awman boundary build");
    assert!(
        !rendered.contains("{{"),
        "the {agent} template still has an unresolved placeholder after substitution"
    );
    let (dockerfile, context) = engine.write_context(agent, &rendered);
    cleanup.build_image(&tag, &dockerfile, &context);
    assert!(
        engine.has_image(&tag),
        "{tag} is absent after a successful build"
    );
    if matches!(agent, "opencode" | "opencode-v2" | "cursor") {
        // Run this registered suite on native amd64 and arm64 engines. Record
        // which of those architectures the granted daemon proves in this run.
        let architecture =
            engine.run_ok(&["image", "inspect", "--format", "{{.Architecture}}", &tag]);
        assert!(matches!(architecture.as_str(), "amd64" | "arm64"));
        engine.sandbox.note("image_architecture", &architecture);
        let name = format!("awman-version-{agent}-{id}");
        let owner_label = cleanup.owner_label();
        cleanup.container(&name);
        let binary = if agent == "cursor" {
            "/home/awman/.local/bin/cursor-agent"
        } else {
            "/usr/local/bin/opencode"
        };
        let mut args = vec![
            "run",
            "--rm",
            "--name",
            &name,
            "--label",
            &owner_label,
            "--network",
            "none",
            "--entrypoint",
            binary,
            &tag,
        ];
        args.push("--version");
        let output = engine.run_ok(&args);
        engine.sandbox.note("in_image_cli_version", &output);
        if agent == "cursor" {
            assert!(
                !output.trim().is_empty(),
                "Cursor --version returned no output"
            );
        } else {
            let major = if agent == "opencode" { "1." } else { "2." };
            assert!(
                output
                    .split_whitespace()
                    .any(|token| token.trim_start_matches('v').starts_with(major)),
                "{agent} inside {architecture} image: expected major {major}x, got {output:?}"
            );
        }
        assert_eq!(
            engine.run_ok(&["image", "inspect", "--format", "{{.Config.User}}", &tag]),
            "awman",
            "the probe must execute as the runtime user"
        );
    }
    drop(cleanup);
}

fn shipped(agent: &str) -> &'static str {
    agent_dockerfile_for(agent)
        .unwrap_or_else(|| panic!("no shipped Dockerfile template for {agent}"))
}

#[test]
fn every_dockerfile_template_has_a_build_test() {
    let mut on_disk: Vec<String> = std::fs::read_dir(templates_dir())
        .expect("templates directory")
        .map(|entry| entry.expect("a readable directory entry"))
        .filter_map(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .strip_prefix("Dockerfile.")
                .map(str::to_string)
        })
        .collect();
    on_disk.sort();
    assert_eq!(
        on_disk, DOCKERFILE_TEMPLATES,
        "templates/Dockerfile.* and DOCKERFILE_TEMPLATES differ: add a build test and list the template"
    );
}

#[test]
fn shipped_templates_equal_the_files_under_templates() {
    for agent in DOCKERFILE_TEMPLATES
        .iter()
        // `base` is the recipe of the published default base image. awman
        // does not ship it in the binary; `cargo xtask images` builds it.
        .filter(|a| !["project", "custom", "base"].contains(a))
    {
        let file = std::fs::read_to_string(templates_dir().join(format!("Dockerfile.{agent}")))
            .unwrap_or_else(|e| panic!("Dockerfile.{agent}: {e}"));
        assert_eq!(
            shipped(agent),
            file,
            "the binary ships a different {agent} template"
        );
    }
    let project = std::fs::read_to_string(templates_dir().join("Dockerfile.project"))
        .expect("project template");
    assert_eq!(project_dockerfile_dev(), project);
}

#[test]
fn the_project_template_builds() {
    let mut sandbox = support::sandbox("templates::the_project_template_builds");
    let engine = Engine::grant(&mut sandbox);
    let tag = engine.unique_tag("awman-boundary-project");
    let cleanup = crate::docker::engine::Cleanup::new(&engine);
    let (dockerfile, context) = engine.write_context("project", project_dockerfile_dev());
    cleanup.build_image(&tag, &dockerfile, &context);
    assert!(engine.has_image(&tag));
    drop(cleanup);
    sandbox.finish();
}

/// The default base that awman publishes: it builds from its pinned Debian,
/// and an agent template builds on top of it as on a project image.
#[test]
fn the_default_base_template_builds() {
    let mut sandbox = support::sandbox("templates::the_default_base_template_builds");
    let engine = Engine::grant(&mut sandbox);
    let base_tag = engine.unique_tag("awman-boundary-default-base");
    let tag = engine.unique_tag("awman-boundary-default-base-opencode");
    let cleanup = crate::docker::engine::Cleanup::new(&engine);
    let base = std::fs::read_to_string(templates_dir().join("Dockerfile.base"))
        .expect("templates/Dockerfile.base");
    let (dockerfile, context) = engine.write_context("default-base", &base);
    cleanup.build_image(&base_tag, &dockerfile, &context);
    assert!(engine.has_image(&base_tag));
    let rendered = shipped("opencode").replace("{{AWMAN_BASE_IMAGE}}", &base_tag);
    let (dockerfile, context) = engine.write_context("default-base-opencode", &rendered);
    cleanup.build_image(&tag, &dockerfile, &context);
    assert!(engine.has_image(&tag));
    drop(cleanup);
    sandbox.finish();
}

#[test]
fn the_antigravity_template_builds() {
    let mut sandbox = support::sandbox("templates::the_antigravity_template_builds");
    build_on_project_base(&mut sandbox, "antigravity", shipped("antigravity"));
    sandbox.finish();
}

#[test]
fn the_claude_template_builds() {
    let mut sandbox = support::sandbox("templates::the_claude_template_builds");
    build_on_project_base(&mut sandbox, "claude", shipped("claude"));
    sandbox.finish();
}

#[test]
fn the_cline_template_builds() {
    let mut sandbox = support::sandbox("templates::the_cline_template_builds");
    build_on_project_base(&mut sandbox, "cline", shipped("cline"));
    sandbox.finish();
}

#[test]
fn the_codex_template_builds() {
    let mut sandbox = support::sandbox("templates::the_codex_template_builds");
    build_on_project_base(&mut sandbox, "codex", shipped("codex"));
    sandbox.finish();
}

#[test]
fn the_copilot_template_builds() {
    let mut sandbox = support::sandbox("templates::the_copilot_template_builds");
    build_on_project_base(&mut sandbox, "copilot", shipped("copilot"));
    sandbox.finish();
}

#[test]
fn the_custom_agent_template_builds() {
    let mut sandbox = support::sandbox("templates::the_custom_agent_template_builds");
    let text = std::fs::read_to_string(templates_dir().join("Dockerfile.custom"))
        .expect("templates/Dockerfile.custom");
    // Render a minimal custom definition through every template slot. The
    // renderer's substitutions have separate unit coverage.
    let rendered = text
        .replace("{{AWMAN_NODE_BLOCK}}", "")
        .replace("{{AWMAN_APT_BLOCK}}", "")
        .replace("{{AWMAN_INSTALL_BLOCK}}", "")
        .replace("{{AWMAN_BINARY}}", "sh");
    build_on_project_base(&mut sandbox, "custom", &rendered);
    sandbox.finish();
}

#[test]
fn the_cursor_template_builds() {
    let mut sandbox = support::sandbox("templates::the_cursor_template_builds");
    build_on_project_base(&mut sandbox, "cursor", shipped("cursor"));
    sandbox.finish();
}

#[test]
fn the_opencode_template_builds() {
    let mut sandbox = support::sandbox("templates::the_opencode_template_builds");
    build_on_project_base(&mut sandbox, "opencode", shipped("opencode"));
    sandbox.finish();
}

#[test]
fn the_opencode_v2_template_builds() {
    let mut sandbox = support::sandbox("templates::the_opencode_v2_template_builds");
    build_on_project_base(&mut sandbox, "opencode-v2", shipped("opencode-v2"));
    sandbox.finish();
}

#[test]
fn the_opencode_image_runs_1x() {
    let mut sandbox = support::sandbox("templates::the_opencode_image_runs_1x");
    build_on_project_base(&mut sandbox, "opencode", shipped("opencode"));
    sandbox.finish();
}

#[test]
fn the_opencode_v2_image_runs_2x() {
    let mut sandbox = support::sandbox("templates::the_opencode_v2_image_runs_2x");
    build_on_project_base(&mut sandbox, "opencode-v2", shipped("opencode-v2"));
    sandbox.finish();
}

#[test]
fn the_cursor_image_runs_its_installed_binary() {
    let mut sandbox = support::sandbox("templates::the_cursor_image_runs_its_installed_binary");
    build_on_project_base(&mut sandbox, "cursor", shipped("cursor"));
    sandbox.finish();
}

/// Exercise an installer refusal in the real build shell without downloading
/// or executing an agent. These commands replace uname/ldd only inside RUN.
fn assert_install_refused(engine: &Engine<'_>, agent: &str, functions: &str, expected: &str) {
    let template = shipped(agent);
    let install = template
        .split("\nRUN ")
        .nth(1)
        .expect("pinned install RUN")
        .split("\n\n")
        .next()
        .unwrap();
    let base = engine.base_image();
    // The granted shell base need not provide bash. This installer prefix uses
    // POSIX shell grammar; no agent or runtime-user smoke is reached here.
    let dockerfile = format!("FROM {base}\nUSER root\nRUN {functions}; {install}\n");
    let (file, context) = engine.write_context(&format!("refused-{agent}"), &dockerfile);
    let output = engine
        .command()
        .args(["build", "--file"])
        .arg(file)
        .arg(context)
        .deadline(crate::docker::engine::BUILD_DEADLINE)
        .run();
    assert!(
        !output.exit.success(),
        "{agent} installer accepted {expected}"
    );
    let diagnostics = format!("{}\n{}", output.stdout_text(), output.stderr_text());
    assert!(diagnostics.contains(expected), "{agent}: {diagnostics}");
}

#[test]
fn pinned_installers_refuse_an_unsupported_architecture_precisely() {
    let mut sandbox = support::sandbox(
        "templates::pinned_installers_refuse_an_unsupported_architecture_precisely",
    );
    let engine = Engine::grant(&mut sandbox);
    for (agent, binary) in [
        ("opencode", "opencode"),
        ("opencode-v2", "opencode-v2"),
        ("cursor", "cursor-agent"),
    ] {
        let version = pinned_cli_version(agent)
            .map(|v| format!(" {v}"))
            .unwrap_or_default();
        assert_install_refused(
            &engine, agent, "uname() { echo riscv64; }",
            &format!("awman: {binary}{version} has no Linux package for architecture 'riscv64' (supported: x86_64, aarch64)"),
        );
    }
    sandbox.finish();
}

#[test]
fn cursor_refuses_a_musl_base_even_when_ldd_exits_nonzero() {
    let mut sandbox =
        support::sandbox("templates::cursor_refuses_a_musl_base_even_when_ldd_exits_nonzero");
    let engine = Engine::grant(&mut sandbox);
    assert_install_refused(
        &engine,
        "cursor",
        "uname() { echo aarch64; }; ldd() { echo musl; return 1; }",
        "awman: cursor-agent requires glibc; this base image uses musl",
    );
    sandbox.finish();
}

fn aw_release_boundary(expected_arch: &str, test: &'static str) {
    let template = shipped("aw");
    support::aw_journey::release_pins();
    let mut sandbox = support::sandbox(test);
    let engine = Engine::grant(&mut sandbox);
    let architecture = engine.run_ok(&["info", "--format", "{{.Architecture}}"]);
    let daemon_arch = match architecture.trim() {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    assert_eq!(
        daemon_arch, expected_arch,
        "BLOCKED[aw-architecture]: this test requires {expected_arch}"
    );
    engine.sandbox.note("image_architecture", expected_arch);
    let id = engine.run_id();
    let base = format!("awman-boundary-aw-{id}-base:latest");
    let tag = format!("awman-boundary-aw-{id}:latest");
    let probe_tag = format!("awman-boundary-aw-{id}-probe:latest");
    let cleanup = crate::docker::engine::Cleanup::new(&engine);
    let (file, context) = engine.write_context("aw-base", project_dockerfile_dev());
    cleanup.build_image(&base, &file, &context);
    let rendered = template.replace("{{AWMAN_BASE_IMAGE}}", &base);
    let (file, context) = engine.write_context("aw", &rendered);
    cleanup.build_image(&tag, &file, &context);
    // A separate probe build retains only the synthetic preparation inputs for
    // the offline check. The actual shipped image above retains none of them.
    let probe = rendered.replace("rm -rf \"$prep\"; trap - EXIT", "cp -R \"$prep\" /home/awman/aw-boundary-prep; chown -R awman:awman /home/awman/aw-boundary-prep; rm -rf \"$prep\"; trap - EXIT");
    assert_ne!(probe, rendered);
    let (file, context) = engine.write_context("aw-probe", &probe);
    cleanup.build_image(&probe_tag, &file, &context);
    let name = format!("awman-boundary-aw-{id}-inspect");
    let label = cleanup.owner_label();
    cleanup.container(&name);
    engine.run_ok(&["run", "--rm", "--name", &name, "--label", &label, "--network", "none", "--entrypoint", "/bin/bash", &tag, "-ec", "test \"$(id -un)\" = awman; test \"$HOME\" = /home/awman; test -O /awman; test -O $AW_CACHE_DIR; test -O $AW_DATA_DIR; test -O $HOME/.agents/skills; test ! -e $HOME/.aw/aw.toml; test ! -e $HOME/.config/aw/aw.toml; test ! -e /workspace/aw.toml; test ! -e $HOME/aw-boundary-prep; test ! -e $HOME/.aw/state/trust; test ! -e $HOME/.local/state/aw/trust"]);
    for model in ["model-anthropic", "model-openai"] {
        let name = format!("awman-boundary-aw-{id}-{model}");
        cleanup.container(&name);
        let manifest = format!("/home/awman/aw-boundary-prep/{model}.toml");
        engine.run_ok(&[
            "run",
            "--rm",
            "--name",
            &name,
            "--label",
            &label,
            "--network",
            "none",
            "--entrypoint",
            "aw",
            &probe_tag,
            "check",
            "-m",
            &manifest,
        ]);
    }
    // A manifest for a newer aw is aw's to refuse, offline as well.
    let name = format!("awman-boundary-aw-{id}-unsupported");
    cleanup.container(&name);
    engine.run_ok(&[
        "run", "--rm", "--name", &name, "--label", &label, "--network", "none",
        "--entrypoint", "/bin/bash", &probe_tag, "-ec",
        "cd /home/awman; sed 's/^manifest = 1$/&\\nrequires = \">=99\"/' aw-boundary-prep/model-openai.toml > aw-boundary-prep/newer.toml; cp aw-boundary-prep/model-openai.lock aw-boundary-prep/newer.lock; if aw check -m aw-boundary-prep/newer.toml; then exit 1; fi",
    ]);
    #[cfg(unix)]
    aw_offline_profile_resume(&engine, &cleanup, &probe_tag);
    drop(cleanup);
    sandbox.finish();
}

#[cfg(unix)]
fn aw_offline_profile_resume(
    engine: &Engine<'_>,
    cleanup: &crate::docker::engine::Cleanup<'_, '_>,
    image: &str,
) {
    use awman::engine::agent::first_party::first_party;
    let root = engine.sandbox.tmp().join("resume");
    awman::data::fs::private_files::create_private_dir(&root).unwrap();
    let run = root.join("run");
    let stage = root.join("stage");
    let fresh = root.join("fresh");
    for dir in [&run.join(".local/state/aw"), &stage.join("tree"), &fresh] {
        awman::data::fs::private_files::create_private_dir(dir).unwrap();
    }
    let label = cleanup.owner_label();
    let setup = r#"set -eu
export HOME=/home/awman AW_STATE_DIR=/home/awman/.local/state/aw
mkdir -p "$HOME/.aw/manifests"
cp "$HOME"/aw-boundary-prep/model-openai.{toml,lock} "$HOME/.aw/manifests/"
export OPENAI_API_KEY=synthetic-offline AW_MANIFEST=$HOME/.aw/manifests/model-openai.toml
# aw's input and output hooks need the terminal, and a manifest that grants
# anything is the user's to trust before aw runs it.
sed -i '/^name = "\(input-stdin\|output-cli\)"$/a permissions = { terminal = true }' "$AW_MANIFEST"
aw trust --yes -m "$AW_MANIFEST"
"#;
    // Closed stdin ends an empty interactive session without requesting a model.
    let first = engine.unique_name("aw-profile-first");
    cleanup.container(&first);
    engine.run_ok(&[
        "run",
        "--name",
        &first,
        "--label",
        &label,
        "--network",
        "none",
        "--entrypoint",
        "/bin/bash",
        image,
        "-ec",
        &format!("{setup}aw </dev/null"),
    ]);
    cleanup.created_container(&first);
    let state = run.join(".local/state/aw");
    engine.run_ok(&[
        "cp",
        &format!("{first}:/home/awman/.local/state/aw/."),
        state.to_str().unwrap(),
    ]);
    let spec = first_party("aw").unwrap().profile_state.unwrap();
    let before = spec.list_sessions(&run).unwrap();
    assert_eq!(before.len(), 1);
    let session = state.join("sessions").join(before[0].as_str());
    let gate = session.join("hooks/gate");
    awman::data::fs::private_files::create_private_dir(&gate).unwrap();
    std::fs::write(gate.join("always-by-origin"), b"[]").unwrap();
    let snapshot = spec
        .export_qualified(
            &run,
            &stage,
            None,
            &[("gate".to_owned(), "gate-ask".to_owned())].into(),
        )
        .unwrap();
    assert_eq!(snapshot.sessions, before);
    spec.import(
        &awman::data::fs::path_guard::TrustedBase::resolve(&stage.join("tree")),
        &fresh,
    )
    .unwrap();
    let second = engine.unique_name("aw-profile-second");
    cleanup.container(&second);
    // Only the sanitized tree moves to the second container. Its manifest and
    // lock are copied anew from the pinned test image, with network disabled.
    let script = format!(
        r#"{setup}
test ! -e "$AW_STATE_DIR/sessions/{id}/hooks"
aw --resume {id} </dev/null
set -- "$AW_STATE_DIR"/sessions/*/session.json
test "$#" = 1
test "$1" = "$AW_STATE_DIR/sessions/{id}/session.json"
"#,
        id = before[0].as_str()
    );
    engine.run_ok(&[
        "create",
        "--name",
        &second,
        "--label",
        &label,
        "--network",
        "none",
        "--user",
        "0",
        "--entrypoint",
        "/bin/bash",
        image,
        "-ec",
        r#"install -d -o awman -g awman /home/awman/.local/state
mv /tmp/aw /home/awman/.local/state/aw
chown -R awman:awman /home/awman/.local/state/aw
exec su -s /bin/bash awman -c "$1""#,
        "resume",
        &script,
    ]);
    cleanup.created_container(&second);
    let state = fresh.join(".local/state/aw");
    engine.run_ok(&["cp", state.to_str().unwrap(), &format!("{second}:/tmp/")]);
    engine.run_ok(&["start", "-a", &second]);
    assert_eq!(
        engine.run_ok(&["inspect", "--format", "{{.State.ExitCode}}", &second]),
        "0"
    );
}

// aw publishes one archive per architecture, so each is built where it can run.
#[cfg(target_arch = "x86_64")]
#[test]
fn the_aw_template_builds_amd64_with_offline_warm_cache() {
    aw_release_boundary(
        "amd64",
        "templates::the_aw_template_builds_amd64_with_offline_warm_cache",
    );
}

#[cfg(target_arch = "aarch64")]
#[test]
fn the_aw_template_builds_arm64_with_offline_warm_cache() {
    aw_release_boundary(
        "arm64",
        "templates::the_aw_template_builds_arm64_with_offline_warm_cache",
    );
}
