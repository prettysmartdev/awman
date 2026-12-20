#[path = "../../boundary/support/workspace_handle_telemetry.rs"]
mod telemetry;

#[test]
fn host_descriptor_samples_include_secondary_shares_and_exclude_lsof_metadata() {
    let counts = telemetry::handles("p123\nfcwd\nn/test/repo\nf2\nn/dev/null\nf10\nn/test/repo/app/node_modules/a.js\nf11\nn/test/secondary/cache/b\nf12\nn/test/repository-unrelated/file\nftxt\nn/test/repo/exe\n", &["/test/repo", "/test/secondary"]);
    assert_eq!(counts.descriptors, 4);
    assert_eq!(counts.shared, 2);
}

#[test]
fn open_totals_are_separate_from_handle_peaks_and_trace_loss_invalidates_measurement() {
    let counts = telemetry::opens("12:00 open F=10 /test/repo/a 0.1 VM.123\n12:00 read F=10 /test/repo/a 0.1 VM.123\n12:00 openat F=11 /test/secondary/b 0.1 VM.123\n12:00 open F=12 /usr/lib/dyld 0.1 VM.123\n12:00 open F=13 /test/repo-unrelated/a 0.1 VM.123\nDROPPED 2 events\n", &["/test/repo", "/test/secondary"]);
    assert_eq!(counts.total, 4);
    assert_eq!(counts.shared, 2);
    assert!(counts.lost);
    assert!(!telemetry::opens("", &["/test/repo"]).lost);
}
