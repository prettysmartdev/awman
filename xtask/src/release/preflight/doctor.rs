//! Doctor is optional. Its scratch contains diagnostics, never release attempt state.
use super::{
    catalog::Scope,
    record::Mode,
    runner::{run_checks, Request},
    Remaining,
};
use crate::release::{
    error::{Step, Stop},
    journal::StateRoot,
    plan::Plan,
    util::{private_dir, valid_ssh_destination, valid_version},
    world::World,
};
pub struct DoctorOptions {
    pub version: Option<String>,
    pub linux_host: Option<String>,
    pub rehearse: bool,
    pub exercise: bool,
    pub canonical_repo: Option<String>,
}
pub fn run(w: &World, root: &StateRoot, opts: &DoctorOptions) -> Step {
    let repo = w.forge.repo()?;
    if opts
        .canonical_repo
        .as_ref()
        .is_some_and(|r| r != &repo.full_name)
        || w.source.origin_repo()? != repo.full_name
    {
        return Err(Stop::new(
            "wrong-repo",
            format!(
                "doctor origin {} does not match the selected repository",
                repo.full_name
            ),
        ));
    }
    if !repo.can_push {
        return Err(Stop::new(
            "gh-auth",
            format!("this login cannot push to {}", repo.full_name),
        ));
    }
    let head = w.source.head()?;
    let version = opts
        .version
        .clone()
        .map(Ok)
        .unwrap_or_else(|| super::version_at(w, &head.commit))?;
    if !valid_version(&version) {
        return Err(Stop::new("usage", "VERSION must be vX.Y.Z"));
    }
    let linux = opts
        .linux_host
        .clone()
        .or_else(|| w.source.config_get("awman.release.linuxHost"));
    if linux.as_deref().is_some_and(|h| !valid_ssh_destination(h)) {
        return Err(Stop::new(
            "usage",
            "LINUX_HOST must be a plain SSH destination",
        ));
    }
    let scratch = root.root.join("doctor");
    private_dir(&scratch)?;
    let src = w.source.checkout(&head.commit, &scratch.join("src"))?;
    let result = (|| {
        let (plan, sha) = Plan::parse(&w.tools.release_plan(&src)?)?;
        let remaining = Remaining {
            phases: crate::release::journal::PHASES.iter().copied().collect(),
            natives: plan.native.iter().map(|n| n.id.as_str()).collect(),
        };
        let mut command = format!("make release-doctor VERSION={version}");
        if let Some(host) = &opts.linux_host {
            command.push_str(&format!(" LINUX_HOST={host}"));
        }
        if opts.exercise {
            command.push_str(" EXERCISE=1");
        }
        if opts.rehearse {
            command.push_str(" REHEARSE=1");
        }
        let report = run_checks(
            w,
            &Request {
                mode: if opts.exercise {
                    Mode::Exercise
                } else {
                    Mode::Inspect
                },
                repo: &repo,
                scope: Scope {
                    plan: &plan,
                    remaining: &remaining,
                    linux_host: linux.as_deref(),
                    rehearsal: opts.rehearse,
                    publishes_images: !opts.rehearse,
                },
                version: &version,
                commit: &head.commit,
                plan_sha256: &sha,
                source_dir: &src,
                fixture_cache: &scratch.join("fixtures"),
                dir: &scratch.join("preflight"),
                // Exercise modes never read the cache, always refresh it (section 2.5);
                // inspection neither reads nor writes it.
                cache: opts
                    .exercise
                    .then(|| root.root.join("readiness-cache.json"))
                    .as_deref(),
                command: &command,
                recorder: None,
            },
        )?;
        println!("{}", report.summary());
        Ok(())
    })();
    w.source.remove_checkout(&scratch.join("src"));
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn default_doctor_writes_only_diagnostics_and_never_creates_an_attempt() {
        use super::*;
        use awman_test_support::{TestCase, TestSandbox};
        use std::sync::{atomic::AtomicBool, Arc};
        let s = TestSandbox::for_test(TestCase::component("release::preflight::doctor::inspect"));
        let world_dir = s.root().join("world");
        let plan = serde_json::from_slice(&crate::release::plan::tests::fixture_bytes()).unwrap();
        crate::release::forge_dir::seed(&world_dir, "v0.15.0", plan);
        let w = crate::release::forge_dir::world(&world_dir, Arc::new(AtomicBool::new(false)));
        let root = StateRoot::new(s.root().join("state")).unwrap();
        run(
            &w,
            &root,
            &DoctorOptions {
                version: Some("v0.15.0".into()),
                linux_host: Some("build@selected".into()),
                rehearse: false,
                exercise: false,
                canonical_repo: None,
            },
        )
        .unwrap();
        assert_eq!(std::fs::read_dir(&root.root).unwrap().count(), 1);
        assert!(root.root.join("doctor/preflight/report.json").is_file());
        assert!(!root.root.join("doctor/preflight/exercise.lock").exists());
        let report: super::super::record::PreflightReport =
            crate::release::util::read_json(&root.root.join("doctor/preflight/report.json"))
                .unwrap();
        assert!(report.checks.iter().all(|c| c.ownership.is_none()));
        assert!(!root.root.join("doctor/src").exists());
        s.finish();
    }
}
