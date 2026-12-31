//! Secret leak assertions retain every encoded form and every binary file.
use crate::support::no_secrets::files_with;
use std::collections::BTreeSet;

#[test]
fn every_representation_is_found_in_binary_files_and_sidecars() {
    let sandbox = crate::support::sandbox(
        "security::secret_scan::every_representation_is_found_in_binary_files_and_sidecars",
    );
    let root = sandbox.work().join("records");
    std::fs::create_dir_all(root.join("nested")).unwrap();
    let secret = "test-secret-A/B+C=\"\na\u{ffff}";
    let representations: [&[u8]; 5] = [
        secret.as_bytes(),
        b"test-secret-A/B+C=\\\"\\na\xef\xbf\xbf",
        b"test-secret-A%2FB%2BC%3D%22%0Aa%EF%BF%BF",
        b"dGVzdC1zZWNyZXQtQS9CK0M9Igph77+/",
        b"dGVzdC1zZWNyZXQtQS9CK0M9Igph77-_",
    ];
    let mut expected = BTreeSet::new();
    for (name, representation) in [
        "raw.db",
        "json.wal",
        "percent.log",
        "nested/base64",
        "nested/url",
    ]
    .into_iter()
    .zip(representations)
    {
        let path = root.join(name);
        let mut bytes = vec![0, 255, 254];
        bytes.extend_from_slice(representation);
        bytes.extend_from_slice(&[253, 0]);
        std::fs::write(&path, bytes).unwrap();
        expected.insert(path);
    }
    std::fs::write(root.join("unrelated"), b"test-secret-A/B+C").unwrap();
    assert_eq!(
        files_with(&root, &[secret])
            .into_iter()
            .collect::<BTreeSet<_>>(),
        expected
    );
    sandbox.finish();
}

#[test]
fn duplicate_and_overlapping_values_keep_the_complete_match_set() {
    let sandbox = crate::support::sandbox(
        "security::secret_scan::duplicate_and_overlapping_values_keep_the_complete_match_set",
    );
    let root = sandbox.work().join("records");
    std::fs::create_dir_all(&root).unwrap();
    let plain = root.join("plain.db");
    let encoded = root.join("encoded.wal");
    std::fs::write(&plain, b"prefix test-secret-overlap suffix").unwrap();
    std::fs::write(&encoded, b"dGVzdC1zZWNyZXQtb3ZlcmxhcA").unwrap();
    std::fs::write(root.join("near-match.log"), b"test-secreX-overlap").unwrap();
    let found = files_with(
        &root,
        &["test-secret", "test-secret-overlap", "test-secret-overlap"],
    );
    assert_eq!(
        found.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([plain, encoded])
    );
    assert!(files_with(&root, &["test-secret-absent"]).is_empty());
    sandbox.finish();
}
