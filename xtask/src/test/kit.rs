//! Relocatable exact-asset native tests. No repository or Cargo is used at run time.
use super::runtime_owned::{self, Service};
use super::*;
use crate::evidence::{actions, digest, junit, schema::Outcome};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Parser)]
struct BuildArgs {
    #[arg(long)]
    native: String,
    #[arg(long)]
    commit: String,
    #[arg(long)]
    out: PathBuf,
}
#[derive(Parser)]
struct RunArgs {
    #[arg(long)]
    native: Option<String>,
    #[arg(long)]
    kit: PathBuf,
    #[arg(long)]
    artifact: PathBuf,
    #[arg(long)]
    artifact_sha256: String,
    #[arg(long)]
    fixtures: PathBuf,
    #[arg(long)]
    tmproot: PathBuf,
    #[arg(long)]
    out: PathBuf,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Kit {
    schema: u32,
    native_id: String,
    commit: String,
    tree: String,
    triple: String,
    manifest_sha256: String,
    plan_sha256: String,
    policy_sha256: String,
    nextest_version: String,
    tests: BTreeSet<String>,
    filter: String,
    files: BTreeMap<String, String>,
    fixtures: Vec<Fixture>,
    previous_release: Option<serde_json::Value>,
    budget_seconds: u64,
    socket_suffix_bytes: usize,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    id: String,
    file: String,
    arch: String,
    sha256: String,
}
fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(if path.is_absolute() {
        path.to_owned()
    } else {
        std::env::current_dir()?.join(path)
    })
}
fn files(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = std::fs::symlink_metadata(&path)?;
        ensure!(!meta.file_type().is_symlink(), "kit contains symlink");
        if meta.is_dir() {
            files(root, &path, out)?;
        } else {
            ensure!(meta.is_file(), "kit contains special file");
            let name = path
                .strip_prefix(root)?
                .to_str()
                .context("non UTF-8 kit path")?
                .replace('\\', "/");
            out.insert(name, digest::sha256_file(&path)?);
        }
    }
    Ok(())
}
fn runner(kit: &Path, verb: &str) -> Command {
    let mut c =
        Command::new(kit.join(format!("bin/cargo-nextest{}", std::env::consts::EXE_SUFFIX)));
    c.arg("nextest").arg(verb);
    c
}
fn selection(kit: &Path, c: &mut Command, filter: &str) {
    selection_at(kit, &kit.join("workspace"), c, filter);
}
fn selection_at(kit: &Path, workspace: &Path, c: &mut Command, filter: &str) {
    c.current_dir(workspace);
    if kit
        .join("payload/target/nextest/cargo-metadata.json")
        .exists()
    {
        c.arg("--cargo-metadata")
            .arg(kit.join("payload/target/nextest/cargo-metadata.json"))
            .arg("--binaries-metadata")
            .arg(kit.join("payload/target/nextest/binaries-metadata.json"))
            .arg("--target-dir-remap")
            .arg(kit.join("payload/target"));
    } else {
        c.arg("--archive-file")
            .arg(kit.join("tests.tar.zst"))
            .arg("--extract-to")
            .arg(kit.join("payload"));
    }
    c.arg("--workspace-remap")
        .arg(workspace)
        .arg("--config-file")
        .arg(kit.join("nextest.toml"))
        .args(["--user-config-file", "none", "-E", filter]);
}
/// Ship each byte once (WI 0140 §2.6). The inventory listing above extracted
/// the nextest archive into `payload/`, and `selection_at` runs from that
/// extracted tree whenever its metadata exists, so `tests.tar.zst` is a
/// second copy of the same test binaries: drop it. Extraction at run time
/// would also need a writable kit and would change the verified inventory.
/// Then strip DWARF debug information from the kit's own ELF executables
/// (Linux only: re-signing stripped macOS binaries is not attempted). The
/// pinned `cargo-nextest` is left byte-identical. Digests in `kit.json` are
/// computed afterwards, so they bind the shipped bytes.
fn minimize(out: &Path) -> Result<()> {
    ensure!(
        out.join("payload/target/nextest/cargo-metadata.json")
            .is_file()
            && out
                .join("payload/target/nextest/binaries-metadata.json")
                .is_file(),
        "kit-corrupt: the extracted test payload is missing"
    );
    std::fs::remove_file(out.join("tests.tar.zst"))?;
    if cfg!(target_os = "linux") {
        let mut targets = vec![out.join("bin/xtask")];
        elf_executables(&out.join("payload/target"), &mut targets)?;
        for path in targets {
            let status = Command::new("strip")
                .arg("--strip-debug")
                .arg(&path)
                .status();
            if !status.is_ok_and(|s| s.success()) {
                eprintln!(
                    "kit: {} keeps its debug information (strip unavailable or refused)",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

/// Owner-executable ELF files below `dir`.
fn elf_executables(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            elf_executables(&path, out)?;
            continue;
        }
        #[cfg(unix)]
        {
            use std::io::Read;
            use std::os::unix::fs::PermissionsExt;
            if meta.is_file() && meta.permissions().mode() & 0o100 != 0 {
                let mut magic = [0u8; 4];
                if std::fs::File::open(&path)
                    .and_then(|mut f| f.read_exact(&mut magic))
                    .is_ok()
                    && magic == *b"\x7fELF"
                {
                    out.push(path);
                }
            }
        }
    }
    Ok(())
}
pub(super) fn build(root: &Path, args: &[String]) -> Result<ExitCode> {
    let a =
        BuildArgs::try_parse_from(std::iter::once("kit".to_string()).chain(args.iter().cloned()))?;
    let m = crate::manifest::load(root)?;
    let plan_bytes = crate::gates::release_plan::encoded(&m)?;
    let native = m
        .release
        .native
        .get(&a.native)
        .context("unknown native obligation")?;
    ensure!(
        native.required,
        "only required release checks can build a native kit"
    );
    for id in &native.fixtures {
        let f = &m.fixtures[id];
        ensure!(
            f.pending.is_none() && f.sha256.as_deref().is_some_and(digest::is_sha256),
            "fixture-digest: {id} needs a reviewed published pin"
        );
    }
    let source = actions::source(root)?;
    ensure!(
        source["clean"] == true && source["commit"] == a.commit,
        "kit needs exact clean source commit"
    );
    let asset = m
        .builds
        .values()
        .find(|b| b.asset.as_ref() == Some(&native.asset))
        .context("asset build")?;
    let triple = &m.platforms[&asset.platform].triple;
    ensure!(
        host_triple()? == *triple,
        "kit must be compiled on its native target"
    );
    require_nextest(root, &m)?;
    let out = absolute(&a.out)?;
    ensure!(
        !out.exists(),
        "kit output already exists; use a fresh directory"
    );
    for d in ["bin", "workspace/crates/awman-cli", "payload"] {
        std::fs::create_dir_all(out.join(d))?;
    }
    let tests: BTreeSet<_> = crate::manifest::release_policy::native_tests(&a.native)?
        .into_iter()
        .collect();
    let filter = tests
        .iter()
        .map(|s| format!("test(={})", s.split_once(' ').expect("test ID").1))
        .collect::<Vec<_>>()
        .join(" | ");
    let mut compile = Command::new("cargo");
    compile
        .current_dir(root)
        .env("PATH", tool_path(root))
        .args([
            "nextest",
            "archive",
            "--locked",
            "-p",
            "awman-cli",
            "--test",
            "artifact",
            "--archive-file",
        ])
        .arg(out.join("tests.tar.zst"));
    ensure!(execute(&mut compile)? == 0, "native kit compilation failed");
    let mut companion = Command::new("cargo");
    companion.current_dir(root).args([
        "build",
        "--locked",
        "-p",
        "awman-cli",
        "--bin",
        "awman-fake-cli",
    ]);
    ensure!(
        execute(&mut companion)? == 0,
        "kit companion compilation failed"
    );

    std::fs::copy(
        std::env::current_exe()?,
        out.join("bin")
            .join(format!("xtask{}", std::env::consts::EXE_SUFFIX)),
    )?;
    std::fs::copy(
        tools_dir(root).join(format!("cargo-nextest{}", std::env::consts::EXE_SUFFIX)),
        out.join("bin")
            .join(format!("cargo-nextest{}", std::env::consts::EXE_SUFFIX)),
    )?;
    std::fs::write(out.join("workspace/Cargo.toml"), "[workspace]\n")?;
    std::fs::write(out.join("nextest.toml"), format!("nextest-version = \"{}\"\n[profile.default]\nretries = 0\nfail-fast = false\ntest-threads = 1\nslow-timeout = {{ period = \"1s\", terminate-after = {} }}\n[profile.default.junit]\npath = \"junit.xml\"\n", m.tools["nextest"].version, native.suites.iter().map(|id| m.suites[id].budget_seconds.or(m.tiers["artifact"].budget_seconds).unwrap_or(300)).max().context("artifact deadline")?))?;
    // Only the necessary fixture is visible to GuestFixtures. The runtime's
    // logical name remains guest-oci-base; evidence retains its concrete ID.
    let mut config = toml::Table::new();
    for key in ["tiers", "capabilities"] {
        let raw: toml::Table = std::fs::read_to_string(root.join("ci/gates.toml"))?.parse()?;
        config.insert(key.into(), raw[key].clone());
    }
    let mut fixtures = Vec::new();
    for id in &native.fixtures {
        let f = &m.fixtures[id];
        ensure!(
            f.pending.is_none(),
            "fixture-digest: {id} is pending publication"
        );
        let sha = f
            .sha256
            .clone()
            .filter(|s| digest::is_sha256(s))
            .context("fixture-digest: missing native fixture pin")?;
        fixtures.push(Fixture {
            id: id.clone(),
            file: f.file.clone().context("fixture file")?,
            arch: f.arch.clone().context("fixture arch")?,
            sha256: sha.clone(),
        });
        config.insert(
            "fixtures".into(),
            toml::Value::Table(toml::Table::from_iter([(
                "guest-oci-base".into(),
                toml::Value::Table(toml::Table::from_iter([
                    ("sha256".into(), sha.into()),
                    ("file".into(), f.file.clone().unwrap().into()),
                    (
                        "tiers".into(),
                        toml::Value::Array(vec!["guest".into(), "artifact".into()]),
                    ),
                ])),
            )])),
        );
    }
    let predecessor = if let Some(t) = &native.previous_release {
        let p = &m.previous_release[t];
        ensure!(
            p.pending.is_none() && p.sha256.as_deref().is_some_and(digest::is_sha256),
            "fixture-digest: predecessor pin unavailable"
        );
        config.insert(
            "previous_release".into(),
            toml::Value::try_from(BTreeMap::from([(t, p)]))?,
        );
        Some(serde_json::json!({"triple":t,"asset":p.asset,"sha256":p.sha256}))
    } else {
        None
    };
    std::fs::write(out.join("run-config.toml"), toml::to_string(&config)?)?;
    let mut listing = runner(&out, "list");
    selection(&out, &mut listing, &filter);
    listing.args(["--message-format", "json"]);
    let listing = listing.output()?;
    ensure!(
        listing.status.success(),
        "kit standalone inventory failed: {}",
        String::from_utf8_lossy(&listing.stderr)
    );
    ensure!(
        actions::expected(&serde_json::from_slice(&listing.stdout)?)? == tests,
        "kit inventory differs from required native test IDs"
    );
    std::fs::write(out.join("expected.json"), listing.stdout)?;
    std::fs::copy(
        std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .map(|p| if p.is_absolute() { p } else { root.join(p) })
            .unwrap_or_else(|| root.join("target"))
            .join("debug")
            .join(format!("awman-fake-cli{}", std::env::consts::EXE_SUFFIX)),
        out.join("payload/target/debug")
            .join(format!("awman-fake-cli{}", std::env::consts::EXE_SUFFIX)),
    )?;
    std::fs::write(
        out.join("capabilities.json"),
        serde_json::to_vec_pretty(&capability_contract(&m, native))?,
    )?;
    minimize(&out)?;
    let mut contents = BTreeMap::new();
    files(&out, &out, &mut contents)?;
    let kit = Kit {
        schema: 1,
        native_id: a.native,
        commit: a.commit,
        tree: source["tree"].as_str().context("tree")?.into(),
        triple: triple.clone(),
        manifest_sha256: m.version().into(),
        plan_sha256: digest::sha256(&plan_bytes),
        policy_sha256: crate::manifest::release_policy::digest(&m)?,
        nextest_version: m.tools["nextest"].version.clone(),
        tests,
        filter,
        files: contents,
        fixtures,
        previous_release: predecessor,
        budget_seconds: native.budget_seconds,
        socket_suffix_bytes: super::temp_root::KIT_SOCKET_SUFFIX_BYTES,
    };
    std::fs::write(out.join("kit.json"), serde_json::to_vec_pretty(&kit)?)?;
    let mut digests = kit.files.clone();
    digests.insert(
        "kit.json".into(),
        digest::sha256_file(&out.join("kit.json"))?,
    );
    std::fs::write(
        out.join("digests.json"),
        serde_json::to_vec_pretty(&digests)?,
    )?;
    Ok(ExitCode::SUCCESS)
}
pub(super) fn run(args: &[String]) -> Result<ExitCode> {
    let a = RunArgs::try_parse_from(
        std::iter::once("kit-run".to_string()).chain(args.iter().cloned()),
    )?;
    std::fs::create_dir_all(&a.out)?;
    let timing = crate::release::native::telemetry::Trace::new(
        a.out.join("timing.json"),
        Default::default(),
        crate::release::timing::Source::HostReported,
    );
    let started = awman_time::Utc::now();
    let mut result = serde_json::json!({"schema":1,"native_id":null,"commit":null,"tree":null,"artifact_sha256":a.artifact_sha256,"kit_sha256":null,"outcome":"blocked","reason":null,"reason_code":"kit-corrupt","tests":[],"host":{"os":std::env::consts::OS,"arch":std::env::consts::ARCH,"os_build":null},"started":started,"finished":null});
    let mut runtime_service: Option<RuntimeService> = None;
    let checked = (|| -> Result<()> {
        let root = a.kit.canonicalize()?;
        let kit: Kit = serde_json::from_slice(&std::fs::read(root.join("kit.json"))?)?;
        let binding = crate::release::timing::Binding {
            check_id: Some(kit.native_id.clone()),
            commit: Some(kit.commit.clone()),
            tree: Some(kit.tree.clone()),
            manifest_sha256: Some(kit.manifest_sha256.clone()),
            plan_sha256: Some(kit.plan_sha256.clone()),
            policy_sha256: Some(kit.policy_sha256.clone()),
            asset_sha256: Some(a.artifact_sha256.clone()),
            kit_metadata_sha256: Some(digest::sha256_file(&root.join("kit.json"))?),
            ..Default::default()
        };
        timing.binding(binding.clone());
        if crate::release::util::write_json(&a.out.join("timing-binding.json"), &binding).is_err() {
            eprintln!("runtime helper timing binding INCOMPLETE");
        }
        ensure!(
            crate::release::plan::NATIVE_IDS.contains(&kit.native_id.as_str()),
            "kit-corrupt: unsupported native check"
        );
        ensure!(
            a.native.as_ref().is_none_or(|id| id == &kit.native_id),
            "kit-corrupt: runner check differs"
        );
        let mut actual_files = BTreeMap::new();
        files(&root, &root, &mut actual_files)?;
        actual_files.remove("digests.json");
        let digests: BTreeMap<String, String> =
            serde_json::from_slice(&std::fs::read(root.join("digests.json"))?)?;
        ensure!(
            digests == actual_files,
            "kit-corrupt: directory digest manifest differs"
        );
        actual_files.remove("kit.json");
        ensure!(
            actual_files == kit.files,
            "kit-corrupt: missing, extra or modified runtime file"
        );
        ensure!(
            kit.schema == 1 && !kit.tests.is_empty(),
            "kit-corrupt: unsupported or empty kit"
        );
        let expected: BTreeSet<_> = crate::manifest::release_policy::native_tests(&kit.native_id)?
            .into_iter()
            .collect();
        ensure!(
            kit.tests == expected
                && kit.filter == crate::manifest::release_policy::native_filter(&kit.native_id)?,
            "kit-corrupt: required selection differs"
        );
        let essential = [
            "bin/xtask",
            "bin/cargo-nextest",
            "run-config.toml",
            "capabilities.json",
            "nextest.toml",
            "expected.json",
            "workspace/Cargo.toml",
            "payload/target/nextest/cargo-metadata.json",
            "payload/target/nextest/binaries-metadata.json",
        ];
        for name in essential {
            let name = if name.starts_with("bin/") {
                format!("{name}{}", std::env::consts::EXE_SUFFIX)
            } else {
                name.into()
            };
            ensure!(
                kit.files.contains_key(&name),
                "kit-corrupt: unbound essential file {name}"
            );
        }
        for (name, sha) in &kit.files {
            let p = Path::new(name);
            ensure!(
                !p.is_absolute()
                    && p.components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                "kit-corrupt: invalid file path"
            );
            let path = root.join(p);
            let meta = std::fs::symlink_metadata(&path)?;
            ensure!(
                meta.is_file()
                    && !meta.file_type().is_symlink()
                    && path.canonicalize()?.starts_with(&root)
                    && digest::sha256_file(&path)? == *sha,
                "kit-corrupt: file digest mismatch {name}"
            );
        }
        result["native_id"] = serde_json::json!(kit.native_id);
        result["commit"] = serde_json::json!(kit.commit);
        result["tree"] = serde_json::json!(kit.tree);
        result["kit_sha256"] = serde_json::json!(digest::sha256_file(&root.join("kit.json"))?);
        result["manifest_sha256"] = serde_json::json!(kit.manifest_sha256);
        result["plan_sha256"] = serde_json::json!(kit.plan_sha256);
        result["policy_sha256"] = serde_json::json!(kit.policy_sha256);
        artifact_input(&Options {
            artifact: Some(a.artifact.clone()),
            artifact_sha256: Some(a.artifact_sha256.clone()),
            ..Options::default()
        })?;
        ensure!(
            a.tmproot.is_absolute() && a.tmproot.is_dir(),
            "socket-budget: private temporary root required"
        );
        #[cfg(unix)]
        ensure!(
            super::temp_root::kit_guest_socket_len(&a.tmproot)?
                <= if cfg!(target_os = "macos") {
                    super::temp_root::APPLE_SOCKET_LIMIT
                } else {
                    107
                },
            "socket-budget: root too long"
        );
        for f in &kit.fixtures {
            ensure!(
                digest::sha256_file(&a.fixtures.join(&f.file))? == f.sha256,
                "fixture-digest: {}",
                f.id
            );
            verify_oci_arch(&a.fixtures.join(&f.file), &f.arch)?;
            ensure!(
                f.arch
                    == if kit.triple.starts_with("x86_64") {
                        "amd64"
                    } else {
                        "arm64"
                    },
                "fixture-digest: architecture mismatch"
            );
        }
        if let Some(p) = &kit.previous_release {
            let path = a
                .fixtures
                .join("previous-release")
                .join(p["triple"].as_str().context("predecessor target")?)
                .join(p["asset"].as_str().context("predecessor asset")?);
            ensure!(
                digest::sha256_file(&path)?
                    == p["sha256"].as_str().context("predecessor digest")?,
                "fixture-digest: predecessor mismatch"
            );
            // The same rule staging applies: refused before any upgrade
            // test starts, never discovered inside it (the v0.15.0 audit
            // script's missing chmod).
            if let Some(why) = crate::release::native::inputs::pinned_defect(
                &path,
                p["sha256"].as_str().context("predecessor digest")?,
                true,
            ) {
                anyhow::bail!("fixture-digest: predecessor unusable: {why}");
            }
        }
        let capabilities: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("capabilities.json"))?)?;
        let grants: Vec<String> = serde_json::from_value(capabilities["grants"].clone())?;
        ensure!(
            grants == crate::manifest::release_policy::native_grants(&kit.native_id)?,
            "kit-corrupt: invalid native capability grant"
        );
        #[cfg(target_os = "linux")]
        if grants.iter().any(|g| g == "hypervisor") {
            let kvm = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/kvm");
            ensure!(kvm.is_ok(), "no-hypervisor: read/write /dev/kvm required");
        }
        #[cfg(target_os = "macos")]
        if grants.iter().any(|g| g == "hypervisor") {
            let hv = Command::new("/usr/sbin/sysctl")
                .args(["-n", "kern.hv_support"])
                .output()?;
            ensure!(
                hv.status.success() && String::from_utf8_lossy(&hv.stdout).trim() == "1",
                "no-hypervisor: HVF unavailable"
            );
        }
        result["env_contract_sha256"] =
            serde_json::json!(digest::sha256_file(&root.join("capabilities.json"))?);
        result["fixtures"] = serde_json::to_value(&kit.fixtures)?;
        result["previous_release"] = serde_json::json!(kit.previous_release);
        let version = {
            let mut c = Command::new(
                root.join(format!("bin/cargo-nextest{}", std::env::consts::EXE_SUFFIX)),
            );
            c.args(["nextest", "--version"]);
            c
        }
        .output()?;
        ensure!(
            version.status.success()
                && String::from_utf8_lossy(&version.stdout).contains(&kit.nextest_version),
            "kit-corrupt: runner version mismatch"
        );
        timing.push(
            crate::release::timing::EventInput::instant("native", "check.start")
                .datum("fixture_state", "unknown")
                .datum("image_state", "unknown")
                .datum("template_state", "unknown")
                .datum("state_source", "not-observed")
                .datum("kit_deadline_seconds", kit.budget_seconds),
        );
        runtime_service = RuntimeService::probe(&kit.native_id)?;
        let resources = if let Some(service) = &runtime_service {
            result["service"] = service.identity()?;
            reserve_runtime(&a.out, &a.tmproot, service, kit.budget_seconds)?;
            if let Some(engine) = &service.engine {
                format!("docker={engine}")
            } else {
                "apple-containers".to_owned()
            }
        } else {
            grants.join(",")
        };
        let home = tempfile::tempdir_in(&a.tmproot)?;
        let isolation = super::isolation::Run::for_home(home.path().to_owned())?;
        let workspace = home.path().join("workspace");
        // Every exit from the selection below, including the deadline and
        // early errors, reaches the owned-process sweep in `finish` before
        // the run's roots are removed; a leak is a recorded failure.
        let ran = (|| -> Result<(std::process::ExitStatus, Vec<crate::evidence::schema::ResultRecord>)> {
            std::fs::create_dir_all(workspace.join("crates/awman-cli"))?;
            std::fs::write(workspace.join("Cargo.toml"), "[workspace]\n")?;
            let mut command = runner(&root, "list");
            selection_at(&root, &workspace, &mut command, &kit.filter);
            command.args(["--message-format", "json"]);
            isolation.apply(&mut command);
            let listed = command.output()?;
            ensure!(
                listed.status.success()
                    && actions::expected(&serde_json::from_slice(&listed.stdout)?)? == kit.tests,
                "kit-corrupt: relocated inventory differs"
            );
            std::fs::write(a.out.join("expected.json"), &listed.stdout)?;
            let junit_path = workspace.join("target/nextest/default/junit.xml");
            if junit_path.exists() {
                std::fs::remove_file(&junit_path)?;
            }
            let mut command = runner(&root, "run");
            selection_at(&root, &workspace, &mut command, &kit.filter);
            command.args([
                "--profile",
                "default",
                "--no-fail-fast",
                "--no-tests",
                "fail",
            ]);
            isolation.apply(&mut command);
            command
                .env("AWMAN_TEST_ARTIFACT", &a.artifact)
                .env("AWMAN_TEST_ARTIFACT_SHA256", &a.artifact_sha256)
                .env("AWMAN_TEST_FIXTURES", absolute(&a.fixtures)?)
                .env("AWMAN_TEST_RUN_CONFIG", root.join("run-config.toml"))
                .env("AWMAN_TEST_TIER", "artifact")
                .env("AWMAN_TEST_TMPROOT", &a.tmproot)
                .env("AWMAN_TEST_EVIDENCE_DIR", absolute(&a.out)?)
                .env("AWMAN_TEST_HOST_RESOURCES", &resources);
            let log = std::fs::File::create(a.out.join("runner.log"))?;
            command.stdout(log.try_clone()?).stderr(log);
            // Its own process group, so the deadline stops every descendant.
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
            let mut child = command.spawn()?;
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_secs(kit.budget_seconds);
            let status = loop {
                if let Some(status) = child.try_wait()? {
                    break status;
                }
                if std::time::Instant::now() >= deadline {
                    // Signal the group before reaping its leader, while the
                    // group ID cannot have been reused.
                    #[cfg(unix)]
                    let _ = nix::sys::signal::killpg(
                        nix::unistd::Pid::from_raw(child.id() as i32),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                    let _ = child.kill();
                    child.wait()?;
                    return Err(crate::release::error::Stop::new("timeout", "native kit deadline").into());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            };
            result["runner_log_sha256"] =
                serde_json::json!(digest::sha256_file(&a.out.join("runner.log"))?);
            result["command_exit"] = serde_json::json!(status.code());
            let xml = std::fs::read_to_string(&junit_path).context("kit-corrupt: missing JUnit")?;
            std::fs::write(a.out.join("junit.xml"), &xml)?;
            let records = junit::parse(&xml)?;
            let got: BTreeSet<_> = records.iter().map(|r| r.test.clone()).collect();
            result["tests"] = serde_json::json!(records
                .iter()
                .map(
                    |r| serde_json::json!({"id":r.test,"outcome":r.outcome,"duration_ms":r.duration_ms})
                )
                .collect::<Vec<_>>());
            result["expected_inventory_sha256"] =
                serde_json::json!(digest::sha256_file(&a.out.join("expected.json"))?);
            result["junit_sha256"] =
                serde_json::json!(digest::sha256_file(&a.out.join("junit.xml"))?);
            ensure!(got == kit.tests, "kit-corrupt: JUnit inventory differs");
            Ok((status, records))
        })();
        let cleanup_span = timing.span("check.cleanup", "kit-reconciliation-and-process-sweep");
        let runtime_cleaned = if let Some(service) = &runtime_service {
            reconcile_runtime(&a.out, &a.tmproot, service)
        } else {
            Ok(false)
        };
        let swept = isolation.finish();
        enforce_cleanup(runtime_cleaned, swept)?;
        cleanup_span.finish(crate::release::timing::Outcome::Succeeded);
        if let Some(service) = &runtime_service {
            ensure!(
                result["service"]["cli_sha256"] == digest::sha256_file(&service.cli)?,
                "service CLI changed during the check"
            );
            if a.out.join("runtime-smoke.json").exists() {
                result["runtime_smoke_sha256"] =
                    serde_json::json!(digest::sha256_file(&a.out.join("runtime-smoke.json"))?);
            }
            result["runtime_reconcile_sha256"] =
                serde_json::json!(digest::sha256_file(&a.out.join("runtime-reconcile.json"))?);
            result["runtime_owned_sha256"] =
                serde_json::json!(digest::sha256_file(&a.out.join("runtime-owned.json"))?);
        }
        let (status, records) = ran?;
        if records.iter().any(|r| r.outcome == Outcome::Blocked) {
            return Err(crate::release::error::Stop::new("native-blocked", "required test reported blocked; inspect runner.log and JUnit for the missing capability").into());
        }
        ensure!(
            status.success() && records.iter().all(|r| r.outcome == Outcome::Passed),
            "native tests failed"
        );
        Ok(())
    })();
    let code = match checked {
        Ok(()) => {
            result["outcome"] = serde_json::json!("passed");
            result["reason_code"] = serde_json::Value::Null;
            0
        }
        Err(e) => {
            let reason = format!("{e:#}");
            let code = blocked_reason(&e);
            // A service was admitted and execution exceeded its bound: this is
            // a failed runtime check, not a retryable missing prerequisite.
            let code = if result["service"].is_object() && code == Some("timeout") {
                None
            } else {
                code
            };
            result["outcome"] =
                serde_json::json!(if code.is_some() { "blocked" } else { "failed" });
            result["reason"] = serde_json::json!(reason);
            result["reason_code"] = serde_json::json!(code);
            if code.is_some() {
                2
            } else {
                1
            }
        }
    };
    let uname = |flag: &str| {
        let mut c = Command::new("/usr/bin/uname");
        c.arg(flag)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        crate::release::util::output_bounded(&mut c, None, std::time::Duration::from_secs(20))
            .ok()
            .filter(|o| o.status.success())
    };
    let os = uname("-v");
    result["host"]["hostname_sha256"] =
        serde_json::json!(uname("-n").map(|o| crate::release::util::sha256(&o.stdout)));
    result["host"]["os_build"] =
        serde_json::json!(os.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()));
    result["finished"] = serde_json::json!(awman_time::Utc::now());
    timing.helpers(&a.out);
    timing.metadata(serde_json::Map::from_iter([
        (
            "host_identity_sha256".into(),
            result["host"]["hostname_sha256"].clone(),
        ),
        (
            "host_label".into(),
            serde_json::json!(if result["native_id"]
                .as_str()
                .is_some_and(|id| id.contains("macos"))
            {
                "release-mac"
            } else {
                "release-linux"
            }),
        ),
    ]));
    timing.finish(code == 0);
    let path = a.out.join("result.json");
    let tmp = a.out.join("result.json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec_pretty(&result)?)?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    Ok(ExitCode::from(code))
}

/// Preserve the two offline environment contracts byte-for-byte; derive host grants
/// from the selected suites rather than granting every native run a hypervisor.
fn capability_contract(
    m: &Manifest,
    native: &crate::manifest::schema::Native,
) -> serde_json::Value {
    let grants: Vec<_> = ["hypervisor", "offline", "apple-containers", "docker"]
        .into_iter()
        .filter(|cap| {
            native
                .suites
                .iter()
                .any(|id| m.suites[id].requires.iter().any(|c| c == cap))
        })
        .collect();
    serde_json::json!({"schema":1,"tier":"artifact","grants":grants,"private_home":true,
        "offline_enforced":if grants.contains(&"offline") {serde_json::json!("per-child")} else {serde_json::Value::Null}})
}
fn enforce_cleanup(cleaned: Result<bool>, swept: Result<()>) -> Result<()> {
    let leaked =
        cleaned.map_err(|e| anyhow::anyhow!("runtime cleanup unverified; result void: {e:#}"))?;
    ensure!(
        !leaked,
        "owned runtime object survived its test; result void"
    );
    swept.map_err(|e| anyhow::anyhow!("owned-process cleanup failed; result void: {e:#}"))
}

fn blocked_reason(error: &anyhow::Error) -> Option<&'static str> {
    let infrastructure = ["timeout", "native-blocked"];
    let legacy = [
        "apple-service-unavailable",
        "docker-daemon-unavailable",
        "no-hypervisor",
        "fixture-digest",
        "socket-budget",
        "artifact-digest",
        "kit-corrupt",
    ];
    if let Some(stop) = error.downcast_ref::<crate::release::error::Stop>() {
        return infrastructure.into_iter().find(|code| stop.code == *code);
    }
    // Existing offline-kit diagnostics retain their prefix contract.
    let reason = format!("{error:#}");
    legacy
        .into_iter()
        .find(|code| reason.starts_with(&format!("{code}:")))
}

/// Inspect content-addressed OCI config bytes without extracting host paths.
fn verify_oci_arch(path: &Path, arch: &str) -> Result<()> {
    use std::io::Read;
    let mut archive = tar::Archive::new(std::fs::File::open(path)?);
    let mut found = false;
    let mut count = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
        count += 1;
        ensure!(count <= 100_000, "fixture-digest: oversized OCI archive");
        let name = entry.path()?.into_owned();
        ensure!(
            !name.is_absolute()
                && !name
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir)),
            "fixture-digest: unsafe OCI path"
        );
        ensure!(
            entry.header().entry_type().is_file() || entry.header().entry_type().is_dir(),
            "fixture-digest: OCI links/devices forbidden"
        );
        if entry.header().entry_type().is_file()
            && entry.size() <= 1024 * 1024
            && name.starts_with("blobs/sha256")
        {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(actual) = v["architecture"].as_str() {
                    ensure!(actual == arch, "fixture-digest: OCI architecture mismatch");
                    found = true;
                }
            }
        }
    }
    ensure!(
        found,
        "fixture-digest: OCI archive lacks an architecture config"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_kits_receive_only_required_grants() {
        let m = crate::manifest::load(&crate::gates::root()).unwrap();
        let old = serde_json::json!({"schema":1,"tier":"artifact","grants":["hypervisor","offline"],"private_home":true,"offline_enforced":"per-child"});
        for id in ["native.macos-arm64", "native.linux-x64"] {
            assert_eq!(
                serde_json::to_vec_pretty(&capability_contract(&m, &m.release.native[id])).unwrap(),
                serde_json::to_vec_pretty(&old).unwrap()
            );
        }
        for (id, grant) in [
            ("native.macos-arm64-apple", "apple-containers"),
            ("native.linux-x64-docker", "docker"),
        ] {
            assert_eq!(
                capability_contract(&m, &m.release.native[id])["grants"],
                serde_json::json!([grant])
            );
        }
    }
    #[test]
    fn prerequisites_and_deadlines_block_but_kit_or_product_defects_fail() {
        for reason in ["timeout", "native-blocked"] {
            assert_eq!(
                blocked_reason(&crate::release::error::Stop::new(reason, "prerequisite").into()),
                Some(reason)
            );
        }
        assert_eq!(
            blocked_reason(&anyhow::anyhow!("native tests failed")),
            None
        );
        assert_eq!(
            blocked_reason(&anyhow::anyhow!("kit-corrupt: missing JUnit")),
            Some("kit-corrupt")
        );
    }
    #[test]
    fn cleanup_failure_overrides_even_a_typed_blocked_primary_error() {
        for result in [
            enforce_cleanup(Ok(true), Ok(())),
            enforce_cleanup(
                Err(crate::release::error::Stop::new("timeout", "cleanup timeout").into()),
                Ok(()),
            ),
            enforce_cleanup(Ok(false), Err(anyhow::anyhow!("descendant leak"))),
        ] {
            let error = result.unwrap_err();
            assert_eq!(blocked_reason(&error), None);
        }
    }

    #[test]
    fn a_minimal_kit_ships_the_extracted_payload_once() {
        let out = tempfile::tempdir().unwrap();
        let out = out.path();
        std::fs::create_dir_all(out.join("bin")).unwrap();
        std::fs::write(out.join("bin/xtask"), "#!/bin/sh\n").unwrap();
        std::fs::write(out.join("tests.tar.zst"), "archive").unwrap();
        // Without the extracted payload the archive is the only copy: refuse.
        assert!(minimize(out)
            .unwrap_err()
            .to_string()
            .contains("kit-corrupt"));
        assert!(out.join("tests.tar.zst").exists());
        std::fs::create_dir_all(out.join("payload/target/nextest")).unwrap();
        for f in ["cargo-metadata.json", "binaries-metadata.json"] {
            std::fs::write(out.join("payload/target/nextest").join(f), "{}").unwrap();
        }
        minimize(out).unwrap();
        assert!(!out.join("tests.tar.zst").exists());
        // Non-ELF files are never rewritten.
        assert_eq!(
            std::fs::read_to_string(out.join("bin/xtask")).unwrap(),
            "#!/bin/sh\n"
        );
        let mut found = Vec::new();
        elf_executables(&out.join("payload/target"), &mut found).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn oci_fixture_architecture_is_checked_from_the_archive_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oci.tar");
        let mut tar = tar::Builder::new(std::fs::File::create(&path).unwrap());
        let config = br#"{"architecture":"amd64","os":"linux"}"#;
        let mut header = tar::Header::new_gnu();
        header.set_size(config.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        tar.append_data(&mut header, "blobs/sha256/config", config.as_slice())
            .unwrap();
        tar.finish().unwrap();
        drop(tar);
        verify_oci_arch(&path, "amd64").unwrap();
        assert!(verify_oci_arch(&path, "arm64").is_err());
    }
    #[test]
    fn native_selection_uses_standalone_metadata_and_disables_user_config() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("payload/target/nextest")).unwrap();
        std::fs::write(
            dir.path()
                .join("payload/target/nextest/cargo-metadata.json"),
            b"{}",
        )
        .unwrap();
        let mut c = runner(dir.path(), "run");
        selection(dir.path(), &mut c, "test(=signed_boot::required)");
        let args = describe(&c);
        assert!(args.contains("--cargo-metadata"));
        assert!(args.contains("--binaries-metadata"));
        assert!(args.contains("--target-dir-remap"));
        assert!(args.contains("--user-config-file none"));
        assert!(!args.contains("--archive-file"));
    }
}

/// Bounded service commands, separate from nextest's private HOME. No credentials
/// or arbitrary inherited variables are copied into this process environment.
struct RuntimeService {
    cli: PathBuf,
    runtime: &'static str,
    engine: Option<String>,
    private_home: Option<PathBuf>,
}
fn runtime_cli(name: &str) -> Result<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|p| p.join(name))
        .find(|p| p.is_file())
        .context("runtime CLI missing")?
        .canonicalize()
        .map_err(Into::into)
}
impl RuntimeService {
    fn probe(id: &str) -> Result<Option<Self>> {
        use crate::manifest::release_policy::{APPLE_NATIVE, DOCKER_NATIVE};
        let (name, runtime, prefix) = match id {
            APPLE_NATIVE => ("container", "apple", "apple-service-unavailable"),
            DOCKER_NATIVE => ("docker", "docker", "docker-daemon-unavailable"),
            _ => return Ok(None),
        };
        let cli = runtime_cli(name)
            .with_context(|| format!("{prefix}: {name} CLI missing or unreadable"))?;
        let service = Self {
            cli,
            runtime,
            private_home: None,
            engine: (runtime == "docker").then(|| {
                std::env::var("DOCKER_HOST")
                    .unwrap_or_else(|_| "unix:///var/run/docker.sock".into())
            }),
        };
        service
            .identity()
            .map_err(|e| anyhow::anyhow!("{prefix}: {e:#}"))?;
        Ok(Some(service))
    }
    fn identity(&self) -> Result<serde_json::Value> {
        let (version, server) = runtime_owned::versions(self.runtime, self)?;
        let mut value = serde_json::json!({"kind": if self.runtime == "apple" {"apple-containers"} else {"docker"},
            "cli_path":self.cli,"cli_sha256":digest::sha256_file(&self.cli)?,"cli_version":version});
        if let Some(engine) = &self.engine {
            value["server_version"] = server.into();
            value["engine"] = engine.clone().into();
        } else {
            value["service_version"] = server.into();
        }
        Ok(value)
    }
}
impl Service for RuntimeService {
    fn output(&self, args: &[&str]) -> Result<Vec<u8>> {
        let stdout = tempfile::tempfile()?;
        let stderr = tempfile::tempfile()?;
        let mut c = Command::new(&self.cli);
        c.args(args)
            .env_clear()
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        for name in [
            "HOME",
            "PATH",
            "XDG_RUNTIME_DIR",
            "TMPDIR",
            "SystemRoot",
            "DOCKER_TLS_VERIFY",
            "DOCKER_CERT_PATH",
        ] {
            if self.private_home.is_some()
                && [
                    "HOME",
                    "XDG_RUNTIME_DIR",
                    "DOCKER_TLS_VERIFY",
                    "DOCKER_CERT_PATH",
                ]
                .contains(&name)
            {
                continue;
            }
            if let Some(value) = std::env::var_os(name) {
                c.env(name, value);
            }
        }
        if let Some(home) = &self.private_home {
            c.env("HOME", home).env("USERPROFILE", home);
        }
        if let Some(engine) = &self.engine {
            c.env("DOCKER_HOST", engine);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        let mut child = c.spawn()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                #[cfg(unix)]
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(child.id() as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("runtime service command deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        // Never store CLI stderr: it may contain endpoint or login diagnostics.
        ensure!(status.success(), "runtime service command failed: {args:?}");
        use std::io::{Read, Seek};
        let mut stdout = stdout;
        stdout.rewind()?;
        ensure!(
            stdout.metadata()?.len() <= 8 * 1024 * 1024,
            "oversized runtime inventory"
        );
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}
fn reserve_runtime(
    out: &Path,
    tmproot: &Path,
    service: &RuntimeService,
    budget: u64,
) -> Result<()> {
    ensure!(
        !out.join("runtime-owned.json").exists(),
        "runtime reservation already exists; reconcile allocation before reuse"
    );
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("runtime owner randomness: {e}"))?;
    let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let owner = format!("awr-{token}");
    runtime_owned::Reservation {
        schema: 1,
        runtime: service.runtime.into(),
        project: format!("awsmoke-{token}"),
        image_tag: format!("awman-smoke/guest:{owner}"),
        label: format!("awman.release.smoke.owner={owner}"),
        owner,
        cli_path: service.cli.clone(),
        cli_sha256: digest::sha256_file(&service.cli)?,
        engine: service.engine.clone(),
        root: tmproot.canonicalize()?,
        deadline: (awman_time::Utc::now() + awman_time::Duration::seconds(budget.try_into()?))
            .to_rfc3339(),
        armed: false,
    }
    .write(out)
}
/// The same owned reservation used by native kits, for the Docker artifact
/// case selected by full coverage. This allocates names, not a passing result:
/// the test must prove absence, arm the reservation and audit actual resources.
pub(super) struct CoverageRuntime {
    service: RuntimeService,
    out: PathBuf,
    tmproot: PathBuf,
    retention: super::isolation::RootRetention,
    reconciled: bool,
}
impl CoverageRuntime {
    pub(super) fn prepare(
        out: &Path,
        tmproot: &Path,
        resources: Option<&str>,
        private_home: &Path,
        retention: super::isolation::RootRetention,
    ) -> Result<Option<Self>> {
        let grants: BTreeMap<_, _> = resources
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.split_once('=').unwrap_or((s, "")))
            .map(|(key, value)| (key.trim(), value.trim()))
            .collect();
        let Some(engine) = grants.get("docker") else {
            return Ok(None);
        };
        ensure!(
            !engine.is_empty() && !engine.contains(['\n', '\r']),
            "coverage Docker grant must name its endpoint"
        );
        let service = RuntimeService {
            cli: runtime_cli("docker")?,
            runtime: "docker",
            engine: Some((*engine).into()),
            private_home: Some(private_home.into()),
        };
        service.identity()?;
        // Matches the 90-minute full-workspace coverage job budget. It is a
        // reservation lifetime through compilation, not a test timeout change.
        reserve_runtime(out, tmproot, &service, 90 * 60)?;
        Ok(Some(Self {
            service,
            out: out.into(),
            tmproot: tmproot.into(),
            retention,
            reconciled: false,
        }))
    }
    pub(super) fn finish(&mut self) -> Result<()> {
        let cli = runtime_cli("docker");
        self.finish_with_cli(cli)
    }
    fn finish_with_cli(&mut self, cli: Result<PathBuf>) -> Result<()> {
        self.reconciled = true;
        let result = (|| {
            let mut service = validate_reserved_runtime_service(
                crate::manifest::release_policy::DOCKER_NATIVE,
                &self.out,
                &self.tmproot,
                &cli?,
            )?;
            service.private_home = self.service.private_home.clone();
            ensure!(
                service.engine == self.service.engine,
                "reserved Docker endpoint changed"
            );
            let leaked = reconcile_runtime(&self.out, &self.tmproot, &service)?;
            ensure!(!leaked, "coverage runtime objects leaked and were removed");
            Ok(())
        })();
        if result.is_err() {
            self.retention.preserve();
        }
        result
    }
}
impl Drop for CoverageRuntime {
    fn drop(&mut self) {
        if !self.reconciled {
            if let Err(error) = self.finish() {
                eprintln!(
                    "coverage runtime reconciliation failed; private root retained: {error:#}"
                );
            }
        }
    }
}

fn reconcile_runtime(out: &Path, tmproot: &Path, cli: &RuntimeService) -> Result<bool> {
    let r = runtime_owned::Reservation::read(out, tmproot)?;
    ensure!(
        r.runtime == cli.runtime,
        "reservation runtime differs from kit"
    );
    runtime_owned::reconcile(&r, cli, out)
}

fn reserved_runtime_service(native: &str, out: &Path, tmproot: &Path) -> Result<RuntimeService> {
    let name = match native {
        crate::manifest::release_policy::APPLE_NATIVE => "container",
        crate::manifest::release_policy::DOCKER_NATIVE => "docker",
        _ => anyhow::bail!("kit has no owned runtime"),
    };
    // An output document must never choose a host executable. Resolve only
    // the known runtime program, then compare its pinned identity before use.
    validate_reserved_runtime_service(native, out, tmproot, &runtime_cli(name)?)
}
fn validate_reserved_runtime_service(
    native: &str,
    out: &Path,
    tmproot: &Path,
    cli: &Path,
) -> Result<RuntimeService> {
    let r = runtime_owned::Reservation::read(out, tmproot)?;
    let expected = match native {
        crate::manifest::release_policy::APPLE_NATIVE => "apple",
        crate::manifest::release_policy::DOCKER_NATIVE => "docker",
        _ => anyhow::bail!("kit has no owned runtime"),
    };
    ensure!(
        r.runtime == expected
            && cli.canonicalize()? == r.cli_path
            && digest::sha256_file(cli)? == r.cli_sha256,
        "reserved service CLI changed; cleanup unverified"
    );
    Ok(RuntimeService {
        cli: cli.canonicalize()?,
        runtime: expected,
        engine: r.engine,
        private_home: None,
    })
}

#[derive(Parser)]
struct ReconcileArgs {
    #[arg(long)]
    kit: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    tmproot: PathBuf,
}
/// Dispatch from `test.rs`: `Some("kit-reconcile") => kit::reconcile(&args[1..])`.
pub(super) fn reconcile(args: &[String]) -> Result<ExitCode> {
    let a = ReconcileArgs::try_parse_from(
        std::iter::once("kit-reconcile".to_owned()).chain(args.iter().cloned()),
    )?;
    if !a.out.join("runtime-owned.json").exists() {
        println!("leaked=0");
        return Ok(ExitCode::SUCCESS);
    }
    let kit: Kit = serde_json::from_slice(&std::fs::read(a.kit.join("kit.json"))?)?;
    let service = reserved_runtime_service(&kit.native_id, &a.out, &a.tmproot)?;
    match reconcile_runtime(&a.out, &a.tmproot, &service) {
        Ok(_) => {
            let receipt: serde_json::Value =
                serde_json::from_slice(&std::fs::read(a.out.join("runtime-reconcile.json"))?)?;
            println!(
                "leaked={}",
                receipt["leaked"]
                    .as_u64()
                    .context("missing cleanup leak count")?
            );
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            eprintln!("runtime reconciliation failed: {e:#}");
            Ok(ExitCode::FAILURE)
        }
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::*;
    use awman_test_support::{TestCase, TestSandbox};
    #[test]
    fn coverage_without_a_named_docker_grant_never_allocates_a_reservation() {
        let s = TestSandbox::for_test(TestCase::component(
            "test::kit::runtime_tests::coverage_without_a_named_docker_grant_never_allocates_a_reservation",
        ));
        for grants in [None, Some("offline,network=loopback")] {
            let runtime = CoverageRuntime::prepare(
                &s.work(),
                &s.tmp(),
                grants,
                &s.home(),
                super::super::isolation::RootRetention::default(),
            )
            .unwrap();
            assert!(runtime.is_none());
            assert!(!s.work().join("runtime-owned.json").exists());
        }
        assert!(CoverageRuntime::prepare(
            &s.work(),
            &s.tmp(),
            Some("docker="),
            &s.home(),
            super::super::isolation::RootRetention::default(),
        )
        .is_err());
        s.finish();
    }

    #[test]
    fn changed_coverage_runtime_cli_fails_and_retains_the_private_root() {
        let s = TestSandbox::for_test(TestCase::component(
            "test::kit::runtime_tests::changed_coverage_runtime_cli_fails_and_retains_the_private_root",
        ));
        let isolation = super::super::isolation::Run::for_roots(
            s.home(),
            None,
            &super::super::temp_root::short_parent(),
        )
        .unwrap();
        let root = isolation.root_path().to_owned();
        let tmproot = isolation.temp_root();
        let retention = isolation.retention();
        let cli = s.work().join("reserved-cli");
        std::fs::write(&cli, "original private CLI").unwrap();
        let service = RuntimeService {
            cli: cli.canonicalize().unwrap(),
            runtime: "docker",
            engine: Some("unix:///private-test/docker.sock".into()),
            private_home: Some(isolation.private_home()),
        };
        reserve_runtime(&s.work(), &tmproot, &service, 60).unwrap();
        let mut runtime = CoverageRuntime {
            service,
            out: s.work(),
            tmproot,
            retention: retention.clone(),
            reconciled: false,
        };
        std::fs::write(&cli, "substituted CLI must never run").unwrap();
        let error = runtime
            .finish_with_cli(Ok(cli.canonicalize().unwrap()))
            .unwrap_err();
        assert!(format!("{error:#}").contains("changed"), "{error:#}");
        assert!(retention.is_preserved());
        isolation.finish().unwrap();
        assert!(root.is_dir());
        assert!(s.work().join("runtime-owned.json").is_file());
        assert!(!s.work().join("runtime-reconcile.json").exists());
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
        s.finish();
    }

    #[test]
    fn runtime_contracts_grant_only_their_service_and_cleanup_overrides_blocking() {
        use crate::manifest::release_policy::{APPLE_NATIVE, DOCKER_NATIVE};
        let m = crate::manifest::load(&crate::gates::root()).unwrap();
        for (id, cap) in [
            (APPLE_NATIVE, "apple-containers"),
            (DOCKER_NATIVE, "docker"),
        ] {
            let contract = capability_contract(&m, &m.release.native[id]);
            assert_eq!(contract["grants"], serde_json::json!([cap]));
            assert!(contract["offline_enforced"].is_null());
        }
        for code in ["apple-service-unavailable", "docker-daemon-unavailable"] {
            assert_eq!(
                blocked_reason(&anyhow::anyhow!("{code}: absent")),
                Some(code)
            );
        }
        for error in [
            anyhow::anyhow!("native tests failed"),
            anyhow::anyhow!("service CLI changed during the check"),
            enforce_cleanup(Ok(true), Ok(())).unwrap_err(),
            enforce_cleanup(Err(anyhow::anyhow!("unreadable listing")), Ok(())).unwrap_err(),
        ] {
            assert_eq!(blocked_reason(&error), None);
        }
    }
    struct FakeService<'a> {
        s: &'a TestSandbox,
        exe: PathBuf,
    }
    impl Service for FakeService<'_> {
        fn output(&self, args: &[&str]) -> Result<Vec<u8>> {
            let o = self.s.command(&self.exe).args(args).run();
            ensure!(o.exit.success(), "fake service failed");
            Ok(o.stdout)
        }
    }
    #[cfg(unix)]
    fn fake(s: &mut TestSandbox, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = s.bin().join("runtime-service");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        s.register_exe("runtime-service", &path);
        path
    }
    fn reservation(s: &TestSandbox, runtime: &str) -> runtime_owned::Reservation {
        let owner = "awr-0123456789abcdef";
        let cli = s.work().join("reserved-cli");
        std::fs::write(&cli, "private service identity").unwrap();
        runtime_owned::Reservation {
            schema: 1,
            runtime: runtime.into(),
            owner: owner.into(),
            cli_path: cli.canonicalize().unwrap(),
            cli_sha256: digest::sha256(b"private service identity"),
            engine: (runtime == "docker").then(|| "unix:///private-test/docker.sock".into()),
            project: "awsmoke-0123456789abcdef".into(),
            image_tag: format!("awman-smoke/guest:{owner}"),
            label: format!("awman.release.smoke.owner={owner}"),
            root: s.root().canonicalize().unwrap(),
            deadline: awman_time::Utc::now().to_rfc3339(),
            armed: true,
        }
    }
    #[test]
    #[cfg(unix)]
    fn fake_docker_reconciliation_removes_only_reserved_objects_and_records_the_leak() {
        let mut s = TestSandbox::for_test(TestCase::component("test::kit::runtime_tests::fake_docker_reconciliation_removes_only_reserved_objects_and_records_the_leak"));
        let exe = fake(
            &mut s,
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'ps --all')
 echo '{"ID":"peer","Image":"user-project:latest"}'
 test -f gone-container || echo '{"ID":"owned","Image":"awman-awsmoke-0123456789abcdef-claude:latest"}' ;;
'image ls') test -f gone-image || echo '{"Repository":"awman-smoke/guest","Tag":"awr-0123456789abcdef"}' ;;
'rm --force') test "$3" = owned || exit 4; touch gone-container ;;
'image rm') test "$3" = awman-smoke/guest:awr-0123456789abcdef || exit 5; touch gone-image ;;
*) exit 8 ;;
esac
exit 0
"#,
        );
        let r = reservation(&s, "docker");
        r.write(&s.work()).unwrap();
        let cli = FakeService { s: &s, exe };
        assert!(runtime_owned::reconcile(&r, &cli, &s.work()).unwrap());
        assert!(!runtime_owned::reconcile(&r, &cli, &s.work()).unwrap());
        assert_eq!(runtime_owned::inventory(&r, &cli).unwrap().len(), 0);
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(s.work().join("runtime-reconcile.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record["leaked"], 0);
        assert_eq!(record["verified"], true);
        drop(cli);
        s.finish();
    }

    #[test]
    #[cfg(unix)]
    fn failed_removal_command_is_not_erased_by_an_empty_followup_inventory() {
        let mut s = TestSandbox::for_test(TestCase::component("test::kit::runtime_tests::failed_removal_command_is_not_erased_by_an_empty_followup_inventory"));
        let exe = fake(
            &mut s,
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
case "$1 $2" in
'ps --all') test -f present || exit 0; echo '{"ID":"owned","Image":"awman-awsmoke-0123456789abcdef-claude:latest"}' ;;
'image ls') ;;
'rm --force') rm -f present; exit 17 ;;
'image rm') ;;
*) exit 8 ;;
esac
"#,
        );
        std::fs::write(s.bin().join("present"), b"owned").unwrap();
        let r = reservation(&s, "docker");
        r.write(&s.work()).unwrap();
        let cli = FakeService { s: &s, exe };
        assert!(runtime_owned::reconcile(&r, &cli, &s.work()).is_err());
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(s.work().join("runtime-reconcile.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record["remaining"], 0);
        assert_eq!(record["verified"], false);
        assert_eq!(record["removal_errors"].as_array().unwrap().len(), 1);
        s.finish();
    }
    #[test]
    #[cfg(unix)]
    fn unarmed_occupied_names_and_unreadable_listings_never_authorize_removal() {
        let mut s = TestSandbox::for_test(TestCase::component("test::kit::runtime_tests::unarmed_occupied_names_and_unreadable_listings_never_authorize_removal"));
        let exe = fake(
            &mut s,
            r#"#!/bin/sh
case "$1 $2" in
'list --all') echo '[{"configuration":{"id":"owned","image":{"reference":"awman-awsmoke-0123456789abcdef-claude:latest"}}}]' ;;
'image list') echo '[]' ;;
*) exit 9 ;;
esac
"#,
        );
        let mut r = reservation(&s, "apple");
        r.armed = false;
        let cli = FakeService {
            s: &s,
            exe: exe.clone(),
        };
        assert!(!runtime_owned::reconcile(&r, &cli, &s.work()).unwrap());
        assert_eq!(
            runtime_owned::inventory(&r, &cli).unwrap().len(),
            1,
            "the pre-existing container must be preserved"
        );
        drop(cli);
        let exe = fake(&mut s, "#!/bin/sh\necho invalid-json\n");
        let cli = FakeService { s: &s, exe };
        assert!(runtime_owned::reconcile(&r, &cli, &s.work()).is_err());
        drop(cli);
        s.finish();
    }
    #[test]
    #[cfg(unix)]
    fn fake_service_probe_requires_a_server_and_versions_never_count_as_a_session() {
        let mut s = TestSandbox::for_test(TestCase::component("test::kit::runtime_tests::fake_service_probe_requires_a_server_and_versions_never_count_as_a_session"));
        let exe = fake(
            &mut s,
            r#"#!/bin/sh
case "$1 $2" in
'--version ') echo 'container 0.12.0' ;;
'system status') echo 'apiserver is running' ;;
'system version') echo '{"appName":"container CLI","version":"0.12.0","server":{"version":"0.12.0"}}' ;;
'version --format') echo '28.0.0' ;;
*) exit 9 ;;
esac
"#,
        );
        let cli = FakeService { s: &s, exe };
        assert_eq!(runtime_owned::versions("apple", &cli).unwrap().1, "0.12.0");
        assert_eq!(runtime_owned::versions("docker", &cli).unwrap().1, "28.0.0");
        let rows = r#"[{"appName":"container","version":"0.12.0"},{"appName":"container-apiserver","version":"0.13.0"}]"#;
        let script = format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo container; elif [ \"$2\" = version ]; then echo '{rows}'; elif [ \"$2\" = status ]; then exit 0; else exit 9; fi\n");
        std::fs::write(&cli.exe, script).unwrap();
        assert_eq!(runtime_owned::versions("apple", &cli).unwrap().1, "0.13.0");
        // Read-only probes cannot produce an attested session or clean inventory.
        assert!(!s.work().join("runtime-smoke.json").exists());
        assert!(runtime_owned::inventory(&reservation(&s, "docker"), &cli).is_err());
        drop(cli);
        let exe = fake(
            &mut s,
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo client-only; exit 0; fi\nexit 1\n",
        );
        let cli = FakeService { s: &s, exe };
        for runtime in ["apple", "docker"] {
            assert!(runtime_owned::versions(runtime, &cli).is_err());
        }
        drop(cli);
        s.finish();
    }
    #[test]
    fn local_archive_conversion_preserves_every_pinned_blob_and_owns_only_the_new_tag() {
        use awman_test_support::fixtures::OciImageBuilder;
        use std::io::Read;
        fn members(path: &Path) -> BTreeMap<String, Vec<u8>> {
            tar::Archive::new(std::fs::File::open(path).unwrap())
                .entries()
                .unwrap()
                .map(|e| {
                    let mut e = e.unwrap();
                    let path = e.path().unwrap().to_string_lossy().into_owned();
                    let mut bytes = Vec::new();
                    e.read_to_end(&mut bytes).unwrap();
                    (path, bytes)
                })
                .collect()
        }
        let s = TestSandbox::for_test(TestCase::component("test::kit::runtime_tests::local_archive_conversion_preserves_every_pinned_blob_and_owns_only_the_new_tag"));
        let source = s.work().join("pinned.tar");
        OciImageBuilder::new()
            .ref_name("awman-test/guest:fixture")
            .layer(&[("etc/proof", b"pinned")])
            .build()
            .write_archive(&source);
        let original = digest::sha256_file(&source).unwrap();
        let before = members(&source);
        let tag = "awman-smoke/guest:awr-0123456789abcdef";
        for docker in [false, true] {
            let target = s.work().join("private.tar");
            runtime_owned::private_archive(&source, &target, tag, docker).unwrap();
            let after = members(&target);
            for (path, bytes) in &before {
                if path.starts_with("blobs/") {
                    assert_eq!(after.get(path), Some(bytes));
                }
            }
            if docker {
                let manifest: serde_json::Value =
                    serde_json::from_slice(&after["manifest.json"]).unwrap();
                assert_eq!(manifest[0]["RepoTags"], serde_json::json!([tag]));
                assert!(after.contains_key(manifest[0]["Config"].as_str().unwrap()));
                for layer in manifest[0]["Layers"].as_array().unwrap() {
                    assert!(after.contains_key(layer.as_str().unwrap()));
                }
                assert!(!after.contains_key("index.json"));
            } else {
                let index: serde_json::Value =
                    serde_json::from_slice(&after["index.json"]).unwrap();
                assert_eq!(
                    index["manifests"][0]["annotations"]["org.opencontainers.image.ref.name"],
                    tag
                );
            }
            assert_eq!(digest::sha256_file(&source).unwrap(), original);
        }
        s.finish();
    }
    #[test]
    fn recovery_uses_the_reserved_engine_and_rejects_changed_cli_bytes() {
        let s = TestSandbox::for_test(TestCase::component("test::kit::runtime_tests::recovery_uses_the_reserved_engine_and_rejects_changed_cli_bytes"));
        let r = reservation(&s, "docker");
        r.write(&s.work()).unwrap();
        let recovered = validate_reserved_runtime_service(
            crate::manifest::release_policy::DOCKER_NATIVE,
            &s.work(),
            s.root(),
            &r.cli_path,
        )
        .unwrap();
        assert_eq!(recovered.engine, r.engine);
        assert_eq!(recovered.cli, r.cli_path);
        let other_cli = s.work().join("other-cli");
        std::fs::write(&other_cli, "private service identity").unwrap();
        assert!(
            validate_reserved_runtime_service(
                crate::manifest::release_policy::DOCKER_NATIVE,
                &s.work(),
                s.root(),
                &other_cli
            )
            .is_err(),
            "a reservation cannot redirect the resolved runtime executable"
        );
        assert!(validate_reserved_runtime_service(
            crate::manifest::release_policy::APPLE_NATIVE,
            &s.work(),
            s.root(),
            &r.cli_path
        )
        .is_err());
        std::fs::write(&r.cli_path, "replacement executable").unwrap();
        assert!(validate_reserved_runtime_service(
            crate::manifest::release_policy::DOCKER_NATIVE,
            &s.work(),
            s.root(),
            &r.cli_path
        )
        .is_err());
        s.finish();
    }
    #[test]
    fn reservation_rejects_foreign_roots_tags_and_projects() {
        let s = TestSandbox::for_test(TestCase::component(
            "test::kit::runtime_tests::reservation_rejects_foreign_roots_tags_and_projects",
        ));
        let r = reservation(&s, "docker");
        r.write(&s.work()).unwrap();
        runtime_owned::Reservation::read(&s.work(), s.root()).unwrap();
        for field in 0..6 {
            let mut bad = r.clone();
            match field {
                0 => bad.root = s.work(),
                1 => bad.image_tag = "user-image:latest".into(),
                2 => bad.project = "user-project".into(),
                3 => bad.engine = None,
                4 => bad.cli_path = PathBuf::from("relative-cli"),
                _ => bad.cli_sha256 = "invalid".into(),
            }
            bad.write(&s.work()).unwrap();
            assert!(runtime_owned::Reservation::read(&s.work(), s.root()).is_err());
        }
        s.finish();
    }
}
