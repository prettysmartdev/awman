//! Extract one exact archive into fresh run-owned state. Each selected suite's
//! listing and execution share these immutable binaries and metadata; none
//! can fall back to compiling the checkout or reusing another run's payload.
use super::*;

pub(super) struct Prepared {
    payload: PathBuf,
}

impl Prepared {
    pub(super) fn extract(root: &Path, archive: &Path, isolation: &isolation::Run) -> Result<Self> {
        let payload = isolation.root_path().join("archive");
        std::fs::create_dir(&payload).context("create fresh run-owned archive payload")?;
        let mut command = Command::new("cargo");
        command
            .current_dir(root)
            .args(["nextest", "list", "--message-format", "json"])
            .arg("--archive-file")
            .arg(archive)
            .arg("--extract-to")
            .arg(&payload)
            .arg("--workspace-remap")
            .arg(root)
            .env("PATH", tool_path(&crate::gates::root()));
        isolation.apply(&mut command);
        let result = command.output().context("extract the run's test archive")?;
        ensure!(
            result.status.success(),
            "test archive extraction failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        for file in ["cargo-metadata.json", "binaries-metadata.json"] {
            ensure!(
                payload.join("target/nextest").join(file).is_file(),
                "extracted archive is missing {file}"
            );
        }
        Ok(Self { payload })
    }

    pub(super) fn select(&self, command: &mut Command, root: &Path) {
        command
            .arg("--cargo-metadata")
            .arg(self.payload.join("target/nextest/cargo-metadata.json"))
            .arg("--binaries-metadata")
            .arg(self.payload.join("target/nextest/binaries-metadata.json"))
            .arg("--target-dir-remap")
            .arg(self.payload.join("target"))
            .arg("--workspace-remap")
            .arg(root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awman_test_support::{EnvMap, TestCase, TestSandbox};

    #[test]
    /// hygiene-allow(H2): Command only inspects the runner's isolated environment; test tool invocations use supervised sandbox commands.
    fn suites_run_from_one_extraction_after_the_archive_and_source_are_unusable() {
        let mut sandbox = TestSandbox::for_test(TestCase::component("test::archive_reuse"));
        // This is a separate runner fixture inside the outer runner. Its
        // roots must not nest another guest socket below the outer TMPROOT.
        let isolation =
            isolation::Run::for_roots(sandbox.home().to_owned(), None, &std::env::temp_dir())
                .unwrap();
        let root = sandbox.work();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::create_dir(root.join(".config")).unwrap();
        std::fs::write(
            root.join(".config/nextest.toml"),
            "[profile.default.junit]\npath='junit.xml'\n",
        )
        .unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='archive-probe'\nversion='0.0.0'\nedition='2021'\n",
        )
        .unwrap();
        std::fs::write(root.join("src/lib.rs"), "#[test] fn first() { assert_eq!(2+2, 4); }\n#[test] fn second() { assert_eq!(3+3, 6); }\n").unwrap();
        let archive = root.join("tests.tar.zst");
        let mut environment = Command::new("cargo");
        environment.env("PATH", tool_path(&crate::gates::root()));
        isolation.apply(&mut environment);
        let mut env = EnvMap::new();
        for (key, value) in environment.get_envs() {
            if let Some(value) = value {
                env.set(key, value);
            }
        }
        // A separate tiny workspace must not contend with the running test's
        // Cargo output directory or depend on any checkout build products.
        env.set("CARGO_TARGET_DIR", root.join("build"));
        // CI colors the summary; archive reuse is checked through JUnit below.
        env.set("CARGO_TERM_COLOR", "always");
        #[cfg(all(windows, target_env = "msvc"))]
        {
            // This fixture tests archive reuse, with all descendants reaped.
            // MSVC's linker can leave vctip running and modifying the private
            // profile after Cargo exits. Use the pinned compiler's bundled
            // LLVM linker; retain the SDK inputs and the strict leak checks.
            let rustc = env.resolve(std::ffi::OsStr::new("rustc")).unwrap();
            sandbox.allow_tool(&rustc);
            let libdir = sandbox
                .command(&rustc)
                .envs(&env)
                .args(["--print", "target-libdir"])
                .run();
            libdir.assert_success();
            let linker = PathBuf::from(libdir.stdout_text().trim())
                .parent()
                .unwrap()
                .join("bin/rust-lld.exe");
            assert!(linker.is_file(), "pinned Rust bundled linker is missing");
            // Rust 1.94 infers the MSVC LLD flavor from `rust-lld.exe`.
            env.set(
                format!(
                    "CARGO_TARGET_{}_PC_WINDOWS_MSVC_LINKER",
                    std::env::consts::ARCH.to_uppercase()
                ),
                linker,
            );
        }
        let cargo = env.resolve(std::ffi::OsStr::new("cargo")).unwrap();
        sandbox.allow_tool(&cargo);
        sandbox
            .command(&cargo)
            .envs(&env)
            .args(["nextest", "archive", "--offline", "--archive-file"])
            .arg(&archive)
            .run()
            .assert_success();
        let prepared = Prepared::extract(&root, &archive, &isolation).unwrap();
        std::fs::remove_file(&archive).unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "compile_error!(\"must execute the archived binaries\");",
        )
        .unwrap();
        for name in ["first", "second"] {
            let invocation = Invocation {
                tier: "component".into(),
                package: "archive-probe".into(),
                suites: vec![name.into()],
                targets: vec!["lib".into()],
                filters: vec![format!("test(={name})")],
            };
            let options = Options {
                archive: Some(archive.clone()),
                ..Default::default()
            };
            let command =
                nextest_command(&root, &invocation, &[], &options, Some(&prepared)).unwrap();
            let result = sandbox
                .command(&cargo)
                .envs(&env)
                .args(command.get_args())
                .run();
            result.assert_success();
            let junit = super::super::nextest_junit_path(&root).unwrap();
            let records =
                crate::evidence::junit::parse(&std::fs::read_to_string(&junit).unwrap()).unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].test, format!("archive-probe {name}"));
            assert_eq!(records[0].outcome, crate::evidence::schema::Outcome::Passed);
            std::fs::remove_file(junit).unwrap();
        }
        isolation.finish().unwrap();
        sandbox.finish();
    }
}
