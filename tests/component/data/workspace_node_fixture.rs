use crate::support;
use base64::Engine;
use sha2::{Digest, Sha512};
use std::io::Read;

#[path = "../../boundary/support/workspace_exclusions.rs"]
mod probe;

#[test]
fn offline_platform_packages_and_lock_are_pinned_and_contain_the_bounded_workload() {
    let s = support::sandbox("data::workspace_node_fixture::offline_platform_packages_and_lock_are_pinned_and_contain_the_bounded_workload");
    let pins = include_str!("../../fixtures/workspace-node/MANIFEST.sha256");
    for line in pins.lines() {
        let (hash, name) = line.split_once("  ").unwrap();
        let (_, bytes) = probe::FIXTURE.iter().find(|(n, _)| *n == name).unwrap();
        assert_eq!(
            awman_test_support::fixtures::sha256_hex(bytes),
            hash,
            "{name}"
        );
    }
    let lock: serde_json::Value = serde_json::from_slice(probe::FIXTURE[1].1).unwrap();
    for platform in ["linux", "darwin"] {
        let filename = format!("{platform}-only-1.0.0.tgz");
        let (_, bytes) = probe::FIXTURE.iter().find(|(n, _)| *n == filename).unwrap();
        let package = &lock["packages"][format!("node_modules/@awman/{platform}-only")];
        assert_eq!(
            package["integrity"],
            format!(
                "sha512-{}",
                base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
            )
        );
        assert_eq!(package["resolved"], format!("file:{filename}"));
        assert_eq!(package["os"], serde_json::json!([platform]));
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(*bytes));
        let mut count = 0;
        let mut saw_executable = false;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_path_buf();
            assert!(path.starts_with("package"));
            if path.starts_with("package/discovery") && entry.header().entry_type().is_file() {
                count += 1;
            }
            if path == std::path::Path::new("package/check.js") {
                assert_eq!(entry.header().mode().unwrap() & 0o111, 0o111);
                let mut script = String::new();
                entry.read_to_string(&mut script).unwrap();
                assert!(script.starts_with("#!/usr/bin/env node\n"));
                assert!(script.contains(&format!("process.platform !== '{platform}'")));
                saw_executable = true;
            }
        }
        assert_eq!(count, 4096);
        assert!(saw_executable);
    }
    s.finish();
}
