//! Bounded native comparison, deliberately outside the ordinary PR boundary
//! suite. A missing trace, VM PID or resource ceiling is BLOCKED evidence.
use super::{pinned_image, probe};
use crate::support;
use crate::support::workspace_handle_telemetry as telemetry;
use awman::command::commands::api_server::event_bus::EventBus;
use awman::data::workspace::WorkspaceAccess;
use awman::engine::container::options::{
    ContainerName, ContainerOption, CpuLimit, Entrypoint, ImageRef, MemoryLimit, OverlayPermission,
    OverlaySpec, ResolvedContainerOptions,
};
use awman::engine::container::ContainerRuntime;
use awman::frontend::api::command_frontend::ApiDispatchFrontend;
use awman_test_support::capability::AppleContainers;
use awman_test_support::{wait_for, TestSandbox};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

fn sample(s: &TestSandbox, pid: &str, root: &str) -> Result<telemetry::Handles, String> {
    let out = s
        .command("lsof")
        .args(["-nP", "-a", "-p", pid, "-Ffn"])
        .deadline(Duration::from_secs(2))
        .run();
    if !out.exit.success() {
        return Err(format!(
            "BLOCKED[apple-handle-telemetry]: lsof: {}",
            out.stderr_text()
        ));
    }
    Ok(telemetry::handles(&out.stdout_text(), &[root]))
}

fn one_run(
    s: &TestSandbox,
    runtime: &ContainerRuntime,
    image: &str,
    root: &Path,
    excluded: bool,
    ceiling: usize,
) -> Value {
    let run_started = Instant::now();
    let budget = awman_test_support::wait::DeadlineBudget::new(Duration::from_secs(80));
    probe::materialize(root);
    let plans = if excluded {
        probe::plans(
            root,
            Path::new("/workspace"),
            WorkspaceAccess::ReadWrite,
            r#"{"workspace":{"excludedDirs":["app/node_modules"]}}"#,
        )
    } else {
        vec![]
    };
    // Only this disposable share is passed. No secret, settings or secondary
    // host shares exist in this options union; telemetry counts every VM fd
    // as well as the descriptors and opens for this entire share.
    let backing = if excluded {
        "awk '$5 == \"/workspace/app/node_modules\" && / - tmpfs / {ok=1} END {exit !ok}' /proc/self/mountinfo || exit 91;"
    } else {
        ""
    };
    let script = format!(
        r#"
set -u
for tool in node npm timeout awk; do command -v "$tool" >/dev/null || exit 77; done
[ "$(node --version)" = v22.14.0 ] && [ "$(npm --version)" = 10.9.2 ] || exit 77
{backing}
printf ready > /workspace/ready
while [ ! -f /workspace/go ]; do sleep 0.05; done
cd /workspace/app
timeout -k 2 50 sh -ec '{install}; npm run discovery; {install}; npm run discovery; {install}; npm run discovery'
status=$?
printf '%s' "$status" > /workspace/done
while [ ! -f /workspace/release ]; do sleep 0.05; done
exit "$status"
"#,
        install = probe::INSTALL
    );
    let options = ResolvedContainerOptions::resolve_in(
        [
            ContainerOption::Image(ImageRef::new(image)),
            ContainerOption::Name(ContainerName(format!(
                "awman-exclusion-{}-{}",
                std::process::id(),
                root.file_name().unwrap().to_string_lossy()
            ))),
            ContainerOption::Entrypoint(Entrypoint::new(["/bin/sh", "-c", &script])),
            ContainerOption::Interactive(false),
            ContainerOption::Cpu(CpuLimit(2.0)),
            ContainerOption::Memory(MemoryLimit(1024)),
            ContainerOption::WorkingDir("/workspace".into()),
            ContainerOption::Overlay(OverlaySpec {
                host_path: root.into(),
                container_path: "/workspace".into(),
                permission: OverlayPermission::ReadWrite,
            }),
            ContainerOption::WorkspaceExclusions(plans),
        ],
        &support::env_snapshot(s),
    )
    .unwrap();
    let instance = runtime.build(options).expect("qualified native build");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = rt.enter();
    let bus = EventBus::new(256);
    let frontend = ApiDispatchFrontend::new("exec prompt", &[], bus.sender());
    let mut execution = instance
        .run_with_frontend(Box::new(frontend))
        .expect("start owned native VM");
    let handle = execution.handle().clone();
    let cancel = execution.cancel_handle().unwrap();
    let output = execution.output_tail().unwrap();
    let waiting = rt.spawn(async move { execution.wait().await });
    // Every return and panic requests cancellation; the wait task owns cleanup.
    struct Cleanup(awman::engine::agent_runtime::execution::CancelHandle);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.0.cancel();
        }
    }
    let cleanup = Cleanup(cancel);
    let began = Instant::now();
    let ready = wait_for(
        "owned comparison VM readiness",
        budget.remaining().min(Duration::from_secs(12)),
        || {
            if root.join("ready").exists() {
                Some("ready")
            } else if waiting.is_finished() {
                Some("crash")
            } else if began.elapsed() > Duration::from_secs(10) {
                Some("timeout")
            } else {
                None
            }
        },
    );
    if ready != "ready" {
        drop(cleanup);
        let ended = rt.block_on(waiting);
        let outcome = match ended {
            Ok(Ok(info)) if info.exit_code == 77 => "BLOCKED",
            Ok(Ok(info)) if ![137, 139].contains(&info.exit_code) && ready != "timeout" => "failed",
            _ => ready,
        };
        return json!({"excluded":excluded,"outcome":outcome,"reason":if outcome == "BLOCKED" {"pinned Node/npm guest tools missing or mismatched"} else {"guest did not reach readiness"},"tail":output.snapshot_text(),"io_measurement":"unavailable"});
    }
    let ps = s
        .command("ps")
        .args(["-axo", "pid=,args="])
        .deadline(budget.remaining().min(Duration::from_secs(2)))
        .run();
    if !ps.exit.success() {
        drop(cleanup);
        let _ = rt.block_on(waiting);
        return json!({"excluded":excluded,"outcome":"BLOCKED","reason":"host VM process telemetry unavailable within the run deadline"});
    }
    let candidates: Vec<String> = ps
        .stdout_text()
        .lines()
        .filter(|line| {
            line.contains("container-runtime-linux")
                && ((!handle.id.is_empty() && line.contains(&handle.id))
                    || (!handle.name.is_empty() && line.contains(&handle.name)))
        })
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect();
    if candidates.len() != 1 {
        drop(cleanup);
        let _ = rt.block_on(waiting);
        return json!({"excluded":excluded,"outcome":"BLOCKED","reason":"cannot identify exactly one owned host VM process; no guest-count substitute"});
    }
    let pid = &candidates[0];
    let share = root.to_string_lossy();
    let before = sample(s, pid, &share);
    let mut trace = s
        .command("fs_usage")
        .args(["-w", "-f", "filesystem", pid])
        .deadline(Duration::from_secs(75))
        .max_output(16 * 1024 * 1024)
        .label("owned VM filesystem opens")
        .spawn();
    // Give tracing a bounded startup interval and record permission failures.
    let started = Instant::now();
    wait_for("trace startup", Duration::from_secs(2), || {
        (trace.try_exit().is_some() || started.elapsed() >= Duration::from_millis(300))
            .then_some(())
    });
    if trace.try_exit().is_some() || before.is_err() {
        trace.kill_and_reap();
        drop(cleanup);
        let _ = rt.block_on(waiting);
        return json!({"excluded":excluded,"outcome":"BLOCKED","reason":format!("host descriptor/open telemetry unavailable: {:?}; {}", before, trace.stderr_so_far())});
    }
    let before = before.unwrap();
    // Reserve for retained descriptors across all three installs, in addition
    // to the 128 descriptors the application can hold at one instant.
    if before.descriptors + 16_384 >= ceiling {
        trace.kill_and_reap();
        drop(cleanup);
        let _ = rt.block_on(waiting);
        return json!({"excluded":excluded,"outcome":"BLOCKED","reason":"insufficient approved descriptor headroom before bounded workload"});
    }
    std::fs::write(root.join("go"), "go").unwrap();
    let workload = Instant::now();
    let mut samples =
        vec![json!({"phase":"before","fds":before.descriptors,"shared":before.shared})];
    let mut peak = before.shared;
    let mut peak_fds = before.descriptors;
    let outcome = wait_for(
        "bounded install/discovery measurement",
        budget.remaining().min(Duration::from_secs(60)),
        || {
            let observed = match sample(s, pid, &share) {
                Ok(v) => v,
                Err(e) => return Some(e),
            };
            peak = peak.max(observed.shared);
            peak_fds = peak_fds.max(observed.descriptors);
            samples.push(json!({"phase":"during","ms":workload.elapsed().as_millis(),"fds":observed.descriptors,"shared":observed.shared}));
            if observed.descriptors + 4096 >= ceiling {
                Some("headroom-stop".to_owned())
            } else if root.join("done").exists() {
                Some(
                    match std::fs::read_to_string(root.join("done")).unwrap().trim() {
                        "0" => "completed",
                        "124" => "timeout",
                        "137" | "139" => "crash",
                        _ => "failed",
                    }
                    .to_owned(),
                )
            } else if waiting.is_finished() {
                Some("crash".to_owned())
            } else if budget.is_expired() || workload.elapsed() > Duration::from_secs(55) {
                Some("timeout".to_owned())
            } else {
                None
            }
        },
    );
    // Sample the still-running VM after completion and through a real idle
    // interval before releasing it; retained share descriptors remain visible.
    let idle = Instant::now();
    let mut idle_error = None;
    wait_for(
        "idle host descriptor samples",
        budget.remaining().min(Duration::from_secs(5)),
        || {
            match sample(s, pid, &share) {
                Ok(v) => samples.push(json!({"phase":if idle.elapsed() < Duration::from_millis(100) {"after"} else {"idle"},"ms":idle.elapsed().as_millis(),"fds":v.descriptors,"shared":v.shared})),
                Err(error) => idle_error = Some(error),
            }
            (budget.is_expired() || idle.elapsed() >= Duration::from_secs(2)).then_some(())
        },
    );
    trace.kill_and_reap();
    let raw = trace.stdout_so_far();
    let opens = telemetry::opens(&raw, &[&share]);
    std::fs::write(root.join("release"), "release").unwrap();
    let result = rt.block_on(async { tokio::time::timeout(Duration::from_secs(6), waiting).await });
    drop(cleanup);
    let telemetry_valid = !opens.lost
        && opens.total > 0
        && raw.len() < 16 * 1024 * 1024
        && (excluded || (opens.shared > 0 && peak > 0))
        && trace.stderr_so_far().is_empty()
        && idle_error.is_none();
    json!({"excluded":excluded,"outcome":outcome,"elapsed_ms":run_started.elapsed().as_millis(),"run_deadline_seconds":80,
        "peak_shared_handles":peak,"peak_vm_descriptors":peak_fds,"total_vm_opens":opens.total,"shared_opens":opens.shared,
        "telemetry_status":if telemetry_valid {"measured"} else {"BLOCKED: missing/lost open events"},
        "descriptor_samples":samples,"idle_error":idle_error,
        "peak_semantics":"sampled lower bound; lsof polling can miss shorter-lived handles",
        "teardown_finished":matches!(result, Ok(Ok(Ok(_)))),"tail":output.snapshot_text()})
}

#[test]
fn repeated_installs_compare_host_share_handles_opens_and_idle_vm_descriptors() {
    let mut s = support::sandbox("workspace_exclusions::apple_comparison::repeated_installs_compare_host_share_handles_opens_and_idle_vm_descriptors");
    let apple = s.require::<AppleContainers>();
    s.grant(&apple);
    assert!(Path::new("/usr/sbin/lsof").is_file() && Path::new("/usr/bin/fs_usage").is_file(),
        "BLOCKED[apple-handle-telemetry]: native lsof and fs_usage are required; guest counts cannot replace them");
    let env = support::env_snapshot(&s);
    let runtime = ContainerRuntime::apple_in(env.clone());
    let root = s.work().join("qualification");
    probe::materialize(&root);
    let plans = probe::plans(
        &root,
        Path::new("/workspace"),
        WorkspaceAccess::ReadWrite,
        r#"{"workspace":{"excludedDirs":["app/node_modules"]}}"#,
    );
    probe::require_qualified(
        &probe::Proof {
            runtime: &runtime,
            env: &env,
            image: "unused",
            root: &root,
            builtin: false,
        },
        &plans,
    );
    let image = pinned_image(&s);
    assert!(
        runtime.image_exists(&image),
        "BLOCKED[workspace-node-fixture]: immutable Node image is not preloaded"
    );
    let reports = awman_test_support::runtime_env::get().evidence_dir.clone()
        .unwrap_or_else(|| panic!("BLOCKED[apple-handle-telemetry]: set AWMAN_TEST_EVIDENCE_DIR to retain successful comparison reports"))
        .join("workspace-exclusions");
    std::fs::create_dir_all(&reports).unwrap();
    let report = reports.join(format!(
        "apple-{}.json",
        s.root().file_name().unwrap().to_string_lossy()
    ));
    let ceiling = awman_test_support::runtime_env::get().host_resource("apple-exclusion-fd-ceiling").and_then(|v| v.parse::<usize>().ok()).filter(|n| *n >= 32_768)
        .unwrap_or_else(|| panic!("BLOCKED[apple-handle-telemetry]: name apple-exclusion-fd-ceiling=<safe limit below the VM's host descriptor limit> on an isolated test host"));
    let version = s.command("container").arg("--version").run();
    version.assert_success();
    let mut runs = vec![];
    for round in 0..3 {
        for excluded in [false, true] {
            runs.push(one_run(
                &s,
                &runtime,
                &image,
                &s.work().join(format!("round-{round}-{excluded}")),
                excluded,
                ceiling,
            ));
            let evidence = json!({"runtime":version.stdout_text(),"image":image,"cpus":2,"memory_mib":1024,"concurrency":128,"files":4096,"fd_ceiling":ceiling,"runs":runs,"stability_improvement":"unconfirmed; completion, timeout and crash counts are separate from I/O"});
            s.note("apple_workspace_comparison", &evidence.to_string());
            std::fs::write(&report, serde_json::to_vec_pretty(&evidence).unwrap()).unwrap();
        }
    }
    assert!(
        runs.iter().all(|r| r["outcome"] != "BLOCKED"
            && r["telemetry_status"] == "measured"
            && r["teardown_finished"] == true),
        "BLOCKED[apple-handle-telemetry]: {runs:?}"
    );
    let peaks = |excluded| {
        let mut values: Vec<u64> = runs
            .iter()
            .filter(|r| r["excluded"] == excluded && r["outcome"] == "completed")
            .map(|r| r["peak_shared_handles"].as_u64().unwrap())
            .collect();
        values.sort();
        values
    };
    let baseline = peaks(false);
    let shadow = peaks(true);
    assert_eq!(
        (baseline.len(), shadow.len()),
        (3, 3),
        "incomplete runs: {runs:?}"
    );
    assert!(
        shadow[1] < baseline[1],
        "no measured reduction in median peak host-share handles: {runs:?}"
    );
    s.finish();
}
