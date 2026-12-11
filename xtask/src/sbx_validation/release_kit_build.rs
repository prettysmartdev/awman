//! Environment-readiness kit build (WI 0140 §2.3) and SBX kit-builder control
//! (§2.4). The exercise runs the pinned, digest-verified **predecessor**
//! release's `awman ready --prepare-only` exactly as the smoke runs the
//! candidate, so it reaches `sbx kit validate` and the kit builder. It is never
//! evidence for the candidate.
use super::*;
use std::sync::atomic::Ordering;

/// SBX kit-builder control. **UNVERIFIED on a real host** (WI 0140 §6 item 1):
/// the name, the listing fields and the stop verb come only from the v0.15.0
/// incident record. Every value lives here; any deviation in what the CLI
/// reports (builder row absent, unknown state, stop refused) makes the repair
/// refuse with the operator remedy. Nothing broader is ever attempted.
pub(crate) mod builder {
    /// Exact builder sandbox name observed in the incident.
    pub(crate) const NAME: &str = "sbx-kit-builder";
    /// Read-only listing (also proves the account is signed in).
    pub(crate) const LIST: &[&str] = &["--no-input", "ls", "--json"];
    /// Stop only the named builder. No start: the next kit build starts it.
    pub(crate) const STOP: &[&str] = &["--no-input", "stop", NAME];
    /// Bound for the stop itself (design: 120 s restart bound).
    pub(crate) const STOP_SECS: u64 = 120;
    /// Bound for one listing (existing smoke listing bound).
    pub(crate) const LIST_SECS: u64 = 60;
    /// States that mean "no work in progress".
    pub(crate) const IDLE: &[&str] = &["running", "stopped", "exited", "created"];
    /// States that mean "work in progress"; anything else is unknown.
    pub(crate) const ACTIVE: &[&str] = &[
        "creating",
        "starting",
        "stopping",
        "building",
        "pulling",
        "removing",
        "restarting",
    ];
}

/// Storage fault signature in readiness/kit-build output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageSignature {
    ReadOnly,
    IoError,
}
pub(crate) fn storage_signature(text: &str) -> Option<StorageSignature> {
    let t = text.to_ascii_lowercase();
    if t.contains("input/output error") || t.contains("i/o error") {
        Some(StorageSignature::IoError)
    } else if t.contains("read-only file system") || t.contains("emergency_ro") {
        Some(StorageSignature::ReadOnly)
    } else {
        None
    }
}
/// The signature must also name the kit builder or its containerd store, so an
/// unrelated read-only path (for example the private repository) is a product
/// or environment failure, never a builder repair candidate.
pub(crate) fn builder_storage_fault(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    storage_signature(text).is_some()
        && (t.contains(builder::NAME) || t.contains("containerd") || t.contains("meta.db"))
}

/// One parsed SBX listing, as the builder repair reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ListingFacts {
    /// `Some` only when exactly one row is named `builder::NAME`.
    pub builder: Option<String>,
    pub builder_rows: usize,
    pub builder_state: String,
    /// Rows in an `ACTIVE` state, by name.
    pub active: Vec<String>,
    /// Rows whose state is absent or not in `IDLE`/`ACTIVE`.
    pub unknown_rows: usize,
    /// Every listed name other than the builder.
    pub others: Vec<String>,
}
pub(crate) fn parse_listing(bytes: &[u8]) -> Result<ListingFacts> {
    let v: Value = serde_json::from_slice(bytes).context("unreadable SBX listing")?;
    // Same envelope rules as the smoke; unknown JSON is never "idle".
    crate::release::sbx::contains_name(&v, builder::NAME)?;
    let rows = match &v {
        Value::Array(rows) => rows.clone(),
        other => other
            .get("sandboxes")
            .or_else(|| other.get("Sandboxes"))
            .and_then(Value::as_array)
            .cloned()
            .context("invalid SBX listing envelope")?,
    };
    let mut f = ListingFacts::default();
    for row in rows {
        let name = row
            .get("name")
            .or_else(|| row.get("Name"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let state = ["status", "Status", "state", "State"]
            .iter()
            .filter_map(|k| row.get(*k).and_then(Value::as_str))
            .next()
            .map(|s| s.trim().to_ascii_lowercase());
        let state = state
            .as_deref()
            .map(|s| s.split_whitespace().next().unwrap_or(""));
        match state {
            Some(s) if builder::ACTIVE.contains(&s) => f.active.push(name.clone()),
            Some(s) if builder::IDLE.contains(&s) => {}
            _ => f.unknown_rows += 1,
        }
        if name == builder::NAME {
            f.builder_rows += 1;
            f.builder_state = state.unwrap_or("unknown").to_owned();
        } else {
            f.others.push(name);
        }
    }
    if f.builder_rows == 1 {
        f.builder = Some(builder::NAME.into());
    }
    Ok(f)
}

/// Readiness input: the cached pinned predecessor.
pub(crate) enum KitInput<'a> {
    /// A local file whose digest was verified against the plan pin.
    Local { path: &'a Path, sha256: &'a str },
    /// `~/.cache/awman-release/fixtures/<sha256>` on the SSH account.
    Remote { sha256: &'a str },
}
pub(crate) struct KitBuildReq<'a> {
    pub dir: &'a Path,
    /// `awman-preflight-<16 hex>`: private, unique, persisted before use.
    pub name: &'a str,
    pub agent: &'a str,
    pub input: KitInput<'a>,
    pub deadline: Instant,
    pub interrupted: &'a AtomicBool,
    pub ssh: &'a Path,
    pub remote_tmp: &'a str,
}
#[derive(Debug, Clone, Default)]
pub(crate) struct KitBuild {
    /// `false`: no verified diagnostic input exists; nothing ran.
    pub input_present: bool,
    pub blocked: Option<String>,
    pub cli_sha256: String,
    pub cli_version: String,
    pub ready_exit: Option<i32>,
    pub ready: bool,
    pub runtime_kind: Option<String>,
    /// Sanitised tail of stdout+stderr for classification and the record.
    pub output: String,
    pub cleanup_verified: bool,
    pub ready_sandbox: String,
}
impl KitBuild {
    pub(crate) fn passed(&self) -> bool {
        self.input_present
            && self.blocked.is_none()
            && self.ready_exit == Some(0)
            && self.ready
            && self.runtime_kind.as_deref() == Some("sbx")
    }
}
pub(crate) fn kit_remote_root(remote_tmp: &str, name: &str) -> String {
    format!(
        "{}/awman-sbx-release-{name}",
        remote_tmp.trim_end_matches('/')
    )
}
fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let start = text.len().saturating_sub(4096);
    let start = (start..text.len())
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(text.len());
    text[start..].to_owned()
}
fn first_semver(text: &str) -> Option<String> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find(|w| w.split('.').count() == 3 && w.split('.').all(|p| !p.is_empty()))
        .map(str::to_owned)
}
fn remaining(deadline: Instant) -> Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(TimedOut("kit build deadline".into()).into());
    }
    Ok(left)
}

/// Run the minimal kit build. The caller persisted its intent (with `name`)
/// before calling and reconciles with [`kit_build_reconcile`] on any error.
pub(crate) fn kit_build(target: &Target, req: &KitBuildReq) -> Result<KitBuild> {
    ensure!(
        req.name.starts_with("awman-preflight-") && safe_word(req.name) && safe_word(req.agent),
        "invalid kit-build ownership name or agent"
    );
    match (target, &req.input) {
        (Target::Local, KitInput::Local { path, sha256 }) => kit_build_local(req, path, sha256),
        (Target::Ssh { destination }, KitInput::Remote { sha256 }) => {
            kit_build_remote(destination, req, sha256)
        }
        _ => bail!("kit-build input does not match its target"),
    }
}

fn kit_build_local(req: &KitBuildReq, input: &Path, sha: &str) -> Result<KitBuild> {
    let mut out = KitBuild::default();
    if !input.is_file() {
        return Ok(out);
    }
    let dir = req.dir;
    private_dir(dir)?;
    // Never execute the cached path: copy, set 0700, verify the copy.
    let exe = dir.join("awman");
    fs::copy(input, &exe)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
    }
    if digest::sha256_file(&exe)? != sha {
        out.blocked = Some("input-digest".into());
        return Ok(out);
    }
    out.input_present = true;
    let cli = match locate("sbx") {
        Ok(c) => c,
        Err(_) => {
            out.blocked = Some("sbx-cli-missing".into());
            return Ok(out);
        }
    };
    out.cli_sha256 = digest::sha256_file(&cli)?;
    let mut v = Command::new(&cli);
    v.current_dir(dir).arg("--version");
    let code = to_files(
        &mut v,
        &dir.join("version.stdout"),
        &dir.join("version.stderr"),
        Instant::now() + Duration::from_secs(PROBE_SECS).min(remaining(req.deadline)?),
        Some(req.interrupted),
        "sbx --version",
    )?;
    out.cli_version = fs::read_to_string(dir.join("version.stdout"))
        .ok()
        .and_then(|s| first_semver(&s))
        .unwrap_or_default();
    if code != 0 {
        out.blocked = Some("sbx-cli-missing".into());
        return Ok(out);
    }
    let repo = dir.join("repo");
    private_dir(&repo)?;
    let repo = repo.canonicalize()?;
    out.ready_sandbox = sandbox_name(&repo, req.agent);
    match local_listing(&cli, dir, "pre", req.deadline) {
        Ok(bytes) => {
            if listing_contains(&bytes, &out.ready_sandbox)? {
                out.blocked = Some("sbx-name-occupied".into());
                return Ok(out);
            }
        }
        Err(e) if is::<TimedOut>(&e) || is::<Interrupted>(&e) => return Err(e),
        Err(_) => {
            out.blocked = Some("sbx-not-signed-in".into());
            return Ok(out);
        }
    }
    git_init(&repo, &dir.join("repo.log"))?;
    let home = dir.join("awman-home");
    private_dir(&home)?;
    write_atomic(&home.join("config.json"), READY_CONFIG.as_bytes())?;
    // Creation intent for the readiness sandbox, before it can exist.
    write_atomic(&dir.join("ready-claim"), out.ready_sandbox.as_bytes())?;
    let mut ready = readiness_command(&exe, &repo, &home, &cli);
    ready.args(ready_argv(req.agent));
    let exit = to_files(
        &mut ready,
        &dir.join("ready.stdout"),
        &dir.join("ready.stderr"),
        req.deadline,
        Some(req.interrupted),
        "awman ready (kit build)",
    )?;
    let stdout = fs::read(dir.join("ready.stdout"))?;
    let mut text = stdout.clone();
    text.extend(fs::read(dir.join("ready.stderr")).unwrap_or_default());
    let result = ready_result(req.agent, Some(exit), &stdout);
    out.ready_exit = Some(exit);
    out.ready = result.ready;
    out.runtime_kind = result.runtime_kind;
    out.output = tail(&text);
    Ok(out)
}

fn local_listing(cli: &Path, dir: &Path, label: &str, deadline: Instant) -> Result<Vec<u8>> {
    let stdout = dir.join(format!("{label}.stdout"));
    let mut c = Command::new(cli);
    c.current_dir(dir).args(builder::LIST);
    let until = (Instant::now() + Duration::from_secs(builder::LIST_SECS)).min(deadline);
    let code = to_files(
        &mut c,
        &stdout,
        &dir.join(format!("{label}.stderr")),
        until,
        None,
        "sbx ls",
    )?;
    ensure!(code == 0, "sbx ls --json exited {code}");
    Ok(fs::read(stdout)?)
}

fn kit_build_remote(destination: &str, req: &KitBuildReq, sha: &str) -> Result<KitBuild> {
    ensure!(
        crate::release::util::is_sha256(sha),
        "invalid predecessor digest"
    );
    let root = kit_remote_root(req.remote_tmp, req.name);
    let ready_sandbox = sandbox_name(Path::new(&format!("{root}/repo")), req.agent);
    let total = remaining(req.deadline)?;
    // The remote readiness bound leaves time for setup and owned cleanup.
    let ready_secs = total.as_secs().saturating_sub(40).max(10).to_string();
    let mut c = ssh_command_with(
        req.ssh,
        destination,
        &[
            "sh",
            "-s",
            "--",
            "kit-build",
            req.name,
            &root,
            sha,
            req.agent,
            &ready_sandbox,
            &ready_secs,
        ],
    )?;
    let (code, bytes) = capture(
        &mut c,
        Some(script_stdin()?),
        total,
        Some(req.interrupted),
        "Linux SBX kit build",
    )?;
    write_atomic(&req.dir.join("receipt.json"), &bytes)?;
    if matches!(code, Some(255) | None) {
        return Err(blocked(
            "linux-host-unreachable",
            format!("{destination}: SSH lost during the kit build (exit {code:?})"),
        ));
    }
    let line = String::from_utf8_lossy(&bytes);
    let receipt: Value = line
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str(l.trim()).ok())
        .context("kit-build receipt missing")?;
    ensure!(
        receipt["schema"] == 1 && receipt["mode"] == "kit-build" && receipt["name"] == req.name,
        "kit-build receipt does not belong to this check"
    );
    let stdout = b64_field(&receipt["stdout"])?.unwrap_or_default();
    let mut text = stdout.clone();
    text.extend(b64_field(&receipt["stderr"])?.unwrap_or_default());
    let exit = receipt["ready_exit"].as_i64().map(|e| e as i32);
    let result = ready_result(req.agent, exit, &stdout);
    Ok(KitBuild {
        input_present: receipt["input"] == "executed",
        blocked: receipt["blocked"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        cli_sha256: receipt["cli_sha256"].as_str().unwrap_or_default().into(),
        cli_version: receipt["cli_version"].as_str().unwrap_or_default().into(),
        ready_exit: exit,
        ready: result.ready,
        runtime_kind: result.runtime_kind,
        output: tail(&text),
        cleanup_verified: receipt["cleanup_verified"] == true,
        ready_sandbox,
    })
}

/// Stop code for an error out of this module: interruption and deadlines keep
/// their own codes; a typed prerequisite keeps its code; anything else is an
/// environment block (never a product verdict).
pub(crate) fn error_code(e: &anyhow::Error) -> &'static str {
    if is::<Interrupted>(e) {
        "interrupted"
    } else if is::<TimedOut>(e) {
        "timeout"
    } else if let Some(b) = e.chain().find_map(|c| c.downcast_ref::<Blocked>()) {
        b.code
    } else {
        "sbx-smoke-blocked"
    }
}

/// Remove only what the kit build claimed, then read absence back.
pub(crate) fn kit_build_reconcile(
    target: &Target,
    dir: &Path,
    name: &str,
    ssh: &Path,
    remote_tmp: &str,
    budget: Duration,
) -> Result<()> {
    ensure!(
        name.starts_with("awman-preflight-") && safe_word(name),
        "invalid kit-build owner"
    );
    let deadline = Instant::now() + budget;
    match target {
        Target::Local => {
            let claim = dir.join("ready-claim");
            if claim.exists() {
                let sandbox = fs::read_to_string(&claim)?;
                ensure!(safe_word(sandbox.trim()), "invalid readiness claim");
                let cli = locate("sbx")?;
                let mut listing = local_listing(&cli, dir, "reconcile-pre", deadline)?;
                if listing_contains(&listing, sandbox.trim())? {
                    let mut rm = Command::new(&cli);
                    rm.current_dir(dir)
                        .args(["--no-input", "rm", "--force", sandbox.trim()]);
                    to_files(
                        &mut rm,
                        &dir.join("reconcile-rm.stdout"),
                        &dir.join("reconcile-rm.stderr"),
                        deadline,
                        None,
                        "sbx rm",
                    )?;
                    listing = local_listing(&cli, dir, "reconcile-post", deadline)?;
                }
                ensure!(
                    !listing_contains(&listing, sandbox.trim())?,
                    "readiness sandbox {} survived removal",
                    sandbox.trim()
                );
            }
            for scratch in ["repo", "awman-home", "awman"] {
                let p = dir.join(scratch);
                if p.is_dir() {
                    fs::remove_dir_all(&p)?;
                } else if p.exists() {
                    fs::remove_file(&p)?;
                }
                ensure!(!p.exists(), "scratch {} survived", p.display());
            }
            Ok(())
        }
        Target::Ssh { destination } => {
            let root = kit_remote_root(remote_tmp, name);
            let left = || remaining(deadline).map(|d| d.as_secs().max(1));
            let list = |secs: u64| -> Result<Value> {
                let mut c =
                    ssh_command_with(ssh, destination, &["sh", "-s", "--", "list", name, &root])?;
                let (code, bytes) = capture(
                    &mut c,
                    Some(script_stdin()?),
                    Duration::from_secs(secs),
                    None,
                    "kit-build cleanup listing",
                )?;
                ensure!(code == Some(0), "cannot list {destination} (exit {code:?})");
                Ok(serde_json::from_slice(&bytes)?)
            };
            let mut state = list(left()?)?;
            if state["root"] != "absent" {
                let mut c =
                    ssh_command_with(ssh, destination, &["sh", "-s", "--", "remove", name, &root])?;
                let (code, _) = capture(
                    &mut c,
                    Some(script_stdin()?),
                    Duration::from_secs(left()?),
                    None,
                    "kit-build cleanup",
                )?;
                ensure!(
                    code == Some(0),
                    "owned kit-build cleanup failed on {destination} (exit {code:?})"
                );
                state = list(left()?)?;
            }
            ensure!(
                state["root"] == "absent",
                "kit-build root absence is unverifiable on {destination}: {}",
                state["root"]
            );
            Ok(())
        }
    }
}

/// Read-only builder listing for the selected account. Returns the raw bytes;
/// [`parse_listing`] derives the facts. Uses the same CLI the smoke resolves.
pub(crate) fn builder_listing(
    target: &Target,
    ssh: &Path,
    remote_tmp: &str,
    dir: &Path,
) -> Result<Vec<u8>> {
    private_dir(dir)?;
    match target {
        Target::Local => {
            let cli = locate("sbx")?;
            local_listing(
                &cli,
                dir,
                "builder-listing",
                Instant::now() + Duration::from_secs(builder::LIST_SECS),
            )
        }
        Target::Ssh { destination } => {
            // The `list` verb is read-only; this name/root is never created.
            let (name, _) = new_identity("awman-preflight-")?;
            let root = kit_remote_root(remote_tmp, &name);
            let mut c =
                ssh_command_with(ssh, destination, &["sh", "-s", "--", "list", &name, &root])?;
            let (code, bytes) = capture(
                &mut c,
                Some(script_stdin()?),
                Duration::from_secs(builder::LIST_SECS + 10),
                None,
                "SBX builder listing",
            )?;
            ensure!(
                code == Some(0),
                "cannot reach {destination} (exit {code:?})"
            );
            let v: Value = serde_json::from_slice(&bytes)?;
            ensure!(
                v["listing_exit"] == 0,
                "sbx ls --json failed on {destination}"
            );
            b64_field(&v["listing"])?.context("empty SBX listing")
        }
    }
}

/// Stop exactly `builder::NAME`. No start, prune, removal or context change.
pub(crate) fn builder_stop(
    target: &Target,
    ssh: &Path,
    dir: &Path,
    interrupted: &AtomicBool,
) -> Result<()> {
    if interrupted.load(Ordering::SeqCst) {
        return Err(Interrupted("interrupted before builder stop".into()).into());
    }
    match target {
        Target::Local => {
            let cli = locate("sbx")?;
            let mut c = Command::new(&cli);
            c.current_dir(dir).args(builder::STOP);
            let code = to_files(
                &mut c,
                &dir.join("builder-stop.stdout"),
                &dir.join("builder-stop.stderr"),
                Instant::now() + Duration::from_secs(builder::STOP_SECS),
                None,
                "sbx stop (kit builder)",
            )?;
            ensure!(code == 0, "sbx stop {} exited {code}", builder::NAME);
            Ok(())
        }
        Target::Ssh { destination } => {
            let mut c = ssh_command_with(
                ssh,
                destination,
                &["sh", "-s", "--", "builder-stop", builder::NAME],
            )?;
            let (code, _) = capture(
                &mut c,
                Some(script_stdin()?),
                Duration::from_secs(builder::STOP_SECS + 10),
                None,
                "SBX builder stop",
            )?;
            ensure!(
                code == Some(0),
                "builder stop on {destination} exited {code:?}"
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn storage_signature_requires_the_builder_store_for_a_repair_candidate() {
        let incident = "failed to build mixin: open /var/lib/containerd/io.containerd.metadata.v1.bolt/meta.db: read-only file system";
        assert_eq!(
            storage_signature(incident),
            Some(StorageSignature::ReadOnly)
        );
        assert!(builder_storage_fault(incident));
        assert!(builder_storage_fault(
            "sbx-kit-builder: write /dev/vdf: input/output error"
        ));
        // A read-only path elsewhere is not the builder's store.
        assert!(!builder_storage_fault(
            "cannot write repo/.git/index: read-only file system"
        ));
        assert!(!builder_storage_fault("containerd: image not found"));
    }
    #[test]
    fn listing_facts_never_treat_unknown_or_ambiguous_rows_as_idle() {
        let f = parse_listing(br#"[{"name":"sbx-kit-builder","status":"running"},{"name":"mine","status":"stopped"}]"#).unwrap();
        assert_eq!(f.builder.as_deref(), Some("sbx-kit-builder"));
        assert!(f.active.is_empty());
        assert_eq!(f.unknown_rows, 0);
        assert_eq!(f.others, ["mine"]);
        let f = parse_listing(
            br#"{"sandboxes":[{"name":"sbx-kit-builder","status":"building"},{"name":"x"}]}"#,
        )
        .unwrap();
        assert_eq!(f.active, ["sbx-kit-builder"]);
        assert_eq!(f.unknown_rows, 1);
        let f = parse_listing(br#"[{"name":"other","status":"running"}]"#).unwrap();
        assert!(f.builder.is_none());
        assert!(parse_listing(br#"{"rows":[]}"#).is_err());
        assert!(parse_listing(b"not json").is_err());
    }
}
