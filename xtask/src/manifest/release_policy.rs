//! Publication obligations and the independently reviewed coverage floor.
use super::{validate::cells, Manifest};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeSet;

pub const RELEASE_SUITES: &[&str] = &[
    "component-security",
    "component-parity-builtin",
    "boundary-offline",
    "xtask-release-contract",
];
pub const APPLE_NATIVE: &str = "native.macos-arm64-apple";
pub const DOCKER_NATIVE: &str = "native.linux-x64-docker";
pub const APPLE_SUITE: &str = "artifact-apple-smoke";
pub const DOCKER_SUITE: &str = "artifact-docker-smoke";
/// Budget of each native guest boot check; `release::plan` enforces the same value.
pub const BOOT_BUDGET_SECONDS: u64 = 600;
/// Independently checked grants; kit documents cannot widen host access.
pub fn native_grants(id: &str) -> Result<&'static [&'static str]> {
    Ok(match id {
        "native.macos-arm64" | "native.linux-x64" => &["hypervisor", "offline"],
        APPLE_NATIVE => &["apple-containers"],
        DOCKER_NATIVE => &["docker"],
        _ => anyhow::bail!("unknown native obligation {id}"),
    })
}
pub fn native_tests(id: &str) -> Result<Vec<String>> {
    for (native, module) in [
        (APPLE_NATIVE, "apple_smoke"),
        (DOCKER_NATIVE, "docker_smoke"),
    ] {
        if id == native {
            return Ok(vec![format!("awman-cli::artifact {module}::exact_asset_runs_a_synthetic_session_in_an_owned_container")]);
        }
    }
    let names: &[&str] = match id {
        "native.macos-arm64" => &[
            "signed_artifact_runs_an_offline_session",
            "signed_artifact_upgrades_previous_state_offline",
        ],
        "native.linux-x64" => &["linux_artifact_runs_an_offline_session"],
        _ => anyhow::bail!("unknown native obligation {id}"),
    };
    Ok(names
        .iter()
        .map(|n| format!("awman-cli::artifact signed_boot::{n}"))
        .collect())
}
pub fn validate(m: &Manifest) -> Result<()> {
    ensure!(
        m.release.assets
            == [
                "awman-linux-amd64",
                "awman-linux-arm64",
                "awman-macos-arm64",
                "awman-windows-amd64.exe"
            ],
        "all four shipping assets are required"
    );
    {
        let (id, platform, features) = ("linux-x64-default", "linux-x64", "default");
        let b = m.builds.get(id).context("missing release CI build")?;
        ensure!(
            b.platform == platform
                && b.features == features
                && b.profile == "test"
                && b.kind == "test",
            "release CI build features/platform changed: {id}"
        );
    }
    for (id, triple, features) in [
        ("linux-x64-release", "x86_64-unknown-linux-gnu", "builtin"),
        (
            "linux-arm64-release",
            "aarch64-unknown-linux-gnu",
            "default",
        ),
        ("macos-arm64-release", "aarch64-apple-darwin", "builtin"),
        ("windows-x64-release", "x86_64-pc-windows-msvc", "default"),
    ] {
        let b = m.builds.get(id).context("missing shipping build")?;
        ensure!(
            m.platforms[&b.platform].triple == triple
                && b.features == features
                && b.profile == "release"
                && b.kind == "release",
            "shipping build features/platform changed: {id}"
        );
    }
    ensure!(
        m.release_critical.iter().all(|s| s.not_overridable),
        "release-critical results cannot be overridden"
    );
    let switch_tests: BTreeSet<_> = m.shipped_switch.iter().map(|s| s.proof.clone()).collect();
    ensure!(
        m.release_critical
            .iter()
            .any(|s| s.id == "artifact.access-reduction"
                && s.tests.iter().cloned().collect::<BTreeSet<_>>() == switch_tests),
        "exact-asset access reduction catalogue differs from shipped switches"
    );
    let release = &m.gates["release"];
    ensure!(
        release.includes.is_empty() && release.requires_gate.is_none(),
        "release must not inherit broad gates"
    );
    let expected: BTreeSet<_> = RELEASE_SUITES
        .iter()
        .map(|s| format!("{s}@linux-x64-default"))
        .collect();
    ensure!(
        cells(m, "release")?
            .iter()
            .map(|c| c.id.clone())
            .collect::<BTreeSet<_>>()
            == expected,
        "release cell set differs from reviewed policy"
    );
    ensure!(
        m.gates["native-diagnostic"].execution.as_deref() == Some("operator"),
        "native-diagnostic requires operator execution"
    );
    ensure!(
        m.release.gate == "release" && m.release.workflow == ".github/workflows/release.yml",
        "invalid release gate/workflow"
    );
    ensure!(
        m.release.smoke_suites
            == [
                "artifact-smoke",
                "artifact-entrypoints",
                "artifact-switches"
            ],
        "exact-asset smoke set changed"
    );
    ensure!(
        m.release.evidence_valid_days > 0
            && i64::from(m.release.retention_days) >= m.release.evidence_valid_days,
        "invalid evidence validity/retention"
    );
    ensure!(
        m.release.native.len() == 4,
        "exactly four required native checks must remain registered"
    );
    for (id, asset, suite, fixture, arch) in [
        (
            "native.macos-arm64",
            "awman-macos-arm64",
            "artifact-signed-boot",
            "guest-oci-base",
            "arm64",
        ),
        (
            "native.linux-x64",
            "awman-linux-amd64",
            "artifact-linux-boot",
            "guest-oci-base-amd64",
            "amd64",
        ),
    ] {
        let n = m
            .release
            .native
            .get(id)
            .context("missing native obligation")?;
        ensure!(
            n.required
                && n.asset == asset
                && n.suites == [suite]
                && n.fixtures == [fixture]
                // The release plan reader pins the same boot budget.
                && n.budget_seconds == BOOT_BUDGET_SECONDS,
            "invalid required native obligation {id}"
        );
        ensure!(
            ["local", "ssh"].contains(&n.host.as_str()),
            "invalid native host"
        );
        ensure!(
            m.fixtures
                .get(fixture)
                .context("missing native fixture")?
                .arch
                .as_deref()
                == Some(arch),
            "native fixture architecture mismatch"
        );
        let expected_previous = if id == "native.macos-arm64" {
            Some("aarch64-apple-darwin")
        } else {
            None
        };
        ensure!(
            n.previous_release.as_deref() == expected_previous,
            "native predecessor selection changed"
        );
        if let Some(previous) = &n.previous_release {
            ensure!(
                m.previous_release.contains_key(previous),
                "missing native predecessor pin"
            );
        }
        let tests = native_tests(id)?;
        ensure!(
            m.release_critical.iter().any(|s| s.suite == suite
                && s.not_overridable
                && tests.iter().all(|t| s.tests.contains(t))),
            "missing native critical test IDs"
        );
    }
    for (id, asset, host, suite, fixture, arch, cap, group, critical) in [
        (
            APPLE_NATIVE,
            "awman-macos-arm64",
            "local",
            APPLE_SUITE,
            "guest-oci-base",
            "arm64",
            "apple-containers",
            "apple",
            "artifact.apple-container-session",
        ),
        (
            DOCKER_NATIVE,
            "awman-linux-amd64",
            "ssh",
            DOCKER_SUITE,
            "guest-oci-base-amd64",
            "amd64",
            "docker",
            "docker",
            "artifact.docker-container-session",
        ),
    ] {
        let n = m
            .release
            .native
            .get(id)
            .context("missing runtime native obligation")?;
        ensure!(
            n.required
                && n.asset == asset
                && n.host == host
                && n.suites == [suite]
                && n.fixtures == [fixture]
                && n.previous_release.is_none()
                && n.budget_seconds == 480,
            "invalid runtime native obligation {id}"
        );
        ensure!(
            m.fixtures
                .get(fixture)
                .context("missing runtime fixture")?
                .arch
                .as_deref()
                == Some(arch),
            "runtime fixture architecture mismatch"
        );
        let s = m.suites.get(suite).context("missing runtime suite")?;
        ensure!(
            s.tier == "artifact"
                && s.kind == "nextest"
                && s.package.as_deref() == Some("awman-cli")
                && s.target.as_deref() == Some("test:artifact")
                && s.contracts == [suite]
                && s.requires == [cap, "guest-fixtures"]
                && s.budget_seconds == Some(420)
                && s.serial
                && s.group.as_deref() == Some(group)
                && s.filter.as_deref() == Some(native_filter(id)?.as_str()),
            "invalid runtime suite {suite}"
        );
        let tests = native_tests(id)?;
        ensure!(
            m.release_critical
                .iter()
                .filter(|c| c.suite == suite)
                .count()
                == 1,
            "runtime critical inventory must have one declaration"
        );
        ensure!(
            m.release_critical.iter().any(|c| c.id == critical
                && c.suite == suite
                && c.not_overridable
                && c.tests == tests
                && c.gates.is_empty()),
            "runtime critical test inventory differs: {id}"
        );
    }
    for (id, other) in &m.suites {
        for (cap, suite) in [("docker", DOCKER_SUITE), ("apple-containers", APPLE_SUITE)] {
            ensure!(
                other.tier != "artifact" || id == suite || !other.requires.iter().any(|c| c == cap),
                "runtime artifact grant restricted to {suite}"
            );
        }
    }
    for gate in m.gates.keys() {
        ensure!(
            !cells(m, gate)?
                .iter()
                .any(|c| [APPLE_SUITE, DOCKER_SUITE].contains(&c.suite.as_str())),
            "runtime smoke is native-only"
        );
    }
    ensure!(
        m.overrides.iter().all(|o| o.gate != "release"),
        "release overrides forbidden"
    );
    for asset in &m.release.assets {
        let builds: Vec<_> = m
            .builds
            .values()
            .filter(|b| b.asset.as_ref() == Some(asset))
            .collect();
        ensure!(
            builds.len() == 1
                && builds[0].builder == "hosted"
                && m.platforms[&builds[0].platform].trust == "hosted",
            "asset {asset} requires one hosted builder"
        );
    }
    Ok(())
}

/// What decides which images are published, and the workflows that push and
/// tag them.
const IMAGE_POLICY_INPUTS: [&str; 3] = [
    crate::images::list::LIST_PATH,
    ".github/workflows/images.yml",
    ".github/workflows/images-tag.yml",
];

/// Publication-critical policy, independently comparable when main advances.
/// Advisory nightly scheduling does not invalidate passing release work.
pub fn digest(m: &Manifest) -> Result<String> {
    use std::collections::BTreeMap;
    let cells = cells(m, "release")?;
    let builds: BTreeSet<_> = cells
        .iter()
        .map(|c| c.build.as_str())
        .chain(
            m.builds
                .iter()
                .filter(|(_, b)| b.kind == "release")
                .map(|(id, _)| id.as_str()),
        )
        .collect();
    let suites: BTreeSet<_> = cells
        .iter()
        .map(|c| c.suite.as_str())
        .chain(m.release.smoke_suites.iter().map(String::as_str))
        .chain(
            m.release
                .native
                .values()
                .flat_map(|n| n.suites.iter().map(String::as_str)),
        )
        .collect();
    let build_policy: BTreeMap<_, _> = builds.iter().map(|id| (*id, &m.builds[*id])).collect();
    let suite_policy: BTreeMap<_, _> = suites.iter().map(|id| (*id, &m.suites[*id])).collect();
    let platforms: BTreeMap<_, _> = build_policy
        .values()
        .map(|b| (&b.platform, &m.platforms[&b.platform]))
        .collect();
    let fixtures: BTreeMap<_, _> = m
        .release
        .native
        .values()
        .flat_map(|n| &n.fixtures)
        .map(|id| (id, &m.fixtures[id]))
        .collect();
    let previous: BTreeMap<_, _> = m
        .release
        .native
        .values()
        .filter_map(|n| n.previous_release.as_ref())
        .map(|id| (id, &m.previous_release[id]))
        .collect();
    let mut source_inputs = BTreeMap::new();
    if !m.root.as_os_str().is_empty() {
        let mut paths = vec![
            "aspec/architecture/security.md",
            "rust-toolchain.toml",
            ".config/nextest.toml",
            ".github/workflows/ci.yml",
            ".github/workflows/release.yml",
        ];
        // Only for a checkout that publishes images: the digest of an older
        // checkout, which this controller also computes, must not change.
        if crate::gates::release_plan::image_list(&m.root)?.is_some() {
            paths.extend(IMAGE_POLICY_INPUTS);
        }
        for path in paths {
            let path_on_disk = m.root.join(path);
            source_inputs.insert(
                path,
                if path_on_disk.exists() {
                    Some(crate::evidence::digest::sha256_file(&path_on_disk)?)
                } else {
                    None
                },
            );
        }
    }
    crate::evidence::digest::input_digest(&serde_json::json!({
        "schema":2,"release":m.release,"cells":cells,"builds":build_policy,"platforms":platforms,
        "features":m.features,"suites":suite_policy,"tiers":m.tiers,"tools":m.tools["nextest"],
        "fixtures":fixtures,"previous_release":previous,"critical":m.release_critical,
        "switches":m.shipped_switch,"quarantine":m.quarantine,"overrides":m.overrides,
        "test_env":m.test_env,"source_inputs":source_inputs
    }))
}

/// Stable exact test selection shared by kit production and qualification evidence.
pub fn native_filter(id: &str) -> Result<String> {
    let mut tests = native_tests(id)?;
    tests.sort();
    Ok(tests
        .iter()
        .map(|t| format!("test(={})", t.split_once(' ').unwrap().1))
        .collect::<Vec<_>>()
        .join(" | "))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn manifest() -> Manifest {
        crate::manifest::parse(include_bytes!("../../../ci/gates.toml")).unwrap()
    }
    #[test]
    fn native_inventory_and_grants_are_narrow() {
        let m = manifest();
        validate(&m).unwrap();
        assert_eq!(m.release.native.values().filter(|n| n.required).count(), 4);
        assert_eq!(m.release.native.len(), 4);
        for (id, suite, cap, module) in [
            (APPLE_NATIVE, APPLE_SUITE, "apple-containers", "apple_smoke"),
            (DOCKER_NATIVE, DOCKER_SUITE, "docker", "docker_smoke"),
        ] {
            assert_eq!(native_grants(id).unwrap(), [cap]);
            assert_eq!(m.release.native[id].suites, [suite]);
            assert_eq!(native_tests(id).unwrap(), [format!("awman-cli::artifact {module}::exact_asset_runs_a_synthetic_session_in_an_owned_container")]);
            assert_eq!(
                native_filter(id).unwrap(),
                m.suites[suite].filter.clone().unwrap()
            );
        }
        assert!(native_grants("native.windows").is_err());
        assert!(native_tests("native.linux-arm64").is_err());
    }
    #[test]
    fn runtime_inventory_and_native_hosts_cannot_be_widened_or_waived() {
        for (id, suite, other) in [
            (APPLE_NATIVE, APPLE_SUITE, "docker"),
            (DOCKER_NATIVE, DOCKER_SUITE, "apple-containers"),
        ] {
            for field in 0..8 {
                let mut m = manifest();
                let n = m.release.native.get_mut(id).unwrap();
                match field {
                    0 => n.required = false,
                    1 => n.host = "other".into(),
                    2 => n.asset = "awman-linux-arm64".into(),
                    3 => n.budget_seconds += 1,
                    4 => n.suites.push("artifact-smoke".into()),
                    5 => n.previous_release = Some("aarch64-apple-darwin".into()),
                    6 => m.suites.get_mut(suite).unwrap().requires.push(other.into()),
                    _ => m.suites.get_mut(suite).unwrap().filter = Some("all()".into()),
                }
                assert!(validate(&m).is_err(), "{id}: {field}");
            }
            let mut m = manifest();
            m.release_critical
                .iter_mut()
                .find(|c| c.suite == suite)
                .unwrap()
                .tests
                .push("awman-cli::artifact unexpected".into());
            assert!(validate(&m).is_err());
            let mut m = manifest();
            m.gates.get_mut("release").unwrap().cells[0]
                .suites
                .push(suite.into());
            assert!(validate(&m).is_err());
        }
        for cap in ["apple-containers", "docker"] {
            let mut m = manifest();
            m.suites
                .get_mut("artifact-smoke")
                .unwrap()
                .requires
                .push(cap.into());
            assert!(validate(&m).is_err());
        }
    }
    #[test]
    fn boot_budgets_match_what_the_release_plan_reader_enforces() {
        let m = manifest();
        for id in ["native.macos-arm64", "native.linux-x64"] {
            assert_eq!(m.release.native[id].budget_seconds, BOOT_BUDGET_SECONDS);
            let mut changed = m.clone();
            changed.release.native.get_mut(id).unwrap().budget_seconds += 100;
            assert!(validate(&changed).is_err(), "{id}");
        }
    }
    #[test]
    fn image_inputs_are_bound_only_for_a_checkout_that_lists_images() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = manifest();
        m.root = dir.path().into();
        let put = |path: &str, text: &str| {
            let to = dir.path().join(path);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::write(to, text).unwrap();
        };
        // Without a list, an image workflow is not a policy input.
        let before = digest(&m).unwrap();
        put(".github/workflows/images.yml", "one");
        assert_eq!(before, digest(&m).unwrap());
        let plan = crate::gates::release_plan::create(&m).unwrap();
        assert!(plan.get("images").is_none());
        // With one, the list and both workflows are.
        let root = crate::gates::root();
        put(
            crate::images::list::LIST_PATH,
            &std::fs::read_to_string(root.join(crate::images::list::LIST_PATH)).unwrap(),
        );
        for entry in std::fs::read_dir(root.join("templates")).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                let name = entry.file_name().into_string().unwrap();
                put(
                    &format!("templates/{name}"),
                    &std::fs::read_to_string(entry.path()).unwrap(),
                );
            }
        }
        let listed = digest(&m).unwrap();
        assert_ne!(before, listed);
        put(".github/workflows/images.yml", "two");
        assert_ne!(listed, digest(&m).unwrap());
        let plan = crate::gates::release_plan::create(&m).unwrap();
        assert_eq!(plan["images"][0]["name"], "awman-base");
        crate::release::plan::Plan::parse(&serde_json::to_vec(&plan).unwrap()).unwrap();
    }
    #[test]
    fn runtime_changes_are_bound_into_policy_digest() {
        let m = manifest();
        let before = digest(&m).unwrap();
        let mut other = m.clone();
        other.suites.get_mut(APPLE_SUITE).unwrap().filter = Some("all()".into());
        assert_ne!(before, digest(&other).unwrap());
    }
}
