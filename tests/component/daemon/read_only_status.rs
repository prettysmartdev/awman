//! WI 0152: `/v1/status` tells a client whether `--read-only-workspace` can be
//! honoured, without disturbing the WSP lease flag (`lease_read_only`).
use super::support::Api;
use crate::support;
use awman::command::daemon_api::{capabilities, keys};
use awman::data::workspace::READ_ONLY_WORKSPACE_CAPABILITY;
use awman::engine::agent_runtime::{Capabilities, ImageAcquisition};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_advertises_read_only_workspace_once_on_a_runtime_that_enforces_it() {
    let s = support::sandbox(
        "daemon::read_only_status::status_advertises_read_only_workspace_once_on_a_runtime_that_enforces_it",
    );
    let server = Api::start(&s).await;
    let key = keys::keys_create(&server.api, "reader").unwrap();
    s.redact(&key.key);
    let (code, status) = server.get("/v1/status", Some(&key.key)).await;
    assert_eq!(code, 200, "{status}");
    let advertised = status["capabilities"].as_array().unwrap();
    assert_eq!(
        advertised
            .iter()
            .filter(|c| **c == json!(READ_ONLY_WORKSPACE_CAPABILITY))
            .count(),
        1,
        "{status}"
    );
    // The lease flag is a different capability, present only while a pull
    // worker reports it: this daemon runs none.
    assert!(
        !advertised.iter().any(|c| *c == json!("lease_read_only")),
        "{status}"
    );
    server.shutdown().await;
    s.finish();
}

fn caps(image_acquisition: ImageAcquisition) -> Capabilities {
    Capabilities {
        image_acquisition,
        per_launch_vm_settings: image_acquisition == ImageAcquisition::Import,
    }
}

#[test]
fn every_runtime_advertises_the_capability_and_leaves_lease_read_only_unchanged() {
    let s = support::sandbox(
        "daemon::read_only_status::every_runtime_advertises_the_capability_and_leaves_lease_read_only_unchanged",
    );
    let pull = capabilities::PULL_CAPABILITIES;
    let has = |list: &[String], name: &str| list.iter().any(|c| c == name);
    // Docker and Apple build; builtin imports. Every one enforces a
    // read-only workspace and mounts `/awman/output`.
    for acquisition in [ImageAcquisition::Build, ImageAcquisition::Import] {
        let list = capabilities::advertised_for_runtime(&caps(acquisition), pull);
        assert!(
            has(&list, READ_ONLY_WORKSPACE_CAPABILITY),
            "{acquisition:?}"
        );
        assert!(has(&list, "outputs"), "{acquisition:?}");
        // `lease_read_only` is a pull-worker capability, independent of the
        // runtime-derived one, and is still advertised exactly once.
        assert_eq!(list.iter().filter(|c| *c == "lease_read_only").count(), 1);
    }
    assert!(pull.contains(&"lease_read_only"));
    // The runtime-blind projection never claims it.
    assert!(!has(
        &capabilities::advertised(true, &[]),
        READ_ONLY_WORKSPACE_CAPABILITY
    ));
    s.finish();
}
