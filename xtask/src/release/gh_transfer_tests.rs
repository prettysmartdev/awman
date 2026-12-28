//! `GhForge` against a fake `gh` at the subprocess boundary (component
//! tier). The production adapter runs unchanged; only its program path and
//! deadlines are substituted, so these tests detect an upload that runs
//! under the metadata deadline, which a directory-backed forge cannot.
//!
//! The fake is a POSIX shell script: the release controller runs on the
//! developer's Mac (and the Linux CI cell), never on Windows.

use super::*;
use awman_test_support::{wait_for, TestSandbox};

const NAME: &str = "awman-linux-amd64";
/// Short metadata deadline and a longer transfer deadline: an operation that
/// takes `SLOW` passes only under the transfer deadline.
const API: Duration = Duration::from_millis(400);
const TRANSFER: Duration = Duration::from_millis(2500);
const SLOW: &str = "1.2";

struct Fake {
    sandbox: TestSandbox,
    dir: PathBuf,
    forge: GhForge,
    asset: PathBuf,
}

/// The fake `gh`: records argv, then sources `upload.sh` for an upload or
/// `api.sh` for anything else. Behaviour files are sourced, never executed,
/// so writing them races no exec.
const FAKE_GH: &str = r#"#!/bin/sh
dir=$(dirname "$0")/fake-gh
n=$(ls "$dir/calls" | wc -l | tr -d ' ')
printf '%s\n' "$@" > "$dir/calls/$n"
case "$*" in
  *uploads.github.com*) . "$dir/upload.sh" ;;
  *) . "$dir/api.sh" ;;
esac
"#;

impl Fake {
    fn new(id: &str) -> Fake {
        let sandbox = TestSandbox::named(id);
        let dir = sandbox.bin().join("fake-gh");
        std::fs::create_dir_all(dir.join("calls")).unwrap();
        let script = sandbox.tmp().join("gh.sh");
        std::fs::write(&script, FAKE_GH).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let program = sandbox.install_exe(&script, "gh");
        let asset = sandbox.work().join(NAME);
        std::fs::create_dir_all(sandbox.work()).unwrap();
        std::fs::write(&asset, b"12345").unwrap();
        let forge = GhForge {
            repo: "o/r".into(),
            checkout: sandbox.work(),
            program,
            curl: "curl".into(),
            deadlines: Deadlines {
                api: API,
                transfer: TRANSFER,
            },
            interrupted: Arc::new(AtomicBool::new(false)),
        };
        let fake = Fake {
            sandbox,
            dir,
            forge,
            asset,
        };
        fake.api("echo '[]'");
        fake
    }

    fn upload(&self, body: &str) {
        std::fs::write(self.dir.join("upload.sh"), body).unwrap();
    }

    fn api(&self, body: &str) {
        std::fs::write(self.dir.join("api.sh"), body).unwrap();
    }

    fn calls(&self) -> Vec<Vec<String>> {
        let mut names: Vec<u32> = std::fs::read_dir(self.dir.join("calls"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        names.sort();
        names
            .into_iter()
            .map(|n| {
                std::fs::read_to_string(self.dir.join("calls").join(n.to_string()))
                    .unwrap()
                    .lines()
                    .map(str::to_string)
                    .collect()
            })
            .collect()
    }

    fn upload_asset(&self) -> Step<AssetInfo> {
        self.forge.upload_asset(9, NAME, &self.asset)
    }

    /// A pid the fake recorded; `true` once that process no longer runs.
    fn gone(&self, file: &str) -> bool {
        pid_gone(&self.dir.join(file))
    }
}

/// `true` once the pid recorded in `file` no longer runs (or is a zombie).
fn pid_gone(file: &Path) -> bool {
    let pid: i32 = std::fs::read_to_string(file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        s.rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z')
    });
    zombie || nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err()
}

/// The fake stays in the transfer with a helper of its own until stopped.
const HANG: &str = r#"sleep 60 & echo $! > "$dir/helper"; touch "$dir/started"; wait"#;

fn accepted(size: u64) -> String {
    format!(
        r#"echo '{{"id": 77, "name": "{NAME}", "size": {size}, "state": "uploaded", "digest": "sha256:abc", "browser_download_url": "u"}}'"#
    )
}

#[test]
fn an_upload_gets_the_transfer_deadline_while_metadata_keeps_the_api_deadline() {
    let f = Fake::new("release::gh::transfer_deadline");
    // Longer than the metadata deadline, well inside the transfer deadline.
    f.upload(&format!("sleep {SLOW}; {}", accepted(5)));
    let started = Instant::now();
    let asset = f.upload_asset().unwrap();
    assert!(
        started.elapsed() > API,
        "the fake did not outlast the API deadline"
    );
    assert_eq!(
        (
            asset.id,
            asset.name.as_str(),
            asset.size,
            asset.digest.as_deref()
        ),
        (77, NAME, 5, Some("abc"))
    );
    let argv = &f.calls()[0];
    assert_eq!(argv[..3], ["api", "-X", "POST"]);
    assert_eq!(
        argv[3],
        format!("https://uploads.github.com/repos/o/r/releases/9/assets?name={NAME}")
    );
    assert!(argv.ends_with(&[
        "-H".into(),
        "Content-Type: application/octet-stream".into(),
        "--input".into(),
        f.asset.to_string_lossy().into_owned(),
    ]));
    assert_eq!(f.forge.transfer_deadline(), Some(TRANSFER));

    // The same delay on a metadata call is a stall under the API deadline.
    f.api(&format!("sleep {SLOW}; echo '[]'"));
    let started = Instant::now();
    let e = f.forge.delete_asset(77).unwrap_err();
    assert_eq!(e.code, "network", "{}", e.message);
    assert!(
        started.elapsed() < TRANSFER,
        "metadata ran to the transfer deadline"
    );
    assert!(f.sandbox.root().exists());
}

#[test]
fn a_stalled_upload_is_stopped_at_its_deadline_with_its_process_group() {
    let f = Fake::new("release::gh::transfer_stall");
    f.upload(HANG);
    let started = Instant::now();
    let e = f.upload_asset().unwrap_err();
    let elapsed = started.elapsed();
    // A stall is a resumable network block whose remote outcome is unknown.
    assert_eq!(e.code, "network");
    assert!(elapsed >= TRANSFER && elapsed < TRANSFER * 3, "{elapsed:?}");
    for needle in [NAME, "5 bytes", "transfer deadline", "2.5 s", "read back"] {
        assert!(e.message.contains(needle), "{needle}: {}", e.message);
    }
    // gh exposes no byte progress, so none is claimed.
    assert!(!e.message.contains('%'), "{}", e.message);
    wait_for(
        "stalled upload helper stopped",
        Duration::from_secs(5),
        || f.gone("helper").then_some(()),
    );
}

#[test]
fn an_operator_interrupt_stops_an_upload_before_its_deadline() {
    let f = Fake::new("release::gh::transfer_interrupt");
    f.upload(HANG);
    let flag = f.forge.interrupted.clone();
    let started_file = f.dir.join("started");
    let interrupter = std::thread::spawn(move || {
        wait_for("fake upload started", Duration::from_secs(5), || {
            started_file.exists().then_some(())
        });
        flag.store(true, Ordering::SeqCst);
    });
    let started = Instant::now();
    let e = f.upload_asset().unwrap_err();
    interrupter.join().unwrap();
    assert_eq!(e.code, "interrupted", "{}", e.message);
    assert!(started.elapsed() < TRANSFER, "{:?}", started.elapsed());
    assert!(e.message.contains(NAME), "{}", e.message);
    wait_for(
        "interrupted upload helper stopped",
        Duration::from_secs(5),
        || f.gone("helper").then_some(()),
    );
}

#[test]
fn upload_exits_are_classified_once_at_the_subprocess_boundary() {
    let f = Fake::new("release::gh::transfer_exits");
    let cases = [
        (
            "echo 'gh: Bad credentials (HTTP 401)' >&2; exit 1",
            "gh-auth",
        ),
        (
            "echo 'gh: Resource not accessible (HTTP 403)' >&2; exit 1",
            "gh-auth",
        ),
        ("echo 'gh: Server Error (HTTP 502)' >&2; exit 1", "network"),
        // A name GitHub already holds: the draft is read back on resume.
        (
            "echo 'gh: Validation Failed (HTTP 422)' >&2; exit 1",
            "network",
        ),
        ("echo 'connection reset by peer' >&2; exit 1", "network"),
        // Success without a readable acceptance is a lost response.
        ("echo 'not json'", "network"),
        ("echo '{}'", "network"),
    ];
    for (body, code) in cases {
        f.upload(body);
        let e = f.upload_asset().unwrap_err();
        assert_eq!(e.code, code, "{body}: {}", e.message);
        assert!(e.message.contains(NAME), "{body}: {}", e.message);
    }
    // An acknowledgement is returned as observed; the seal decides whether
    // its name, size and state may be adopted.
    f.upload(&accepted(4));
    assert_eq!(f.upload_asset().unwrap().size, 4);

    let missing = GhForge {
        program: f.sandbox.bin().join("no-such-gh"),
        ..GhForge::new("o/r".into(), f.sandbox.work(), Arc::default())
    };
    let e = missing.upload_asset(9, NAME, &f.asset).unwrap_err();
    assert_eq!(e.code, "tool-missing", "{}", e.message);
    let e = f
        .forge
        .upload_asset(9, NAME, &f.sandbox.work().join("absent"))
        .unwrap_err();
    assert_eq!(e.code, "state-corrupt", "{}", e.message);
}

#[test]
fn a_stalled_asset_download_is_a_bounded_transfer_that_leaves_no_file() {
    let f = Fake::new("release::gh::download_stall");
    // Longer than the metadata deadline: a download is a transfer.
    f.api(&format!("sleep {SLOW}; printf 12345"));
    let dest = f.sandbox.work().join("readback");
    f.forge.download_asset(77, &dest).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"12345");

    f.api(HANG);
    let dest = f.sandbox.work().join("stalled");
    let e = f.forge.download_asset(77, &dest).unwrap_err();
    assert_eq!(e.code, "network", "{}", e.message);
    assert!(!dest.exists(), "a stopped download never becomes the file");
    wait_for(
        "stalled download helper stopped",
        Duration::from_secs(5),
        || f.gone("helper").then_some(()),
    );
}

/// The leader answers and exits while a helper it started keeps stdout and
/// stderr open: the transfer is not over until its output closes.
fn exited_leader_with_open_pipes(f: &Fake) {
    f.upload(&format!(
        r#"echo $$ > "$dir/leader"; sleep 60 & echo $! > "$dir/helper"; touch "$dir/started"; {}; exit 0"#,
        accepted(5)
    ));
}

#[test]
fn a_helper_holding_the_output_open_cannot_outlast_the_transfer_deadline() {
    let f = Fake::new("release::gh::transfer_orphan_deadline");
    exited_leader_with_open_pipes(&f);
    let started = Instant::now();
    let e = f.upload_asset().unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(e.code, "network", "{}", e.message);
    assert!(elapsed >= TRANSFER && elapsed < TRANSFER * 3, "{elapsed:?}");
    assert!(e.message.contains("read back"), "{}", e.message);
    wait_for(
        "pipe-holding helper stopped",
        Duration::from_secs(5),
        || f.gone("helper").then_some(()),
    );
}

#[test]
fn an_interrupt_still_stops_a_transfer_whose_leader_already_exited() {
    let f = Fake::new("release::gh::transfer_orphan_interrupt");
    exited_leader_with_open_pipes(&f);
    let flag = f.forge.interrupted.clone();
    let started_file = f.dir.join("started");
    let leader = f.dir.join("leader");
    let interrupter = std::thread::spawn(move || {
        wait_for("fake upload started", Duration::from_secs(5), || {
            started_file.exists().then_some(())
        });
        // The interrupt arrives only after the leader has exited.
        wait_for("fake gh leader exited", Duration::from_secs(5), || {
            pid_gone(&leader).then_some(())
        });
        flag.store(true, Ordering::SeqCst);
    });
    let started = Instant::now();
    let e = f.upload_asset().unwrap_err();
    interrupter.join().unwrap();
    assert_eq!(e.code, "interrupted", "{}", e.message);
    assert!(started.elapsed() < TRANSFER, "{:?}", started.elapsed());
    wait_for(
        "pipe-holding helper stopped",
        Duration::from_secs(5),
        || f.gone("helper").then_some(()),
    );
}

#[test]
fn a_helper_that_closed_its_output_does_not_outlive_a_completed_upload() {
    let f = Fake::new("release::gh::transfer_orphan_closed");
    f.upload(&format!(
        r#"sleep 60 >/dev/null 2>&1 </dev/null & echo $! > "$dir/helper"; {}; exit 0"#,
        accepted(5)
    ));
    let started = Instant::now();
    let asset = f.upload_asset().unwrap();
    assert_eq!(asset.id, 77);
    assert!(started.elapsed() < TRANSFER, "{:?}", started.elapsed());
    wait_for(
        "closed-output helper stopped",
        Duration::from_secs(5),
        || f.gone("helper").then_some(()),
    );
}

/// An image index is verified in the registry with the same signer, source
/// and hosted-runner rules as a release asset.
#[test]
fn an_image_attestation_is_verified_by_digest_with_the_asset_rules() {
    let f = Fake::new("release::gh::image_attestation");
    let index = format!("sha256:{}", "a".repeat(64));
    let commit = "2".repeat(40);
    f.forge
        .verify_image_attestation("ghcr.io/o/awman-codex", &index, "images.yml", &commit)
        .unwrap();
    let calls = f.calls();
    let call = calls.last().unwrap().join(" ");
    for part in [
        format!("attestation verify oci://ghcr.io/o/awman-codex@{index}"),
        "--signer-workflow o/r/.github/workflows/images.yml".into(),
        format!("--source-digest {commit}"),
        "--deny-self-hosted-runners".into(),
    ] {
        assert!(call.contains(&part), "{part}: {call}");
    }
}

/// Texts of gh 2.89: the registry did not serve the image, or the trust root
/// could not be fetched. Only a real verdict condemns the image.
#[test]
fn an_attestation_that_cannot_be_looked_up_is_not_an_invalid_one() {
    let f = Fake::new("release::gh::image_attestation");
    let verify = || {
        f.forge
            .verify_image_attestation("ghcr.io/o/i", "sha256:ab", "images.yml", "c")
    };
    for text in [
        "failed to fetch remote image: Get https://ghcr.io/v2/: dial tcp: i/o timeout",
        "failed to fetch remote image: unexpected status code 503 Service Unavailable",
        "the provided token was denied access to the requested resource",
        "error creating Sigstore verifier: no valid Sigstore verifiers could be initialized",
    ] {
        f.api(&format!("echo '{text}' >&2; exit 1"));
        assert_eq!(verify().unwrap_err().code, "network", "{text}");
    }
    f.api("echo 'Error: verifying with issuer \"sigstore.dev\"' >&2; exit 1");
    assert_eq!(verify().unwrap_err().code, "attestation-invalid");
    f.api("echo '[]'");
    verify().unwrap();
}
