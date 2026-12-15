//! Release SBX smoke: fake `sbx`, `ssh` and `awman` executables owned by the
//! test sandbox. No real SBX CLI, SSH host, provider agent or login is used.
use super::*;
use awman_test_support::{TestCase, TestSandbox};
use std::sync::atomic::Ordering;

const FAKE_SBX: &str = r#"#!/bin/sh
D='@STATE@'
printf '%s\n' "$*" >> "$D/calls"
if test "$1" = --version; then
    test -f "$D/fail-version" && exit 1
    printf 'sbx version %s\n' "$(cat "$D/version" 2>/dev/null || echo 0.54.1)"
    exit 0
fi
test "$1" = --no-input && shift
cmd=$1
shift
test -f "$D/hang-$cmd" && sleep 30
test -f "$D/exit255-$cmd" && exit 255
if test "$cmd" = create && test -f "$D/partial-create"; then
    printf '%s\n' "$4" > "$D/sandboxes/$2"
    exit 1
fi
test -f "$D/fail-$cmd" && exit 1
case "$cmd" in
ls)
    test -f "$D/signed-out" && exit 1
    test -f "$D/consume-stdin" && cat > /dev/null
    count=$(cat "$D/ls-count" 2>/dev/null || echo 0); count=$((count + 1)); printf '%s' "$count" > "$D/ls-count"
    test "$(cat "$D/fail-ls-at" 2>/dev/null || echo 0)" -ne "$count" || exit 1
    listing=$(
        printf '['
        sep=
        for f in "$D"/sandboxes/*; do
            test -e "$f" || continue
            printf '%s{"name":"%s"}' "$sep" "${f##*/}"
            sep=,
        done
        printf ']'
    )
    # A live readiness descendant creates its sandbox just after the second
    # listing since readiness was taken (the worker's final absence check;
    # see FAKE_AWMAN ready-grandchild).
    gc=$(cat "$D/grandchild-pid" 2>/dev/null || true)
    gc_state=$(awk '{print $3}' "/proc/$gc/stat" 2>/dev/null || true)
    if test -n "$gc" && test -n "$gc_state" && test "$gc_state" != Z; then
        echo listed >> "$D/listed-after-ready"
        if test "$(wc -l < "$D/listed-after-ready")" -eq 2; then
            i=0
            while ! test -f "$D/sandboxes/$(cat "$D/grandchild-name")" && test "$i" -lt 100; do sleep 0.05; i=$((i + 1)); done
        fi
    fi
    printf '%s\n' "$listing"
    ;;
create)
    test -e "$D/sandboxes/$2" && exit 1
    printf '%s\n' "$4" > "$D/sandboxes/$2"
    ;;
inspect) printf '{"name":"%s"}\n' "$1" ;;
exec)
    if test -f "$D/orphan-exec"; then sleep 30 & printf '%s' "$!" > "$D/orphan-pid"; fi
    echo exec-output-witness; echo exec-error-witness >&2; cp "$2/.host-probe" "$2/.guest-probe" ;;
run)
    ws=$(cat "$D/sandboxes/$2")
    cp "$ws/.host-probe" "$ws/.guest-probe"
    ;;
stop) ;;
rm)
    if test -f "$D/rm-unknown-fails" && ! test -f "$D/sandboxes/$2"; then exit 1; fi
    test -f "$D/rm-noop" || rm -f "$D/sandboxes/$2" ;;
*) exit 64 ;;
esac
"#;

const FAKE_AWMAN: &str = r#"#!/bin/sh
D='@STATE@'
if test "$1" = --version; then echo 'awman 9.9.9-test'; exit 0; fi
printf '%s\n' "$*" > "$D/ready-argv"
env | sed -n 's/^\(AWMAN_[A-Za-z0-9_]*\)=.*/\1/p' | sort > "$D/ready-env"
cat "$AWMAN_HOME/config.json" > "$D/ready-config"
command -v sbx > "$D/ready-sbx"
pwd -P > "$D/ready-cwd"
n=$(cat ../ready-claim 2>/dev/null || sed -n 's/.*"ready_sandbox": *"\([^"]*\)".*/\1/p' ../../intent.json)
if test -f "$D/ready-creates"; then
    sbx --no-input create --name "$n" shell "$PWD"
fi
if test -f "$D/ready-grandchild"; then
    # A descendant that outlives readiness and creates its sandbox right
    # after the worker's next listing for absence.
    printf '%s' "$n" > "$D/grandchild-name"
    sh -c 'printf "%s" "$$" > "$1/grandchild-pid"; while test "$(cat "$1/listed-after-ready" 2>/dev/null | wc -l)" -lt 2; do sleep 0.05; done; exec sbx --no-input create --name "$2" shell "$3"' grandchild "$D" "$n" "$PWD" > /dev/null 2>&1 &
    while ! test -s "$D/grandchild-pid"; do sleep 0.05; done
fi
test -f "$D/ready-hang" && sleep 30
test -f "$D/ready-stderr" && cat "$D/ready-stderr" >&2
if test -f "$D/ready-output"; then cat "$D/ready-output"; else printf '{"ready":true,"runtime":"docker-sbx-experimental"}\n'; fi
exit "$(cat "$D/ready-exit" 2>/dev/null || echo 0)"
"#;

/// Joins the remote words like ssh does and runs them in a local `sh`, with
/// the fake `sbx` first on PATH. Destinations are recorded, never resolved.
const FAKE_SSH: &str = r#"#!/bin/sh
D='@STATE@'
while test $# -gt 0; do
    case "$1" in
    -T) shift ;;
    -o) shift 2 ;;
    *) break ;;
    esac
done
printf '%s\n' "$1" >> "$D/ssh-dest"
shift
test -f "$D/ssh-unreachable" && exit 255
PATH='@BIN@':$PATH
TMPDIR='@TMP@'
HOME='@HOME@'
export PATH TMPDIR HOME
if test -f "$D/git-routing"; then
    GIT_DIR=$(sed -n '1p' "$D/git-routing")
    GIT_WORK_TREE=$(sed -n '2p' "$D/git-routing")
    export GIT_DIR GIT_WORK_TREE
fi
remote=$*
case "$remote" in
setsid*\ admit\ *)
    if test -f "$D/lose-admit-response"; then
        sh -c "$remote" > "$D/lost-admission"
        exit 255
    fi
    ;;
setsid*\ run\ *)
    if test -f "$D/drop-run-receipt" || test -f "$D/lose-run-response" || test -f "$D/malformed-run-receipt"; then
        sh -c "$remote" > "$D/lost-receipt"
        code=$?
        test -f "$D/lose-run-response" && exit 255
        test -f "$D/malformed-run-receipt" && printf '{}\n'
        exit "$code"
    fi
    ;;
esac
if test -f "$D/force-setsid-fork"; then
    case "$remote" in
    setsid\ *) remote="setsid --fork ${remote#setsid }" ;;
    esac
fi
exec sh -c "$remote"
"#;

/// A fake agent: if anything ran it on the host, the marker would appear.
const FAKE_CLAUDE: &str = "#!/bin/sh\ntouch '@STATE@/claude-ran'\n";

const FAKE_X64_UNAME: &str =
    "#!/bin/sh\nif test \"$1\" = -m; then printf 'x86_64\\n'; else exec /usr/bin/uname \"$@\"; fi\n";

const FAKE_DOCKER: &str = r#"#!/bin/sh
D='@STATE@'
printf '%s\n' "$*" >> "$D/docker-calls"
test -f "$D/docker-consume-stdin" && cat > /dev/null
case "$*" in
"version --format {{.Server.Version}}") test -f "$D/docker-off" && exit 1; echo 29.0 ;;
'buildx version') test -f "$D/buildx-missing" && exit 1; echo 'buildx v0.30' ;;
'buildx inspect') printf 'Name: existing\nDriver: %s\n' "$(cat "$D/driver" 2>/dev/null || echo docker-container)" ;;
"info --format {{json .DriverStatus}}") test -f "$D/classic-store" && echo '[]' || echo '[["driver-type","io.containerd.snapshotter.v1"]]' ;;
'context show') echo default ;;
buildx\ build\ *)
    touch "$D/export-started"
    test -f "$D/export-hang" && sleep 30
    test -f "$D/export-fail" && { echo 'OCI exporter is not supported' >&2; exit 1; }
    if test -f "$D/mutate-global"; then mkdir -p "$HOME/.docker"; echo mutated > "$HOME/.docker/config.json"; fi
    for word in "$@"; do case "$word" in type=oci,dest=*) printf 'fake-oci-export\n' > "${word#type=oci,dest=}" ;; esac; done
    test ! -f "$D/disconnect-after-export" || touch "$D/ssh-unreachable"
    ;;
*) echo "forbidden/unimplemented Docker command: $*" >&2; exit 64 ;;
esac
"#;

struct Fixture {
    s: TestSandbox,
    state: PathBuf,
    sbx: PathBuf,
    ssh: PathBuf,
    asset: PathBuf,
}

fn host_triple() -> String {
    match std::env::consts::OS {
        "macos" => format!("{}-apple-darwin", std::env::consts::ARCH),
        _ => format!("{}-unknown-linux-gnu", std::env::consts::ARCH),
    }
}

fn install(s: &mut TestSandbox, name: &str, dir: &Path, text: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    s.register_exe(name, &path);
    path
}

fn fixture(id: &'static str) -> Fixture {
    let mut s = TestSandbox::for_test(TestCase::component(id));
    let state = s.work().join("fake-state");
    fs::create_dir_all(state.join("sandboxes")).unwrap();
    fs::write(state.join("calls"), b"").unwrap();
    let fill = |t: &str| {
        t.replace("@STATE@", state.to_str().unwrap())
            .replace("@BIN@", s.bin().to_str().unwrap())
            .replace("@TMP@", s.tmp().to_str().unwrap())
            .replace("@HOME@", s.home().to_str().unwrap())
    };
    let (bin, sbx_text, ssh_text, claude_text, awman_text, docker_text) = (
        s.bin(),
        fill(FAKE_SBX),
        fill(FAKE_SSH),
        fill(FAKE_CLAUDE),
        fill(FAKE_AWMAN),
        fill(FAKE_DOCKER),
    );
    let sbx = install(&mut s, "sbx", &bin, &sbx_text);
    let ssh = install(&mut s, "ssh", &bin, &ssh_text);
    install(&mut s, "claude", &bin, &claude_text);
    install(&mut s, "docker", &bin, &docker_text);
    let asset_dir = s.work().join("assets");
    fs::create_dir_all(&asset_dir).unwrap();
    let asset = install(&mut s, "awman", &asset_dir, &awman_text);
    Fixture {
        s,
        state,
        sbx,
        ssh,
        asset,
    }
}

impl Fixture {
    fn binding(&self, id: &str, destination: Option<&str>) -> SbxSmokeBinding {
        let selection = select("sbx.macos-arm64", "sbx.linux-x64", destination).unwrap();
        SbxSmokeBinding {
            schema: BINDING_SCHEMA,
            obligation: id.into(),
            triple: host_triple(),
            commit: "c".repeat(40),
            tree: "t".repeat(40),
            manifest_sha256: "1".repeat(64),
            plan_sha256: "2".repeat(64),
            policy_sha256: "3".repeat(64),
            asset: "awman-test-asset".into(),
            asset_sha256: digest::sha256_file(&self.asset).unwrap(),
            selection_sha256: selection.sha256,
            destination: destination.map(str::to_owned),
            steps: STEPS.iter().map(|s| (*s).to_owned()).collect(),
            ready_agent: "claude".into(),
            min_cli_version: "0.54.0".into(),
            lifecycle_budget_seconds: 600,
            ready_budget_seconds: 420,
            budget_seconds: 1080,
        }
    }
    fn job_with(&self, dir: &str, target: Target, binding: SbxSmokeBinding) -> SbxSmokeJob {
        let out = self.s.work().join("sbx-smoke").join(dir);
        private_dir(&out).unwrap();
        SbxSmokeJob {
            binding,
            target,
            asset_path: self.asset.clone(),
            out_dir: out,
            interrupted: Arc::new(AtomicBool::new(false)),
            sbx_program: self.sbx.clone(),
            ssh_program: self.ssh.clone(),
            remote_tmp: self.s.tmp().to_string_lossy().into_owned(),
        }
    }
    fn mac(&self, dir: &str) -> SbxSmokeJob {
        self.job_with(dir, Target::Local, self.binding("sbx.macos-arm64", None))
    }
    fn linux(&self, dir: &str) -> SbxSmokeJob {
        self.job_with(
            dir,
            Target::Ssh {
                destination: "user@build-host".into(),
            },
            self.binding("sbx.linux-x64", Some("user@build-host")),
        )
    }
    fn admission(&mut self, dir: &str, secs: u64) -> Result<Admission> {
        let bin = self.s.bin();
        install(&mut self.s, "uname", &bin, FAKE_X64_UNAME);
        admission::admit_with(
            &Target::Ssh {
                destination: "user@build-host".into(),
            },
            &self.s.work().join(dir),
            &AtomicBool::new(false),
            &self.ssh,
            self.s.tmp().to_str().unwrap(),
            secs,
        )
    }
    fn flag(&self, name: &str) {
        fs::write(self.state.join(name), b"").unwrap();
    }
    fn clear(&self, name: &str) {
        let _ = fs::remove_file(self.state.join(name));
    }
    fn write(&self, name: &str, text: &str) {
        fs::write(self.state.join(name), text).unwrap();
    }
    fn calls(&self) -> String {
        fs::read_to_string(self.state.join("calls")).unwrap()
    }
    fn sandboxes(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.state.join("sandboxes"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
    fn finish(self) {
        assert!(
            !self.state.join("claude-ran").exists(),
            "an agent executable ran on the host"
        );
        self.s.finish();
    }
}

fn reason(report: &SbxSmokeReport) -> (Outcome, &str) {
    (report.outcome, report.reason_code.as_deref().unwrap_or(""))
}

#[cfg(target_os = "linux")]
fn linux_failure_details(job: &SbxSmokeJob, report: &SbxSmokeReport) -> String {
    let lifecycle = job.out_dir.join("lifecycle");
    let read = |name: &str| {
        fs::read_to_string(lifecycle.join(name))
            .unwrap_or_else(|error| format!("<unavailable: {error}>"))
    };
    format!(
        "reason={:?}; ssh-exit={}; ssh-log={}; receipt-bytes={:?}; reconcile={}",
        report.reason,
        read("ssh-exit.txt"),
        read("ssh.log"),
        fs::metadata(lifecycle.join("receipt.json")).map(|metadata| metadata.len()),
        fs::read_to_string(job.out_dir.join("reconcile.json"))
            .unwrap_or_else(|error| format!("<unavailable: {error}>")),
    )
}

/// Rewrite a report after tampering, refreshing its file list so only the
/// semantic check under test can reject it.
fn rewrite(job: &SbxSmokeJob, edit: impl FnOnce(&mut SbxSmokeReport)) {
    let path = job.out_dir.join("report.json");
    let mut report: SbxSmokeReport = read_json(&path).unwrap();
    edit(&mut report);
    report.files = files_except(&job.out_dir, "report.json").unwrap();
    write_json(&path, &report).unwrap();
}

// ───────────────────────────── pure ─────────────────────────────

#[test]
fn selection_is_mac_only_unless_a_linux_host_is_explicit() {
    let mac = select("sbx.macos-arm64", "sbx.linux-x64", None).unwrap();
    assert_eq!(mac.hosts.len(), 1);
    assert_eq!(mac.hosts[0].host, "local");
    assert_eq!(mac.hosts[0].destination, None);
    let both = select("sbx.macos-arm64", "sbx.linux-x64", Some("user@kvm1")).unwrap();
    assert_eq!(
        both.hosts[1],
        SbxHostSelection {
            id: "sbx.linux-x64".into(),
            host: "ssh".into(),
            destination: Some("user@kvm1".into())
        }
    );
    assert_eq!(both.sha256, SbxSelection::digest(&both.hosts).unwrap());
    assert_eq!(
        both,
        select("sbx.macos-arm64", "sbx.linux-x64", Some("user@kvm1")).unwrap(),
        "the digest is stable"
    );
    assert_ne!(mac.sha256, both.sha256);
    assert_ne!(
        both.sha256,
        select("sbx.macos-arm64", "sbx.linux-x64", Some("user@kvm2"))
            .unwrap()
            .sha256
    );
    for bad in ["-oProxyCommand=x", "a@b;c", "user@$(x)", ""] {
        assert!(select("sbx.macos-arm64", "sbx.linux-x64", Some(bad)).is_err());
    }
}

#[test]
fn a_frozen_selection_never_silently_adds_drops_or_substitutes_a_host() {
    let sel = |host: Option<&str>| select("sbx.macos-arm64", "sbx.linux-x64", host).unwrap();
    let none = BTreeSet::new();
    let linux_passed: BTreeSet<String> = ["sbx.linux-x64".to_owned()].into();
    // Mac only, unchanged.
    assert!(sel(None).admits(&sel(None), &none).is_ok());
    // Mac only, LINUX_HOST now set: blocked with the host named.
    let added = sel(None).admits(&sel(Some("h")), &none).unwrap_err();
    assert!(
        added.contains("Mac only") && added.contains("LINUX_HOST=h"),
        "{added}"
    );
    // Mac + h, same host.
    assert!(sel(Some("h")).admits(&sel(Some("h")), &none).is_ok());
    // Mac + h, LINUX_HOST unset: only a verified Linux pass may continue.
    let dropped = sel(Some("h")).admits(&sel(None), &none).unwrap_err();
    assert!(dropped.contains("LINUX_HOST=h"), "{dropped}");
    assert!(sel(Some("h")).admits(&sel(None), &linux_passed).is_ok());
    // Mac + h, another host: blocked even when h already passed.
    for passed in [&none, &linux_passed] {
        let other = sel(Some("h")).admits(&sel(Some("g")), passed).unwrap_err();
        assert!(
            other.contains("LINUX_HOST=g") && other.contains("LINUX_HOST=h"),
            "{other}"
        );
    }
}

#[test]
fn receipt_fields_decode_and_reject_malformed_base64() {
    assert_eq!(b64_decode("").unwrap(), b"");
    assert_eq!(b64_decode("Zg==").unwrap(), b"f");
    assert_eq!(b64_decode("Zm8=").unwrap(), b"fo");
    assert_eq!(b64_decode("Zm9vYmFy").unwrap(), b"foobar");
    assert_eq!(b64_decode("W10K").unwrap(), b"[]\n");
    for bad in ["Zg=", "Z===", "Zg==Zg==", "Zm9*"] {
        assert!(b64_decode(bad).is_err(), "{bad}");
    }
    assert_eq!(b64_field(&Value::Null).unwrap(), None);
    assert!(b64_field(&json!(1)).is_err());
}

#[test]
fn readiness_output_must_report_the_sbx_runtime() {
    let ok = ready_result(
        "claude",
        Some(0),
        br#"{"ready":true,"runtime":"docker-sbx-experimental"}"#,
    );
    assert!(ok.ready && ok.runtime_kind.as_deref() == Some("sbx"));
    assert_eq!(
        ok.argv,
        ["ready", "--agent", "claude", "--prepare-only", "--json"]
    );
    let docker = ready_result("claude", Some(0), br#"{"ready":true,"runtime":"docker"}"#);
    assert_eq!(docker.runtime_kind.as_deref(), Some("docker"));
    let noisy = ready_result(
        "claude",
        Some(0),
        b"progress\n{\"ready\":false,\"runtime\":\"docker-sbx-experimental\"}\n",
    );
    assert!(!noisy.ready);
    assert!(!ready_result("claude", Some(0), b"not json").ready);
    assert_eq!(
        sandbox_name(Path::new("/tmp/x/repo"), "claude"),
        sandbox_name(Path::new("/tmp/x/repo"), "claude")
    );
    assert!(sandbox_name(Path::new("/r"), "claude").starts_with("awman-"));
    assert!(sandbox_name(Path::new("/r"), "claude").ends_with("-claude"));
}

// ───────────────────────────── Mac (local target) ─────────────────────────────

#[test]
fn local_smoke_passes_binds_its_inputs_and_is_adopted_on_rerun() {
    let f = fixture("sbx_validation::release::tests::local_smoke_passes_binds_its_inputs_and_is_adopted_on_rerun");
    f.write("sandboxes/user-sandbox", "/elsewhere\n");
    let job = f.mac("pass");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Passed, ""),
        "{:?}",
        report.reason
    );
    assert!(report.sandbox.starts_with("awman-release-"));
    assert_eq!(report.steps.len(), STEPS.len());
    assert_eq!(report.cli.as_ref().unwrap().version, "0.54.1");
    assert_eq!(
        report.cli.as_ref().unwrap().sha256,
        digest::sha256_file(&f.sbx).unwrap()
    );
    assert_eq!(report.asset_version.as_deref(), Some("awman 9.9.9-test"));
    assert_eq!(report.limits, LIMITS);
    let record = verify_report(&job).unwrap();
    assert_eq!(record.outcome, "passed");
    assert_eq!(record.binding_sha256, job.binding.sha256().unwrap());
    assert_eq!(record.selection_sha256, job.binding.selection_sha256);
    assert_eq!(
        record.report_sha256,
        digest::sha256_file(&job.out_dir.join("report.json")).unwrap()
    );
    // Production readiness path: fixed argv, private state only, the
    // fingerprinted sbx, no AWMAN_TEST_* or other awman variable.
    assert_eq!(
        fs::read_to_string(f.state.join("ready-argv")).unwrap(),
        "ready --agent claude --prepare-only --json\n"
    );
    assert_eq!(
        fs::read_to_string(f.state.join("ready-env")).unwrap(),
        "AWMAN_HOME\n"
    );
    assert_eq!(
        fs::read_to_string(f.state.join("ready-config")).unwrap(),
        READY_CONFIG
    );
    assert_eq!(
        Path::new(
            fs::read_to_string(f.state.join("ready-sbx"))
                .unwrap()
                .trim()
        ),
        f.sbx
    );
    let cwd = fs::read_to_string(f.state.join("ready-cwd")).unwrap();
    assert_eq!(
        sandbox_name(Path::new(cwd.trim()), "claude"),
        report.ready_sandbox
    );
    assert!(
        !job.out_dir.join("ready/repo").exists(),
        "scratch repository removed"
    );
    assert!(
        !job.out_dir.join("ready/awman-home").exists(),
        "private state removed"
    );
    // Only this check's sandbox was created; the user's survives untouched.
    assert_eq!(f.sandboxes(), ["user-sandbox"]);
    let calls = f.calls();
    assert!(calls.contains(&format!(
        "--no-input create --name {} shell ",
        report.sandbox
    )));
    for forbidden in ["login", "logout", "secret", "--cloud", "user-sandbox"] {
        assert!(!calls.contains(forbidden), "{forbidden} in {calls}");
    }
    // Idempotent: a verifying report is adopted without touching the CLI.
    let again = run(&job).unwrap();
    assert_eq!(again, report);
    assert_eq!(f.calls(), calls);
    f.finish();
}

#[test]
fn local_prerequisites_block_before_any_sandbox_is_created() {
    let f = fixture(
        "sbx_validation::release::tests::local_prerequisites_block_before_any_sandbox_is_created",
    );
    let mut missing = f.mac("missing");
    missing.sbx_program = f.s.work().join("no-such-sbx");
    let report = run(&missing).unwrap();
    assert_eq!(reason(&report), (Outcome::Blocked, "sbx-cli-missing"));
    assert_eq!(verify_report(&missing).unwrap().outcome, "blocked");
    for (i, (flag, code)) in [
        ("fail-version", "sbx-cli-missing"),
        ("version", "sbx-cli-too-old"),
        ("signed-out", "sbx-not-signed-in"),
    ]
    .into_iter()
    .enumerate()
    {
        if flag == "version" {
            f.write("version", "0.53.9");
        } else {
            f.flag(flag);
        }
        let job = f.mac(&format!("blocked-{i}"));
        let report = run(&job).unwrap();
        assert_eq!(reason(&report), (Outcome::Blocked, code));
        assert!(
            !job.out_dir.join("intent.json").exists(),
            "no mutation, no intent"
        );
        f.clear(flag);
    }
    assert!(!f.calls().contains(" create "), "{}", f.calls());
    f.finish();
}

#[test]
fn a_blocked_report_is_retried_and_its_evidence_retained() {
    let f = fixture(
        "sbx_validation::release::tests::a_blocked_report_is_retried_and_its_evidence_retained",
    );
    f.flag("signed-out");
    let job = f.mac("retry");
    assert_eq!(run(&job).unwrap().outcome, Outcome::Blocked);
    f.clear("signed-out");
    assert_eq!(run(&job).unwrap().outcome, Outcome::Passed);
    let retained: Vec<_> = fs::read_dir(job.out_dir.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("retry-blocked-"))
        .collect();
    assert_eq!(retained.len(), 1, "the blocked attempt is kept aside");
    f.finish();
}

#[test]
fn lifecycle_round_trip_and_cleanup_failures_fail_and_only_the_owned_sandbox_is_removed() {
    let f = fixture("sbx_validation::release::tests::lifecycle_round_trip_and_cleanup_failures_fail_and_only_the_owned_sandbox_is_removed");
    f.write("sandboxes/user-sandbox", "/elsewhere\n");
    for (i, (flag, code)) in [
        ("fail-exec", "lifecycle"),
        ("fail-run", "lifecycle"),
        ("fail-stop", "lifecycle"),
        ("fail-rm", "cleanup"),
        ("rm-noop", "cleanup"),
    ]
    .into_iter()
    .enumerate()
    {
        f.flag(flag);
        let job = f.mac(&format!("fault-{i}"));
        let report = run(&job).unwrap();
        assert_eq!(
            reason(&report),
            (Outcome::Failed, code),
            "{flag}: {:?}",
            report.reason
        );
        assert_eq!(verify_report(&job).unwrap().outcome, "failed");
        assert!(
            report.ready.is_none(),
            "readiness never follows a failed lifecycle"
        );
        f.clear(flag);
        if flag == "rm-noop" || flag == "fail-rm" {
            // The fake really kept it; remove it for the next case.
            let _ = fs::remove_file(f.state.join("sandboxes").join(&report.sandbox));
        }
        assert_eq!(f.sandboxes(), ["user-sandbox"], "{flag}");
        // A recorded failure is final: rerunning returns it unchanged.
        assert_eq!(run(&job).unwrap(), report);
    }
    // A passing exit with no guest witness is a round-trip failure.
    let source = fs::read_to_string(&f.sbx).unwrap();
    let witness = "echo exec-output-witness; echo exec-error-witness >&2; cp \"$2/.host-probe\" \"$2/.guest-probe\" ;;";
    assert!(
        source.contains(witness),
        "the fake witness mutation must apply"
    );
    fs::write(
        &f.sbx,
        source.replace(
            witness,
            "echo exec-output-witness; echo exec-error-witness >&2; ;;",
        ),
    )
    .unwrap();
    let job = f.mac("no-witness");
    let report = run(&job).unwrap();
    assert_eq!(reason(&report), (Outcome::Failed, "lifecycle"));
    assert_eq!(
        report.steps.get("exec"),
        Some(&0),
        "exec exited 0 but left no witness"
    );
    assert_eq!(f.sandboxes(), ["user-sandbox"]);
    f.finish();
}

#[test]
fn unreadable_post_creation_cleanup_is_failed_not_retryable_blocked() {
    let f = fixture("sbx_validation::release::tests::unreadable_post_creation_cleanup_is_failed_not_retryable_blocked");
    f.write("fail-ls-at", "5");
    let job = f.mac("cleanup-listing-fails");
    let report = run(&job).unwrap();
    assert_eq!(reason(&report), (Outcome::Failed, "cleanup"));
    assert!(
        !crate::release::timing::read_trace(&job.out_dir.join("timing.json"))
            .unwrap()
            .complete,
        "failed cleanup is never a complete timing trace"
    );
    assert!(
        job.out_dir.join("intent.json").exists(),
        "ownership intent remains for reconciliation"
    );
    assert_eq!(
        run(&job).unwrap(),
        report,
        "a failed post-create cleanup remains final"
    );
    f.finish();
}

#[test]
fn readiness_failures_fail_and_its_sandbox_is_removed_and_verified() {
    let f = fixture("sbx_validation::release::tests::readiness_failures_fail_and_its_sandbox_is_removed_and_verified");
    for (i, (file, text)) in [
        ("ready-exit", "1"),
        (
            "ready-output",
            r#"{"ready":false,"runtime":"docker-sbx-experimental"}"#,
        ),
        ("ready-output", r#"{"ready":true,"runtime":"docker"}"#),
        ("ready-output", "garbage"),
    ]
    .into_iter()
    .enumerate()
    {
        f.write(file, text);
        let job = f.mac(&format!("ready-{i}"));
        let report = run(&job).unwrap();
        assert_eq!(
            reason(&report),
            (Outcome::Failed, "readiness"),
            "{file}={text}"
        );
        let trace = crate::release::timing::read_trace(&job.out_dir.join("timing.json")).unwrap();
        assert!(!trace.complete);
        assert!(
            trace.events.iter().any(|e| e.event == "check.ready"
                && e.edge == crate::release::timing::Edge::End
                && e.outcome == Some(crate::release::timing::Outcome::Failed)),
            "invalid readiness must not be timed as passed"
        );
        f.clear(file);
    }
    // The attested digest differs from the bytes on disk: never executed.
    let _ = fs::remove_file(f.state.join("ready-argv"));
    let mut binding = f.binding("sbx.macos-arm64", None);
    binding.asset_sha256 = "f".repeat(64);
    let job = f.job_with("ready-digest", Target::Local, binding);
    assert_eq!(reason(&run(&job).unwrap()), (Outcome::Failed, "readiness"));
    assert!(
        !f.state.join("ready-argv").exists(),
        "a mismatched asset never runs"
    );
    assert!(f.sandboxes().is_empty());
    f.finish();
}

#[test]
fn readiness_created_sandbox_is_removed_and_verified() {
    let f = fixture(
        "sbx_validation::release::tests::readiness_created_sandbox_is_removed_and_verified",
    );
    // awman ready creating its production sandbox is fine: it is removed
    // and verified absent, and the check still passes.
    f.flag("ready-creates");
    let job = f.mac("ready-creates");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Passed, ""),
        "{:?}",
        report.reason
    );
    assert!(f
        .calls()
        .contains(&format!("--no-input rm --force {}", report.ready_sandbox)));
    assert!(f.sandboxes().is_empty());
    f.clear("ready-creates");
    f.finish();
}

#[test]
fn an_unclaimed_readiness_name_collision_is_never_reconciled_as_owned() {
    let f = fixture("sbx_validation::release::tests::an_unclaimed_readiness_name_collision_is_never_reconciled_as_owned");
    let job = f.mac("ready-collision");
    let repo = job.out_dir.join("ready/repo");
    let name = sandbox_name(&repo, "claude");
    f.write(&format!("sandboxes/{name}"), "/unrelated\n");
    let report = run(&job).unwrap();
    assert_eq!(reason(&report), (Outcome::Blocked, "sbx-name-occupied"));
    assert!(
        f.state.join("sandboxes").join(name).exists(),
        "an unclaimed pre-existing sandbox is preserved"
    );
    assert_eq!(f.sandboxes().len(), 1);
    f.finish();
}

#[test]
fn a_hung_step_is_killed_at_its_deadline_and_never_passes() {
    let f = fixture(
        "sbx_validation::release::tests::a_hung_step_is_killed_at_its_deadline_and_never_passes",
    );
    f.flag("hang-exec");
    let mut binding = f.binding("sbx.macos-arm64", None);
    binding.lifecycle_budget_seconds = 2;
    let job = f.job_with("hang-lifecycle", Target::Local, binding);
    let started = Instant::now();
    let report = run(&job).unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "deadline not enforced"
    );
    assert_eq!(reason(&report), (Outcome::Failed, "timeout"));
    assert!(
        f.sandboxes().is_empty(),
        "cleanup still ran after the deadline"
    );
    f.clear("hang-exec");
    f.flag("ready-hang");
    let mut binding = f.binding("sbx.macos-arm64", None);
    binding.ready_budget_seconds = 2;
    let job = f.job_with("hang-ready", Target::Local, binding);
    let report = run(&job).unwrap();
    assert_eq!(reason(&report), (Outcome::Failed, "timeout"));
    assert!(report.outcome != Outcome::Passed);
    f.clear("ready-hang");
    f.finish();
}

#[test]
fn interruption_and_resume_reconcile_only_this_checks_resources() {
    let f = fixture("sbx_validation::release::tests::interruption_and_resume_reconcile_only_this_checks_resources");
    // An operator interrupt during a hung step: killed, own sandbox removed,
    // intent kept, no report.
    f.flag("hang-exec");
    let job = f.mac("interrupt");
    let flag = job.interrupted.clone();
    let calls = f.state.join("calls");
    let stopper = std::thread::spawn(move || {
        // Interrupt once the hanging `exec` step has started.
        awman_test_support::wait_for("the hung exec step", Duration::from_secs(30), || {
            fs::read_to_string(&calls)
                .ok()
                .filter(|c| c.contains("--no-input exec "))
                .map(|_| ())
        });
        flag.store(true, Ordering::SeqCst);
    });
    let error = run(&job).unwrap_err();
    stopper.join().unwrap();
    assert!(error.to_string().starts_with("interrupted"), "{error:#}");
    assert!(job.out_dir.join("intent.json").exists());
    assert!(!job.out_dir.join("report.json").exists());
    assert!(f.sandboxes().is_empty());
    f.clear("hang-exec");
    // A killed controller left its sandboxes behind next to a user's.
    let intent: Intent = read_json(&job.out_dir.join("intent.json")).unwrap();
    for name in [&intent.sandbox, &"user-sandbox".to_owned()] {
        f.write(&format!("sandboxes/{name}"), "/x\n");
    }
    job.interrupted.store(false, Ordering::SeqCst);
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Passed, ""),
        "{:?}",
        report.reason
    );
    assert_ne!(report.sandbox, intent.sandbox, "a fresh identity is used");
    assert_eq!(
        f.sandboxes(),
        ["user-sandbox"],
        "only owned names were removed"
    );
    let aside: Vec<_> = fs::read_dir(job.out_dir.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("interrupt-interrupted-")
        })
        .collect();
    assert_eq!(aside.len(), 1);
    let resume: Value = read_json(&aside[0].join("resume-reconcile.json")).unwrap();
    assert_eq!(resume["removed"], json!([intent.sandbox]));
    // After creation, unreadable cleanup is a terminal failure with ownership
    // retained, even when the underlying boundary is a signed-out CLI.
    let job2 = f.mac("unverifiable");
    write_json(
        &job2.out_dir.join("intent.json"),
        &Intent {
            obligation: job2.binding.obligation.clone(),
            ..intent.clone()
        },
    )
    .unwrap();
    f.flag("signed-out");
    let report = run(&job2).unwrap();
    assert_eq!(reason(&report), (Outcome::Failed, "cleanup"));
    assert!(job2.out_dir.join("intent.json").exists());
    f.clear("signed-out");
    let calls = f.calls();
    assert_eq!(run(&job2).unwrap(), report);
    assert_eq!(
        f.calls(),
        calls,
        "repairing login does not erase a cleanup failure"
    );
    // Removal that does not take effect is a cleanup failure, not a pass.
    let job3 = f.mac("leak");
    write_json(&job3.out_dir.join("intent.json"), &intent).unwrap();
    f.write(&format!("sandboxes/{}", intent.sandbox), "/x\n");
    f.flag("rm-noop");
    assert!(reconcile(&job3).is_err());
    assert_eq!(reason(&run(&job3).unwrap()), (Outcome::Failed, "cleanup"));
    f.clear("rm-noop");
    // A foreign intent is never acted on.
    let job4 = f.mac("foreign");
    write_json(
        &job4.out_dir.join("intent.json"),
        &Intent {
            sandbox: "user-sandbox".into(),
            ..intent.clone()
        },
    )
    .unwrap();
    assert!(reconcile(&job4).is_err());
    assert!(f.sandboxes().contains(&"user-sandbox".to_owned()));
    for name in f.sandboxes() {
        fs::remove_file(f.state.join("sandboxes").join(name)).unwrap();
    }
    f.finish();
}

#[test]
fn verification_rejects_unbound_tampered_short_or_leaking_evidence() {
    let f = fixture("sbx_validation::release::tests::verification_rejects_unbound_tampered_short_or_leaking_evidence");
    let job = f.mac("verify");
    let original = run(&job).unwrap();
    assert_eq!(original.outcome, Outcome::Passed);
    let report_bytes = fs::read(job.out_dir.join("report.json")).unwrap();
    let restore = || fs::write(job.out_dir.join("report.json"), &report_bytes).unwrap();
    // Unbound: any binding input differs.
    for edit in [
        (|b: &mut SbxSmokeBinding| b.commit = "d".repeat(40)) as fn(&mut SbxSmokeBinding),
        |b| b.asset_sha256 = "e".repeat(64),
        |b| b.selection_sha256 = "9".repeat(64),
        |b| b.plan_sha256 = "8".repeat(64),
    ] {
        let mut other = f.mac("verify");
        other.out_dir = job.out_dir.clone();
        edit(&mut other.binding);
        assert!(verify_report(&other).is_err());
        assert!(
            run(&other).is_err(),
            "a foreign binding never reuses the directory"
        );
    }
    // Modified raw evidence.
    let probe = job.out_dir.join("lifecycle/workspace/.guest-probe");
    let saved = fs::read(&probe).unwrap();
    fs::write(&probe, b"forged\n").unwrap();
    assert!(verify_report(&job).is_err());
    rewrite(&job, |_| {});
    assert!(
        verify_report(&job).is_err(),
        "a forged witness fails even when re-hashed"
    );
    fs::write(&probe, &saved).unwrap();
    restore();
    verify_report(&job).unwrap();
    // Short, duplicated or failed steps.
    for edit in [
        (|r: &mut SbxSmokeReport| {
            r.steps.remove("run");
        }) as fn(&mut SbxSmokeReport),
        |r| {
            r.steps.insert("run".into(), 1);
        },
        |r| {
            r.steps.insert("extra".into(), 0);
        },
        // The check itself overran its budget (the audit end bounds the check).
        |r| r.started = r.finished - awman_time::Duration::seconds(5000),
        |r| r.ready.as_mut().unwrap().runtime_kind = Some("docker".into()),
        |r| r.cli_after.as_mut().unwrap().sha256 = "0".repeat(64),
        |r| r.limits = "Everything is proven.".into(),
        |r| r.reason_code = Some("x".into()),
    ] {
        rewrite(&job, edit);
        assert!(verify_report(&job).is_err());
        restore();
    }
    // Missing step log.
    let log = job.out_dir.join("lifecycle/run.stderr");
    fs::remove_file(&log).unwrap();
    rewrite(&job, |_| {});
    assert!(verify_report(&job).is_err());
    fs::write(&log, b"").unwrap();
    restore();
    // A leaked sandbox in the audit listing.
    let audit_path = job.out_dir.join("reconcile.json");
    let mut audit: Value = read_json(&audit_path).unwrap();
    audit["listing"] = json!([]);
    audit["leaked"] = json!(1);
    write_json(&audit_path, &audit).unwrap();
    rewrite(&job, |_| {});
    assert!(
        verify_report(&job).is_err(),
        "a nonzero leak count cannot pass with an empty listing"
    );
    restore();
    audit = read_json(&audit_path).unwrap();
    audit["listing"] = json!([{"name": original.sandbox}]);
    write_json(&audit_path, &audit).unwrap();
    rewrite(&job, |_| {});
    assert!(verify_report(&job).is_err());
    f.finish();
}

#[test]
fn local_probe_classifies_missing_old_and_signed_out_cli() {
    let f = fixture(
        "sbx_validation::release::tests::local_probe_classifies_missing_old_and_signed_out_cli",
    );
    let probe = |sbx: &Path| probe_with(&Target::Local, "0.54.0", sbx, &f.ssh, LINUX_ARCH, true);
    let identity = probe(&f.sbx).unwrap();
    assert_eq!(identity.version, "0.54.1");
    assert_eq!(identity.sha256, digest::sha256_file(&f.sbx).unwrap());
    assert_eq!(
        probe(&f.s.work().join("absent")).unwrap_err().0,
        "sbx-cli-missing"
    );
    f.write("version", "0.53.0");
    assert_eq!(probe(&f.sbx).unwrap_err().0, "sbx-cli-too-old");
    f.clear("version");
    f.flag("signed-out");
    assert_eq!(probe(&f.sbx).unwrap_err().0, "sbx-not-signed-in");
    // Identity alone does not need a session.
    probe_with(&Target::Local, "0.0.0", &f.sbx, &f.ssh, LINUX_ARCH, false).unwrap();
    f.clear("signed-out");
    assert!(!f.calls().contains("create"));
    f.finish();
}

// ───────────────────────────── Linux over SSH ─────────────────────────────

#[cfg(target_os = "linux")]
#[test]
fn linux_x64_architecture_reaches_the_remote_lifecycle() {
    let mut f = fixture(
        "sbx_validation::release::tests::linux_x64_architecture_reaches_the_remote_lifecycle",
    );
    let bin = f.s.bin();
    install(&mut f.s, "uname", &bin, FAKE_X64_UNAME);
    let mut job = f.linux("x64-architecture");
    job.binding.triple = "x86_64-unknown-linux-gnu".into();
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Passed, ""),
        "{}",
        linux_failure_details(&job, &report)
    );
    assert_eq!(report.host.get("arch").map(String::as_str), Some("x86_64"));
    assert!(f.sandboxes().is_empty());
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_sbx_child_cannot_consume_streamed_probe() {
    let f =
        fixture("sbx_validation::release::tests::linux_sbx_child_cannot_consume_streamed_probe");
    f.flag("consume-stdin");
    let job = f.linux("stdin-fence");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Passed, ""),
        "{}",
        linux_failure_details(&job, &report)
    );
    assert!(f.sandboxes().is_empty());
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_smoke_over_ssh_passes_and_leaves_nothing_on_the_host() {
    let f = fixture("sbx_validation::release::tests::linux_smoke_over_ssh_passes_and_leaves_nothing_on_the_host");
    f.flag("force-setsid-fork");
    f.write("sandboxes/user-sandbox", "/elsewhere\n");
    let job = f.linux("linux");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Passed, ""),
        "{}",
        linux_failure_details(&job, &report)
    );
    assert!(
        fs::read_to_string(job.out_dir.join("remote-logs/exec.stdout"))
            .unwrap()
            .contains("exec-output-witness")
    );
    assert!(
        fs::read_to_string(job.out_dir.join("remote-logs/exec.stderr"))
            .unwrap()
            .contains("exec-error-witness")
    );
    let record = verify_report(&job).unwrap();
    assert_eq!(record.destination.as_deref(), Some("user@build-host"));
    assert_eq!(report.host["os"], "linux");
    assert_eq!(report.host["arch"], std::env::consts::ARCH);
    assert_eq!(
        report.asset_sha256.as_deref(),
        Some(job.binding.asset_sha256.as_str())
    );
    let root = remote_root(&job, &report.sandbox);
    assert_eq!(
        fs::read_to_string(f.state.join("ready-sbx"))
            .unwrap()
            .trim(),
        format!("{root}/bin/sbx")
    );
    assert!(
        !Path::new(&root).exists(),
        "the owned remote root is removed"
    );
    assert_eq!(f.sandboxes(), ["user-sandbox"]);
    assert_eq!(
        fs::read_to_string(f.state.join("ready-env")).unwrap(),
        "AWMAN_HOME\n"
    );
    assert_eq!(
        fs::read_to_string(f.state.join("ready-cwd"))
            .unwrap()
            .trim(),
        format!("{root}/repo")
    );
    let dests = fs::read_to_string(f.state.join("ssh-dest")).unwrap();
    assert!(dests.lines().all(|d| d == "user@build-host"), "{dests}");
    // Tampering: an aarch64 receipt or another destination never verifies.
    let receipt_path = job.out_dir.join("lifecycle/receipt.json");
    let saved = fs::read(&receipt_path).unwrap();
    let mut receipt: Value = serde_json::from_slice(&saved).unwrap();
    receipt["target"] = json!(if std::env::consts::ARCH == "x86_64" {
        "linux/aarch64"
    } else {
        "linux/x86_64"
    });
    fs::write(&receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
    rewrite(&job, |_| {});
    assert!(verify_report(&job).is_err());
    fs::write(&receipt_path, &saved).unwrap();
    rewrite(&job, |_| {});
    verify_report(&job).unwrap();
    let mut other = f.linux("linux");
    other.target = Target::Ssh {
        destination: "user@other".into(),
    };
    other.binding.destination = Some("user@other".into());
    assert!(verify_report(&other).is_err());
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_smoke_ignores_ambient_remote_git_routing() {
    let f =
        fixture("sbx_validation::release::tests::linux_smoke_ignores_ambient_remote_git_routing");
    let sentinel = f.s.work().join("sentinel-repo");
    let init =
        f.s.command("git")
            .args(["init", "--quiet", sentinel.to_str().unwrap()])
            .run();
    init.assert_success();
    let git_dir = sentinel.join(".git");
    fs::write(
        f.state.join("git-routing"),
        format!("{}\n{}\n", git_dir.display(), sentinel.display()),
    )
    .unwrap();

    let job = f.linux("ambient-git-routing");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Passed, ""),
        "{}",
        linux_failure_details(&job, &report)
    );
    assert!(
        !sentinel.join(".git/HEAD.lock").exists(),
        "the external repository was not selected for initialization"
    );
    f.finish();
}

#[test]
#[cfg(target_os = "linux")]
fn remote_reconciliation_stops_a_term_resistant_worker_before_removing_scratch() {
    use awman_test_support::{Ready, Stdin};
    let f = fixture("sbx_validation::release::tests::remote_reconciliation_stops_a_term_resistant_worker_before_removing_scratch");
    let name = "awman-release-0123456789abcdef01234567";
    let job = f.linux("worker-fence");
    let root = PathBuf::from(remote_root(&job, name));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("owner"), name).unwrap();
    let mut worker =
        f.s.command("sh")
            .args(["-s", "--", "run", name])
            .stdin(Stdin::Bytes(
                // Keep a child alive throughout reconciliation: short sleeps
                // could exit before the leak check and hide a parent-only kill.
                b"trap '' TERM\nsleep 60 &\necho worker-ready\nwait\n".to_vec(),
            ))
            .ready(Ready::StdoutLine("worker-ready".into()))
            .deadline(Duration::from_secs(30))
            .spawn();
    let stat = fs::read_to_string(format!("/proc/{}/stat", worker.pid())).unwrap();
    let start = stat.split_whitespace().nth(21).unwrap();
    fs::write(
        root.join("worker"),
        format!("{} {} {}\n", worker.pid(), start, name),
    )
    .unwrap();
    let result =
        f.s.command("sh")
            .args(["-s", "--", "remove", name, root.to_str().unwrap()])
            .stdin(Stdin::Bytes(SCRIPT.as_bytes().to_vec()))
            .deadline(Duration::from_secs(20))
            .run();
    result.assert_success();
    assert!(!root.exists(), "owned scratch root was not removed");
    assert_ne!(
        worker.wait(Duration::from_secs(2)),
        awman_test_support::Exit::Code(0),
        "TERM-resistant worker survived reconciliation"
    );
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_unreachable_signed_out_and_occupied_hosts_block_without_mutation() {
    let f = fixture("sbx_validation::release::tests::linux_unreachable_signed_out_and_occupied_hosts_block_without_mutation");
    f.flag("ssh-unreachable");
    let job = f.linux("unreachable");
    assert_eq!(
        reason(&run(&job).unwrap()),
        (Outcome::Blocked, "linux-host-unreachable")
    );
    assert!(
        job.out_dir.join("intent.json").exists(),
        "intent kept for the next resume"
    );
    assert_eq!(
        reason(&run(&job).unwrap()),
        (Outcome::Blocked, "linux-host-unreachable")
    );
    assert!(
        fs::read_dir(&job.out_dir).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("prior-report-")),
        "an unreachable reconciliation retains the original blocked report"
    );
    let error = probe_with(
        &job.target,
        "0.54.0",
        &f.sbx,
        &f.ssh,
        std::env::consts::ARCH,
        true,
    )
    .unwrap_err();
    assert_eq!(error.0, "linux-host-unreachable");
    f.clear("ssh-unreachable");
    // Reachable again: the earlier intent reconciles (its root never
    // existed) and the retry passes.
    let report = run(&job).unwrap();
    assert_eq!(
        report.outcome,
        Outcome::Passed,
        "{}",
        linux_failure_details(&job, &report)
    );
    fs::write(f.state.join("calls"), b"").unwrap();
    f.flag("signed-out");
    let job = f.linux("signed-out");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Blocked, "sbx-not-signed-in"),
        "{:?}",
        report.reason
    );
    assert_eq!(
        probe_with(
            &job.target,
            "0.54.0",
            &f.sbx,
            &f.ssh,
            std::env::consts::ARCH,
            true
        )
        .unwrap_err()
        .0,
        "sbx-not-signed-in"
    );
    f.clear("signed-out");
    f.write("version", "0.53.0");
    let job = f.linux("too-old");
    assert_eq!(
        reason(&run(&job).unwrap()),
        (Outcome::Blocked, "sbx-cli-too-old")
    );
    f.clear("version");
    assert!(!f.calls().contains(" create "), "{}", f.calls());
    let identity = probe_with(
        &job.target,
        "0.54.0",
        &f.sbx,
        &f.ssh,
        std::env::consts::ARCH,
        true,
    )
    .unwrap();
    assert_eq!(identity.sha256, digest::sha256_file(&f.sbx).unwrap());
    // A remote failure after create fails and still removes the sandbox.
    f.flag("fail-run");
    let job = f.linux("remote-fail");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Failed, "lifecycle"),
        "{:?}",
        report.reason
    );
    assert!(f.sandboxes().is_empty());
    f.clear("fail-run");
    // A foreign directory at the owned root path is never removed.
    let job = f.linux("foreign-root");
    let mut intent = Intent {
        schema: 1,
        obligation: job.binding.obligation.clone(),
        sandbox: "awman-release-0123456789abcdef01234567".into(),
        ready_sandbox: "awman-00000000-claude".into(),
        sandbox_claimed: false,
        ready_claimed: false,
        nonce_sha256: "0".repeat(64),
        workspace: "/w".into(),
        remote_root: Some(remote_root(&job, "awman-release-0123456789abcdef01234567")),
        destination: job.binding.destination.clone(),
        started: Utc::now(),
        deadline: Utc::now(),
    };
    let owned_root = intent.remote_root.as_ref().unwrap();
    intent.workspace = format!("{owned_root}/workspace");
    intent.ready_sandbox = sandbox_name(
        Path::new(&format!("{owned_root}/repo")),
        &job.binding.ready_agent,
    );
    let foreign = PathBuf::from(intent.remote_root.clone().unwrap());
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("owner"), "somebody-else").unwrap();
    write_json(&job.out_dir.join("intent.json"), &intent).unwrap();
    assert!(
        reconcile(&job).is_err(),
        "foreign occupancy never proves absence"
    );
    assert!(
        foreign.join("owner").exists(),
        "a foreign root is left untouched"
    );
    fs::remove_dir_all(&foreign).unwrap();
    f.finish();
}

#[test]
fn source_local_timing_preserves_the_executing_process_clock() {
    let t = fixture(
        "sbx_validation::release::tests::source_local_timing_preserves_the_executing_process_clock",
    );
    let job = t.mac("timing-clean");
    let r = run(&job).unwrap();
    assert!(r.passed(), "{:?}", r.reason);
    let trace = crate::release::timing::read_trace(&job.out_dir.join("timing.json")).unwrap();
    assert!(trace.complete);
    for name in [
        "check.transfer",
        "check.run",
        "check.ready",
        "check.cleanup",
    ] {
        assert!(
            trace.events.iter().any(|e| e.event == name
                && e.edge == crate::release::timing::Edge::End
                && e.outcome == Some(crate::release::timing::Outcome::Succeeded)),
            "missing {name}"
        );
    }
    assert!(trace.events.iter().all(|e| e
        .stamp
        .as_ref()
        .is_some_and(|s| s.source == crate::release::timing::Source::HostReported
            && s.monotonic_ns.is_some())));
    t.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_export_admission_is_bounded_owned_and_reuses_authenticated_completion() {
    let mut f = fixture("sbx_validation::release::tests::linux_export_admission_is_bounded_owned_and_reuses_authenticated_completion");
    f.flag("docker-consume-stdin");
    let a = f.admission("admission", 2).unwrap();
    assert!(!a.modelled && a.cleanup_verified);
    let calls = fs::read_to_string(f.state.join("docker-calls")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|l| l.starts_with("buildx build "))
            .count(),
        1
    );
    assert!(calls
        .contains("--builder existing --provenance=false --sbom=false --output type=oci,dest="));
    assert!(!calls.contains("create") && !calls.contains("use") && !calls.contains("prune"));
    let again = f.admission("admission", 2).unwrap();
    assert_eq!(a.receipt_sha256, again.receipt_sha256);
    let calls = fs::read_to_string(f.state.join("docker-calls")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|l| l.starts_with("buildx build "))
            .count(),
        1
    );
    let dir = f.s.work().join("admission");
    let intent: Value = read_json(&dir.join("intent.json")).unwrap();
    assert!(!Path::new(intent["remote_root"].as_str().unwrap()).exists());
    let receipt: Value = read_json(&dir.join("receipt.json")).unwrap();
    assert_eq!(receipt["global_before"], receipt["global_after"]);
    let result: Value = read_json(&dir.join("result.json")).unwrap();
    assert!(result["proves"]
        .as_str()
        .unwrap()
        .contains("not SBX's internal exporter"));
    fs::write(dir.join("receipt.json"), b"{}").unwrap();
    assert!(format!("{:#}", f.admission("admission", 2).unwrap_err()).contains("receipt changed"));
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_read_only_probe_blocks_the_first_boundary_without_export_or_global_changes() {
    let mut f = fixture("sbx_validation::release::tests::linux_read_only_probe_blocks_the_first_boundary_without_export_or_global_changes");
    let bin = f.s.bin();
    install(&mut f.s, "uname", &bin, FAKE_X64_UNAME);
    let target = Target::Ssh {
        destination: "user@build-host".into(),
    };
    f.flag("signed-out");
    f.flag("docker-off");
    assert_eq!(
        probe(&target, "0.54.0", &f.ssh).unwrap_err().0,
        "sbx-not-signed-in"
    );
    f.clear("signed-out");
    assert_eq!(
        probe(&target, "0.54.0", &f.ssh).unwrap_err().0,
        "sbx-builder-unavailable"
    );
    f.clear("docker-off");
    f.flag("buildx-missing");
    assert_eq!(
        probe(&target, "0.54.0", &f.ssh).unwrap_err().0,
        "sbx-builder-unavailable"
    );
    f.clear("buildx-missing");
    f.write("driver", "docker");
    f.flag("classic-store");
    let e = probe(&target, "0.54.0", &f.ssh).unwrap_err();
    assert_eq!(e.0, "sbx-oci-export-unsupported");
    assert!(e.1.contains("builder existing") && e.1.contains("docker driver"));
    assert!(e.1.contains("docker-container driver builder") && e.1.contains("operator's decision"));
    f.clear("classic-store");
    probe(&target, "0.54.0", &f.ssh).unwrap();
    assert!(!f.state.join("export-started").exists());
    assert!(!f.calls().contains(" create "));
    assert!(!f.s.home().join(".docker/config.json").exists());
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_export_failure_and_timeout_keep_evidence_and_verify_absence() {
    let mut f = fixture("sbx_validation::release::tests::linux_export_failure_and_timeout_keep_evidence_and_verify_absence");
    for flag in ["export-fail", "export-hang"] {
        f.flag(flag);
        let e = f.admission(flag, 1).unwrap_err();
        assert!(
            format!("{e:#}").contains("sbx-oci-export-unsupported"),
            "{e:#}"
        );
        let dir = f.s.work().join(flag);
        let result: Value = read_json(&dir.join("result.json")).unwrap();
        assert_eq!(result["success"], false);
        assert!(result["cleanup_error"].is_null());
        assert!(!dir.join("admission.json").exists());
        let i: Value = read_json(&dir.join("intent.json")).unwrap();
        assert!(!Path::new(i["remote_root"].as_str().unwrap()).exists());
        f.clear(flag);
    }
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_admission_global_mutation_is_failed_and_not_adopted() {
    let mut f = fixture(
        "sbx_validation::release::tests::linux_admission_global_mutation_is_failed_and_not_adopted",
    );
    f.flag("mutate-global");
    let e = f.admission("admission", 2).unwrap_err();
    assert!(format!("{e:#}").contains("global-docker-config-changed"));
    assert!(!f.s.work().join("admission/admission.json").exists());
    let calls = fs::read_to_string(f.state.join("docker-calls")).unwrap();
    assert!(f.admission("admission", 2).is_err());
    assert_eq!(
        fs::read_to_string(f.state.join("docker-calls")).unwrap(),
        calls
    );
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_partial_create_and_missing_or_lost_receipts_never_become_a_pass() {
    let f = fixture("sbx_validation::release::tests::linux_partial_create_and_missing_or_lost_receipts_never_become_a_pass");
    for flag in [
        "partial-create",
        "drop-run-receipt",
        "malformed-run-receipt",
    ] {
        f.flag(flag);
        let job = f.linux(flag);
        let report = run(&job).unwrap();
        assert_eq!(
            report.outcome,
            Outcome::Failed,
            "{flag}: {:?}",
            report.reason
        );
        let calls = f.calls();
        assert_eq!(
            run(&job).unwrap(),
            report,
            "a terminal failure is not rerun"
        );
        assert_eq!(f.calls(), calls);
        assert!(f.sandboxes().is_empty(), "{flag}: partial creation leaked");
        f.clear(flag);
    }
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_timeout_and_interruption_reconcile_the_worker_and_keep_owned_evidence() {
    let f = fixture("sbx_validation::release::tests::linux_timeout_and_interruption_reconcile_the_worker_and_keep_owned_evidence");
    f.flag("hang-create");
    f.flag("rm-unknown-fails");
    let mut job = f.linux("timeout");
    job.binding.lifecycle_budget_seconds = 1;
    job.binding.ready_budget_seconds = 1;
    job.binding.budget_seconds = 1;
    let report = run(&job).unwrap();
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(f.sandboxes().is_empty());
    assert!(
        !Path::new(&remote_root(&job, &report.sandbox)).exists(),
        "an absent partial-create name does not block owned-root cleanup"
    );
    let job = f.linux("interruption");
    job.interrupted.store(true, Ordering::SeqCst);
    assert!(format!("{:#}", run(&job).unwrap_err()).contains("interrupted"));
    assert!(job.out_dir.join("intent.json").exists());
    f.clear("hang-create");
    job.interrupted.store(false, Ordering::SeqCst);
    assert_eq!(run(&job).unwrap().outcome, Outcome::Passed);
    assert!(fs::read_dir(job.out_dir.parent().unwrap())
        .unwrap()
        .any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("interruption-interrupted")));
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_substituted_asset_and_unverifiable_cleanup_are_terminal_failures() {
    let f = fixture("sbx_validation::release::tests::linux_substituted_asset_and_unverifiable_cleanup_are_terminal_failures");
    let job = f.linux("asset-substitution");
    fs::write(&f.asset, b"substituted").unwrap();
    assert_eq!(run(&job).unwrap().outcome, Outcome::Failed);
    assert!(!f.calls().contains(" create "));
    f.finish();
    let f = fixture("sbx_validation::release::tests::linux_substituted_asset_and_unverifiable_cleanup_are_terminal_failures_cleanup");
    f.flag("rm-noop");
    let job = f.linux("unverifiable-cleanup");
    let report = run(&job).unwrap();
    assert_eq!(reason(&report), (Outcome::Failed, "cleanup"));
    assert!(job.out_dir.join("intent.json").exists());
    f.clear("rm-noop");
    reconcile(&job).unwrap();
    assert!(f.sandboxes().is_empty());
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_admission_lost_response_is_reconciled_before_a_bounded_resume() {
    let mut f = fixture("sbx_validation::release::tests::linux_admission_lost_response_is_reconciled_before_a_bounded_resume");
    f.flag("lose-admit-response");
    let e = f.admission("admission", 2).unwrap_err();
    assert_eq!(admission_error(e).0, "linux-host-unreachable");
    let dir = f.s.work().join("admission");
    let i: Value = read_json(&dir.join("intent.json")).unwrap();
    assert!(!Path::new(i["remote_root"].as_str().unwrap()).exists());
    f.flag("ssh-unreachable");
    assert!(f.admission("admission", 2).is_err());
    assert!(dir.join("intent.json").exists());
    f.clear("ssh-unreachable");
    f.clear("lose-admit-response");
    f.admission("admission", 2).unwrap();
    assert!(fs::read_dir(f.s.work()).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("admission-retained-")));
    let calls = fs::read_to_string(f.state.join("docker-calls")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|l| l.starts_with("buildx build "))
            .count(),
        2
    );
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_admission_interrupt_stops_the_owned_exporter_before_cleanup() {
    let mut f = fixture("sbx_validation::release::tests::linux_admission_interrupt_stops_the_owned_exporter_before_cleanup");
    let bin = f.s.bin();
    install(&mut f.s, "uname", &bin, FAKE_X64_UNAME);
    f.flag("export-hang");
    let dir = f.s.work().join("admission");
    let interrupt = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            admission::admit_with(
                &Target::Ssh {
                    destination: "user@build-host".into(),
                },
                &dir,
                &interrupt,
                &f.ssh,
                f.s.tmp().to_str().unwrap(),
                10,
            )
        });
        awman_test_support::wait_for("exporter entered", Duration::from_secs(4), || {
            f.state.join("export-started").exists().then_some(())
        });
        interrupt.store(true, Ordering::SeqCst);
        assert_eq!(
            admission_error(worker.join().unwrap().unwrap_err()).0,
            "interrupted"
        );
    });
    let i: Value = read_json(&dir.join("intent.json")).unwrap();
    assert!(!Path::new(i["remote_root"].as_str().unwrap()).exists());
    assert!(dir.join("transport.json").exists());
    assert!(!dir.join("admission.json").exists());
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_completed_export_survives_unreachable_cleanup_without_running_twice() {
    let mut f = fixture("sbx_validation::release::tests::linux_completed_export_survives_unreachable_cleanup_without_running_twice");
    f.flag("disconnect-after-export");
    assert_eq!(
        admission_error(f.admission("admission", 2).unwrap_err()).0,
        "linux-host-unreachable"
    );
    let dir = f.s.work().join("admission");
    assert!(dir.join("intent.json").exists());
    assert!(!dir.join("admission.json").exists());
    f.clear("ssh-unreachable");
    f.clear("disconnect-after-export");
    f.admission("admission", 2).unwrap();
    let calls = fs::read_to_string(f.state.join("docker-calls")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|l| l.starts_with("buildx build "))
            .count(),
        1
    );
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_completed_worker_reaps_an_orphan_in_its_owned_process_group() {
    let f = fixture("sbx_validation::release::tests::linux_completed_worker_reaps_an_orphan_in_its_owned_process_group");
    f.flag("orphan-exec");
    let job = f.linux("orphan");
    let report = run(&job).unwrap();
    assert_eq!(report.outcome, Outcome::Passed, "{:?}", report.reason);
    let pid = fs::read_to_string(f.state.join("orphan-pid")).unwrap();
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"));
    assert!(stat.is_err() || stat.unwrap().split_whitespace().nth(2) == Some("Z"));
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_reconciliation_rejects_substituted_names_and_destinations_before_removal() {
    let f = fixture("sbx_validation::release::tests::linux_reconciliation_rejects_substituted_names_and_destinations_before_removal");
    let job = f.linux("ownership");
    assert_eq!(run(&job).unwrap().outcome, Outcome::Passed);
    f.write("sandboxes/user-sandbox", "/user-workspace\n");
    let intent: Intent = read_json(&job.out_dir.join("intent.json")).unwrap();
    let calls = f.calls();
    for changed in 0..4 {
        let mut forged = intent.clone();
        match changed {
            0 => forged.ready_sandbox = "user-sandbox".into(),
            1 => forged.ready_sandbox = "--all".into(),
            2 => forged.destination = Some("user@other".into()),
            _ => forged.workspace = "/foreign-workspace".into(),
        }
        write_json(&job.out_dir.join("intent.json"), &forged).unwrap();
        assert!(reconcile(&job).is_err());
        assert_eq!(
            f.calls(),
            calls,
            "reject ownership before any SBX operation"
        );
        assert!(run(&job).is_err(), "changed evidence is not rerun");
    }
    assert_eq!(f.sandboxes(), ["user-sandbox"]);
    f.finish();
}

// ───────────────────── review resolution (WI 0112) ─────────────────────

fn retained_with(job: &SbxSmokeJob, label: &str) -> usize {
    let name = job
        .out_dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    fs::read_dir(job.out_dir.parent().unwrap())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{name}-{label}-"))
        })
        .count()
}

#[cfg(target_os = "linux")]
#[test]
fn linux_lost_response_is_retryable_only_after_a_verified_reconcile() {
    let f = fixture("sbx_validation::release::tests::linux_lost_response_is_retryable_only_after_a_verified_reconcile");
    // The worker finished and cleaned up; only its response was lost.
    f.flag("lose-run-response");
    let job = f.linux("lost");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Blocked, "linux-host-unreachable"),
        "{:?}",
        report.reason
    );
    let audit: Value = read_json(&job.out_dir.join("reconcile.json")).unwrap();
    assert_eq!(audit["transport_lost"], true);
    assert_eq!(audit["root"], "absent");
    assert!(f.sandboxes().is_empty());
    f.clear("lose-run-response");
    // The same command resumes and passes; the blocked attempt is kept aside.
    let report = run(&job).unwrap();
    assert_eq!(
        report.outcome,
        Outcome::Passed,
        "{}",
        linux_failure_details(&job, &report)
    );
    assert_eq!(retained_with(&job, "blocked"), 1);

    // A lost response hiding a product failure: the retry runs the product
    // again, which fails, and that failure is final.
    f.flag("lose-run-response");
    f.flag("fail-run");
    let job = f.linux("lost-product-failure");
    assert_eq!(reason(&run(&job).unwrap()).0, Outcome::Blocked);
    f.clear("lose-run-response");
    let failed = run(&job).unwrap();
    assert_eq!(reason(&failed), (Outcome::Failed, "lifecycle"));
    assert_eq!(run(&job).unwrap(), failed, "a failure is never rerun");
    f.clear("fail-run");

    // Cleanup that cannot be verified after the loss stays FAILED.
    f.flag("lose-run-response");
    f.flag("rm-noop");
    let job = f.linux("lost-unverified");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Failed, "cleanup"),
        "{:?}",
        report.reason
    );
    assert!(job.out_dir.join("intent.json").exists());
    f.clear("rm-noop");
    f.clear("lose-run-response");
    assert_eq!(
        run(&job).unwrap(),
        report,
        "unverified cleanup is not retried"
    );
    reconcile(&job).unwrap();
    assert!(f.sandboxes().is_empty());
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_failed_readiness_listing_keeps_ownership_for_reconciliation() {
    let f = fixture("sbx_validation::release::tests::linux_failed_readiness_listing_keeps_ownership_for_reconciliation");
    // Readiness creates its sandbox; the worker's final listing then fails
    // (session, ready-pre, cleanup, ready-final) and the response is lost.
    f.flag("ready-creates");
    f.write("fail-ls-at", "4");
    f.flag("lose-run-response");
    let job = f.linux("ready-final-fails");
    let report = run(&job).unwrap();
    assert_ne!(report.outcome, Outcome::Passed);
    assert!(
        f.sandboxes().is_empty(),
        "the readiness sandbox leaked behind a failed listing: {:?}",
        f.sandboxes()
    );
    let receipt: Value =
        serde_json::from_slice(&fs::read(f.state.join("lost-receipt")).unwrap()).unwrap();
    assert_eq!(receipt["exit"], 1, "an unverified listing is not a pass");
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_worker_stops_readiness_descendants_before_listing_for_absence() {
    let f = fixture("sbx_validation::release::tests::linux_worker_stops_readiness_descendants_before_listing_for_absence");
    f.flag("ready-grandchild");
    let job = f.linux("grandchild");
    let report = run(&job).unwrap();
    assert_eq!(
        report.outcome,
        Outcome::Passed,
        "{}",
        linux_failure_details(&job, &report)
    );
    assert!(f.sandboxes().is_empty(), "{:?}", f.sandboxes());
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_an_sbx_exit_255_is_a_diagnosed_failure_not_a_lost_response() {
    let f = fixture("sbx_validation::release::tests::linux_an_sbx_exit_255_is_a_diagnosed_failure_not_a_lost_response");
    f.flag("exit255-create");
    let job = f.linux("exit255");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Failed, "lifecycle"),
        "{:?}",
        report.reason
    );
    assert_eq!(
        fs::read_to_string(job.out_dir.join("lifecycle/ssh-exit.txt")).unwrap(),
        "1"
    );
    assert_eq!(report.steps.get("create"), Some(&255));
    assert!(job.out_dir.join("remote-logs/create.stdout").exists());
    assert!(f.sandboxes().is_empty());
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_git_older_than_2_32_blocks_before_any_sandbox() {
    let mut f = fixture(
        "sbx_validation::release::tests::linux_git_older_than_2_32_blocks_before_any_sandbox",
    );
    let bin = f.s.bin();
    install(
        &mut f.s,
        "git",
        &bin,
        "#!/bin/sh\nif test \"$1\" = --version; then echo 'git version 2.25.1'; exit 0; fi\nexec /usr/bin/git \"$@\"\n",
    );
    let job = f.linux("old-git");
    let report = run(&job).unwrap();
    assert_eq!(
        reason(&report),
        (Outcome::Blocked, "linux-host-prerequisite"),
        "{:?}",
        report.reason
    );
    assert!(report.reason.unwrap().contains("git-too-old"));
    assert!(!f.calls().contains(" create "));
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn remote_cleanup_stops_the_survivors_of_a_dead_worker_leader() {
    let f = fixture("sbx_validation::release::tests::remote_cleanup_stops_the_survivors_of_a_dead_worker_leader");
    let name = "awman-release-0123456789abcdef01234568";
    let job = f.linux("dead-leader");
    let root = PathBuf::from(remote_root(&job, name));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("owner"), name).unwrap();
    // A group leader that dies at once, leaving a member in its group:
    // `timeout` (without --foreground) leads its own process group. The
    // supervised wrapper stays alive so the sandbox does not reap the tree.
    let holder = f
        .s
        .command("sh")
        .args([
            "-c",
            "timeout 60 sh -c 'sleep 60 > /dev/null 2>&1 & echo $PPID $!; kill -KILL $PPID'; echo started; exec sleep 60",
        ])
        .ready(awman_test_support::Ready::StdoutLine("started".into()))
        .deadline(Duration::from_secs(30))
        .spawn();
    let text = holder.stdout_so_far();
    let mut pids = text.split_whitespace();
    let (leader, member) = (
        pids.next().unwrap().to_owned(),
        pids.next().unwrap().to_owned(),
    );
    let alive = |pid: &str| {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit(") ").next().and_then(|r| r.split(' ').next()) != Some("Z"))
    };
    awman_test_support::wait_for("leader exited", Duration::from_secs(5), || {
        (!alive(&leader)).then_some(())
    });
    assert!(alive(&member));
    fs::write(root.join("worker"), format!("{leader} 1 {name}\n")).unwrap();
    let result =
        f.s.command("sh")
            .args(["-s", "--", "remove", name, root.to_str().unwrap()])
            .stdin(awman_test_support::Stdin::Bytes(SCRIPT.as_bytes().to_vec()))
            .deadline(Duration::from_secs(20))
            .run();
    let survived = alive(&member);
    if survived {
        f.s.command("kill").args(["-KILL", &member]).run();
    }
    result.assert_success();
    assert!(
        !survived,
        "a member of the dead worker's group survived cleanup"
    );
    assert!(!root.exists());
    f.finish();
}

#[test]
fn a_schema_one_mac_report_still_verifies_under_unchanged_mac_rules() {
    let f = fixture("sbx_validation::release::tests::a_schema_one_mac_report_still_verifies_under_unchanged_mac_rules");
    let job = f.mac("legacy");
    assert_eq!(run(&job).unwrap().outcome, Outcome::Passed);
    // The binding digest is what an in-flight attempt recorded; it is stable.
    assert_eq!(job.binding.schema, 1);
    rewrite(&job, |r| r.schema = 1);
    let intent_path = job.out_dir.join("intent.json");
    let mut intent: Intent = read_json(&intent_path).unwrap();
    intent.schema = 1;
    intent.sandbox_claimed = false;
    intent.ready_claimed = false;
    write_json(&intent_path, &intent).unwrap();
    rewrite(&job, |_| {});
    assert_eq!(verify_report(&job).unwrap().outcome, "passed");
    let calls = f.calls();
    assert_eq!(run(&job).unwrap().schema, 1, "adopted, not rerun");
    assert_eq!(f.calls(), calls);
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn a_schema_one_linux_report_does_not_verify() {
    let f = fixture("sbx_validation::release::tests::a_schema_one_linux_report_does_not_verify");
    let job = f.linux("legacy-linux");
    assert_eq!(run(&job).unwrap().outcome, Outcome::Passed);
    rewrite(&job, |r| r.schema = 1);
    assert!(verify_report(&job).is_err());
    f.finish();
}

#[test]
fn a_legacy_intent_owns_both_of_its_names_on_reconcile() {
    let f = fixture(
        "sbx_validation::release::tests::a_legacy_intent_owns_both_of_its_names_on_reconcile",
    );
    let job = f.mac("legacy-intent");
    let sandbox = "awman-release-0123456789abcdef01234569";
    let ready = "awman-00000000-claude";
    let intent = Intent {
        schema: 1,
        obligation: job.binding.obligation.clone(),
        sandbox: sandbox.into(),
        ready_sandbox: ready.into(),
        sandbox_claimed: false,
        ready_claimed: false,
        nonce_sha256: "0".repeat(64),
        workspace: "/w".into(),
        remote_root: None,
        destination: None,
        started: Utc::now(),
        deadline: Utc::now(),
    };
    write_json(&job.out_dir.join("intent.json"), &intent).unwrap();
    f.write(&format!("sandboxes/{sandbox}"), "/w\n");
    f.write(&format!("sandboxes/{ready}"), "/w\n");
    f.write("sandboxes/user-sandbox", "/elsewhere\n");
    assert!(reconcile(&job).unwrap(), "a live legacy sandbox is a leak");
    assert_eq!(f.sandboxes(), ["user-sandbox"]);
    f.finish();
}

#[test]
fn the_budget_ends_with_the_check_not_after_its_audit() {
    let f = fixture(
        "sbx_validation::release::tests::the_budget_ends_with_the_check_not_after_its_audit",
    );
    let job = f.mac("budget");
    assert_eq!(run(&job).unwrap().outcome, Outcome::Passed);
    let audit: Value = read_json(&job.out_dir.join("reconcile.json")).unwrap();
    let end: DateTime<Utc> = serde_json::from_value(audit["check_finished"].clone()).unwrap();
    let budget = awman_time::Duration::seconds(job.binding.budget_seconds as i64);
    // Finished within budget; the audit then took 30 s.
    rewrite(&job, |r| {
        r.started = end - budget + awman_time::Duration::seconds(1);
        r.finished = end + awman_time::Duration::seconds(30);
    });
    verify_report(&job).unwrap();
    // The check itself overran.
    rewrite(&job, |r| {
        r.started = end - budget - awman_time::Duration::seconds(1)
    });
    assert!(format!("{:#}", verify_report(&job).unwrap_err()).contains("budget"));
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_admission_classifies_unreadable_docker_state_and_follows_a_host_change() {
    let mut f = fixture("sbx_validation::release::tests::linux_admission_classifies_unreadable_docker_state_and_follows_a_host_change");
    let docker = f.s.bin().join("docker");
    let source = fs::read_to_string(&docker).unwrap();
    fs::write(
        &docker,
        source.replace(
            "'context show') echo default ;;",
            "'context show') test -f \"$D/context-unreadable\" && exit 1; echo default ;;",
        ),
    )
    .unwrap();
    f.flag("context-unreadable");
    let e = f.admission("unreadable", 2).unwrap_err();
    assert_eq!(admission_error(e).0, "linux-host-prerequisite");
    let calls = fs::read_to_string(f.state.join("docker-calls")).unwrap();
    assert!(!calls.contains("buildx build"), "nothing is exported");
    f.clear("context-unreadable");
    f.admission("unreadable", 2).unwrap();

    // A completed admission for one host is archived, not fatal, when the
    // (not yet pinned) selection moves to another host.
    let dir = f.s.work().join("unreadable");
    let other = admission::admit_with(
        &Target::Ssh {
            destination: "user@other-host".into(),
        },
        &dir,
        &AtomicBool::new(false),
        &f.ssh,
        f.s.tmp().to_str().unwrap(),
        2,
    )
    .unwrap();
    assert_eq!(other.destination.as_deref(), Some("user@other-host"));
    assert!(fs::read_dir(f.s.work()).unwrap().any(|e| e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("unreadable-retained-")));
    f.finish();
}

/// The production controller glue, not just the library: `run::run` over the
/// fault world, with the World's live SBX transport pointed at the fake SSH.
/// Admission runs the real payload before pin and push, and an explicit
/// supersede reconciles a leftover admission intent before archiving it.
#[cfg(target_os = "linux")]
#[test]
fn production_controller_admits_linux_export_before_pin_and_reconciles_on_supersede() {
    use crate::release::{forge_dir, journal::StateRoot, run, world::SbxTransport};
    let mut f = fixture("sbx_validation::release::tests::production_controller_admits_linux_export_before_pin_and_reconciles_on_supersede");
    let bin = f.s.bin();
    install(&mut f.s, "uname", &bin, FAKE_X64_UNAME);
    let path = f.s.work().join("world");
    let plan = serde_json::from_str(include_str!(
        "../../tests/release_contract/fixtures/release-plan.json"
    ))
    .unwrap();
    let seeded = forge_dir::seed(&path, "v0.15.0", plan);
    let dir = forge_dir::Dir { path: path.clone() };
    let mut world = forge_dir::world(&path, std::sync::Arc::new(AtomicBool::new(false)));
    world.sbx_transport = Some(SbxTransport {
        ssh: f.ssh.clone(),
        remote_tmp: f.s.tmp().to_str().unwrap().into(),
    });
    let root = StateRoot::new(path.join("state")).unwrap();
    let opts = |supersede: bool| run::Options {
        linux_host: Some("user@build-host".into()),
        decided_at: Some(seeded.clock - awman_time::Duration::seconds(600)),
        supersede,
        ..Default::default()
    };
    let builds = || {
        fs::read_to_string(f.state.join("docker-calls"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("buildx build "))
            .count()
    };
    let pushed = || dir.load().calls.iter().any(|c| c.starts_with("push "));
    let admission = path.join("state/v0.15.0/preflight/linux.sbx.oci-export");

    // 1. The export ran through the real payload, its response was lost:
    // blocked before pin, nothing pushed, ownership retained.
    f.flag("lose-admit-response");
    let e = run::run(&world, &root, &opts(false)).unwrap_err();
    assert!(
        e.message.contains("linux-host-unreachable") || e.code == "linux-host-unreachable",
        "{}: {}",
        e.code,
        e.message
    );
    assert_eq!(builds(), 1, "the live admission did not export");
    assert!(!pushed(), "pushed before admission completed");
    assert!(admission.join("intent.json").exists());
    assert!(!admission.join("admission.json").exists());
    // As if the controller was killed before its own readback finished: the
    // intent is the only ownership record left.
    let _ = fs::remove_file(admission.join("reconcile.json"));
    f.clear("lose-admit-response");

    // 2. SUPERSEDE=1 reconciles that intent over SSH before archiving it, then
    // admits again; the fault at pin shows admission precedes pin.
    dir.with(|s| {
        s.faults.push(forge_dir::Fault {
            op: "checkpoint:pin".into(),
            nth: 1,
            effect: "error".into(),
        })
    });
    let e = run::run(&world, &root, &opts(true)).unwrap_err();
    assert_eq!(e.code, "network", "{}", e.message);
    assert!(!pushed());
    let archived: Vec<_> = fs::read_dir(admission.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("linux.sbx.oci-export-superseded-")
        })
        .collect();
    assert_eq!(archived.len(), 1, "{archived:?}");
    let reconciled: Value = read_json(&archived[0].join("reconcile.json")).unwrap();
    assert_eq!(reconciled["cleanup_verified"], true);
    assert_eq!(builds(), 2, "the new selection was not admitted");
    assert!(admission.join("admission.json").exists());
    f.finish();
}

/// WI 0140 section 2.4: a kit-builder storage fault during exact-asset readiness
/// is an environment BLOCK (the same generation resumes after admission's one
/// permitted repair); every other readiness failure stays a FAILED product check.
#[test]
fn readiness_storage_fault_in_the_kit_builder_blocks_and_other_failures_still_fail() {
    let f = fixture("sbx_validation::release::tests::readiness_storage_fault_in_the_kit_builder_blocks_and_other_failures_still_fail");
    f.write("ready-exit", "1");
    for (i, (stderr, expected)) in [
        (
            "build mixin: open /var/lib/containerd/meta.db: read-only file system",
            (Outcome::Blocked, "sbx-builder-storage"),
        ),
        (
            "sbx-kit-builder: write /dev/vdf: input/output error",
            (Outcome::Blocked, "sbx-builder-storage"),
        ),
        // A storage error elsewhere, or a builder error without one, is a product failure.
        (
            "cannot write .git/index: read-only file system",
            (Outcome::Failed, "readiness"),
        ),
        (
            "containerd: kit validation rejected the mixin",
            (Outcome::Failed, "readiness"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        f.write("ready-stderr", stderr);
        let job = f.mac(&format!("storage-{i}"));
        let report = run(&job).unwrap();
        assert_eq!(reason(&report), expected, "{stderr}");
        assert!(f.sandboxes().is_empty());
    }
    f.finish();
}

#[cfg(target_os = "linux")]
#[test]
fn linux_readiness_storage_fault_in_the_kit_builder_blocks_and_other_failures_still_fail() {
    let f = fixture("sbx_validation::release::tests::linux_readiness_storage_fault_in_the_kit_builder_blocks_and_other_failures_still_fail");
    f.write("ready-exit", "1");
    for (i, (stderr, expected)) in [
        (
            "containerd meta.db: read-only file system",
            (Outcome::Blocked, "sbx-builder-storage"),
        ),
        (
            "kit validation rejected the mixin",
            (Outcome::Failed, "readiness"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        f.write("ready-stderr", stderr);
        let job = f.linux(&format!("storage-{i}"));
        let report = run(&job).unwrap();
        assert_eq!(
            reason(&report),
            expected,
            "{}",
            linux_failure_details(&job, &report)
        );
        assert!(f.sandboxes().is_empty());
    }
    f.finish();
}

/// WI 0140 section 2.3: the real `kit-build` verb runs the cached predecessor's
/// readiness through the fake SSH host, removes its readiness sandbox and
/// root, and reports a storage fault for classification. Never candidate
/// evidence: no SBX smoke report or record is written.
#[cfg(target_os = "linux")]
#[test]
fn linux_kit_build_exercise_runs_the_cached_predecessor_and_cleans_up() {
    use super::kit_build::{self as kb, KitBuildReq, KitInput};
    let f = fixture(
        "sbx_validation::release::tests::linux_kit_build_exercise_runs_the_cached_predecessor_and_cleans_up",
    );
    let target = Target::Ssh {
        destination: "user@build-host".into(),
    };
    let sha = digest::sha256_file(&f.asset).unwrap();
    let remote_tmp = f.s.tmp().to_string_lossy().into_owned();
    let interrupted = AtomicBool::new(false);
    let exercise = |label: &str| {
        let dir = f.s.work().join(label);
        private_dir(&dir).unwrap();
        let (name, _) = new_identity("awman-preflight-").unwrap();
        let built = kb::kit_build(
            &target,
            &KitBuildReq {
                dir: &dir,
                name: &name,
                agent: "claude",
                input: KitInput::Remote { sha256: &sha },
                deadline: Instant::now() + Duration::from_secs(120),
                interrupted: &interrupted,
                ssh: &f.ssh,
                remote_tmp: &remote_tmp,
            },
        )
        .unwrap();
        kb::kit_build_reconcile(
            &target,
            &dir,
            &name,
            &f.ssh,
            &remote_tmp,
            Duration::from_secs(60),
        )
        .unwrap();
        assert!(!Path::new(&kb::kit_remote_root(&remote_tmp, &name)).exists());
        built
    };
    // Not cached on the host: nothing runs, nothing is claimed.
    let absent = exercise("absent");
    assert!(!absent.input_present && absent.blocked.is_none() && !absent.passed());
    // Cached and digest-verified: readiness runs against the fake builder.
    let cache = f.s.home().join(".cache/awman-release/fixtures");
    fs::create_dir_all(&cache).unwrap();
    fs::copy(&f.asset, cache.join(&sha)).unwrap();
    let ok = exercise("ok");
    assert!(ok.passed(), "{ok:?}");
    assert!(ok.cleanup_verified);
    f.write("ready-exit", "1");
    f.write("ready-stderr", "containerd meta.db: read-only file system");
    f.flag("ready-creates");
    let bad = exercise("storage");
    assert!(!bad.passed());
    assert!(kb::builder_storage_fault(&bad.output), "{}", bad.output);
    assert!(f.sandboxes().is_empty(), "{:?}", f.sandboxes());
    assert!(!f.state.join("claude-ran").exists());
    f.finish();
}
