//! Native fixture documents, shared by source resolver and exact-artifact tests.
use serde_json::{json, Value};
use std::path::Path;
pub fn session_repo(agent: &str, executable: &str, synthetic: &Path) -> Value {
    json!({"agents":{"default":agent,"auth":{"mode":"none"}},
        "overlays":[format!("dir({}:/usr/local/bin/{executable}:ro)", synthetic.display())]})
}
pub fn builtin_global(state_dir: &Path, archive: &Path) -> Value {
    json!({"agents":{"auth":{"refresh":{"enabled":false}}},
        "runtime":{"kind":"builtin","builtin":{"stateDir":state_dir,
        "imageSource":{"type":"archive","path":archive},"network":{"mode":"none"}}}})
}
pub fn runtime_repo(synthetic: &Path) -> Value {
    session_repo("claude", "claude", synthetic)
}
pub fn runtime_global(runtime: &str) -> Value {
    json!({"runtime":{"kind":runtime},"agents":{"auth":{"refresh":{"enabled":false}}}})
}
pub fn all(root: &Path) -> Vec<(&'static str, &'static str, Value)> {
    let synthetic = root.join("synthetic-agent");
    vec![
        (
            "builtin",
            "repo",
            session_repo("claude", "claude", &synthetic),
        ),
        (
            "builtin",
            "global",
            builtin_global(&root.join("state"), &root.join("guest.oci.tar")),
        ),
        ("docker", "repo", runtime_repo(&synthetic)),
        ("docker", "global", runtime_global("docker")),
        ("apple", "repo", runtime_repo(&synthetic)),
        ("apple", "global", runtime_global("apple")),
    ]
}
