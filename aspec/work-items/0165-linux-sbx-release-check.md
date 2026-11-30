# Work Item: Task

Title: Linux SBX release check — restore or retire the parked Linux SBX release tests
Issue: (to be filed; found while verifying WI 0045 "awman projects")

## Summary:
- The release runs the SBX readiness smoke on the Mac only (`aspec/devops/release.md`;
  `ci/gates.toml` declares one `release.sbx_smoke` entry, `sbx.macos-arm64`;
  `xtask/src/manifest/release_policy.rs` requires exactly one entry).
- Several xtask tests still expected a second `sbx.linux-x64` release check, so `make test` failed in
  `unit-xtask` (5 tests) and `xtask-pipeline` (16 tests). WI 0045 did not cause this and touched no
  `xtask/` source.
- To make `make test` pass, those tests were **parked, not deleted**, with a test-only change. This
  item decides whether Linux SBX returns to the release. Then it either restores the parked tests
  against a real `sbx.linux-x64` declaration, or removes them along with the Linux-only xtask code
  paths.

## User Stories

### User Story 1:
As a: release maintainer

I want to:
a decision on whether a Linux SBX check runs in the release, with config, source and tests in
agreement

So I can:
trust that the xtask test suites describe the release that actually runs, with no parked or
commented-out tests left behind.

## Implementation Details:

### Current parked state (test-only edits made during WI 0045)

| File | Parked change |
|---|---|
| `xtask/src/gates/tests.rs` | `release_plan_freezes_assets_smoke_and_native_test_inventory` expects 1 `sbx_smoke` entry (was 2) |
| `xtask/src/release/rehearse_timing.rs` | `a_real_cohort_sample_fails_the_fault_world_guard` uses `SbxSelection::MacOnly`; `a_complete_fault_world_trace_passes_for_both_selections` loops over `(MacOnly, 5)` only (`(LinuxSelected, 6)` was removed) |
| `xtask/src/release/timing/validate.rs` | `a_fully_instrumented_verified_release_is_complete_and_eligible` loops over `MacOnly` only (`LinuxSelected` was removed) |
| `xtask/src/release/timing/critical_path.rs` | `docker_gates_linux_sbx_even_when_another_slot_is_free` is kept verbatim but disabled with `#[cfg(any())]`; guard test `linux_sbx_is_not_in_the_mac_only_release_inventory` asserts that a Linux SBX trace is `Incomplete` with `required-binding-missing` |
| `xtask/tests/pipeline/main.rs` | `a_second_clone_is_locked_out_until_an_explicit_takeover` expects 1 `sbx-smoke-run` call (was 2). In `scenario_tests!`, 14 Linux SBX scenario entries are commented out: `runtime-sbx-supersede-interrupted`, `-mac-only-with-saved-linux-host`, `-linux-blocked`, `-linux-preflight-blocked`, `-failed-task`, `-timeout`, `-cleanup-failure`, `-missing-step`, `-interrupted`, `-selection-substitution`, `-selection-drop-unfinished`, `-selection-omit-complete`, `-selection-add`, `-tampered`. The `…-saved-linux-host` entry was replaced by `runtime-sbx-mac-only-with-explicit-linux-host`, which the source lists. |

### Option A: restore Linux SBX in the release
1. `ci/gates.toml`: add `[release.sbx_smoke."sbx.linux-x64"]` (asset `awman-linux-x64`, triple
   `x86_64-unknown-linux-gnu`, host = the SSH host, `selection = "explicit-linux-host"`, same steps
   and budgets as the Mac entry).
2. `xtask/src/manifest/release_policy.rs` (around the `sbx_smoke.len() == 1` check): accept 1 or 2
   entries and validate the Linux entry. `SBX_SMOKE_LINUX` is already defined there, and
   `release/runtime_smoke/mod.rs` already accepts `1 | 2`.
3. `xtask/src/release/rehearse.rs` and `release/runtime_smoke/rehearsal.rs`: re-add the Linux SBX
   rehearsal scenarios. Revisit `runtime-sbx-mac-only-with-explicit-linux-host`, which asserts zero
   Linux runs.
4. Revert every parked test edit above: uncomment the scenario entries, remove `#[cfg(any())]` and
   the guard test, restore the `LinuxSelected` loop items, and set the counts back to 2.
5. Update `aspec/devops/release.md`. It currently says passing `LINUX_HOST` never selects a Linux
   SBX check.

### Option B: retire Linux SBX from the release for good
1. Delete the parked tests and commented-out scenario entries instead of keeping them.
2. Remove the Linux-only release code paths (`SBX_SMOKE_LINUX`, `SbxSelection::LinuxSelected`
   handling in `release/timing/*`, the `1 | 2` branch in `runtime_smoke/mod.rs`, the
   Linux dependency-wait check in `rehearse_timing.rs`). Keep `make validate-sbx LINUX_HOST=…`,
   the developer validation path, unchanged.

## Edge Case Considerations:
- Timing ledgers recorded with a Linux selection must still load as historical data under either
  option.
- Option A: a missing or unreachable Linux host must block the release as a prerequisite. It must
  never count as a waiver.

## Test Considerations:
- `make test` (`unit-xtask`, `xtask-pipeline`) and `make gates` must pass. No `#[cfg(any())]` or
  commented-out scenario entries may remain at the end.
- `every_rehearsal_scenario_has_a_test` must match `release rehearse --list` exactly.

## Codebase Integration:
- follow established conventions, best practices, testing, and architecture patterns from the project's aspec.

## Documentation

- Option A: update `docs/` release and SBX pages, if they describe the release checks, and
  `aspec/devops/release.md`.
- Option B: no user-facing change. `aspec/devops/release.md` already describes a Mac-only release.
