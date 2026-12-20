use crate::support;

#[test]
fn offline_dependencies_and_private_lifetime_through_the_builtin_worker_host() {
    let s = support::sandbox("workspace_exclusions::offline_dependencies_and_private_lifetime_through_the_builtin_worker_host");
    let output = support::scenario(&s, "workspace-exclusions");
    assert!(
        output.contains("PASS: workspace exclusions probe builtin"),
        "{output}"
    );
}
