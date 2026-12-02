# Auth refresh enhancements: remaining evidence and closure plan

Reviewed 2026-12-02 against the files in this checkout and
[issue #77](https://github.com/prettysmartdev/awman/issues/77).
This is GitHub issue 77, not either historical completed work item numbered 0077.

## Finding

The implementation is **not merely waiting for a native test run**. It implements
observation, bounded recovery policy, reread/staging, guarded admission and
no-replay safeguards, but deliberately leaves the production mechanisms needed
to demonstrate successful recovery unqualified. No successful native recovery
can be inferred from its fake journeys or from a passing native runtime gate.

The issue still has every acceptance box open. Its body describes the original
implementation plan, not the final implementation. The previous implementation
tasks refer to `/awman/context/workflow/wi0077/final-status.md` and
`integration-review.md`; those artifacts are not mounted here, and the task
reader returned no stored turns. Consequently this review does not invent prior
pass counts or claim to have audited their logs. Git metadata in this workspace
points to the original Mac worktree, so a source commit cannot be established
here. The host collector below records the real revision and working-file hashes.

## What remains unverified or unimplemented

| Claim | Current source evidence | What actually closes the gap |
|---|---|---|
| A rejected OAuth token can trigger a safe host rotation despite future/unknown expiry | `RecoveryRouteDisposition::rejection_eligibility` in `src/command/automation/controller/recovery.rs` always uses `HostPingQualification::Unproven`. The monitor supports a qualified path and fake tests exercise it. | Qualify and enforce a no-tools effective ping configuration, then enable only the verified first-party OAuth authority. Prove rotation with a dedicated identity, successful post-read and unchanged account. Do not simply flip the enum. |
| The running agent uses the replacement | `RecoveryCredentialRoute::usable` defaults to false; production monitor/store routes do not implement a positive usability proof. `RecoveryConsumption` explicitly says no adapter produces its evidence. `record_consumption` and the coordinator's `record_credential_consumed` have no production connection. | Implement a provider mechanism yielding a credential-version-bound native acknowledgment or correlated authenticated request. Wire it through both the enrollment ledger and coordinator. A successful independent HTTP request proves token usability, not agent consumption. |
| awman continues the same task automatically | `owner.rs` enrolls every execution with `ContinuationQualification::Unproven`. `recovery_ingress` requires qualification, usability, bracketed-paste transport and all writers gated. | Prove the provider accepts task input after auth rejection, then enroll that specific route. Test actual input through the existing controller, with a held human grant, manual input, permission/login prompts and uncertain writes as negative controls. Plain owners without admission require an implementation change or an explicit limitation. |
| Recovery is reported as resumed automatically / after user login | Production cannot provide the consumption evidence required by the coordinator. `root_work_retires_the_login_wait_without_claiming_native_resumption` explicitly tests that OSC working does not claim native recovery. | Correlate acquisition, delivery, consumption and newer same-generation progress. Exercise autonomous recovery and login-assisted recovery separately; the latter must retain `manual_auth_required`. |
| ACP recovery | `OwnerRecoveryOptions::resolve` sets `qualified_signal` false for ACP. | Investigate and implement a qualified protocol status/consumption/input route, or document protocol evidence that recovery is unavailable. Never infer it from terminal OSC or open a replacement ACP session. |
| Every provider/source/path is investigated | Route declarations exist for eight agents, but most remain unknown or refused. Copilot's usable file-backed store is explicitly unqualified. | Complete the provider/source/runtime/transport inventory below. Record source/native findings for each unavailable mechanism; an uninvestigated route cannot be marked unsupported merely to close the issue. |
| Mac/Linux native and final implementation gates passed | This environment has neither Cargo nor Rust; existing artifacts are not source-bound evidence. `target/debug/xtask gates check` returned `Cargo target discovery unavailable`. | Run the collector on the Mac host and, separately, Linux. Preserve inventory, JUnit, command exit, exact source and native packet verification. Missing prerequisites remain blocked. |

The current Claude ping declaration is `claude --model haiku --print <greeting>`.
`HostAgentPinger::run_ping` restores the captured environment after `env_clear`;
an empty cwd does not itself remove user settings, startup hooks or plugins.
There is no no-tools enforcement in that argv. This explains why the new live
trigger remains unqualified; it is not evidence that a particular hook executed.
Claude's own [CLI reference](https://code.claude.com/docs/en/cli-reference)
distinguishes built-in tool restriction from MCP tools and warns that restricted
mode can still run configured hooks/plugins/MCP commands. Qualify the complete
effective configuration, not one flag. This review does not broaden any host
trigger or authorize direct host-agent experiments.

## Existing coverage worth running

These are executable coverage anchors, **not results from this review**:

| Boundary | Existing tests | Registered suite |
|---|---|---|
| Raw root evidence, invalidation, reconnect, lease cancellation | `auth_recovery/owner_tests.rs`: `plain_owner_uses_raw_root_evidence_and_reconnect_is_read_only`, `clear_rebinds_only_the_owned_generation_and_preserves_the_budget`, `owner_constraint_cancellation_keeps_the_lease_outcome` | `unit-awman` (current manifest filter includes `command::automation::auth_recovery::`) |
| Rejection checks, future expiry, pre-read repair, source isolation, cancellation, shared backoff | `tests/component/engine/credential_refresh.rs`: `rejected_unexpired_credential_gets_one_fixed_host_check_and_verified_delivery`, `failed_pre_read_of_the_native_store_permits_one_repairing_check`, `api_key_provider_owned_disabled_and_unenrolled_authorities_are_refused`, `failed_rejection_coalesces_a_queued_near_expiry_pre_step_and_preserves_backoff` | `component-engine` |
| Delivery versus consumption, provider-store isolation | `tests/component/command/credential_rotation.rs`: `recovery::acquisition_delivery_and_consumption_are_separate_facts`, `recovery::provider_store_watch_isolates_accounts_and_keeps_last_known_good` | `component-command` |
| Held input, stale authority, uncertain write, single continuation | Recovery cases in `tests/component/command/automation_admission.rs` | `component-command` |
| Workflow pause, independent sibling progress, no auth replay through review/remediation | `src/engine/workflow/auth_recovery_contracts.rs` | `component-core-internals` |
| Fake integrated recovery journey | `src/command/commands/exec_workflow/auth_recovery_journeys.rs::a_split_auth_report_gets_one_same_process_continuation_and_no_second_spawn` uses injected `Rotated` and `Ingress` implementations | `component-core-internals`; it does not exercise real-provider acceptance or production qualification enrollment |
| Status projection and frontend/owner boundaries | Existing frontend, daemon, worker, squad and parity suites; `web/test/lib/terminalSocket.test.ts` | Corresponding component suites and `web` |
| Atomic staged-file visibility in a real VM | `tests/guest/exec/mod.rs`: `mounts_credentials_and_atomic_refresh_reach_the_guest`, `credential_refresh_reaches_multiple_consumers` | `guest-exec`; shell consumers prove mount behavior, not provider credential cache behavior |

## Run the collector

On the Mac host, from this checkout:

```sh
bash tools/validate-auth-refresh.sh
```

This runs the existing manifest/architecture checks, `make check` and the exact
`make test` selection with the manifest runner's evidence capture. It uses a
host-specific Cargo build directory because this workspace is shared with a
Linux agent. It does not execute copied Linux binaries on the Mac. Normal Rust,
native build and web prerequisites must already be installed; it installs only
the manifest-pinned nextest through the existing installer.

Use `--focused` for the initial auth-related suite selection. That is useful
failure triage but does not replace the final full gate. `--dry-run` prints the
commands without compiling, invoking a runtime or writing a report.

Once the reviewed source is committed and the checkout is clean:

```sh
bash tools/validate-auth-refresh.sh --native
```

`--native` delegates to `make validate-native`, the existing broad diagnostic.
On Apple Silicon it uses Apple Containers and HVF; Docker is not needed. Run the
same command **locally in a checkout of the same commit on the Linux VM** for
Docker/KVM evidence. Docker alone does not imply KVM availability. This is a
broad diagnostic, potentially two hours, not an auth-specific provider suite.
It can fetch verified payloads and fixtures and needs the documented native
prerequisites. The script records and verifies newly created native packets.

Return the `target/auth-refresh-validation/run-*.tar.gz` printed by the script
and any native packet paths listed in its summary. The collector does not read
provider logins, export tokens, invoke an agent on the host, SSH, change capability
flags or close the issue. Exit zero means only that its selected checks passed.

## Native qualification procedure to implement next

Start with **Claude / awman-owned staged OAuth / Apple Containers / an owned
interactive input boundary**. It is the only existing source with an awman
refresh descriptor. Then repeat its delivery boundary on Linux Docker; qualify
the builtin microVM route separately if advertised. Avoid a full Cartesian
product of cosmetic frontend combinations.

1. **Add registered boundary qualification cases.** Use `awman-test-support`
   private state, owned processes, deadlines and typed runtime capabilities.
   Add a dedicated identity capability before tests touch external auth; the
   existing SBX identity capability does not grant Apple/Docker identities.
   Provider binaries and task prompts run only in images built from
   `Dockerfile.dev`. Record image digest and observed provider version without
   introducing an exact-version launch gate. Never mount the operator's HOME or
   checkout parent. A missing capability is BLOCKED, not a successful skip.
2. **Probe the real binary with synthetic credentials first.** In an isolated
   guest, use a controlled provider-compatible endpoint and two synthetic token
   generations. Accept A, establish a live conversation, reject A, change only
   the admitted source to B, and record whether the *same agent process* actually
   sends B. The endpoint should retain only generation labels, request ordering
   and outcomes, never tokens. Give response messages a bounded, known protocol
   and correlate progress with the original task. Prove process identity with
   container/VM identity plus PID and process start identity, not PID alone.
   A directly edited file proves only native reload semantics; it does not prove
   awman's delivery path. An overridden endpoint does not qualify first-party
   OAuth selection or the host ping. Keep these evidence scopes separate.
3. **Qualify host-ping safety without a host task.** Exercise the real binary
   inside a disposable guest with the proposed exact argv and synthetic settings.
   Install harmless marker hooks, plugins, MCP startup commands and inherited
   overrides. Require positive controls showing each sentinel can execute when
   enabled, then show enforcement prevents it with the proposed ping policy.
   Absence of a marker after an early auth failure is inconclusive. Inspect the
   provider's policy semantics as well as running sentinels. Implement enforcement
   in the single `HostAgentPinger` path before enabling live checks. Keep real
   host pings limited to the sanctioned fixed greeting and verified source; no
   direct host invocation or second pinger is permitted.
4. **Implement production evidence ingress and safe enrollment.** A qualified
   provider adapter must establish usability and consumption and report it to
   `AuthRecoveryEnrollment::record_consumption` and then
   `RecoveryCoordinator::record_credential_consumed`. Scope continuation to an
   actually accepting task-input state and an existing all-writers-gated
   controller. A native experiment cannot be substituted for these runtime checks.
5. **Run the real owner journey with a dedicated identity.** Launch once through
   awman, establish progress, cause an auth rejection without replacing the
   process, and let the production coordinator acquire/deliver the replacement.
   Require a successful provider request using that generation and newer
   same-generation task progress. Preserve account/profile/provider selection,
   step identity and conversation. Assert one agent spawn, no resume/replay,
   no refresh token delivered, no secret output, and zero or one fixed continuation
   as appropriate. Use a disposable account/session for rejection; do not revoke
   the developer's normal login. If safely inducing rejection is unavailable,
   record external OAuth evidence as BLOCKED.
6. **Exercise failures and login separately.** Cover self-resume (zero input),
   a held human grant and manual-input race (zero automatic input), login/MFA or
   permission prompts (no task text), unchanged/invalid replacement, account
   mismatch, clear/reset/disconnect, exit, cancellation, deadline/worker lease
   expiry and uncertain writes (no retry). For the login journey, authenticate
   only the selected dedicated source, prove the same process consumes it, and
   retain manual-assisted outcome classification. Test parallel sibling progress
   and workflow dependencies through the production owner, not a fake ingress.
7. **Publish only the proved capability.** Keep unsupported mechanisms explicit;
   do not globally change `Unproven` or treat store watchers as native acknowledgments.
   Update the agent/path inventory, acceptance anchors and user docs, then rerun
   full gates and review the packet before checking the issue's acceptance boxes.

Each native record needs: source revision and working-file identity, platform,
runtime/version, image digest, provider/version, non-secret source/account label,
auth mode and refresh owner, transport/input boundary, execution/generation/step,
process identity before/after, ordered acquisition/delivery/consumption/progress
facts, continuation and spawn counts, autonomous versus manual outcome, command
exit, cleanup evidence and artifact digests. File changes, ping exit zero, OSC
clear and synthetic self-reports cannot replace the missing facts.

## Route inventory for that work

| Agent/source | Current implemented behavior | Investigation/qualification needed |
|---|---|---|
| Claude staged host OAuth | Reread and monitor-lease staging; live-trigger ping disabled | No-tools ping enforcement, native reload/cache behavior, usability/consumption ingress, safe input, complete owner journey |
| Codex live store | Watches bound `auth.json` on Unix; provider remains refresh owner | Same-account native reload on 401, readiness/consumption and same-session input. Upstream [auth manager source](https://github.com/openai/codex/blob/main/codex-rs/login/src/auth/manager.rs) is a useful investigation starting point; qualify the binary actually installed in the image. |
| OpenCode 1.x / Cline live store | Watches the bound provider store on Unix | Selected provider/account discrimination, cache invalidation, native consumption and task-input state |
| OpenCode 2.x / Cursor private state | No host-store watch or awman-owned refresher | Native in-session login and same-process continuation mechanisms; a private seed is not a live mount |
| Copilot | No qualified provider-store route | Identify the effective file/keyring source and refresh ownership before claiming a watcher or unsupported result |
| Antigravity staged file | Access-only one-time copy, no live lease | Determine a supported in-process update mechanism; no restart-based recovery |
| Explicit environment credentials | Fixed for the running process; no subscription substitution | Keep frozen-environment limitation. Any explicit helper/native reload route requires its own authority and qualification. |
| Trusted custom definitions | No inherited first-party source privileges; custom ping full-ready-only | Only explicitly authorized in-process mechanisms; no background reuse of custom ping approval |
| ACP, closed stdin, ungated terminal writers, Windows managed stores | Explicit existing limitations | Protocol/ownership/platform work or evidence-backed unavailable reasons; a positive Mac PTY result does not qualify them |

## Closure decision

Do not close #77 after only running the collector. The minimum next implementation
is a qualified production consumption/input route and, for autonomous Claude
rotation, enforced host-ping safety. A later successful native owner journey can
then substantiate the positive feature. All remaining routes need investigated
limits. Narrowing the feature to detection/staging/manual continuation instead
would change the issue's agreed scope and requires an explicit scope decision.
