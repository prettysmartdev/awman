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
| External boundaries | Docker, registry, Git transports, template builds, Apple image-store export/cache and sbx | `tests/boundary` |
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
all four assets, four native checks and the Mac SBX smoke. Moved to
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
