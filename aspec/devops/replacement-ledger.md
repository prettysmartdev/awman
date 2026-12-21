# Test system coverage and certification

WI144 replaces the pre-WI144 tests and harnesses with a holistic contract system.
The unit of review is a user journey or failure boundary, not an old test name.
Tests are retained only when independently derived on the new foundations.
Historical per-test migration spreadsheets and shadow-run instructions have been
removed; Git history is the historical record.

## Important paths

| Slice | Contracts and failure boundaries | Executable location |
|---|---|---|
| Foundation | Private state, scoped capabilities, deterministic clocks, owned children/ports, panic/deadline cleanup, no host agents | `crates/awman-test-support`, component security, runner isolation |
| Data | Configuration precedence and invalid writes, SQLite migration/persistence, session/workflow state and event ordering | `tests/component/data`, command state models |
| Engine | Real private Git histories and worktrees, cancellation and push fencing, OCI integrity/whiteouts, HTTP error mapping, workflow dependency scheduling/resume/retry/stop | `tests/component/engine`, `src/engine/workflow/contracts.rs` |
| Commands | Catalogue authorization, durable config edits, lifecycle admission/idempotency, cancellation, workflow preflight and typed failures, scaffold output | `tests/component/command` |
| Daemon and parity | Actual listeners and request routing, local/remote authentication, lifecycle teardown, shared behavior through builtin and daemon backends | `tests/component/daemon`, `tests/component/parity` |
| Frontends | CLI parsing/output, real API requests and event delivery, TUI key handling, rendering and session switching | `tests/component/frontend`, `src/frontend/tui/contracts.rs` |
| Squad and worker | Refusal before resource allocation, task leases and epochs, duplicate events, queue ownership, authenticated transport, interrupted/idempotent Git publishing | `tests/component/squad`, `tests/component/worker`, WSP state model |
| External boundaries | Docker, registry, Git transports, template builds, Apple image-store export/cache | `tests/boundary` |
| Native guest and artifact | Boot/exec/import/network, persistent upgrade, builders/strategy, signed offline asset boot, dependency and byte-integrity checks | `tests/guest`, `tests/artifact`; the release-required native checks (boot, Apple Containers and Docker smokes) run in `make release`, the rest in the operator-run native diagnostic |
| CI and release | Conservative selection, exact compiled inventory/results, authenticated Actions artifacts/jobs, verified release evidence, sealing and publication guards, resume and recovery, operator interaction | `xtask` unit, CI, pipeline and release contracts |

The `nextgen` reconciliation also covers remote reconnects and parallel-slot
transitions, stale dialog responses, sequential workflow request handover, and
final terminal output before exit in `src/command/instance/remote_contracts.rs`,
`tests/component/command/relay.rs`, and `tests/component/engine/terminal.rs`.
Workflow report-policy contracts preserve the distinction between a reported
error awaiting repair and a failed process; TUI contracts cover closed dialogs
and status visibility in narrow windows. These use the current private-state
contracts rather than restoring the retired harnesses.

The workflow scheduler tests prove actual state transitions through the production
engine. They do not claim that a fake executed a real agent. Real runtime behavior
belongs to the boundary/guest/artifact tiers. Catalogue help or enumeration alone
is not substantive execution coverage. Routine option combinations do not need
one test per permutation when shared behavior and important failure paths are
already exercised.

## Certification record

The authoritative current results are recorded in
[WI144](../work-items/0144-rust-tests-ci-release-rebuild.md) and its linked evidence.
During implementation, uncommitted source and local passing tests are not a
completed CI certification. The independent validation report records which
checks actually ran, their revision, results and limitations.

## Release coverage placement

WI 0089 narrowed what blocks a release and moved the rest. The decisions are
recorded row by row in `ci/release-coverage-baseline.json` and
`ci/release-coverage-migration.json`, and `cargo xtask gates check` rejects a
missing row or a silently shrunk filter. The summary of what blocks, what moved
and where it runs is in [cicd.md](cicd.md#gates); the accepted residual risks
are in [release.md](release.md#residual-risks).

Retained as release blockers: the four-cell `release` gate, exact-byte smoke of
all four assets and four native checks. Moved to
`pr`/`main`/`nightly`: the other Linux unit, component, boundary and xtask suites,
macOS and Windows host suites, lint, web, musl and arm64 builtin units. Moved to
`nightly-artifacts` and `nightly-kit`: artifact dependency, helper and policy
scans and kit relocation. Moved to the operator-run `native-diagnostic`: guest
breadth, soak, Apple and Linux boundaries and Linux replacement and upgrade.
Deleted: the duplicate main, candidate and promotion gates, the
packet-review transport, and reproduction of the four shipping assets.

WI 0094 added release blockers without moving any back: one exact-asset Apple
Containers session (`native.macos-arm64-apple`), one exact-asset Docker session
(`native.linux-x64-docker`) and the lightweight SBX smoke on the selected hosts.
They are narrower than, and do not replace, the Apple, Docker and `sbx` boundary
suites or the optional provider smoke.

The native evidence remains operator evidence. Real macOS HVF boot and upgrade,
Linux KVM over SSH, the Apple Containers, Docker and SBX services, the Windows
firewall, and complete publication timing are
verified by rehearsal on real hosts and recorded in
[release-measurements.md](release-measurements.md); hosted compilation, a Linux
run or local fake-host tests do not stand in for them. Native breadth has no
schedule.

## Lease-image daemon coverage

The former combined pull-runner image test repeated reuse, input invalidation,
concurrent builds and eviction policy through five Git clones and a daemon
restart. It intermittently exceeded the Windows component deadline. Under
grand-architecture tenet 4, the daemon suite now retains only two wiring
boundaries: a completed lease triggers image-budget cleanup, and startup
cleanup remains owned until shutdown joins it. Each runs one mock-server lease.

Reuse, invalidation, shared concurrent builds, active-image protection, ownership,
budget selection and removal failures remain covered through production command
interfaces in `src/command/worker/image_contracts.rs`. The reduction removes their
duplicate full-daemon execution and the combined multi-lease/restart sequence;
it does not add retries, extend deadlines or remove agent-isolation coverage.

## Project store journey tier correction

Four project tests combined persisted store, approval, configuration and session
operations under the one-second unit deadline. CI run 46970318927 timed out all
four on Linux x64 builtin. Their assertions now live unchanged in
`data::project::store_contracts`, selected by `component-core-internals`
and the builtin library suite. Pure project checks remain in `unit-awman`.
The manifest filters remain disjoint and complete; no coverage, deadline or
retry policy is removed or relaxed.

## Historical Linux SBX release selection (WI 0112)

The following record describes coverage before WI 0157. All SBX runtime,
provider, lifecycle and export obligations below are now **runtime retired**;
their names and decisions remain here as history, not active requirements.
The WI 0157 reconciliation below identifies the retained boundaries.

The current plan declares both Mac and conditional Linux SBX. An explicit Linux
host selects six real-host checks; a saved KVM/Docker host selects five. Current
fixtures have both declarations; `release-plan-mac-only-legacy.json` retains the
historical one-declaration input. Compatibility never widens that pinned input.

| Former case | Disposition and active boundary |
|---|---|
| `runtime-sbx-mac-only-with-explicit-linux-host` | Replaced by `runtime-sbx-linux-selected-with-explicit-linux-host`: explicit input selects Linux, which runs after Docker. The saved-host case below retains the boundary where a configured host must not select Linux. |
| `runtime-sbx-supersede-interrupted` | Restore: reconcile the frozen Linux resources before archiving and starting the next generation. |
| `runtime-sbx-mac-only-with-saved-linux-host` | Restore: saved host serves native checks without selecting or probing Linux SBX. |
| `runtime-sbx-linux-blocked` | Restore: retain blocked evidence and retry only that check. |
| `runtime-sbx-linux-preflight-blocked` | Restore: missing/unsupported prerequisite stops before claim or dispatch. |
| `runtime-sbx-failed-task` | Restore under its registry name: failed readiness is terminal, re-reported without rerun; no provider task runs. |
| `runtime-sbx-timeout` | Restore: a post-create deadline is terminal failure. |
| `runtime-sbx-cleanup-failure` | Restore: retain ownership intent and incomplete timing when absence cannot be verified. |
| `runtime-sbx-missing-step` | Restore: incomplete result inventory cannot seal or upload. |
| `runtime-sbx-interrupted` | Restore: reconcile before retry; passed Mac/native work is retained. |
| `runtime-sbx-selection-substitution` | Restore: reject a different explicit host before probing it. |
| `runtime-sbx-selection-drop-unfinished` | Restore: require the frozen host while its check is unfinished. |
| `runtime-sbx-selection-omit-complete` | Restore: omission retains the selected obligation and re-verifies its evidence/CLI identity. |
| `runtime-sbx-selection-add` | Restore: reject expansion of a pinned Mac-only attempt. |
| `runtime-sbx-tampered` | Restore: changed raw evidence cannot license reuse, rerun or sealing. |
| `docker_gates_linux_sbx_even_when_another_slot_is_free` (T1) | Re-enabled: dependency order remains required even with a free slot. |
| `linux_sbx_is_not_in_the_mac_only_release_inventory` (T1b) | Replaced by `a_linux_sbx_trace_under_a_mac_only_pin_is_incomplete` and `a_linux_selected_pin_without_linux_sbx_events_is_incomplete`: reject unexpected checks and missing selected checks separately. |
| `a_fully_instrumented_verified_release_is_complete_and_eligible` (T2) | Restore both selections and keep their timing cohorts separate. |
| `a_complete_fault_world_trace_passes_for_mac_selection` (T3) | Replace with `a_complete_fault_world_trace_passes_for_both_selections`, covering five/six obligations. |
| `unreadable_post_creation_cleanup_is_failed_not_retryable_blocked` (assertion changed) | Previously expected BLOCKED when a claimed sandbox's cleanup listing became unreadable after sign-out; now expects FAILED [cleanup] and proves that restoring login neither reruns nor erases the failure. Strengthened post-creation boundary; no case removed. |
| Supersede before admission (new) | `a_supersede_blocked_at_linux_admission_resumes_as_the_new_generation`: a SUPERSEDE whose new Linux admission blocks continues as the next generation (recovery carries `SUPERSEDE=1`); the archived attempt is never rebuilt from its claim, and a second archive of one generation never merges into the first. |
| Diagnostic `linux.sh` (new) | `diagnostic_failed_create_still_removes_its_claimed_name` (name verified absent, then claimed before create) and `diagnostic_controller_deadline_bounds_a_hung_remote_step`. |
| `ssh_payload_runs_without_keys_and_its_trap_preserves_failure_and_cleanup` (assertion changed) | A failed `create` of a name verified absent is now removed (it may have materialised); new `occupied` case: an occupied or unreadable listing never creates or removes anything, preserving the foreign-sandbox boundary. |
| `linux_partial_create_and_missing_or_lost_receipts_never_become_a_pass` (case moved) | The `lose-run-response` case moved to `linux_lost_response_is_retryable_only_after_a_verified_reconcile`: a lost SSH response is retryable BLOCKED only after a verified reconcile (worker stopped, claimed names and root absent); otherwise FAILED. |
| `verification_rejects_unbound_tampered_short_or_leaking_evidence` (tamper changed) | The budget-overrun tamper now moves `started` back instead of extending `finished`, because the budget is measured to the end of the check, not the audit; the overrun is still rejected. |
| `the_report_carries_every_field_of_the_release_timing_report` (assertion changed) | The synthetic Linux-selected trace now carries its bound `admission.sbx-export` interval, so the report shows a measured export duration; the "unknown" assertion moved to an explicit export-absent trace. A Linux-selected sample without a successful, admission-bound export is incomplete (`a_linux_selected_sample_needs_its_bound_export_admission`). |
| Production controller SBX glue (new) | `production_controller_admits_linux_export_before_pin_and_reconciles_on_supersede` drives `run::run` with the World's live SBX transport set to the fake SSH: the real admission payload runs before pin/push, and `SUPERSEDE=1` reconciles a leftover admission intent before archiving it. Linux-only, like the other fake-SSH payload tests. |

New registry cases are `runtime-sbx-linux-export-blocked` (admission before
dispatch) and `runtime-sbx-legacy-mac-only-plan-not-widened` (historical input).
The rehearsal step's explicit H5 handoff also registers `upload-transfer-timeout`,
`upload-timeout-then-lost-response` and `controller-repair-reuses-evidence`, in
that order after the historical case: bounded transfer loss, reconciliation
across a second lost response, and repaired-controller reuse of verified work.
Separate pipeline contracts exercise that historical fixture through real
subprocess admission and killed-driver resume. `release_plan_freezes_assets_smoke_and_native_test_inventory`
asserts the exact five/six IDs, bound assets and hosts, and Docker dependency.

These scenarios are registered and active in `xtask-pipeline`. This ledger
records coverage decisions, not measured results or qualification. `unit-xtask`
contains the production `GhForge` fake-gh contracts and actual `release.sh` and
`linux.sh` fake-SSH contracts. The image-build lease and credential-dedup
contracts remain in `component-core-internals` and `component-data`.

The script contracts exercise the stdin-consuming child, prerequisite/export
admission, unchanged global Docker state, partial create, missing/lost receipt,
timeout, interruption, substituted asset and unverifiable cleanup. In
`linux_reconciliation_rejects_substituted_names_and_destinations_before_removal`,
foreign names, option-like names, destinations and workspaces cause no removal
or SBX call. `linux_timeout_and_interruption_reconcile_the_worker_and_keep_owned_evidence`
also proves cleanup after a create that never materialized; it does not assume
removal of a nonexistent name succeeds. Unreachable reconciliation preserves
the prior report. These contracts retain the scoped ownership and cleanup
boundaries independently of the controller's scripted outcomes.

No gate cell or suite filter changes, so the cell-based
`ci/release-coverage-{baseline,migration}.json` records need no added rows.
The table above records the scenario/test replacements, including both deleted
names; it does not invent historical gate cells for SBX checks.

No WI 0165 Markdown work item was found in the checkout. Tracker lookup and
historical commit comparison remain unavailable in this environment; no tracker
closure or native/publication qualification is claimed. Fake-world timing is
behavioral evidence and never publication latency evidence.

## Docker Sandboxes retirement (WI 0157)

| Removed obligation | Disposition and retained coverage |
|---|---|
| `boundary-sbx` on the operator Mac platform; nightly `sandbox-coverage` | Runtime retired. Remove the cell, platform and job, dedicated identity and provider grants; Docker, Apple, registry, Git, protected Git and read-only project boundaries remain registered. |
| `artifact-sbx-smoke`, optional SBX native check and both release SBX smokes | Runtime retired. Four assets, exact-byte entrypoint/access-reduction checks and four required native checks remain. Explicit and saved Linux destinations select identical obligations. |
| SBX engine component suite, test-support identity, CLI capability, cleanup parser and overrides | Runtime retired. Shared chat/exec/workflow, attach/cancel, prepare-only, independent native plan, owner cancellation, daemon/WSP parity, Build/Import and builtin settings stay in their existing suites. |
| Ten SBX prefixes in `unit-awman` and `component-core-internals` | Runtime retired. Remove those prefixes from both complementary selectors; preserve every other term. All 702 historical baseline and migration rows and their original filters remain. Append this narrowing to the 30 existing NARROW decisions, preserving prior WI 0160 decisions. No historical cell named either dedicated SBX suite, so no synthetic DELETE row is invented. |
| SBX lifecycle, provider task, export and builder repair scenarios | Runtime retired. Native cleanup moved to `release/native/cleanup.rs`; Apple/Docker validation stays in `release/plan.rs`. Existing pipeline/kit/seal contracts preserve missing/failed evidence, identity tampering, cancellation, lost responses, interrupted upload, retries and anonymous verification. |
| Current SBX host/timing selection | Runtime retired. Isolated legacy readers/fixtures preserve schema-1 Mac/Linux plans, claims/journals, sealed/unsealed and interrupted recovery, schema-2 and pre-schema ledgers, malformed/future data and mixed state roots. Historical evidence never admits current work, rewrites history, pools cohorts or supplies an invented measured finish. |

Removal refusal and global configuration repair are covered through registered
`component-command` and `component-core-internals` contracts, with narrow
shipped executable checks in `artifact-entrypoints`. Unknown historical runtime
metadata remains unknown. Outputs are measured at launch; failed/stopped stats
remain unavailable. The squad acceptance-matrix row follows its surviving
runtime-unavailable test rather than referring to its retired SBX-specific name.

Real Docker/Apple/builtin execution and host process containment still require
explicit grants on the applicable native hosts. Linux component fakes certify
contracts only. Missing infrastructure is BLOCKED evidence, never a passing skip;
fault-world and prepublication rehearsals do not measure publication latency.

## Continuing policy

- Add tests for a concrete risk and choose the lowest tier that proves it.
- Use TestSandbox and production interfaces; do not restore the removed
  `test-support` feature, old helper trees, raw subprocess harnesses or fallback workflows.
- Maintain every platform/build/suite declaration in the manifest. Required
  missing infrastructure fails closed; it is never a passing skip.
- Keep automated hygiene claims limited to the checks implemented. Resource
  ownership is not a security sandbox for hostile host code.
- Report actual cold/warm timing and repeat counts. p95 and flake-rate claims
  require a series of comparable measurements, not extrapolation from one run.
- Production release admission and fixture publication
  remain enforced independently of local acceptance. A native diagnostic directory is
  evidence for review, not an attestation or authorization to publish.
