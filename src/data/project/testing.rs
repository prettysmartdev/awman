use awman_test_support::{TestCase, TestSandbox};

pub(crate) fn sandbox(case: TestCase) -> TestSandbox {
    private_home(TestSandbox::for_test(case))
}

pub(crate) fn named(id: &'static str) -> TestSandbox {
    private_home(TestSandbox::named(id))
}

fn private_home(sandbox: TestSandbox) -> TestSandbox {
    #[cfg(windows)]
    {
        // TestSandbox's generic directory inherits the runner's broad ACL.
        std::fs::remove_dir(sandbox.awman_home()).unwrap();
        crate::data::fs::private_files::create_private_dir(&sandbox.awman_home()).unwrap();
    }
    sandbox
}
