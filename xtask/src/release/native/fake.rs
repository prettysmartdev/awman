//! Fault-world packets. Only FakeHosts uses this seam; production verifies the
//! lifecycle module's raw service receipts. No fake evidence is native proof.
use crate::release::{
    error::Step,
    util::{sha256_file, write_json},
};
use serde_json::{json, Value};
pub(crate) fn native(job: &crate::release::native::NativeJob, r: &mut Value) -> Step {
    let apple = job.plan.id == crate::manifest::release_policy::APPLE_NATIVE;
    let runtime = if apple { "apple" } else { "docker" };
    let root = "/tmp/awr-fake/tmp";
    let owner = "awr-0123456789abcdef";
    let project = "awsmoke-0123456789abcdef";
    let engine = (!apple).then_some("unix:///var/run/docker.sock");
    r["host"]["hostname_sha256"] = json!("f".repeat(64));
    r["service"] = json!({"kind":if apple {"apple-containers"} else {"docker"},"cli_path":"/fake/runtime","cli_sha256":"d".repeat(64),"cli_version":"1.0","service_version":"1.0","server_version":"1.0","engine":engine});
    for (file, key, value) in [
        (
            "runtime-owned.json",
            "runtime_owned_sha256",
            json!({"schema":1,"armed":true,"runtime":runtime,"owner":owner,"project":project,"root":root,"cli_path":"/fake/runtime","cli_sha256":"d".repeat(64),"engine":engine}),
        ),
        (
            "runtime-reconcile.json",
            "runtime_reconcile_sha256",
            json!({"schema":1,"owner":owner,"leaked":0,"remaining":0,"verified":true,"removal_errors":[]}),
        ),
        (
            "runtime-smoke.json",
            "runtime_smoke_sha256",
            json!({"schema":1,"runtime":runtime,"owner":owner,"project":project,"artifact_sha256":job.asset_sha256,"ready_exit":0,"task_exit":37,"guest_os":"Linux","prompt_observed":true,"stderr_observed":true,"removed":true,"verified_absent":true,"mount_sources":[format!("{root}/repo")],"containers":["owned"]}),
        ),
    ] {
        write_json(&job.out_dir.join(file), &value)?;
        r[key] = json!(sha256_file(&job.out_dir.join(file))?);
    }
    Ok(())
}
