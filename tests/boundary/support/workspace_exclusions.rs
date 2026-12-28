#![allow(dead_code)]
//! Shared real filesystem proof. Like project_mounts.rs this uses production
//! resolution and runtime launches, never hand-written mount flags. Kept free
//! of dev-dependencies so the builtin worker-host driver can include it.
use awman::data::config::{effective::ConfigLayers, env::EnvSnapshot, ConfigFile, FileKind};
use awman::data::workspace::{
    resolve_workspace_exclusions, WorkspaceAccess, WorkspaceExclusionDeclarations,
    WorkspaceExclusionMount, WorkspaceExclusionPlan, WorkspaceExclusionRequest,
};
use awman::engine::container::background::{BackgroundContainer, BackgroundLaunchRequest};
use awman::engine::container::ContainerRuntime;
use std::path::{Path, PathBuf};

pub const FIXTURE: &[(&str, &[u8])] = &[
    (
        "package.json",
        include_bytes!("../../fixtures/workspace-node/package.json"),
    ),
    (
        "package-lock.json",
        include_bytes!("../../fixtures/workspace-node/package-lock.json"),
    ),
    (
        "test.js",
        include_bytes!("../../fixtures/workspace-node/test.js"),
    ),
    (
        "discovery.js",
        include_bytes!("../../fixtures/workspace-node/discovery.js"),
    ),
    (
        "linux-only-1.0.0.tgz",
        include_bytes!("../../fixtures/workspace-node/linux-only-1.0.0.tgz"),
    ),
    (
        "darwin-only-1.0.0.tgz",
        include_bytes!("../../fixtures/workspace-node/darwin-only-1.0.0.tgz"),
    ),
];
pub const INSTALL: &str =
    "npm ci --offline --no-audit --no-fund --cache /tmp/awman-npm-cache && npm test";

pub fn materialize(root: &Path) {
    std::fs::create_dir_all(root.join("app/node_modules")).unwrap();
    for (name, data) in FIXTURE {
        std::fs::write(root.join("app").join(name), data).unwrap();
    }
    std::fs::write(root.join("source.txt"), "host-v1\n").unwrap();
    std::fs::write(
        root.join("app/node_modules/host-darwin-marker"),
        "darwin-original\n",
    )
    .unwrap();
}

pub fn plans(
    root: &Path,
    guest: &Path,
    access: WorkspaceAccess,
    config: &str,
) -> Vec<WorkspaceExclusionPlan> {
    let layers = ConfigLayers {
        repo: ConfigFile::parse(config, FileKind::Repo, &root.join(".awman/config.json")).unwrap(),
        ..Default::default()
    };
    let declarations =
        WorkspaceExclusionDeclarations::from_layers(&layers, None, Some(root)).unwrap();
    resolve_workspace_exclusions(WorkspaceExclusionRequest {
        declarations: &declarations,
        mounts: &[WorkspaceExclusionMount::default_mount(root, guest, access)],
        overlays: &[],
        invoking_cwd: root,
    })
    .unwrap()
    .into_plans()
}

pub struct Proof<'a> {
    pub runtime: &'a ContainerRuntime,
    pub env: &'a EnvSnapshot,
    pub image: &'a str,
    pub root: &'a Path,
    pub builtin: bool,
}

pub fn launch(
    proof: &Proof<'_>,
    exclusions: &[WorkspaceExclusionPlan],
) -> Result<BackgroundContainer, awman::engine::error::EngineError> {
    let settings = awman::data::config::builtin_launch::BuiltinLaunchSettings::default();
    proof.runtime.launch_background_with_exclusions(
        &BackgroundLaunchRequest {
            host_access: false,
            private_git: None,
            labels: &[],
            secret_env: &[],
            name: None,
            image: proof.image,
            workdir: proof.root,
            env: &Default::default(),
            literal_env: &Default::default(),
            overlays: &[],
            builtin_launch: proof.builtin.then_some(&settings),
        },
        exclusions,
    )
}

pub fn exec(container: &BackgroundContainer, script: &str) -> String {
    // A deadline inside the guest bounds installs too. The test runner and
    // driver additionally supervise the whole run, including a stuck service.
    let script = format!("timeout -k 2 25 sh -ec {}", quote(script));
    let out = container.exec(&script, None).expect("guest exec");
    assert_ne!(out.exit_code, 77, "BLOCKED[workspace-node-fixture]: requires Node 22.14.0 and npm 10.9.2 in the offline guest image");
    assert_eq!(
        out.exit_code, 0,
        "guest probe: {}\n{}",
        out.stdout, out.stderr
    );
    out.stdout
}
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// No synthetic support table: a refusal remains BLOCKED for the positive
/// isolation journey, even though the separate refusal contract passes.
pub fn require_qualified(proof: &Proof<'_>, plans: &[WorkspaceExclusionPlan]) {
    proof
        .runtime
        .capabilities()
        .require_workspace_exclusions(plans, proof.runtime.runtime_name())
        .unwrap_or_else(|e| panic!("BLOCKED[workspace-exclusion-qualification]: {e}"));
}

/// Present/missing files and directories must either implement true selective
/// absence or explicitly refuse before launch. At present all four refuse.
pub fn prove_refusals(proof: &Proof<'_>) {
    std::fs::create_dir_all(proof.root.join("app/node_modules")).unwrap();
    std::fs::write(proof.root.join("host-only"), "original").unwrap();
    for (config, absent) in [
        (
            r#"{"workspace":{"excludedFiles":["host-only"]}}"#,
            "host-only",
        ),
        (
            r#"{"workspace":{"excludedFiles":["missing/secret"]}}"#,
            "missing",
        ),
        (
            r#"{"workspace":{"excludedDirs":["missing/deps"]}}"#,
            "missing",
        ),
    ] {
        let plans = plans(proof.root, proof.root, WorkspaceAccess::ReadWrite, config);
        let error = match launch(proof, &plans) {
            Err(e) => e.to_string(),
            Ok(container) => {
                container.kill().unwrap();
                panic!("an unsupported target launched");
            }
        };
        assert!(error.contains("workspace.excluded"), "{error}");
        assert!(error.contains("cannot enforce"), "{error}");
        assert_eq!(
            std::fs::read_to_string(proof.root.join("host-only")).unwrap(),
            "original"
        );
        if absent == "missing" {
            assert!(!proof.root.join(absent).exists());
        }
    }
}

/// Positive selective-absence proof, independently blocked for unqualified
/// file/missing-path cells. Creating absent ancestors must stay guest-local.
pub fn prove_selective_absence(proof: &Proof<'_>) {
    std::fs::create_dir_all(proof.root).unwrap();
    std::fs::write(proof.root.join("host-only"), "original").unwrap();
    for (config, target, directory) in [
        (
            r#"{"workspace":{"excludedFiles":["host-only"]}}"#,
            "host-only",
            false,
        ),
        (
            r#"{"workspace":{"excludedFiles":["missing/secret"]}}"#,
            "missing/secret",
            false,
        ),
        (
            r#"{"workspace":{"excludedDirs":["missing/deps"]}}"#,
            "missing/deps",
            true,
        ),
    ] {
        let plans = plans(proof.root, proof.root, WorkspaceAccess::ReadWrite, config);
        require_qualified(proof, &plans);
        let before = snapshot(proof.root);
        let container = launch(proof, &plans).expect("selective absence launch");
        let target = quote(target);
        let create = if directory {
            format!("mkdir -p {target}; printf guest > {target}/marker; test -f {target}/marker")
        } else {
            format!("mkdir -p \"$(dirname {target})\"; printf guest > {target}; test -f {target}")
        };
        exec(&container, &format!("test ! -e {target}; {create}"));
        container.kill().unwrap();
        assert_eq!(snapshot(proof.root), before);
        assert!(!proof.root.join("missing").exists());
    }
}

pub fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn collect(root: &Path, path: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let meta = std::fs::symlink_metadata(path).unwrap();
        let relative = path.strip_prefix(root).unwrap().to_path_buf();
        if meta.file_type().is_symlink() {
            out.push((
                relative,
                std::fs::read_link(path)
                    .unwrap()
                    .to_string_lossy()
                    .as_bytes()
                    .to_vec(),
            ));
        } else if meta.is_dir() {
            out.push((relative, b"directory".to_vec()));
            for entry in std::fs::read_dir(path).unwrap() {
                collect(root, &entry.unwrap().path(), out);
            }
        } else {
            out.push((relative, std::fs::read(path).unwrap()));
        }
    }
    let mut out = vec![];
    collect(root, root, &mut out);
    out.sort();
    out
}

/// Two execs in A, concurrent B, clean exit, forced stop and workflow retry.
/// `host_reinstall` runs the host's offline npm on macOS; Linux callers only
/// replace their planted Darwin tree and must not claim native Mac evidence.
pub fn prove_lifecycle(
    proof: &Proof<'_>,
    host_reinstall: impl Fn(),
    force_stop: impl Fn(&BackgroundContainer),
) -> Vec<String> {
    let plans = plans(
        proof.root,
        proof.root,
        WorkspaceAccess::ReadWrite,
        r#"{"workspace":{"excludedDirs":["app/node_modules"]}}"#,
    );
    require_qualified(proof, &plans);
    let original = snapshot(&proof.root.join("app/node_modules"));
    let a = launch(proof, &plans).expect("container A");
    let mut owners = vec![a.container_id().to_owned()];
    exec(&a, "command -v node >/dev/null && command -v npm >/dev/null || exit 77; test \"$(node --version)\" = v22.14.0 && test \"$(npm --version)\" = 10.9.2 || exit 77");
    exec(
        &a,
        "command -v su >/dev/null && test \"$(id -u node)\" = 1000 || exit 77",
    );
    let install = format!(
        "su node -s /bin/sh -c {}",
        quote(&format!(
            "cd app; {INSTALL}; printf private > node_modules/marker"
        ))
    );
    let empty = "test -z \"$(ls -A app/node_modules)\"";
    exec(&a, empty);
    // Prove the backing is a guest mount, not a second host share.
    let target = format!("{}/app/node_modules", proof.root.display());
    exec(&a, &format!("awk -v target={} '$5 == target && / - tmpfs / {{ ok=1 }} END {{ exit !ok }}' /proc/self/mountinfo", quote(&target)));
    exec(&a, &format!("{install}; {install}"));
    exec(
        &a,
        "cd app; npm test; test \"$(cat node_modules/marker)\" = private",
    );
    let b = launch(proof, &plans).expect("concurrent container B");
    owners.push(b.container_id().to_owned());
    exec(&b, empty);
    b.kill().unwrap();
    assert_eq!(snapshot(&proof.root.join("app/node_modules")), original);
    host_reinstall();
    let reinstalled = snapshot(&proof.root.join("app/node_modules"));
    std::fs::write(proof.root.join("source.txt"), "host-v2\n").unwrap();
    exec(&a, "cd app; npm test; cd ..; test \"$(cat source.txt)\" = host-v2; printf guest-v3 > source.txt");
    assert_eq!(
        std::fs::read_to_string(proof.root.join("source.txt")).unwrap(),
        "guest-v3"
    );
    a.kill().unwrap();
    for forced in [false, true] {
        // Host npm may replace the directory itself. Each production launch
        // resolves new identities rather than reusing A's old observations.
        let fresh = self::plans(
            proof.root,
            proof.root,
            WorkspaceAccess::ReadWrite,
            r#"{"workspace":{"excludedDirs":["app/node_modules"]}}"#,
        );
        let next = launch(proof, &fresh).expect("fresh workflow container");
        owners.push(next.container_id().to_owned());
        exec(&next, empty);
        exec(&next, &install);
        if forced {
            force_stop(&next);
        }
        next.kill().unwrap();
        let fresh = self::plans(
            proof.root,
            proof.root,
            WorkspaceAccess::ReadWrite,
            r#"{"workspace":{"excludedDirs":["app/node_modules"]}}"#,
        );
        let retry = launch(proof, &fresh).expect("retry after stop");
        owners.push(retry.container_id().to_owned());
        exec(&retry, empty);
        retry.kill().unwrap();
        assert_eq!(snapshot(&proof.root.join("app/node_modules")), reinstalled);
    }
    // Each BackgroundContainer::kill removes its owned namespace and tmpfs.
    // Callers additionally inspect their recorded ids; never enumerate or
    // remove unrelated containers on the granted service.
    owners
}
