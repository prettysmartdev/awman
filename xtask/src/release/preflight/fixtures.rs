//! Run the registered product resolver regression; xtask does not link awman.
use super::exercise::output;
use crate::release::{
    error::{Step, Stop},
    world::World,
};
use std::{
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
pub const TEST: &str =
    "data::release_fixtures::native_fixture_configs_load_through_the_production_resolver";
pub fn check(w: &World, source: &Path, commit: &str, dir: &Path, deadline: Duration) -> Step {
    if !w.production {
        return Ok(());
    }
    crate::release::util::private_dir(dir)?;
    let isolated = crate::test::isolation::Run::new()
        .map_err(|e| Stop::new("fixture-config-invalid", e.to_string()))?;
    let expires = Instant::now() + deadline;
    // Share the existing build cache when the admitted main checkout still
    // contains exactly R. A resume with changed source uses the frozen checkout.
    let checkout = crate::gates::root();
    // gates::root can name a different checkout from the active Source (for
    // example a relocated xtask). Verify that directory's bytes, not a head
    // read from some other clone, before choosing its build cache.
    let probe = |args: &[&str]| {
        let mut git = Command::new("git");
        git.current_dir(&checkout)
            .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
            .args(args);
        isolated.apply(&mut git);
        output(
            &mut git,
            expires.min(Instant::now() + Duration::from_secs(20)),
            &w.interrupted,
            dir,
        )
    };
    let at_commit = probe(&["rev-parse", "HEAD"]).is_ok_and(|out| {
        out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == commit
    });
    let clean = at_commit
        && probe(&["status", "--porcelain", "--untracked-files=no"])
            .is_ok_and(|out| out.status.success() && out.stdout.is_empty());
    let source = if clean { checkout.as_path() } else { source };
    let mut c = Command::new("cargo");
    c.current_dir(source).args([
        "test",
        "--locked",
        "-p",
        "awman-cli",
        "--test",
        "component",
        "--",
        "--exact",
        TEST,
    ]);
    isolated.apply(&mut c);
    let result = output(&mut c, expires, &w.interrupted, dir);
    isolated
        .finish()
        .map_err(|e| Stop::new("preflight-cleanup-unverified", e.to_string()))?;
    let out = result.map_err(|error| {
        if error.code == "timeout" {
            error.with_remedy("run make test once to warm the build, then run the same command")
        } else {
            error
        }
    })?;
    if !out.status.success() {
        return Err(Stop::new(
            "fixture-config-invalid",
            "actual native fixture documents failed the production resolver regression",
        ));
    }
    // A renamed filter must not silently succeed with zero tests.
    if !String::from_utf8_lossy(&out.stdout).contains("1 passed") {
        return Err(Stop::new(
            "fixture-config-invalid",
            "registered fixture resolver test did not execute",
        ));
    }
    Ok(())
}
