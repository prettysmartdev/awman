//! Historical formats at the maintained dependency boundaries. These run in
//! the hosted builtin component cell and need no guest or external service.
use awman_test_support::{TestCase, TestSandbox};
use awman_time::NaiveDateTimeExt as _;
use sqlx::{Connection, Row};

#[tokio::test]
async fn historical_sqlite_timestamps_decode_and_new_writes_keep_the_same_instants() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::container::builtin::dependency_compat::historical_sqlite_timestamps_decode_and_new_writes_keep_the_same_instants",
    ));
    let mut db = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE historical (at TEXT NOT NULL)")
        .execute(&mut db)
        .await
        .unwrap();
    // The exact strings written by SQLx's former chrono backend, including
    // pre-epoch, subsecond, and whole-second catalog values.
    for text in [
        "1969-12-31 23:59:59.999999999",
        "2026-01-02 03:04:05",
        "2026-01-02 03:04:05.100",
        "2026-01-02 03:04:05.123400",
        "2026-01-02 03:04:05.123456789",
    ] {
        sqlx::query("DELETE FROM historical")
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO historical (at) VALUES (?)")
            .bind(text)
            .execute(&mut db)
            .await
            .unwrap();
        let row = sqlx::query("SELECT at FROM historical")
            .fetch_one(&mut db)
            .await
            .unwrap();
        let parsed: awman_time::NaiveDateTime = row.try_get("at").unwrap();
        let old = format!("{}Z", text.replace(' ', "T"))
            .parse::<awman_time::DateTime>()
            .unwrap();
        assert_eq!(parsed.and_utc(), old);
        sqlx::query("UPDATE historical SET at = ?")
            .bind(parsed)
            .execute(&mut db)
            .await
            .unwrap();
        let row = sqlx::query("SELECT at FROM historical")
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(
            row.try_get::<awman_time::NaiveDateTime, _>("at").unwrap(),
            parsed
        );
        // The existing SQLite/chrono-compatible text grammar remains usable.
        let stored: String = row.try_get("at").unwrap();
        assert_eq!(stored, text, "persisted SQL timestamp bytes changed");
        assert_eq!(
            format!("{}Z", stored.replace(' ', "T"))
                .parse::<awman_time::DateTime>()
                .unwrap(),
            old
        );
    }
    db.close().await.unwrap();
    sandbox.finish();
}

#[tokio::test]
async fn maintained_tar_ingestion_preserves_long_names_whiteouts_spooling_and_bounds() {
    use microsandbox_image::tar::{ingest_tar, IngestError};
    use microsandbox_image::tree::{DataSpool, ResourceLimits, TreeNode};
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::container::builtin::dependency_compat::maintained_tar_ingestion_preserves_long_names_whiteouts_spooling_and_bounds",
    ));
    let name = format!("directory/{}/file", "x".repeat(150));
    let content = vec![b'x'; 2 * 1024 * 1024];
    let mut tar = tar::Builder::new(Vec::new());
    for (path, bytes) in [
        (name.as_str(), content.as_slice()),
        (".wh.deleted", b"".as_slice()),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o640);
        h.set_uid(123);
        h.set_gid(456);
        h.set_mtime(1_767_323_045);
        h.set_cksum();
        tar.append_data(&mut h, path, bytes).unwrap();
    }
    let bytes = tar.into_inner().unwrap();
    let mut spool = DataSpool::new(&sandbox.tmp().join("layer.spool")).unwrap();
    let limits = ResourceLimits::default();
    let tree = ingest_tar(std::io::Cursor::new(&bytes), &limits, Some(&mut spool))
        .await
        .unwrap();
    let TreeNode::RegularFile(file) = tree.get(name.as_bytes()).unwrap() else {
        panic!("regular file lost")
    };
    assert_eq!(file.data.read_all().unwrap(), content);
    assert_eq!(
        (file.metadata.uid, file.metadata.gid, file.metadata.mode),
        (123, 456, 0o640)
    );
    assert!(matches!(
        tree.get(b"deleted"),
        Some(TreeNode::CharDevice(_))
    ));
    let mut bounded = limits;
    bounded.max_file_size = 1024;
    assert!(matches!(
        ingest_tar(std::io::Cursor::new(&bytes), &bounded, None).await,
        Err(IngestError::FileTooLarge(_))
    ));
    assert!(
        ingest_tar(std::io::Cursor::new(&bytes[..700]), &limits, None)
            .await
            .is_err()
    );
    drop(tree);
    drop(spool);
    sandbox.finish();
}

#[path = "../../../../third_party/microsandbox-0.7.8/lib/backend/local/snapshot/archive/stream_writer.rs"]
mod snapshot_writer;

#[tokio::test]
async fn async_snapshot_writer_matches_the_existing_tar_transport_and_rejects_short_input() {
    let sandbox = TestSandbox::for_test(TestCase::component(
        "engine::container::builtin::dependency_compat::async_snapshot_writer_matches_the_existing_tar_transport_and_rejects_short_input",
    ));
    let name = format!("snapshots/{}/rootfs", "a".repeat(130));
    let mut header = tar::Header::new_gnu();
    header.set_size(7);
    header.set_mode(0o600);
    header.set_mtime(1_767_323_045);
    header.set_cksum();
    let mut old = tar::Builder::new(Vec::new());
    old.append_data(&mut header.clone(), &name, b"payload".as_slice())
        .unwrap();
    let expected = old.into_inner().unwrap();
    let mut next = snapshot_writer::Builder::new(Vec::new());
    next.append_data(&mut header.clone(), &name, b"payload".as_slice())
        .await
        .unwrap();
    let bytes = next.into_inner().await.unwrap();
    // GNU long names, header fallback name and EOF records are byte contracts.
    // Compare the payload and effective member identity using the maintained
    // original codec as well as the raw padded length.
    assert_eq!(bytes.len(), expected.len());
    let mut decoded = tar::Archive::new(bytes.as_slice());
    let mut entries = decoded.entries().unwrap();
    let mut entry = entries.next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap(), std::path::Path::new(&name));
    let mut payload = Vec::new();
    std::io::Read::read_to_end(&mut entry, &mut payload).unwrap();
    assert_eq!(payload, b"payload");
    assert!(entries.next().is_none());
    let mut short = snapshot_writer::Builder::new(Vec::new());
    assert_eq!(
        short
            .append_data(&mut header, "short", b"bad".as_slice())
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    sandbox.finish();
}
