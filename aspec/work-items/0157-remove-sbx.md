# Work Item: Task

Title: Remove the Docker Sandboxes (sbx) runtime and its release tooling
Issue: #157

## Summary:

- Remove the experimental Docker Sandboxes (`runtime.kind = "sbx"`) runtime and its release, validation and test tooling. Keep Docker, Apple Containers and builtin, using one container-option model. Builtin provides a microVM alternative on macOS Apple Silicon and Linux x86_64 GNU with KVM; this is not a claim of identical isolation, platform prerequisites or session migration.
- SBX drives the container/sandbox option split and a separate release host-selection axis. Removing those distinctions reduces maintenance and release obligations without changing the remaining runtimes' security boundaries.

### Review basis and current-main findings

- Reviewed on 2026-12-20 against GitHub `main` and the matching clean local checkout at [`ca6564a0bbd62d55ccd8f733bef13e2518982a0f`](https://github.com/prettysmartdev/awman/commit/ca6564a0bbd62d55ccd8f733bef13e2518982a0f), “Prepare awman v0.15.3”. Recheck this baseline before implementation if main advances.
- Source/spec inspection only: no build, product test, native check, doctor or release rehearsal was run for this draft. All implementation acceptance remains open.
- SBX remains selectable, but current docs and mount admission refuse writable Git checkouts because it cannot provide the protected nested Git mounts. Do not describe its isolation guarantees as equivalent to builtin or remove the shared protection machinery with SBX.
- Config files are validated by the key table before typed deserialization. `EffectiveConfig::runtime_selection()` already receives a typed value; an error added only to runtime detection would miss invalid-file startup. `Engines::detect_result` currently propagates failures, so the TUI modal and runtime-independent configuration repair below are implementation requirements, not verified existing behavior.
- `Capabilities::mounts_outputs(requested)` returns `requested && arbitrary_host_mounts`. Removing the capability does **not** make every result's `outputs_mounted` true. Stats can still be unavailable for stopped agents or failed probes.
- Release plans currently contain four assets, four required native checks, and separate Mac/conditionally selected Linux SBX smokes. The optional provider suite `native.macos-arm64-sbx` is another declaration, excluded from the normal plan. Remove both forms of SBX coverage.
- `runtime_smoke/` is not wholly disposable: its plan validation also checks Apple/Docker obligations, `cleanup.rs` cancels unfinished native jobs, and `timing.rs` and parts of `fake.rs` serve native checks.
- The web app was already removed in v0.15.2. [Issue #154](https://github.com/prettysmartdev/awman/issues/154) is already closed as not planned (2026-12-15); no tracker mutation is part of this item.

**Size:** the dedicated Rust paths identified below contain 18,141 lines at this revision: 7,424 in `src/engine/sandbox/` plus `sbx_contract.rs` (including inline tests), 2,082 in the dedicated external tests/test-support helper, and 8,635 in SBX validation/release modules. These are source line counts, not a promised net deletion: shared behavior and compatibility fixtures must survive. Distributed call sites, shell scripts, templates and docs add work; the draft's earlier occurrence counts are superseded.

**Estimate:** retain 2–3 engineer-weeks as a planning estimate, not measured delivery evidence: product deletion and option simplification, 5–8 days; release migration and recovery, 4–6 days; docs and qualification, 1–2 days. Config repair and legacy release recovery are the main uncertainty.

### Goals

- No selectable SBX runtime, kit generation, SBX process execution, provider contract, validation command or active release/test obligation.
- **One runtime model:** remove the container/sandbox option split and flags used only to distinguish it, while keeping the runtime abstraction and real backend differences.
- **No SBX axis for new releases:** no host selection, export admission, builder repair, smoke scheduling or SBX timing events.
- Both retired runtime spellings fail clearly before runtime construction, with a working explicit configuration repair command and no silent fallback.
- Preserve historical release evidence and timing readability without allowing it to satisfy the reduced release plan.

### Non-goals

- Changing the default runtime, adding platforms, broadening agent support, changing builtin image preparation, or redesigning Docker/Apple/builtin lifecycle and isolation.
- Changing `third_party/microsandbox-*`, builtin VM catalogs or builtin sandbox terminology. Microsandbox is not Docker Sandboxes.
- Removing the web app again; changing provider-native sandbox options such as Codex's `--sandbox read-only`; changing `TestSandbox`.
- Automatically migrating SBX sessions, copying credentials, uninstalling the external `sbx` CLI, stopping user workloads, deleting old state, or publishing a release.

## User Stories

### User Story 1:
As a: user upgrading an SBX configuration

I want to:
receive a precise removal error and explicitly select an available replacement without losing my files or conversations

So I can:
choose the isolation and platform requirements I need instead of unknowingly running under a different runtime.

### User Story 2:
As a: maintainer or automation integrator

I want to:
use one launch-option model with unchanged output, mount, readiness and lifecycle contracts

So I can:
maintain Docker, Apple and builtin without SBX-only branches or protocol regressions.

### User Story 3:
As a: release operator

I want to:
run the four remaining required host checks without SBX login, builder or host-selection requirements, and retain readable historical evidence

So I can:
release with fewer dependencies while preserving ownership, recovery and publication verification.


## Implementation Details:

These are implementation instructions, not completed work. This file is the repository record the plan called for (`aspec/work-items/NNNN-remove-sbx.md`, from the repository template); update the governing specs with each behavior change.

The phase headings group work; dependent removals must land together. In particular, product type deletion and its callers/fakes, and release schema deletion and its manifest/generators/fixtures, are indivisible buildable changes. Run focused registered suites while developing and `make test` at each buildable delivery boundary, not after a deliberately uncompilable intermediate deletion. Do not publish a candidate between product removal and release-policy removal.

### Phase 1: Remove the runtime from the product and provide migration

1. **Implement refusal and repair before removing the selectable variant.** Update `src/data/config/{runtime,fields,file,effective}.rs`, configuration help/completions and startup orchestration. Remove SBX from `RuntimeSelection::ALL`, valid values, serialization and engine-name mapping; replace the old alias hint for `docker-sbx-experimental` with the same removal hint as `sbx`. Both names must fail through file, environment and `--set` validation, and attempts to set them must fail without writing config. Keep unknown values fatal and unchanged.
2. **Removal message:** planned for v0.16.0: “The Docker Sandboxes runtime (sbx) was removed in v0.16.0. For microVM isolation on a supported host, select builtin: `awman config set runtime.kind builtin --global`.” Include the source/key and point to the runtime guide for macOS Apple Silicon/Linux x86_64 GNU with KVM requirements. Finalize the version against the actual first release containing the removal; do not claim it shipped merely because the draft names it.
3. **Make repair reachable with retired config still on disk.** Add a narrow configuration-only startup path in Layer 2, before normal session/engine construction, for inspecting the retired setting and replacing/unsetting `runtime.kind` globally. Reuse key validation, scope rules and safe config writers; preserve unrelated JSON fields and reject malformed files/unrelated invalid settings rather than resetting them. No Docker/Apple/builtin/SBX handle, daemon launch, host-agent ping or credential refresh may be created just to repair config. If an environment value is also retired, name it and explain that it must be cleared; never silently override it. Test the actual CLI repair journey from an existing file, including failure leaving the original bytes intact.
4. **Frontend failure:** CLI commands and headless/API/worker admission return the normal nonzero/config-error outcome without allocating runtime resources. Bare TUI startup presents a fatal removal modal and exits on acknowledgement; reuse the presentation contract in `src/frontend/tui/mod.rs` without constructing a fallback runtime merely to display it. Route the typed failure from `src/command/startup.rs`; keep `src/main.rs` as transport/rendering glue.
5. **Delete dedicated implementation:** `src/engine/sandbox/`, `src/engine/agent/sbx_contract.rs`, `templates/sbx-v3/`, `src/data/fs/kit_paths.rs` and their module/template registrations. The kit path resolver is `SandboxKitPaths`, rooted under the awman config home; do not assume every path lives in `data_paths.rs`.
6. **Remove distributed SBX behavior:** audit `engine/agent/{definition,first_party,registry,mod}.rs`, `data/config/agent_definition.rs`, `engine/error.rs`, `engine/host_cli.rs`, auth helpers, config environment overrides and template tables. Delete SBX routes, support matrix, policy/secret/system-prompt delivery and SBX-only errors. Preserve container credential delivery, native plan modes, preparation-only behavior, automation/profile isolation and custom-agent trust.
7. **UI and historical metadata:** remove `RuntimeIsolation::Sandboxed`, the SBX title label/colour, tips and runtime choices. Old launch metadata containing SBX must use the existing unknown-runtime presentation without failing the whole frame or being relabelled Docker/builtin. Review `src/data/launch_metadata.rs`, worker labels, daemon/remote frames and TUI contracts.
8. **Cleanup/state:** remove SBX discovery and deletion through the shared cleanup paths; retain image and owned-container cleanup for remaining runtimes. Leave old kits, sessions, credentials and state untouched. Document saving guest-only data and inspecting/removing individually selected SBX sandboxes with the external CLI; do not prescribe bulk pruning or automatic data migration.

**Delivery evidence:** both retired names reject before side effects; global repair works with no runtime installed; allowed runtime choices remain correct; old metadata remains readable.

### Phase 2: Collapse the two runtime models into one

1. Replace `ResolvedAgentOptions::{Container, Sandbox}` with `ResolvedContainerOptions` across `AgentRuntimeEngine::build`, launch builders, workflows, daemon wrappers and fakes. Keep fallible option resolution and conflicting-option/mount validation. Remove `paradigm()`, sandbox construction and `OptionVariantMismatch`; remove the obsolete wrapper itself rather than leave a one-variant enum.
2. Replace `DetectedRuntime`'s sum type with the single concrete container-runtime handle (or a small record if needed for notices), preserving `Arc<dyn AgentRuntimeEngine>` injection at command boundaries. Remove `sandbox_runtime` and `require_sandbox_runtime` from `Engines`, shared instance/daemon engine bundles and constructors. Remove optional container-handle branches only where their sole reason was SBX; keep genuine unavailable/deferred/test-engine states explicit.
3. Remove the following fields and helpers from `agent_runtime/capabilities.rs`, updating `container/runtime.rs`, `container/builtin/backend.rs` and every wrapper/fake together:

| Removed distinction | Replacement behavior |
|---|---|
| `arbitrary_host_mounts`, `project_workspace()`, `squad_supported()`, `read_only_workspace()` | All remaining backends support these runtime operations. Remove only this admission branch; retain per-agent/project support, mount authority, platform restrictions, read-only enforcement and worker policy. |
| `mounts_outputs(requested)` | Preserve the request/result condition. A command with no output directory, or a launch that never mounted it, must not report `outputs_mounted: true`. |
| `kit_declarative` | Build container options and use existing image preparation. |
| `has_image_store` | Use the image-store path; unavailable runtime/image-list errors and cleanup ownership still apply. |
| `reports_resource_stats` | Attempt measurement for running agents; retain optional/unavailable values for failed probes and stopped agents. Do not replace unknown with zero or delete the generic unavailable display. |
| `ImageAcquisition::Kit` | Keep `Build` and `Import`, including builtin's per-image builder policy. |

4. **Keep `Capabilities` with `image_acquisition` and `per_launch_vm_settings`.** They still distinguish Docker/Apple from builtin and have production consumers. Keeping this small description avoids replacing real capability decisions with backend-name switches. Do not remove `protected_git_view`, resource ownership/endpoint inspection, checked removal or attach capabilities: these are independent security/lifecycle contracts.
5. Remove the kit-only `AgentRuntimeEngine::ready_agent` operation and `ReadyAgentOptions`, including forwarding methods and test doubles. The container implementation currently only refuses that operation; actual image preparation stays in `ReadyEngine`/`AgentImagePreparer`. Preserve `--prepare-only`, build/import/no-cache behavior, source selection and authentication-not-checked reporting.
6. **Keep `list_running_with_name_prefix`.** Daemon command cleanup calls it to identify owned containers. Remove only the SBX implementation/documentation. Preserve stopped-agent queries, background execution, stats, image operations and wrapper forwarding; do not infer that a method is SBX-only from one mention.
7. Update `command/daemon_api/capabilities.rs`, worker registration/eligibility/result paths and WSP documentation. Keep `lease_read_only`, `outputs` and `outputs_mounted` wire contracts, with existing non-runtime eligibility conditions. Continue refusing unadvertised remote capabilities and preserve the Build/Import distinction where currently used.
8. Revisit `engine/agent/mod.rs` and shared command preparation after removal and flatten helpers whose only job was selecting an option variant. Keep large-prompt staging, read-only mounts, protected Git views, host Docker grant restrictions, profile/credential handling and failure propagation.

**Delivery evidence:** launch/ready/workflow/attach/cleanup paths work through the same production interfaces for the three remaining backends; wire values and unavailable metrics remain truthful.

### Phase 3: Remove SBX tests and test infrastructure without losing shared coverage

- Delete `tests/boundary/sbx/`, `tests/artifact/sbx_smoke/`, `tests/component/engine/sandbox.rs` and `crates/awman-test-support/src/sbx.rs`, including module registrations.
- Remove SBX-only matrix rows and fakes. Inspect shared assertions in native-plan, read-only, project, launch-metadata, daemon, worker, squad and security tests before deleting them; retain their non-SBX journeys. Update fake runtime trait implementations to the simplified interface.
- Remove test-support SBX capabilities, environment variables/overrides and fake-CLI routes from `capability.rs`, `config.rs`, `runtime_env.rs`, `tier.rs`, `lib.rs` and `fake-cli/main.rs`; update `xtask/src/test{,/isolation,/kit}.rs` and native-validation packet handling.
- In `ci/gates.toml`, remove `docker-sbx`, `sbx-test-identity`, `boundary-sbx`, `artifact-sbx-smoke`, `macos-arm64-sbx`, `release.native."native.macos-arm64-sbx"`, both `release.sbx_smoke` entries, SBX environment mappings and all referencing cells/filters. Preserve the non-SBX parts of the large unit-suite inclusion/exclusion expressions.
- Update the source generators and policies in `xtask/src/{manifest,gates,ci,matrix.rs}`, especially manifest schema, release policy, release-plan generation and nightly rendering. Regenerate with `cargo xtask gates render`; do not hand-edit only the generated nightly workflow, nextest config or spec blocks.
- Reconcile `ci/release-coverage-baseline.json`, `ci/release-coverage-migration.json` and `aspec/devops/replacement-ledger.md` with the gate policy. Record “runtime retired” for removed obligations; do not erase historical evidence or drop unrelated mandatory tests to make inventories agree.
- Add the migration, remaining-runtime and release-compatibility coverage below at the lowest useful registered tier. Test counts and one-for-one replacements are not acceptance criteria.

**Delivery evidence:** `cargo xtask gates check` passes; compiled test inventory, suite filters, generated files and coverage migration agree, without an active SBX suite or grant.

### Phase 4: Remove SBX from release and validation tooling

This is the highest-risk phase: active release state, recovery and historical reporting must be separated before deleting executable SBX tooling.

#### 4a. Reduced plan and active execution

- Delete `xtask/src/sbx_validation.rs` and its directory (including shell scripts), `release/sbx.rs`, `release/sbx/` and `release/runtime_smoke/sbx.rs`. Remove `make validate-sbx`, its phony/help entries, `SBX_VALIDATION_DIR`, the xtask command and SBX-only CLI/env plumbing.
- Update both producer and consumer: `gates/release_plan.rs`, `manifest/{schema,release_policy}.rs`, `release/{plan,world,run,journal,evidence,forge_dir,status,progress,error}.rs`, `phases/{hosted,seal}.rs`, native kit code and contract fixtures. New plans, claims, journals and sealed evidence contain no SBX selection, bindings, limits or result requirements.
- Preserve all four assets and the four required host checks: `native.macos-arm64`, `native.macos-arm64-apple`, `native.linux-x64`, `native.linux-x64-docker`. Preserve exact-byte hosted builds, attestations, native kits, inventory/JUnit reconciliation, policy digest checks, seal/readback, confirmation, anonymous verification and receipt rules.
- Move the Apple/Docker checks currently enforced in `runtime_smoke::validate_plan` into the remaining plan validator. Move native telemetry, native fake-host behavior and unfinished-native cancellation out of `runtime_smoke/` before deleting SBX scheduling. Keep native cancellation on interruption, supersede and abandon; a missing cleanup proof is not success.
- `LINUX_HOST` chooses the SSH destination for mandatory Linux KVM and Docker checks only. Keep the existing explicit argument/environment versus saved Git-config precedence and frozen-host recovery checks. Omitted versus explicitly supplied values must select the same obligations. Changing a pinned destination still requires the existing controlled recovery/supersede behavior; removing `sbx-selection-changed` must not allow silent host replacement.
- Remove `mac.sbx.identity`, `linux.sbx.identity`, `*.sbx.kit-build` and `linux.sbx.oci-export` from preflight. Source confirms the latter is the SBX admission export exercise. Remove its predecessor/cache admission requirement, not builtin's independent upgrade fixtures or Docker/image-builder checks.
- `preflight/repair.rs` currently repairs only the SBX kit builder. Remove that execution path and its builder locks/history/probes. Retire `REPAIR=1`/`--repair` with an explicit removal error (including direct xtask use), rather than silently accepting a now-meaningless repair request. Retain read-only `release-doctor` and owned `EXERCISE=1` checks for remaining services.
- Remove SBX deadlines, joins, host-slot work and the Linux Docker-before-SBX dependency. Preserve the remaining two-slots-per-host limit, native deadlines, source/artifact dependencies and cleanup. Update rehearsal/fault-world scenarios and progress/recovery messages to the actual reduced plan.

#### 4b. Versioned state and attempts in progress

Use explicit version boundaries: emit release plan, journal, claim and `release-evidence.json` schema 2 for the reduced contract (currently schema 1). Update every producer/consumer and policy digest in the same change. Seal/receipt formats need no unrelated change if their fields retain their existing meaning. Do not silently ignore SBX fields in an otherwise current-schema document.

| Retained state | Required behavior |
|---|---|
| New reduced-plan attempt | Resume normally with pinned source, plan, host, owner and evidence identities. |
| Legacy unsealed attempt | Detect before host work, dispatch or evidence adoption. Report that the old contract cannot resume under new tooling. Require `SUPERSEDE=1` for a new generation, retaining the same `DECIDED_AT` and archived evidence. Never reinterpret the old generation as a reduced-plan pass. |
| Legacy attempt with unfinished SBX ownership/cleanup | Block supersede/abandon while cleanup remains unresolved. Direct the operator to the original pinned tooling to reconcile it; new tooling must not retain an SBX executor or discard ownership records. |
| Legacy sealed/tagged/published attempt | Read-only status/history remains available. Do not reseal, supersede, republish or strip requirements using the new contract. Finish/reverify with original pinned tooling where needed, or choose a new version. |
| Lost local journal, retained remote legacy claim/seal | Apply the same legacy boundary; never treat missing local state as a fresh release or adopt legacy evidence into the new generation. |
| Unknown future/corrupt schema | Refuse with a diagnostic and preserve the evidence; never guess defaults. |

Keep minimal version-specific data readers for status, archival and migration. They may preserve SBX identifiers and inert JSON, but may not probe an SBX CLI or authorize publication. Update `release-status`, recovery commands, takeover handling and supersede markers so crash recovery retains the boundary. Preserve compare-and-swap claim ownership and archive-before-delete behavior.

#### 4c. Timing history and cohorts

- Current events use schema 2 and requirement set `release-current-v3`. Emit event schema 3 and requirement set `release-current-v4` for the reduced contract, with no SBX-selection field or SBX events. Keep explicit readers for schema-2 and pre-schema ledgers; preserve raw history rather than rewriting it.
- Separate historical SBX inventory/dependency validation from the new four-check inventory. A legacy sample is reported under its original requirement set and selection, never relabelled as current. Keep old timing events, identifiers and compatibility fixtures in a narrow read-only path.
- New cohorts use kind × condition × requirement set × environment; old selection-based cohorts remain separate historical groups. Preserve distinction among production, disposable-repository, prepublication and fault-world samples. A lineage superseded across old/new requirements must remain mixed/historical and ineligible for the new percentiles; do not assign its old work to the new cohort.
- Update `timing/{schema,ledger,recorder,validate,report,stats,critical_path,lifecycle}.rs` and `rehearse_timing.rs`. Version the JSON report if fields/grouping change. Preserve decision lineage, incomplete/lost-ledger diagnostics, source labels, pause/retry accounting and critical-path dependency ordering.
- Keep the existing qualification thresholds: below 10 eligible samples, p50/p95 are `UNMEASURED`; any aggregate acceptance rollup also requires at least 3 cold samples. Keep the under-60-minute, normal-path-at-most-45-minute and p95-at-most-50-minute targets.
- Replace active uses of `release-plan-with-sbx.json` with the reduced fixture, but retain or relocate historical plans (including `release-plan-mac-only-legacy.json`) needed to prove old-state refusal and reporting. Do not delete the only legacy fixtures while promising compatibility.
- Run the fault-world release tests, then operator-host `make release-doctor`, `EXERCISE=1` and `make release REHEARSE=1` with the reduced plan. The expected inventory falls from five/six host checks to four; elapsed-time savings are unmeasured until observed. Report timings over the whole state root, including superseded attempts, and `release-status`; retain evidence and distinguish rehearsal from verified publication.

### Phase 5: Docs, specs and agent instructions

- Update `docs/11-runtimes.md` to list only Docker, Apple and builtin, with a concise SBX migration note, the global repair command and supported-host prerequisites. Explain that changing runtime does not migrate guest-only state or active conversations.
- Review affected current guides and README: getting started, concepts, TUI, sessions, security, workflows, configuration, API/remote, squad, custom agents, daemon and architecture. Remove active SBX tables, labels and examples; preserve descriptions of native provider sandboxes and builtin internals. Regenerate `docs/14-command-reference.md` with `make docs-reference` when command metadata changes.
- Update governing `aspec/architecture/{design,security,work-server-protocol}.md`, `aspec/uxui/cli.md`, `aspec/devops/{release,release-measurements,testing,cicd,localdev,replacement-ledger}.md` and any additional active contracts found by the reference audit. Generated blocks come from the generators. Retain historical work items, measurements and published release notes as history.
- In `AGENTS.md` and `.agents/skills/release-prep/SKILL.md`, replace selected-SBX reporting with the four-check inventory and the legacy reporting boundary. Preserve `DECIDED_AT`, timing targets, retained-evidence reporting and reports on failure/interruption.
- Add user-facing migration notes to `docs/releases/unreleased.md`: both retired spellings, explicit runtime choice, platform limitations, no session migration, manual owned-sandbox cleanup and leaving old files untouched. Do not create a work-item-specific implementation guide in `docs/`.

### Implementation validation order

1. Run focused registered suites as the product and release changes become buildable, including `unit-xtask`, `xtask-release-contract` and `xtask-pipeline` as registered in `ci/gates.toml`.
2. Run `cargo xtask gates render`, `cargo xtask gates check`, `make check` and `make test`; review the inventory/coverage diff so no unrelated cell disappears.
3. Run `make release-rehearse` for fault-world recovery and scheduling. On the required operator Mac/Linux hosts, run doctor inspection/exercises and the prepublication rehearsal, carrying one `DECIDED_AT` through each attempt lineage. Never publish merely to complete this item.
4. Run `make release-timings LEDGER=<whole-state-root>` (also `JSON=1`) and `make release-status VERSION=vX.Y.Z` with the matching rehearsal mode. Retain records, blockers and per-phase/critical-path reporting; do not sum overlapping phases or claim publication timing from `REHEARSE=1`.
5. Audit SBX references across `src crates tests xtask ci templates .github .config Makefile README.md docs aspec .agents AGENTS.md` using `rg -i '\bsbx\b|Sbx[A-Z]|dsbx|docker.?sandbox'`. Allowed remnants are removal diagnostics/tests, migration text, historical documents and narrowly isolated legacy state/timing readers/fixtures. No executable SBX adapter, active selection, requirement or invocation may remain.

### Acceptance criteria

- [x] The reviewed source anchors and governing specs match implementation main; later changes were reconciled before deletion.
- [x] SBX backend, templates, provider contract, CLI dispatch, host overrides, dedicated tests and active gate/release obligations are removed. The reference audit has only documented compatibility/history exceptions.
- [x] Both retired runtime spellings fail in file/env/override/set paths before runtime side effects. CLI/config-error and TUI-fatal presentation work, and global runtime repair preserves unrelated settings.
- [x] `ResolvedAgentOptions` and the detected sandbox variant/handle are gone; redundant capability fields and Kit acquisition are gone, while remaining lifecycle/security operations are retained.
- [ ] Docker, Apple and builtin preserve registered launch, readiness, read-only/Git protection, cancellation and cleanup journeys. Component and fake journeys passed; real native mount, containment and cleanup qualification is **BLOCKED** pending the required granted Mac and Linux hosts.
- [x] New release plans have four assets and four mandatory native checks, with no SBX selection or execution. Linux host precedence/pinning, Apple/Docker policy validation, native cleanup and publication verification remain enforced by contract and fault-world tests.
- [x] Old unsealed attempts require controlled supersede; unresolved ownership blocks cleanup/destruction; old sealed attempts cannot be rewritten by new tooling. Status/history and remote-claim recovery preserve the explicit schema boundary.
- [x] Retained ledgers remain readable under their original requirements; the new requirement set/cohort is separate, mixed lineages are ineligible and percentiles stay `UNMEASURED` until qualified.
- [ ] Gate generation/checks, `make check`, `make test` and default ten-repeat fault-world rehearsal passed. Required real-host doctor inspection, exercises and prepublication rehearsal are **BLOCKED**: provision a supported Apple Silicon Mac and Linux x86_64 KVM/Docker host with required grants and fixtures, then run the release runbook with one `DECIDED_AT` per lineage and retain status/timings.
- [x] Current docs, specs, generated reference, `AGENTS.md`, release-prep skill and unreleased migration notes agree. No user state is automatically deleted or migrated.

### Risks and notes

- **Scope of compatibility:** removal diagnostics, unknown historical launch metadata and inert release/timing readers are intentional exceptions to deleting SBX references. They must not retain runnable support.
- **No blanket “no capability loss” claim:** remaining runtimes support more launch features, but platform availability, persistent SBX sessions and provider state differ. Native host qualification remains necessary.
- **Release history:** preserve old bytes and ownership, including superseded attempts. A smaller required inventory must not make earlier incomplete evidence appear complete.
- **Related:** #154 is already closed as not planned; removal eliminates its SBX-only motivation. Do not remove independent Linux published-upgrade coverage or predecessor policy as collateral cleanup.
- **Validation limits:** final local gates and fault-world rehearsal passed; native behavior and publication timing savings remain unverified. The planned removal version is v0.16.0 and must match the eventual release. A pre-removal controller whose local state is lost may have left live SBX resources that current tooling cannot detect; inspect and reconcile those resources with the original tooling before controlled supersede.


## Edge Case Considerations:

- A valid replacement may be unavailable on this host. Config repair must still save a valid choice without booting it; the next launch reports the real unsupported-platform/KVM/availability error without fallback. Unset continues to select the documented Docker default only when the user explicitly unsets the key.
- Linux x86_64 without usable KVM cannot use builtin. Do not promise every former SBX installation has a drop-in microVM replacement or assert that SBX itself had no virtualization prerequisites. Windows/Linux ARM64 support is not expanded by this item.
- An invalid environment or invocation override can outlive a corrected config file. Diagnostics must identify the effective source; editing the file must not falsely claim that launch is now possible.
- A running older daemon or retained terminal may still report SBX metadata. Reading history must not crash, but a new launch must not adopt/reuse that SBX execution or send cleanup to a different runtime.
- Profile leases, project-use markers and other persisted runtime identities need an audit. Unknown/retired identity must not become proof of resource absence, authorize profile deletion or be mapped to the selected replacement runtime.
- Existing SBX sandboxes may contain unexported files or credentials. The new `clean` path must not delete them; old release ownership records must survive unresolved cleanup.
- Shared host checks, built-in sandbox naming, provider `--sandbox` flags and `TestSandbox` are not removal targets. Review search matches semantically rather than deleting every occurrence of “sandbox”.

## Test Considerations:

Use `awman-test-support`, private homes, owned processes, deadlines and typed resource grants. No host provider agent execution; missing real infrastructure is blocked evidence, never a passing skip.

| Tier / existing area | Required evidence |
|---|---|
| Pure config/metadata contracts | Both retired names yield the same removal hint through supported config sources; three valid choices round-trip; unknown metadata remains unknown. Invalid writes leave config unchanged. |
| Component startup/config + frontend contracts | Existing SBX file → CLI refusal/TUI modal → global set/unset → valid config; no runtime construction, daemon bootstrap, ping or refresh on refusal/repair. Test environment conflict and invalid unrelated config. |
| Component launch/ready/project/daemon/worker | Existing registered journeys for chat, exec, workflow, attach/cancel and cleanup on the three backends/fakes. Preserve read-only/protected Git mounts, independent native plan mode, preparation-only, owner-scoped cancellation and API/WSP parity. |
| Component output/stats | Output directory absent/present and pre-launch failure preserve accurate `outputs_mounted`; failed/stopped metrics remain unavailable. Preserve Build/Import and per-launch builtin settings. |
| xtask gate/release contract + pipeline | Four assets/four required native checks, no SBX grant/probe/export/repair; explicit and saved Linux host choose identical obligations. Prove Apple/Docker validation and native cleanup survived moving out of `runtime_smoke/`. Preserve failure, missing evidence, tampered identity, interrupted upload, lost response, retry, seal and verification cases. |
| Legacy state/timing fixtures | Mac-only and Linux-selected schema-1 plans/claims/journals, sealed and unsealed states, missing journal, supersede/cleanup interruption, schema-2 and pre-schema ledgers, malformed/future data, and a mixed old/new state root. No old evidence admission, history rewrite, cohort pooling or invented measured finish. |
| Artifact/boundary/native qualification | Narrow shipped-CLI refusal/repair checks where components cannot prove entrypoint behavior, plus applicable remaining Docker/Apple/builtin registered checks on granted hosts. A Linux fake does not certify native mounts or process containment. |

## Codebase Integration:

- Follow the repository's `AGENTS.md`, work-item template, architecture/security specs and manifest testing system. Layer 0 owns config, serialized identities and inert history; Layer 1 owns remaining runtime/image operations; Layer 2 owns startup, admission and lifecycle; frontends present shared outcomes. Keep release-plan generation gates-owned and update consumers together. Do not add backend-name switches, unregistered suites, old harness fallbacks or a second release workflow to avoid the migration.

## Documentation

After implementation is complete, update user-facing documentation in `docs/` to reflect the current state of the tool:

- **Update existing feature docs** (Phase 5 above lists them: `docs/11-runtimes.md`, the affected guides and README, and the migration notes in `docs/releases/unreleased.md`)
- **Create new user guides only if a new user-visible feature warrants it** (none is expected for this removal)
- **Never create work-item-specific docs** (e.g., no "WI 0157 implementation guide" in published docs)
- **Keep all technical/implementation details in work item specs or code comments**, not in `docs/`
- **Docs are for end users**, not for developers trying to understand implementation

See `AGENTS.md` for more guidance on documentation standards.
