# Work Item: Enhancement

Title: Unify workflow attachment owners and terminal control across launch origins
Issue: Draft follow-up to [#180](https://github.com/prettysmartdev/awman/issues/180) (issue number to be assigned)

## Summary

WI 0180 delivered the Squad pseudo-project, its permanent dashboard, daemon-held task tabs, and the shared workflow execution and presentation path used by ordinary TUI workflow tabs. Whole-run Squad attachment now opens the execution owner's existing tab, including live terminals, workflow overview, countdowns and Workflow Control Board (WCB). The original detach regression is fixed.

Complete the remaining generic owner-publication, attachment and multi-viewer control work. Make an authorized attachment to any running workflow consume the same authoritative presentation, execution controls and lifecycle contracts, regardless of its launch origin. Keep the existing shared workflow drive and resident Squad tab set.

### Current state

| Execution owner or launch origin | Delivered state | Remaining work |
|---|---|---|
| Squad resident task run (`run_`) | Ordinary instance-backed workflow tab; whole-run attach resolves its immutable owner tab and opens a scoped secondary view. | Bring the same owner contract to every origin and filtered workflow selector. |
| Ordinary daemon-backed TUI tab or relayed CLI session (`tab_`) | Shared instance, workflow frontend, snapshot/delta and terminal presenter already exist. | Publish and resolve an immutable command invocation within the reusable tab for generic attachment. |
| Builtin TUI or locally executing CLI workflow | Runs through the shared workflow command; a builtin TUI uses the ordinary tab presenter. | Publish a reachable, authorized execution owner while retaining local execution and lifetime. |
| Daemon API, queue, worker push and worker pull (`cmd_` and worker lease identities) | Existing command/run state and terminal publication support monitoring. | Expose full authoritative workflow presentation and control through the shared owner contract. |

The generic polling follower remains for targets without a published owner tab and for explicit step/container selectors. Ordinary tab terminals still use eager, first-come input grants, while resident run terminals support explicit on-demand transfer. These differences were recorded during the WI 0180 adversarial review.

## User Stories

### User Story 1

As a user monitoring a running workflow, I want to attach to its exact invocation from an ordinary TUI tab, including workflows launched by another TUI, the CLI, an API client or a worker, so I can observe and steer it with the normal workflow controls.

### User Story 2

As a user with several frontends, I want a consistent way to claim a terminal for input and resize, see who holds its grant, and detach without ending the producer, so switching between viewers works for every workflow.

## Implementation Details

### 1. Publish and resolve the execution owner

- Inventory the ordinary daemon and builtin TUI, local and relayed CLI, daemon/API, worker push and worker pull launch paths. Give every live workflow an immutable invocation identity and a reachable execution-owner handle through the existing instance/owner presentation contracts.
- A reusable instance tab must be scoped to its particular active invocation. An attachment cannot follow a replacement command in the same tab or a later scheduled task run.
- Publish the authoritative current snapshot, subsequent ordered deltas, terminal identities, pending decision identities and workflow-control endpoint through the common owner interface. Reuse the resident task owner handoff in `AttachCommand`, `RemoteInstanceBackend` and the ordinary tab presenter.
- Bridge locally owned workflows and worker execution through authenticated, lifecycle-bound owner publication. Preserve builtin execution and local CLI behavior. An unreachable owner or insufficient authority produces a clear, typed failure. Never discover arbitrary runtime containers or widen existing access.
- Keep Squad daemon-owned and always interactive. Worker push and pull retain their existing interactive/headless settings; a headless run exposes the workflow state and controls its execution owner actually supports.

### 2. One authoritative attachment path

- Resolve generic `attach` command, task, terminal and explicit step/container selectors to the pinned invocation and execution owner. Preserve the existing CLI flags, aliases, history and terminal-only behavior for non-workflow targets.
- For a workflow, consume the actual owner presentation and control feeds with the same container slots, launch metadata, OSC statuses/colours, overview, countdowns, WCB and dialog routing as direct execution. A filtered selector focuses the intended launch in that pinned run. It must never change the run or select a different terminal silently.
- Remove the reduced workflow polling follower once the owner contract covers the supported origins. Maintain bounded, redacted terminal replay, reconnect and snapshot resynchronization.
- Preserve the separation between closing an owned workflow tab, explicit abort/cancel, and closing or detaching a viewer. Both detach shortcuts remain effective in every phase, including pending dialogs, agent-step and parallel execution. Viewer cleanup releases subscriptions and grants promptly while the producer continues.

### 3. Unify terminal input and workflow authority

- Use the existing terminal hub grant system for ordinary instance-tab terminals and resident run terminals with identical on-demand input/resize acquisition and transfer semantics. Preserve the normal primary-presenter experience and existing observer restrictions.
- Connecting, restoring a snapshot, or rendering a passive view must never steal another viewer's input grant. Concurrent explicit claims yield exactly one holder. Transfer and release retain the correct PTY size and report the current holder to viewers.
- Remove the owner-kind-specific transfer, holder-state and resize-release branches once the common claim behavior is qualified. Preserve terminal-only attach and legacy protocol compatibility where needed.
- Workflow mutation authorization remains separate from terminal input authority. Read-only viewers inspect current decisions and countdowns but cannot mutate the workflow, type into the producer or resize its PTY.
- Fence dialogue and workflow-control requests with the actual invocation, dialog identity, launch identity and countdown generation. Handle delayed WCB-open requests for the same launch after a prior board was resolved. Legitimate repeat requests remain possible; stale or duplicate requests cannot independently advance or cancel a run. Never replay uncertain mutations after reconnect.

### 4. Finish synchronization and parity qualification

- Exercise live mixed-backend TUI reconnect after an actual daemon restart, including a focused terminal during an in-flight task. Show owner loss honestly and recover the correct current state when the owner is reachable.
- Qualify aggregate snapshot size and bounded replay/backpressure with very large resident tab sets and parallel launches. Restore ordinary git/ACP/last-container facts, command completion history and historical per-view resource statistics with honest availability.
- Serialize competing explicit feature-enable/start config writes across processes. Qualify simultaneous task creation, delete/recreate and cancel races at dashboard entry points, and ordinary concurrent tab-open waiter ordering.
- Extend the architecture gate beyond Squad-named identifiers to catch origin-specific branches hidden behind neutral names in the shared run, attachment, terminal grant and control paths. Retain the existing dashboard/sidebar, scheduling, owner lifetime and start-of-run-data exceptions with reviewed allowlist entries.

## Acceptance Criteria

- [ ] Each listed launch origin has a demonstrated generic owner-backed attachment path with stable invocation identity, authoritative current state, history, live controls and explicit unreachable/unauthorized failures.
- [ ] Equivalent ordinary and Squad workflow tabs, and attachments to those workflows, use the same presentation and control implementation for equivalent state and authority.
- [ ] Static/dynamic workflows, leaders, setup/teardown, sequential/parallel slots and filtered selectors restore and follow the correct invocation through replacement, countdowns and decisions.
- [ ] Ordinary and resident terminal viewers share one grant acquisition/transfer/release path. Passive viewers cannot steal control, competing claims yield one holder, and read-only viewers cannot mutate terminals or workflow state.
- [ ] Explicit abort/cancel reaches the intended invocation/launch exactly once. Viewer detach/close and connection loss leave the producer running and permit prompt reattachment.
- [ ] Actual multi-TUI restart recovery, aggregate snapshot bounds, remaining delayed/concurrent-control cases and dashboard/feature-enable races are either implemented and proved or have an explicit documented supported limit agreed by the maintainer.
- [ ] The architecture and behavior parity gates cover the shared owner and grant paths, and the remaining origin-specific workflow follower is removed.
- [ ] Registered tests, `make check`, `make test` and a focused real-terminal smoke pass. The API audit documents the disposition and executed evidence for every remaining gap.

## Edge Case Considerations

- A command is replaced in a reusable local or daemon instance tab while discovery, admission, dialogue response or cancellation is in flight.
- A worker lease expires or is reassigned, a local execution owner disappears, or the daemon restarts during an attached run.
- An explicit terminal, step or container is replaced during leader handoff or a parallel workflow. A stale reference cannot silently retarget control.
- Multiple viewers claim simultaneously, a primary remains connected, a grant is revoked, or a read-only viewer attempts a producer mutation.
- Snapshot fragmentation, output lag, absent OSC reports, no active PTY, headless runs and truncated replay remain distinguishable; no stale status or phantom control capability is introduced.
- Viewer teardown races transport loss, completion and a pending board, and remains bounded without retransmission of uncertain control actions.

## Test Considerations

- Extend the registered component command, daemon, frontend, Squad, worker and core-internals suites using `awman-test-support` private state and deterministic runtimes.
- Drive each origin through its production command admission and owner publication. Compare ordinary execution, resident task tab and generic attachment snapshots, deltas, slots, replay, countdowns, WCB availability, authority and control routing.
- Add real key-routing tests for detach versus abort, including PTY focus, parallel and minimized slots, existing countdown/board, replacement and immediate reattachment.
- Exercise stale invocation/dialog/launch/countdown IDs, read-only and competing viewers, delayed same-launch board requests, terminal transfer, reconnect without uncertain replay, simultaneous actions and large snapshots.
- Retain WI 0180's registered dynamic parity and real-terminal tests. Its final review passed all lint and 702 selected unit tests in `make check`, and all 3,902 selected test executions in `make test`. That evidence establishes the delivered scope; the new tests must qualify the remaining origins and race boundaries.
- Follow `aspec/devops/testing.md` and `ci/gates.toml`. Missing infrastructure is blocked evidence.

## Codebase Integration

- Follow `AGENTS.md` and the existing contracts in `aspec/architecture/design.md` (Squad tab set, shared run path and attachment; multi-frontend synchronization), `aspec/architecture/security.md`, and `aspec/uxui/cli.md`.
- Reuse `src/command/commands/attach.rs`, `attach/{resolve,follow}.rs`, `src/command/instance/{host,remote,authority,relay,backend}.rs`, `src/data/{terminal,frontend_protocol,instance_snapshot}.rs` and the existing worker command/lease publication contracts.
- Unify grants through `src/command/terminals/operations.rs` and `src/engine/terminal_hub/`. Reuse `src/frontend/tui/owner_views.rs`, the ordinary tab presenter and its existing key handlers. Preserve the one-code-path gate in `tools/one-code-path.sh` and its reviewed allowlist.
- Maintain host-agent isolation, mount scope, output redaction, authorization and existing network exposure restrictions. No new host execution mechanism is permitted.

## Documentation

Update the existing user guides for TUI usage, agent sessions, workflows, the daemon, remote mode, engine/frontends and Squad to document the newly supported attachment origins and common terminal-control behavior. Describe verified capabilities and remaining supported limits. Regenerate `docs/14-command-reference.md` if catalogue entries change.
