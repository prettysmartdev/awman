//! Pre-dispatch OCI export capability. This is prerequisite evidence, never
//! release-readiness evidence. No context/default builder changes or registry pulls.
use super::*;
use std::sync::atomic::Ordering;

const EXPORT_SECS: u64 = 120;
/// What a passing admission proves, stated in its log and its result record.
/// Which process and builder SBX itself uses to export during readiness has
/// not been observed on a real host, so this is not evidence about it.
pub(super) const PROVES: &str = "this exercise proves only that the existing Buildx builder \
can perform a Buildx OCI export; it is not SBX's internal exporter and not readiness evidence";

fn validate_receipt(receipt: &Value, intent: &AdmissionIntent, builder: &str) -> Result<()> {
    ensure!(
        receipt["schema"] == 1
            && receipt["mode"] == "admit"
            && receipt["name"] == intent.name
            && receipt["root"] == intent.remote_root
            && receipt["exit"] == 0
            && receipt["export_exit"] == 0
            && receipt["blocked"] == ""
            && b64_field(&receipt["builder"])? == Some(builder.as_bytes().to_vec())
            && b64_field(&receipt["global_before"])?.is_some_and(|v| !v.is_empty())
            && receipt["global_before"] == receipt["global_after"]
            && receipt["export_bytes"].as_u64().is_some_and(|n| n > 0)
            && receipt["export_sha256"]
                .as_str()
                .is_some_and(digest::is_sha256),
        "invalid or incomplete OCI export admission receipt"
    );
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Admission {
    pub schema: u32,
    pub modelled: bool,
    pub destination: Option<String>,
    pub probe_sha256: String,
    pub receipt_sha256: String,
    pub cleanup_verified: bool,
}
impl Admission {
    pub(crate) fn modelled(target: &Target) -> Self {
        Self {
            schema: 1,
            modelled: true,
            destination: match target {
                Target::Local => None,
                Target::Ssh { destination } => Some(destination.clone()),
            },
            probe_sha256: String::new(),
            receipt_sha256: String::new(),
            cleanup_verified: true,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdmissionIntent {
    schema: u32,
    obligation: String,
    name: String,
    remote_root: String,
    destination: String,
    started: DateTime<Utc>,
    deadline: DateTime<Utc>,
}

fn call(
    ssh: &Path,
    destination: &str,
    args: &[&str],
    secs: u64,
    interrupted: Option<&AtomicBool>,
) -> Result<(Option<i32>, Vec<u8>)> {
    let mut c = ssh_command_with(ssh, destination, args)?;
    capture(
        &mut c,
        Some(script_stdin()?),
        Duration::from_secs(secs),
        interrupted,
        "Linux SBX export admission",
    )
    // An SSH call that did not answer in time is the same infrastructure
    // condition as a lost connection: retryable after reconciliation.
    .map_err(|e| {
        if is::<TimedOut>(&e) {
            blocked(
                "linux-host-unreachable",
                format!("{destination}: SSH call timed out after {secs} s: {e:#}"),
            )
        } else {
            e
        }
    })
}

/// Reconcile *before* probing/retrying. A live worker is stopped before its
/// root is removed. Absence is read back independently; intent stays on error.
pub(crate) fn reconcile_admission(dir: &Path, ssh: &Path) -> Result<()> {
    let path = dir.join("intent.json");
    if !path.exists() {
        return Ok(());
    }
    let i: AdmissionIntent = read_json(&path)?;
    let until = Instant::now() + Duration::from_secs(60);
    let remaining = || -> Result<u64> {
        let secs = until.saturating_duration_since(Instant::now()).as_secs();
        if secs == 0 {
            return Err(blocked(
                "linux-host-unreachable",
                "admission cleanup reached its 60 s deadline; ownership retained",
            ));
        }
        Ok(secs)
    };
    ensure!(
        i.schema == 1
            && i.obligation == "sbx.linux-x64"
            && valid_ssh_destination(&i.destination)
            && i.name.starts_with(SANDBOX_PREFIX)
            && safe_word(&i.name)
            && i.remote_root
                .ends_with(&format!("/awman-sbx-release-{}", i.name))
            && !i.remote_root.contains(".."),
        "untrusted admission ownership"
    );
    let list = || -> Result<Value> {
        let (code, bytes) = call(
            ssh,
            &i.destination,
            &["sh", "-s", "--", "admission-list", &i.name, &i.remote_root],
            remaining()?,
            None,
        )?;
        if code != Some(0) {
            return Err(blocked(
                "linux-host-unreachable",
                format!(
                    "cannot reach {} to verify admission cleanup (exit {code:?})",
                    i.destination
                ),
            ));
        }
        Ok(serde_json::from_slice(&bytes)?)
    };
    let mut state = list()?;
    if state["root"] == "owned" {
        let (code, _) = call(
            ssh,
            &i.destination,
            &["sh", "-s", "--", "remove", &i.name, &i.remote_root],
            remaining()?,
            None,
        )?;
        if matches!(code, Some(255) | None) {
            return Err(blocked(
                "linux-host-unreachable",
                format!(
                    "cannot reach {} to remove the admission root",
                    i.destination
                ),
            ));
        }
        ensure!(
            code == Some(0),
            "owned admission worker/root cleanup failed on {}",
            i.destination
        );
        state = list()?;
    }
    ensure!(
        state["root"] == "absent",
        "admission root absence is unverifiable on {}: {}",
        i.destination,
        state["root"]
    );
    write_json(
        &dir.join("reconcile.json"),
        &json!({"schema":1,"destination":i.destination,"root":i.remote_root,"cleanup_verified":true,"at":Utc::now()}),
    )?;
    Ok(())
}

/// The controller's admission over the World's SBX transport (`ssh` and
/// remote base: `ssh` and `/tmp` in production, a fake in tests).
pub(crate) fn admit_export(
    target: &Target,
    dir: &Path,
    interrupted: &AtomicBool,
    ssh: &Path,
    remote_tmp: &str,
) -> Result<Admission> {
    admit_with(target, dir, interrupted, ssh, remote_tmp, EXPORT_SECS)
}

pub(super) fn admit_with(
    target: &Target,
    dir: &Path,
    interrupted: &AtomicBool,
    ssh: &Path,
    remote_tmp: &str,
    secs: u64,
) -> Result<Admission> {
    let Target::Ssh { destination } = target else {
        bail!("export admission requires a selected Linux SSH host");
    };
    ensure!(
        valid_ssh_destination(destination),
        "invalid admission destination"
    );
    private_dir(dir)?;
    // A completed admission is written only after its cleanup verified
    // absence and nothing can recreate that root, so it needs no new readback
    // (which would tie a pre-pin host change to the old host's reachability).
    if dir.join("intent.json").exists() && !dir.join("admission.json").exists() {
        reconcile_admission(dir, ssh)
            .context("previous admission ownership retained; cleanup must verify before retry")?;
    }
    if dir.join("result.json").exists() {
        let old: Value = read_json(&dir.join("result.json"))?;
        ensure!(old["failure_kind"] != "failed", "retained admission failed; inspect its evidence and explicitly supersede before another export");
    }
    if interrupted.load(Ordering::SeqCst) {
        return Err(Interrupted("export admission interrupted".into()).into());
    }
    let probe = remote_probe(destination, ssh)?;
    let text = |key: &str| -> Result<String> {
        Ok(
            String::from_utf8(b64_field(&probe[key])?.unwrap_or_default())?
                .trim()
                .into(),
        )
    };
    check_tools(&probe, destination)?;
    ensure!(
        text("os")? == "Linux" && text("arch")? == LINUX_ARCH,
        "admission requires Linux/x86_64"
    );
    check_builder(&probe, destination)?;
    if probe["session"] != 0 {
        return Err(blocked(
            "sbx-not-signed-in",
            format!("run sbx login on {destination} as the SSH account"),
        ));
    }
    // Unrelated sandboxes in the session listing are not builder identity.
    let mut identity = probe.clone();
    identity
        .as_object_mut()
        .context("probe object")?
        .remove("listing");
    let probe_sha256 = digest::input_digest(&identity)?;
    // A valid export receipt can outlive a lost cleanup readback. Reconcile
    // first (above), then adopt only with the same live host/builder facts.
    if !dir.join("admission.json").exists() && dir.join("result.json").exists() {
        let previous: Value = read_json(&dir.join("result.json"))?;
        if previous["error"].is_null()
            && previous["failure_kind"] == "blocked"
            && digest::input_digest(&read_json::<Value>(&dir.join("probe.json"))?)? == probe_sha256
        {
            let receipt: Value = read_json(&dir.join("receipt.json"))?;
            let intent: AdmissionIntent = read_json(&dir.join("intent.json"))?;
            validate_receipt(&receipt, &intent, &builder_name(&probe)?)?;
            let recovered = Admission {
                schema: 1,
                modelled: false,
                destination: Some(destination.clone()),
                probe_sha256,
                receipt_sha256: digest::sha256_file(&dir.join("receipt.json"))?,
                cleanup_verified: true,
            };
            write_json(&dir.join("admission.json"), &recovered)?;
            eprintln!("release sbx [Linux {destination}]: adopted authenticated OCI export after verified cleanup; logs {}", dir.display());
            return Ok(recovered);
        }
    }
    let retained: Option<Admission> = if dir.join("admission.json").exists() {
        Some(read_json(&dir.join("admission.json"))?)
    } else {
        None
    };
    // An admission for another host is not evidence for this one. Before pin
    // the selection may still move: it is archived below and this host exercised.
    if let Some(old) = retained.filter(|old| old.destination.as_deref() == Some(destination)) {
        ensure!(
            !old.modelled && old.schema == 1 && old.cleanup_verified,
            "invalid retained export admission"
        );
        ensure!(
            digest::sha256_file(&dir.join("receipt.json"))? == old.receipt_sha256,
            "retained admission receipt changed"
        );
        ensure!(
            digest::input_digest(&read_json::<Value>(&dir.join("probe.json"))?)?
                == old.probe_sha256,
            "retained admission probe changed"
        );
        if old.probe_sha256 == probe_sha256 {
            let retained: Value = read_json(&dir.join("receipt.json"))?;
            let owned: AdmissionIntent = read_json(&dir.join("intent.json"))?;
            validate_receipt(&retained, &owned, &builder_name(&probe)?)?;
            eprintln!(
                "release sbx [Linux {destination}]: reusing verified OCI export admission; logs {}",
                dir.display()
            );
            return Ok(old);
        }
    }
    if fs::read_dir(dir)?.next().is_some() {
        let archive = dir.with_file_name(format!(
            "{}-retained-{}",
            dir.file_name()
                .context("admission directory")?
                .to_string_lossy(),
            crate::release::util::random_id()?
        ));
        fs::rename(dir, archive)?;
        private_dir(dir)?;
    }
    write_json(&dir.join("probe.json"), &identity)?;
    let (name, _) = new_identity(SANDBOX_PREFIX)?;
    let root = format!(
        "{}/awman-sbx-release-{name}",
        remote_tmp.trim_end_matches('/')
    );
    let now = Utc::now();
    let intent = AdmissionIntent {
        schema: 1,
        obligation: "sbx.linux-x64".into(),
        name: name.clone(),
        remote_root: root.clone(),
        destination: destination.clone(),
        started: now,
        // Staging (60), bounded worker/response (export + 60), cleanup (60).
        deadline: now + awman_time::Duration::seconds((secs + 180) as i64),
    };
    // Durable authority precedes staging and every remote mutation.
    write_json(&dir.join("intent.json"), &intent)?;
    let started = Instant::now();
    eprintln!(
        "release sbx [Linux {destination}]: pre-dispatch OCI export ({secs} s deadline); logs {}\n\
         release sbx [Linux {destination}]: {PROVES}",
        dir.display()
    );
    let result = (|| -> Result<Admission> {
        let (code, _) = call(
            ssh,
            destination,
            &["sh", "-s", "--", "stage", &name, &root],
            60,
            Some(interrupted),
        )?;
        if code != Some(0) {
            return Err(blocked(
                "linux-host-unreachable",
                format!("{destination}: export staging exited {code:?}; reconcile before retry"),
            ));
        }
        // The existing builder is selected explicitly, never made the default.
        let builder = builder_name(&probe)?;
        let args = [
            "setsid",
            "--wait",
            "sh",
            "-s",
            "--",
            "admit",
            &name,
            &root,
            &builder,
            &secs.to_string(),
        ];
        let mut command = ssh_command_with(ssh, destination, &args)?;
        command
            .stdin(Stdio::from(script_stdin()?))
            .stdout(fs::File::create(dir.join("receipt.json"))?)
            .stderr(fs::File::create(dir.join("ssh.log"))?);
        group(&mut command);
        let mut child = command.spawn()?;
        let waited = wait_bounded(
            &mut child,
            Instant::now() + Duration::from_secs(secs + 60),
            Some(interrupted),
            "Linux OCI export admission",
            || {},
        );
        write_json(
            &dir.join("transport.json"),
            &json!({"exit":waited.as_ref().ok().and_then(|s|s.code()),"error":waited.as_ref().err().map(|e|format!("{e:#}")),"elapsed_ms":started.elapsed().as_millis()}),
        )?;
        let status = waited.map_err(|e| {
            if is::<TimedOut>(&e) {
                blocked(
                    "linux-host-unreachable",
                    format!("{destination}: export response timed out; reconcile before retry"),
                )
            } else {
                e
            }
        })?;
        write_atomic(
            &dir.join("ssh-exit.txt"),
            status.code().unwrap_or(-1).to_string().as_bytes(),
        )?;
        if status.code() == Some(255) {
            return Err(blocked(
                "linux-host-unreachable",
                format!("{destination}: export response lost; reconcile before retry"),
            ));
        }
        let receipt: Value = read_json(&dir.join("receipt.json"))?;
        ensure!(
            receipt["schema"] == 1
                && receipt["mode"] == "admit"
                && receipt["name"] == name
                && receipt["root"] == root
                && b64_field(&receipt["builder"])? == Some(builder.as_bytes().to_vec()),
            "invalid admission receipt identity"
        );
        if receipt["blocked"] == "global-state-unreadable" {
            if receipt["export_exit"].is_null() {
                // Unreadable before the export ran: nothing was exported.
                return Err(blocked(
                    "linux-host-prerequisite",
                    format!(
                        "{destination}: Docker context/builder state was unreadable before the \
                         export; nothing was exported; inspect {}/receipt.json",
                        dir.display()
                    ),
                ));
            }
            bail!(
                "global-state-unreadable: Docker configuration could not be read back after the \
                 export, so it cannot be shown unchanged"
            );
        }
        if receipt["global_before"] != receipt["global_after"]
            || receipt["blocked"] == "global-docker-config-changed"
        {
            bail!("global-docker-config-changed: Docker configuration changed during admission");
        }
        ensure!(
            receipt["blocked"] != "worker-cleanup-unverified",
            "owned exporter cleanup was not verified; evidence retained"
        );
        if receipt["exit"] != 0 || receipt["export_exit"] != 0 || !status.success() {
            return Err(blocked("sbx-oci-export-unsupported", format!("{destination}: OCI export failed (export exit {}, SSH {:?}, {secs} s deadline); inspect {}/ssh.log and receipt.json", receipt["export_exit"], status.code(), dir.display())));
        }
        ensure!(
            receipt["export_bytes"].as_u64().is_some_and(|n| n > 0)
                && receipt["export_sha256"]
                    .as_str()
                    .is_some_and(digest::is_sha256),
            "OCI export receipt has no authenticated output"
        );
        validate_receipt(&receipt, &intent, &builder)?;
        Ok(Admission {
            schema: 1,
            modelled: false,
            destination: Some(destination.clone()),
            probe_sha256,
            receipt_sha256: digest::sha256_file(&dir.join("receipt.json"))?,
            cleanup_verified: true,
        })
    })();
    // SSH status cannot prove absence. Even a successful receipt is audited.
    let cleanup = reconcile_admission(dir, ssh);
    let terminal = cleanup.as_ref().err().is_some_and(|e| !is::<Blocked>(e))
        || result
            .as_ref()
            .err()
            .is_some_and(|e| !is::<Blocked>(e) && !is::<Interrupted>(e));
    write_json(
        &dir.join("result.json"),
        &json!({"schema":1,"proves":PROVES,"elapsed_ms":started.elapsed().as_millis(),"success":result.is_ok() && cleanup.is_ok(),"failure_kind":if terminal {"failed"} else {"blocked"},"error":result.as_ref().err().map(|e|format!("{e:#}")),"cleanup_error":cleanup.as_ref().err().map(|e|format!("{e:#}"))}),
    )?;
    eprintln!(
        "release sbx [Linux {destination}]: export admission stopped after {:.1} s; logs {}",
        started.elapsed().as_secs_f64(),
        dir.display()
    );
    cleanup.context("admission cleanup unverifiable; ownership retained; no retry")?;
    let admission = result?;
    write_json(&dir.join("admission.json"), &admission)?;
    Ok(admission)
}
